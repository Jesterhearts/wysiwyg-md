//! Startup terminal capability and theme probing.
//!
//! Every startup probe ends with a Primary Device Attributes query (DA1,
//! `CSI c`) as a sentinel and blocks until the terminal replies with
//! `CSI ? ... c` (or the user cancels startup with Ctrl-C, or the input stream
//! closes or errors).
//!
//! Intentional design choice and accepted tradeoffs:
//! - VT100-compatible terminals process control sequences in FIFO order, emit
//!   replies for supported queries before answering DA1, and silently ignore
//!   unsupported queries. Relying on DA1 as the synchronization boundary keeps
//!   startup probing completely separate from the post-startup input loop.
//! - We intentionally do NOT bound the DA1 wait with a timeout, because a
//!   timeout reintroduces post-startup escape-sequence completion while the
//!   user is editing. Instead, pressing Ctrl-C (`0x03`) aborts startup with an
//!   interrupted error (restoring the terminal via `TerminalSession::drop`) if
//!   a non-compliant PTY never replies to DA1.
//! - Non-TTY stdout, mismatched input/output terminals, or an unset, empty, or
//!   `dumb` `TERM` skip probing up front so startup never blocks waiting on a
//!   terminal that cannot answer the query.
//! - Reading strictly one byte at a time stops on the final `c` byte of DA1,
//!   leaving all user input arriving after DA1 unread in the terminal buffer
//!   for the main input reader. Non-probe bytes arriving before DA1 are
//!   intentionally discarded.

use std::env;
use std::io;
use std::io::Write;
#[cfg(all(unix, test))]
use std::os::fd::BorrowedFd;
use std::time::Duration;
use std::time::Instant;

use super::TerminalCapabilities;
use super::TerminalTheme;
use super::platform;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeOutcome<T> {
    Ready(T),
    /// The user pressed Ctrl-C while waiting for the terminal's DA1 sentinel.
    Interrupted,
}

const FULL_CAPABILITIES_PROBE: &[u8] = b"\x1b[H\x1b]66;w=2; \x1b\\\x1b[6n\x1b[H\x1b]66;s=2;X\x1b\\\x1b[6n\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[?996n\x1b]11;?\x1b\\\x1b[c";

const THEME_ONLY_PROBE: &[u8] = b"\x1b[?996n\x1b]11;?\x1b\\\x1b[c";

