//! Unix terminal raw mode, window dimensions, and single-fd VT input backend.
//!
//! Live resize notifications intentionally rely on DEC mode 2048
//! (`CSI ? 2048 h`, in-band resize reports) rather than registering a
//! `SIGWINCH` signal handler or polling `ioctl(TIOCGWINSZ)` on every event.
//! Terminals without mode 2048 keep their startup geometry from
//! `terminal_geometry()`.

use std::env;
use std::fs::File;
use std::io;
use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use rustix::event::PollFd;
use rustix::event::PollFlags;
use rustix::event::Timespec;
use rustix::termios::OptionalActions;
use rustix::termios::Termios;

use super::event::WindowPixels;
use super::input::RawInputBackend;
use super::input::VtInputParser;
use super::probe::ProbeByteSource;
use crate::style::Size;

static SAVED_TERMIOS: Mutex<Option<Termios>> = Mutex::new(None);

enum TtyFd {
    Stdin(io::Stdin),
    File(File),
}

impl TtyFd {
    fn open_input() -> io::Result<Self> {
        let stdin = io::stdin();
        if stdin.is_terminal() {
            Ok(Self::Stdin(stdin))
        } else {
            Ok(Self::File(File::open("/dev/tty")?))
        }
    }

    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Stdin(stdin) => stdin.as_fd(),
            Self::File(file) => file.as_fd(),
        }
    }
}

pub fn enable_raw_mode() -> io::Result<()> {
    let tty = TtyFd::open_input()?;
    let original = rustix::termios::tcgetattr(tty.as_fd()).map_err(io::Error::from)?;
    let mut raw = original.clone();
    raw.make_raw();
    rustix::termios::tcsetattr(tty.as_fd(), OptionalActions::Now, &raw).map_err(io::Error::from)?;
    let mut guard = SAVED_TERMIOS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(original);
    }
    Ok(())
}

pub fn disable_raw_mode() -> io::Result<()> {
    let saved = SAVED_TERMIOS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let Some(original) = saved else {
        return Ok(());
    };
    let tty = TtyFd::open_input()?;
    rustix::termios::tcsetattr(tty.as_fd(), OptionalActions::Now, &original)
        .map_err(io::Error::from)
}

fn query_winsize() -> io::Result<rustix::termios::Winsize> {
    let stdout = io::stdout();
    if stdout.is_terminal() {
        return rustix::termios::tcgetwinsize(stdout.as_fd()).map_err(io::Error::from);
    }
    let tty = File::open("/dev/tty")?;
    rustix::termios::tcgetwinsize(tty.as_fd()).map_err(io::Error::from)
}

fn winsize_to_geometry(ws: rustix::termios::Winsize) -> (Size, Option<WindowPixels>) {
    let size = Size::new(ws.ws_col, ws.ws_row);
    let pixels = (ws.ws_col > 0 && ws.ws_row > 0 && ws.ws_xpixel > 0 && ws.ws_ypixel > 0)
        .then_some(WindowPixels {
            cols: ws.ws_col,
            rows: ws.ws_row,
            pixel_width: ws.ws_xpixel,
            pixel_height: ws.ws_ypixel,
        });
    (size, pixels)
}

pub fn terminal_geometry() -> io::Result<(Size, Option<WindowPixels>)> {
    Ok(winsize_to_geometry(query_winsize()?))
}

pub fn window_pixels() -> Option<WindowPixels> {
    terminal_geometry().ok().and_then(|(_, pixels)| pixels)
}

fn poll_fd(
    fd: BorrowedFd<'_>,
    timeout: Option<Duration>,
) -> io::Result<bool> {
    let deadline = timeout.map(|d| Instant::now() + d);
    loop {
        let ts = deadline.map(|end| {
            let rem = end.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: rem.as_secs() as _,
                tv_nsec: rem.subsec_nanos() as _,
            }
        });
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match rustix::event::poll(&mut fds, ts.as_ref()) {
            Ok(0) => return Ok(false),
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.contains(PollFlags::IN) {
                    return Ok(true);
                }
                if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "terminal input closed",
                    ));
                }
                return Ok(false);
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

pub struct RawInput {
    tty: TtyFd,
    buf: [u8; 4096],
}

impl RawInput {
    pub fn open() -> io::Result<Self> {
        Ok(Self {
            tty: TtyFd::open_input()?,
            buf: [0u8; 4096],
        })
    }
}