fn is_kitty_graphics_probe_ok(data: &[u8]) -> bool {
    let Ok(body) = std::str::from_utf8(data) else {
        return false;
    };
    let Some(rest) = body.strip_prefix('G') else {
        return false;
    };
    let Some((header, payload)) = rest.split_once(';') else {
        return false;
    };
    header.split(',').any(|kv| kv == "i=31") && payload == "OK"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeMode {
    /// Expects CPR #1 for `w=2` (explicit width) and CPR #2 for `s=2` (sizing),
    /// followed by optional Kitty graphics and theme replies before DA1.
    FullCapabilities,
    /// Expects optional theme replies before the trailing DA1 sentinel.
    ThemeOnly,
}

struct CapabilityProbeActor {
    mode: ProbeMode,
    sizing: bool,
    explicit_width: bool,
    graphics: bool,
    dsr_theme: Option<TerminalTheme>,
    osc11_theme: Option<TerminalTheme>,
    cprs_seen: u8,
    saw_da1: bool,
}

impl CapabilityProbeActor {
    fn new(mode: ProbeMode) -> Self {
        Self {
            mode,
            sizing: false,
            explicit_width: false,
            graphics: false,
            dsr_theme: None,
            osc11_theme: None,
            cprs_seen: 0,
            saw_da1: false,
        }
    }
}

fn parse_probe_byte(
    parser: &mut vtparse::VTParser,
    actor: &mut CapabilityProbeActor,
    byte: u8,
) {
    parser.parse_byte(byte, actor);
    // `vtparse` consumes `0x1b` as an invalid UTF-8 continuation byte when
    // exiting `Utf8Sequence` back to either `Ground` or `OscString`. Feeding
    // `0x1b` a second time transitions `Ground` or `OscString` into `Escape`
    // and is a no-op when the parser is already in `Escape`.
    if byte == 0x1b {
        parser.parse_byte(byte, actor);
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
        if let [b"11", color, ..] = params
            && let Some((r, g, b)) = parse_osc_rgb(color)
        {
            self.osc11_theme = Some(theme_from_rgb(r, g, b));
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
        // Primary Device Attributes (DA1) reply: CSI ? <params> c.
        if byte == b'c'
            && matches!(params.first(), Some(vtparse::CsiParam::P(b'?')))
            && params[1..].iter().all(|param| {
                matches!(
                    param,
                    vtparse::CsiParam::Integer(_) | vtparse::CsiParam::P(b';')
                )
            })
        {
            self.saw_da1 = true;
            return;
        }
        if self.mode == ProbeMode::FullCapabilities
            && byte == b'R'
            && let [
                vtparse::CsiParam::Integer(row),
                vtparse::CsiParam::P(b';'),
                vtparse::CsiParam::Integer(col),
            ] = params
        {
            let widened = *row == 1 && *col == 3;
            match self.cprs_seen {
                0 => self.explicit_width = widened,
                1 => self.sizing = widened,
                _ => {}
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
        if is_kitty_graphics_probe_ok(&data) {
            self.graphics = true;
        }
    }
}

pub(super) trait ProbeByteSource {
    fn read_byte(
        &mut self,
        timeout: Option<Duration>,
    ) -> io::Result<Option<u8>>;

    fn flush_input(&mut self);
}

enum ProbeResult {
    Completed(CapabilityProbeActor),
    Interrupted,
    Unavailable,
}

const INTERRUPT_DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

fn drain_on_interrupt(
    source: &mut impl ProbeByteSource,
    parser: &mut vtparse::VTParser,
    actor: &mut CapabilityProbeActor,
    timeout: Duration,
) {
    // Give already-queued or in-flight probe replies a short bounded window to
    // reach DA1 so they do not leak into the parent shell after
    // `TerminalSession::drop` restores cooked mode. A second Ctrl-C (`0x03`)
    // exits immediately.
    let deadline = Instant::now() + timeout;
    while !actor.saw_da1 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match source.read_byte(Some(remaining)) {
            Ok(Some(0x03)) | Ok(None) | Err(_) => break,
            Ok(Some(byte)) => parse_probe_byte(parser, actor, byte),
        }
    }
    if !actor.saw_da1 {
        source.flush_input();
    }
}

fn run_probe_with_source(
    source: &mut impl ProbeByteSource,
    out: &mut impl Write,
    probe: &[u8],
    mode: ProbeMode,
) -> ProbeResult {
    if out.write_all(probe).is_err() || out.flush().is_err() {
        return ProbeResult::Unavailable;
    }
    let mut parser = vtparse::VTParser::new();
    let mut actor = CapabilityProbeActor::new(mode);
    while !actor.saw_da1 {
        match source.read_byte(None) {
            Ok(Some(0x03)) => {
                drain_on_interrupt(source, &mut parser, &mut actor, INTERRUPT_DRAIN_TIMEOUT);
                return ProbeResult::Interrupted;
            }
            Ok(Some(byte)) => parse_probe_byte(&mut parser, &mut actor, byte),
            Ok(None) | Err(_) => break,
        }
    }
    if actor.saw_da1 {
        ProbeResult::Completed(actor)
    } else {
        ProbeResult::Unavailable
    }
}

#[cfg(all(unix, test))]
fn run_unix_probe_on_fd(
    fd: BorrowedFd<'_>,
    out: &mut impl Write,
    probe: &[u8],
    mode: ProbeMode,
) -> ProbeResult {
    struct FdSource<'a>(BorrowedFd<'a>);

    impl ProbeByteSource for FdSource<'_> {
        fn read_byte(
            &mut self,
            timeout: Option<Duration>,
        ) -> io::Result<Option<u8>> {
            super::unix::read_probe_byte_fd(self.0, timeout)
        }

        fn flush_input(&mut self) {
            let _ = rustix::termios::tcflush(self.0, rustix::termios::QueueSelector::IFlush);
        }
    }

    let mut source = FdSource(fd);
    run_probe_with_source(&mut source, out, probe, mode)
}

fn run_platform_probe(
    probe: &[u8],
    mode: ProbeMode,
) -> ProbeResult {
    let Some(mut source) = platform::ProbeSource::open() else {
        return ProbeResult::Unavailable;
    };
    run_probe_with_source(&mut source, &mut io::stdout(), probe, mode)
}

pub fn detect_kitty_capabilities() -> ProbeOutcome<TerminalCapabilities> {
    // Measure OSC 66 explicit-width (`w=2`) and text-sizing (`s=2`) advances
    // separately, query Kitty graphics support, query DEC color scheme
    // preference (CSI ? 996 n), query OSC 11 background color, and finish with
    // DA1 (CSI c) as a sentinel before the main input loop starts.
    let actor = match run_platform_probe(FULL_CAPABILITIES_PROBE, ProbeMode::FullCapabilities) {
        ProbeResult::Completed(actor) => actor,
        ProbeResult::Interrupted => return ProbeOutcome::Interrupted,
        ProbeResult::Unavailable => {
            return ProbeOutcome::Ready(TerminalCapabilities {
                theme: fallback_theme(),
                ..TerminalCapabilities::PLAIN
            });
        }
    };
    let colorfgbg = env::var("COLORFGBG").ok();
    let theme = resolve_theme(actor.dsr_theme, actor.osc11_theme, colorfgbg.as_deref());
    ProbeOutcome::Ready(TerminalCapabilities {
        sizing: actor.sizing,
        explicit_width: actor.explicit_width,
        graphics: actor.graphics,
        curly_underlines: true,
        theme,
    })
}

pub fn detect_theme_capabilities() -> ProbeOutcome<TerminalTheme> {
    let actor = match run_platform_probe(THEME_ONLY_PROBE, ProbeMode::ThemeOnly) {
        ProbeResult::Completed(actor) => actor,
        ProbeResult::Interrupted => return ProbeOutcome::Interrupted,
        ProbeResult::Unavailable => return ProbeOutcome::Ready(fallback_theme()),
    };
    let colorfgbg = env::var("COLORFGBG").ok();
    ProbeOutcome::Ready(resolve_theme(
        actor.dsr_theme,
        actor.osc11_theme,
        colorfgbg.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::CapabilityProbeActor;
    use super::ProbeMode;
    use super::is_kitty_graphics_probe_ok;
    use super::parse_probe_byte;
    use crate::document::Document;
    use crate::images::write_test_png;
    use crate::tabs::Tab;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn kitty_capability_probe_parsing_and_sizing_only_rendering() {
        use crate::terminal::event::Event;

        // Kitty graphics probe response parsing recognizes only a matching
        // `i=31` `OK` reply, and `vtparse::VTParser` + `CapabilityProbeActor`
        // decodes split CPR, APC, and DA1 replies independently.
        assert!(is_kitty_graphics_probe_ok(b"Gi=31;OK"));
        assert!(is_kitty_graphics_probe_ok(b"Gi=31,p=0;OK"));
        assert!(!is_kitty_graphics_probe_ok(b"Gi=31;ENOTSUP"));
        assert!(!is_kitty_graphics_probe_ok(b"Gi=99;OK"));
        assert!(!is_kitty_graphics_probe_ok(b"not_kitty"));

        let mut vt = vtparse::VTParser::new();
        let mut actor = CapabilityProbeActor::new(ProbeMode::FullCapabilities);
        for chunk in [
            &b"ignored"[..],
            &b"\x1b[1;3R"[..],
            &b"\x1b[1;3R"[..],
            &b"\x1b"[..],
            &b"_Gi="[..],
            &b"31;OK\x1b"[..],
            &b"\\\x1b[?62;c"[..],
        ] {
            for &b in chunk {
                parse_probe_byte(&mut vt, &mut actor, b);
            }
        }
        assert!(actor.saw_da1);
        assert!(actor.explicit_width);
        assert!(actor.sizing);
        assert!(actor.graphics);
        assert!(vt.is_ground());

        // Foot-like terminal: supports explicit width (`w=2`) without text
        // sizing (`s=2`) or Kitty graphics.
        let mut vt_w_only = vtparse::VTParser::new();
        let mut actor_w_only = CapabilityProbeActor::new(ProbeMode::FullCapabilities);
        for &b in b"\x1b[1;3R\x1b[1;2R\x1b[?62;4;22;28c" {
            parse_probe_byte(&mut vt_w_only, &mut actor_w_only, b);
        }
        assert!(actor_w_only.saw_da1);
        assert!(actor_w_only.explicit_width);
        assert!(!actor_w_only.sizing);
        assert!(!actor_w_only.graphics);
        assert!(vt_w_only.is_ground());

        let mut vt_plain = vtparse::VTParser::new();
        let mut actor_plain = CapabilityProbeActor::new(ProbeMode::FullCapabilities);
        for &b in b"\x1b[1;1R\x1b[1;2R\x1b_Gi=31;ENOTSUP\x1b\\\x1b[?6c" {
            parse_probe_byte(&mut vt_plain, &mut actor_plain, b);
        }
        assert!(actor_plain.saw_da1);
        assert!(!actor_plain.explicit_width);
        assert!(!actor_plain.sizing);
        assert!(!actor_plain.graphics);
        assert!(vt_plain.is_ground());

        let mut vt_gfx_only = vtparse::VTParser::new();
        let mut actor_gfx_only = CapabilityProbeActor::new(ProbeMode::FullCapabilities);
        for &b in b"\x1b[1;1R\x1b[1;2R\x1b_Gi=31;OK\x9c\x1b[?1;2c" {
            parse_probe_byte(&mut vt_gfx_only, &mut actor_gfx_only, b);
        }
        assert!(actor_gfx_only.saw_da1);
        assert!(!actor_gfx_only.explicit_width);
        assert!(!actor_gfx_only.sizing);
        assert!(actor_gfx_only.graphics);
        assert!(vt_gfx_only.is_ground());

        // Long DA1 replies that exceed vtparse's parameter buffer still set
        // `saw_da1`, while DA2 (`CSI > ... c`) and Cursor Right (`CSI C`) do
        // not trigger the sentinel. Incomplete UTF-8 bytes immediately before
        // DA1 also do not hide the sentinel's ESC byte.
        let mut vt_long = vtparse::VTParser::new();
        let mut actor_long = CapabilityProbeActor::new(ProbeMode::ThemeOnly);
        for &b in b"\x1b[>0;276;0c\x1b[C\x1b[1;5C" {
            parse_probe_byte(&mut vt_long, &mut actor_long, b);
        }
        assert!(!actor_long.saw_da1);
        for &b in b"\x1b[?64;1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17;18;19;20c" {
            parse_probe_byte(&mut vt_long, &mut actor_long, b);
        }
        assert!(actor_long.saw_da1);
        assert!(vt_long.is_ground());

        for broken_utf8_prefix in [
            &b"\xc3"[..],
            &b"\xe2\x80"[..],
            &b"\xf0\x9f\x98"[..],
            &b"\x1b]11;\xc3"[..],
            &b"\x1b]11;\xe2\x80"[..],
        ] {
            let mut vt_utf8 = vtparse::VTParser::new();
            let mut actor_utf8 = CapabilityProbeActor::new(ProbeMode::ThemeOnly);
            for &b in broken_utf8_prefix.iter().chain(b"\x1b[?6c") {
                parse_probe_byte(&mut vt_utf8, &mut actor_utf8, b);
            }
            assert!(
                actor_utf8.saw_da1,
                "incomplete UTF-8 prefix {broken_utf8_prefix:x?} must not hide DA1"
            );
            assert!(vt_utf8.is_ground());
        }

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
                Ok(Event::Key(crate::terminal::event::KeyEvent::new(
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
    fn unix_probe_blocks_for_da1_sentinel_and_preserves_trailing_input() {
        use std::fs::File;
        use std::io::Read;
        use std::io::Write;
        use std::os::fd::AsFd;
        use std::thread;
        use std::time::Duration;

        use super::super::unix::same_terminal;
        use super::super::unix::should_probe_term;
        use super::FULL_CAPABILITIES_PROBE;
        use super::ProbeResult;
        use super::THEME_ONLY_PROBE;
        use super::run_unix_probe_on_fd;

        // 1. Full capabilities probe collects split replies arriving over time,
        //    blocks until DA1 arrives, and stops on the final 'c' byte so user
        //    bytes right after DA1 stay in the fd for the main input reader.
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let sender = thread::spawn(move || {
            writer.write_all(b"\x1b[1;3R\x1b[1;3R").unwrap();
            thread::sleep(Duration::from_millis(20));
            writer
                .write_all(b"\x1b_Gi=31;OK\x1b\\\x1b[?997;2n\x1b]11;rgb:00/00/00\x1b\\")
                .unwrap();
            thread::sleep(Duration::from_millis(20));
            writer.write_all(b"\x1b[?62;chi\x11").unwrap();
        });
        let mut sink = Vec::new();
        let ProbeResult::Completed(actor) = run_unix_probe_on_fd(
            reader.as_fd(),
            &mut sink,
            FULL_CAPABILITIES_PROBE,
            ProbeMode::FullCapabilities,
        ) else {
            panic!("probe must complete on DA1");
        };
        sender.join().unwrap();
        assert_eq!(sink, FULL_CAPABILITIES_PROBE);
        assert!(actor.saw_da1);
        assert!(actor.explicit_width);
        assert!(actor.sizing);
        assert!(actor.graphics);
        assert_eq!(actor.dsr_theme, Some(crate::terminal::TerminalTheme::Light));
        assert_eq!(
            actor.osc11_theme,
            Some(crate::terminal::TerminalTheme::Dark)
        );
        let mut remaining = [0u8; 3];
        reader.read_exact(&mut remaining).unwrap();
        assert_eq!(
            &remaining, b"hi\x11",
            "probe must stop at DA1 and leave trailing user input untouched"
        );

        // 2. Unsupported optional probes (no APC, no DSR 997, no OSC 11) still
        //    finish cleanly when DA1 arrives, even when user keys, bare ESC,
        //    incomplete OSC, or incomplete UTF-8 precede DA1.
        let (mut reader2, mut writer2) = std::io::pipe().unwrap();
        writer2
            .write_all(b"\x1b\x1b[1;3R\x1b[C\x1b[1;2R\x1b[>0;276;0c\x1b]11;\xc3\x1b[?6cz")
            .unwrap();
        drop(writer2);
        let mut sink2 = Vec::new();
        let ProbeResult::Completed(actor2) = run_unix_probe_on_fd(
            reader2.as_fd(),
            &mut sink2,
            FULL_CAPABILITIES_PROBE,
            ProbeMode::FullCapabilities,
        ) else {
            panic!("probe must complete on DA1");
        };
        assert!(actor2.saw_da1);
        assert!(actor2.explicit_width);
        assert!(!actor2.sizing);
        assert!(!actor2.graphics);
        assert_eq!(actor2.dsr_theme, None);
        assert_eq!(actor2.osc11_theme, None);
        let mut next = [0u8; 1];
        reader2.read_exact(&mut next).unwrap();
        assert_eq!(&next, b"z");

        // 3. Non-blocking fd waits via poll until delayed ThemeOnly replies and
        //    DA1 arrive.
        let (mut reader3, mut writer3) = std::io::pipe().unwrap();
        let flags = rustix::fs::fcntl_getfl(reader3.as_fd()).unwrap();
        rustix::fs::fcntl_setfl(reader3.as_fd(), flags | rustix::fs::OFlags::NONBLOCK).unwrap();
        let sender3 = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            writer3
                .write_all(b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?1;2cQ")
                .unwrap();
        });
        let mut sink3 = Vec::new();
        let ProbeResult::Completed(actor3) = run_unix_probe_on_fd(
            reader3.as_fd(),
            &mut sink3,
            THEME_ONLY_PROBE,
            ProbeMode::ThemeOnly,
        ) else {
            panic!("non-blocking probe must complete on DA1");
        };
        sender3.join().unwrap();
        assert_eq!(sink3, THEME_ONLY_PROBE);
        assert_eq!(
            actor3.osc11_theme,
            Some(crate::terminal::TerminalTheme::Light)
        );
        rustix::fs::fcntl_setfl(reader3.as_fd(), flags).unwrap();
        let mut trailing = [0u8; 1];
        reader3.read_exact(&mut trailing).unwrap();
        assert_eq!(&trailing, b"Q");

        // 4. Ctrl-C (0x03) while waiting on a peer that never sends DA1 cancels
        //    probing within a bounded drain window, and drains both queued and
        //    shortly delayed in-flight probe replies through DA1.
        let (reader_ctrlc, mut writer_ctrlc) = std::io::pipe().unwrap();
        let sender_ctrlc = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            writer_ctrlc.write_all(b"\x03").unwrap();
        });
        let mut sink_ctrlc = Vec::new();
        let ctrlc_result = run_unix_probe_on_fd(
            reader_ctrlc.as_fd(),
            &mut sink_ctrlc,
            THEME_ONLY_PROBE,
            ProbeMode::ThemeOnly,
        );
        sender_ctrlc.join().unwrap();
        assert!(matches!(ctrlc_result, ProbeResult::Interrupted));

        let (mut reader_ctrlc_delayed, mut writer_ctrlc_delayed) = std::io::pipe().unwrap();
        let sender_ctrlc_delayed = thread::spawn(move || {
            writer_ctrlc_delayed.write_all(b"\x03").unwrap();
            thread::sleep(Duration::from_millis(15));
            writer_ctrlc_delayed
                .write_all(b"\x1b[1;3R\x1b[?997;1n\x1b[?62;c")
                .unwrap();
        });
        let mut sink_ctrlc_delayed = Vec::new();
        let ctrlc_delayed_result = run_unix_probe_on_fd(
            reader_ctrlc_delayed.as_fd(),
            &mut sink_ctrlc_delayed,
            FULL_CAPABILITIES_PROBE,
            ProbeMode::FullCapabilities,
        );
        sender_ctrlc_delayed.join().unwrap();
        assert!(matches!(ctrlc_delayed_result, ProbeResult::Interrupted));
        let mut leftover = Vec::new();
        reader_ctrlc_delayed.read_to_end(&mut leftover).unwrap();
        assert!(
            leftover.is_empty(),
            "in-flight probe replies arriving after Ctrl-C must be drained: {leftover:?}"
        );

        let (mut reader_ctrlc_partial, mut writer_ctrlc_partial) = std::io::pipe().unwrap();
        writer_ctrlc_partial.write_all(b"\x03\x1b[1;3R").unwrap();
        // Keep writer open to prove draining stays bounded without DA1.
        let mut sink_ctrlc_partial = Vec::new();
        let ctrlc_partial_result = run_unix_probe_on_fd(
            reader_ctrlc_partial.as_fd(),
            &mut sink_ctrlc_partial,
            FULL_CAPABILITIES_PROBE,
            ProbeMode::FullCapabilities,
        );
        assert!(matches!(ctrlc_partial_result, ProbeResult::Interrupted));
        drop(writer_ctrlc_partial);
        let mut leftover_partial = Vec::new();
        reader_ctrlc_partial
            .read_to_end(&mut leftover_partial)
            .unwrap();
        assert!(
            leftover_partial.is_empty(),
            "partial queued probe replies behind Ctrl-C must be drained: {leftover_partial:?}"
        );

        // 5. EOF before DA1 returns Unavailable without hanging.
        let (reader_eof, mut writer_eof) = std::io::pipe().unwrap();
        writer_eof.write_all(b"\x1b[?997;2n").unwrap();
        drop(writer_eof);
        let mut sink_eof = Vec::new();
        let eof_result = run_unix_probe_on_fd(
            reader_eof.as_fd(),
            &mut sink_eof,
            THEME_ONLY_PROBE,
            ProbeMode::ThemeOnly,
        );
        assert!(matches!(eof_result, ProbeResult::Unavailable));

        // 6. `same_terminal` matches identical character devices and rejects
        //    mismatched or non-device descriptors; `should_probe_term` skips
        //    unset, empty, and `dumb` TERM values.
        let null_a = File::open("/dev/null").unwrap();
        let null_b = File::open("/dev/null").unwrap();
        let zero = File::open("/dev/zero").unwrap();
        assert!(same_terminal(null_a.as_fd(), null_b.as_fd()));
        assert!(!same_terminal(null_a.as_fd(), zero.as_fd()));
        assert!(!same_terminal(reader.as_fd(), reader.as_fd()));
        assert!(!same_terminal(reader.as_fd(), reader2.as_fd()));
        assert!(!should_probe_term(None));
        assert!(!should_probe_term(Some("")));
        assert!(!should_probe_term(Some("dumb")));
        assert!(should_probe_term(Some("xterm-256color")));
        assert!(should_probe_term(Some("xterm-kitty")));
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
        let mut actor_dark = CapabilityProbeActor::new(ProbeMode::ThemeOnly);
        for chunk in [&b"\x1b[?997;"[..], &b"1n\x1b[?62;c"[..]] {
            for &b in chunk {
                parse_probe_byte(&mut vt_dark, &mut actor_dark, b);
            }
        }
        assert_eq!(actor_dark.dsr_theme, Some(TerminalTheme::Dark));
        assert!(actor_dark.saw_da1);

        let mut vt_light = vtparse::VTParser::new();
        let mut actor_light = CapabilityProbeActor::new(ProbeMode::ThemeOnly);
        for &b in b"\x1b[?997;2n\x1b[?62;c" {
            parse_probe_byte(&mut vt_light, &mut actor_light, b);
        }
        assert_eq!(actor_light.dsr_theme, Some(TerminalTheme::Light));
        assert!(actor_light.saw_da1);

        // 2. OSC 11 background RGB replies (ST and BEL terminators, 4-digit and
        //    2-digit hex, #RRGGBB).
        let mut vt_osc_light = vtparse::VTParser::new();
        let mut actor_osc_light = CapabilityProbeActor::new(ProbeMode::ThemeOnly);
        for &b in b"\x1b]11;rgb:fdfd/f6f6/e3e3\x1b\\\x1b[?62;c" {
            parse_probe_byte(&mut vt_osc_light, &mut actor_osc_light, b);
        }
        assert_eq!(actor_osc_light.osc11_theme, Some(TerminalTheme::Light));
        assert!(actor_osc_light.saw_da1);

        let mut vt_osc_dark = vtparse::VTParser::new();
        let mut actor_osc_dark = CapabilityProbeActor::new(ProbeMode::ThemeOnly);
        for &b in b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07\x1b[?62;c" {
            parse_probe_byte(&mut vt_osc_dark, &mut actor_osc_dark, b);
        }
        assert_eq!(actor_osc_dark.osc11_theme, Some(TerminalTheme::Dark));
        assert!(actor_osc_dark.saw_da1);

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