impl RawInputBackend for RawInput {
    fn poll_ready(
        &mut self,
        timeout: Option<Duration>,
    ) -> io::Result<bool> {
        poll_fd(self.tty.as_fd(), timeout)
    }

    fn read_into(
        &mut self,
        parser: &mut VtInputParser,
    ) -> io::Result<()> {
        let fd = self.tty.as_fd();
        loop {
            match rustix::io::read(fd, &mut self.buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "terminal input closed",
                    ));
                }
                Ok(n) => {
                    parser.feed(&self.buf[..n]);
                    return Ok(());
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(err)
                    if err == rustix::io::Errno::AGAIN || err == rustix::io::Errno::WOULDBLOCK =>
                {
                    return Ok(());
                }
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }
}

pub(super) fn same_terminal(
    input_fd: BorrowedFd<'_>,
    output_fd: BorrowedFd<'_>,
) -> bool {
    if let (Ok(in_stat), Ok(out_stat)) = (rustix::fs::fstat(input_fd), rustix::fs::fstat(output_fd))
    {
        let in_chr = rustix::fs::FileType::from_raw_mode(in_stat.st_mode)
            == rustix::fs::FileType::CharacterDevice;
        let out_chr = rustix::fs::FileType::from_raw_mode(out_stat.st_mode)
            == rustix::fs::FileType::CharacterDevice;
        if in_chr
            && out_chr
            && in_stat.st_dev == out_stat.st_dev
            && in_stat.st_ino == out_stat.st_ino
            && in_stat.st_rdev == out_stat.st_rdev
        {
            return true;
        }
    }
    // `/dev/tty` has its own device node distinct from `/dev/pts/N`, so
    // compare controlling-terminal session IDs as well.
    match (
        rustix::termios::tcgetsid(input_fd),
        rustix::termios::tcgetsid(output_fd),
    ) {
        (Ok(in_sid), Ok(out_sid)) => in_sid == out_sid,
        _ => false,
    }
}

pub(super) fn should_probe_term(term: Option<&str>) -> bool {
    !matches!(term, None | Some("" | "dumb"))
}

pub(super) struct ProbeSource {
    tty: TtyFd,
}

impl ProbeSource {
    pub(super) fn open() -> Option<Self> {
        let stdout = io::stdout();
        let term = env::var("TERM").ok();
        if !stdout.is_terminal() || !should_probe_term(term.as_deref()) {
            return None;
        }
        let tty = TtyFd::open_input().ok()?;
        if !same_terminal(tty.as_fd(), stdout.as_fd()) {
            return None;
        }
        Some(Self { tty })
    }
}

pub(super) fn read_probe_byte_fd(
    fd: BorrowedFd<'_>,
    timeout: Option<Duration>,
) -> io::Result<Option<u8>> {
    let deadline = timeout.map(|d| Instant::now() + d);
    let mut byte = [0u8; 1];
    loop {
        if let Some(end) = deadline {
            let rem = end.saturating_duration_since(Instant::now());
            if rem.is_zero() || !poll_fd(fd, Some(rem))? {
                return Ok(None);
            }
        }
        match rustix::io::read(fd, &mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) if err == rustix::io::Errno::AGAIN || err == rustix::io::Errno::WOULDBLOCK => {
                if deadline.is_some() {
                    continue;
                }
                if !poll_fd(fd, None)? {
                    return Ok(None);
                }
            }
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

impl ProbeByteSource for ProbeSource {
    fn read_byte(
        &mut self,
        timeout: Option<Duration>,
    ) -> io::Result<Option<u8>> {
        read_probe_byte_fd(self.tty.as_fd(), timeout)
    }

    fn flush_input(&mut self) {
        let _ = rustix::termios::tcflush(self.tty.as_fd(), rustix::termios::QueueSelector::IFlush);
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::time::Duration;

    use super::RawInput;
    use super::TtyFd;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::input::TerminalInput;

    #[test]
    fn unix_pipe_backend_decodes_split_csi_sequence_cleanly() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let mut input = TerminalInput::new(RawInput {
            tty: TtyFd::File(File::from(OwnedFd::from(reader))),
            buf: [0u8; 4096],
        });

        writer.write_all(b"a\x1b").unwrap();
        assert!(input.poll(Duration::from_millis(50)).unwrap());
        assert_eq!(
            input.read().unwrap(),
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
        );

        writer.write_all(b"[A").unwrap();
        assert_eq!(
            input.read().unwrap(),
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
        );
    }
}
