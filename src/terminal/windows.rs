//! Windows console VT raw mode, window dimensions, and Unicode VT input
//! backend.
//!
//! Intentional design choices and accepted tradeoffs:
//! - Input is read as a pure UTF-16 -> UTF-8 VT byte stream via
//!   `ENABLE_VIRTUAL_TERMINAL_INPUT` and fed directly into [`VtInputParser`],
//!   matching Unix. We intentionally omit a legacy `dwControlKeyState` key
//!   decoder, `ENABLE_MOUSE_INPUT`, and `WINDOW_BUFFER_SIZE_EVENT` fallback
//!   handling; keyboard modifiers, SGR 1006 mouse events, and DEC mode 2048
//!   resizes arrive as VT escape sequences from modern terminal emulators.
//! - Clearing `ENABLE_QUICK_EDIT_MODE` with `ENABLE_EXTENDED_FLAGS` prevents
//!   the Windows console host from intercepting clicks before SGR mouse
//!   sequences reach the application.

use std::collections::VecDeque;
use std::env;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::IsTerminal;
use std::mem;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::RawHandle;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use windows_sys::Win32::Foundation::WAIT_FAILED;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console;
use windows_sys::Win32::System::Console::CONSOLE_MODE;
use windows_sys::Win32::System::Console::CONSOLE_SCREEN_BUFFER_INFO;
use windows_sys::Win32::System::Console::INPUT_RECORD;
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::event::WindowPixels;
use super::input::RawInputBackend;
use super::input::VtInputParser;
use super::probe::ProbeByteSource;
use crate::style::Size;

const CP_UTF8: u32 = 65001;
const RECORD_BUF_LEN: usize = 128;
const VK_MENU: u16 = 0x12;

/// Decodes a stream of UTF-16 code units from `ReadConsoleInputW` into UTF-8
/// bytes while preserving incomplete surrogate pairs across reads.
#[derive(Debug, Default)]
struct Utf16StreamDecoder {
    high_surrogate: Option<u16>,
}

impl Utf16StreamDecoder {
    fn push_unit(
        &mut self,
        unit: u16,
        repeat: usize,
        mut emit: impl FnMut(&[u8]),
    ) {
        let repeat = repeat.max(1);
        let decoded = if (0xD800..=0xDBFF).contains(&unit) {
            self.high_surrogate = Some(unit);
            None
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            self.high_surrogate.take().and_then(|high| {
                let codepoint =
                    0x10000 + (((u32::from(high) - 0xD800) << 10) | (u32::from(unit) - 0xDC00));
                char::from_u32(codepoint)
            })
        } else {
            self.high_surrogate = None;
            char::from_u32(u32::from(unit))
        };
        if let Some(ch) = decoded {
            let mut buf = [0u8; 4];
            let bytes = ch.encode_utf8(&mut buf).as_bytes();
            for _ in 0..repeat {
                emit(bytes);
            }
        }
    }
}

struct SavedConsole {
    input_mode: CONSOLE_MODE,
    output_mode: CONSOLE_MODE,
    input_cp: u32,
    output_cp: u32,
}

static SAVED_CONSOLE: Mutex<Option<SavedConsole>> = Mutex::new(None);

enum ConsoleHandle {
    Stdin(io::Stdin),
    Stdout(io::Stdout),
    File(File),
}

impl ConsoleHandle {
    fn open_input() -> io::Result<Self> {
        let stdin = io::stdin();
        if stdin.is_terminal() {
            Ok(Self::Stdin(stdin))
        } else {
            Ok(Self::File(
                OpenOptions::new().read(true).write(true).open("CONIN$")?,
            ))
        }
    }

    fn open_output() -> io::Result<Self> {
        let stdout = io::stdout();
        if stdout.is_terminal() {
            Ok(Self::Stdout(stdout))
        } else {
            Ok(Self::File(
                OpenOptions::new().read(true).write(true).open("CONOUT$")?,
            ))
        }
    }

    fn raw(&self) -> RawHandle {
        match self {
            Self::Stdin(stdin) => stdin.as_raw_handle(),
            Self::Stdout(stdout) => stdout.as_raw_handle(),
            Self::File(file) => file.as_raw_handle(),
        }
    }
}

fn get_console_mode(handle: RawHandle) -> io::Result<CONSOLE_MODE> {
    let mut mode = 0;
    if unsafe { Console::GetConsoleMode(handle, &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mode)
}

fn set_console_mode(
    handle: RawHandle,
    mode: CONSOLE_MODE,
) -> io::Result<()> {
    if unsafe { Console::SetConsoleMode(handle, mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Converts a `Duration` timeout for `WaitForSingleObject`, rounding any
/// non-zero sub-millisecond wait up to 1 ms so callers do not busy-spin or
/// time out early.
fn timeout_to_ms(timeout: Option<Duration>) -> u32 {
    match timeout {
        None => INFINITE,
        Some(d) if d.is_zero() => 0,
        Some(d) => {
            let ms = d.as_millis();
            let rounded = if ms == 0 { 1 } else { ms };
            rounded.min(u128::from(u32::MAX - 1)) as u32
        }
    }
}

pub fn enable_raw_mode() -> io::Result<()> {
    let input = ConsoleHandle::open_input()?;
    let output = ConsoleHandle::open_output()?;

    let original_input_mode = get_console_mode(input.raw())?;
    let original_output_mode = get_console_mode(output.raw())?;
    let original_input_cp = unsafe { Console::GetConsoleCP() };
    let original_output_cp = unsafe { Console::GetConsoleOutputCP() };

    let saved = SavedConsole {
        input_mode: original_input_mode,
        output_mode: original_output_mode,
        input_cp: original_input_cp,
        output_cp: original_output_cp,
    };

    let desired_output_mode = original_output_mode
        | Console::ENABLE_PROCESSED_OUTPUT
        | Console::ENABLE_VIRTUAL_TERMINAL_PROCESSING
        | Console::DISABLE_NEWLINE_AUTO_RETURN;
    let desired_input_mode = (original_input_mode
        & !(Console::ENABLE_ECHO_INPUT
            | Console::ENABLE_LINE_INPUT
            | Console::ENABLE_PROCESSED_INPUT
            | Console::ENABLE_QUICK_EDIT_MODE))
        | Console::ENABLE_VIRTUAL_TERMINAL_INPUT
        | Console::ENABLE_EXTENDED_FLAGS;

    let setup = (|| -> io::Result<()> {
        if unsafe { Console::SetConsoleCP(CP_UTF8) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { Console::SetConsoleOutputCP(CP_UTF8) } == 0 {
            return Err(io::Error::last_os_error());
        }
        set_console_mode(output.raw(), desired_output_mode)?;
        set_console_mode(input.raw(), desired_input_mode)?;
        Ok(())
    })();

    if let Err(err) = setup {
        restore_saved(&input, &output, &saved);
        return Err(err);
    }

    let mut guard = SAVED_CONSOLE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(saved);
    }
    Ok(())
}

fn restore_saved(
    input: &ConsoleHandle,
    output: &ConsoleHandle,
    saved: &SavedConsole,
) {
    let _ = set_console_mode(input.raw(), saved.input_mode);
    let _ = set_console_mode(output.raw(), saved.output_mode);
    if saved.input_cp != 0 {
        unsafe {
            Console::SetConsoleCP(saved.input_cp);
        }
    }
    if saved.output_cp != 0 {
        unsafe {
            Console::SetConsoleOutputCP(saved.output_cp);
        }
    }
}

pub fn disable_raw_mode() -> io::Result<()> {
    let saved = SAVED_CONSOLE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let Some(saved) = saved else {
        return Ok(());
    };
    let input = ConsoleHandle::open_input()?;
    let output = ConsoleHandle::open_output()?;
    restore_saved(&input, &output, &saved);
    Ok(())
}

pub fn terminal_geometry() -> io::Result<(Size, Option<WindowPixels>)> {
    let output = ConsoleHandle::open_output()?;
    let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { mem::zeroed() };
    if unsafe { Console::GetConsoleScreenBufferInfo(output.raw(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let width = (info.srWindow.Right - info.srWindow.Left + 1).max(0) as u16;
    let height = (info.srWindow.Bottom - info.srWindow.Top + 1).max(0) as u16;
    Ok((Size::new(width, height), None))
}

pub fn window_pixels() -> Option<WindowPixels> {
    None
}

pub(super) struct ProbeSource {
    input: ConsoleHandle,
    decoder: Utf16StreamDecoder,
    queued: VecDeque<u8>,
}

impl ProbeSource {
    pub(super) fn open() -> Option<Self> {
        // Native Windows shells (cmd.exe, PowerShell) normally leave `TERM`
        // unset even inside modern VT emulators, so allow unset `TERM` while
        // skipping probes when `TERM` explicitly declares an empty or dumb
        // terminal.
        let term = env::var("TERM").ok();
        if !io::stdout().is_terminal() || matches!(term.as_deref(), Some("" | "dumb")) {
            return None;
        }
        let input = ConsoleHandle::open_input().ok()?;
        let mode = get_console_mode(input.raw()).ok()?;
        if mode & Console::ENABLE_VIRTUAL_TERMINAL_INPUT == 0 {
            return None;
        }
        Some(Self {
            input,
            decoder: Utf16StreamDecoder::default(),
            queued: VecDeque::new(),
        })
    }
}

impl ProbeByteSource for ProbeSource {
    fn read_byte(
        &mut self,
        timeout: Option<Duration>,
    ) -> io::Result<Option<u8>> {
        if let Some(byte) = self.queued.pop_front() {
            return Ok(Some(byte));
        }
        let deadline = timeout.map(|d| Instant::now() + d);
        loop {
            let wait = deadline.map(|end| end.saturating_duration_since(Instant::now()));
            if wait.is_some_and(|d| d.is_zero()) {
                return Ok(None);
            }
            let status = unsafe { WaitForSingleObject(self.input.raw(), timeout_to_ms(wait)) };
            if status == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            if status != WAIT_OBJECT_0 {
                return Ok(None);
            }
            let mut record: INPUT_RECORD = unsafe { mem::zeroed() };
            let mut count = 0u32;
            if unsafe { Console::ReadConsoleInputW(self.input.raw(), &mut record, 1, &mut count) }
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            if count == 0 {
                return Ok(None);
            }
            if u32::from(record.EventType) == Console::KEY_EVENT {
                let key = unsafe { record.Event.KeyEvent };
                if key.bKeyDown != 0 {
                    let unit = unsafe { key.uChar.UnicodeChar };
                    if unit != 0 {
                        let repeat = usize::from(key.wRepeatCount.max(1));
                        self.decoder.push_unit(unit, repeat, |bytes| {
                            self.queued.extend(bytes);
                        });
                        if let Some(byte) = self.queued.pop_front() {
                            return Ok(Some(byte));
                        }
                    }
                }
            }
        }
    }

    fn flush_input(&mut self) {
        unsafe {
            Console::FlushConsoleInputBuffer(self.input.raw());
        }
    }
}

pub struct RawInput {
    input: ConsoleHandle,
    utf16: Utf16StreamDecoder,
    records: Vec<INPUT_RECORD>,
}

impl RawInput {
    pub fn open() -> io::Result<Self> {
        let zeroed: INPUT_RECORD = unsafe { mem::zeroed() };
        Ok(Self {
            input: ConsoleHandle::open_input()?,
            utf16: Utf16StreamDecoder::default(),
            records: vec![zeroed; RECORD_BUF_LEN],
        })
    }
}

impl RawInputBackend for RawInput {
    fn poll_ready(
        &mut self,
        timeout: Option<Duration>,
    ) -> io::Result<bool> {
        let status = unsafe { WaitForSingleObject(self.input.raw(), timeout_to_ms(timeout)) };
        if status == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(status == WAIT_OBJECT_0)
    }

    fn read_into(
        &mut self,
        parser: &mut VtInputParser,
    ) -> io::Result<()> {
        let mut pending = 0u32;
        if unsafe { Console::GetNumberOfConsoleInputEvents(self.input.raw(), &mut pending) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if pending == 0 {
            return Ok(());
        }
        let mut count = 0u32;
        if unsafe {
            Console::ReadConsoleInputW(
                self.input.raw(),
                self.records.as_mut_ptr(),
                self.records.len() as u32,
                &mut count,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        for record in &self.records[..count as usize] {
            if u32::from(record.EventType) == Console::KEY_EVENT {
                let key = unsafe { record.Event.KeyEvent };
                let unit = unsafe { key.uChar.UnicodeChar };
                // Accept key-down records as well as character-bearing Alt
                // key-up records used by Windows for Alt-numpad input.
                if unit != 0 && (key.bKeyDown != 0 || key.wVirtualKeyCode == VK_MENU) {
                    let repeat = usize::from(key.wRepeatCount.max(1));
                    self.utf16
                        .push_unit(unit, repeat, |bytes| parser.feed(bytes));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Utf16StreamDecoder;
    use crate::terminal::event::Event;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;
    use crate::terminal::input::VtInputParser;

    #[test]
    fn utf16_stream_decoder_preserves_surrogate_pairs_and_repeat_counts() {
        let mut decoder = Utf16StreamDecoder::default();
        let mut parser = VtInputParser::default();
        decoder.push_unit(u16::from(b'a'), 3, |bytes| parser.feed(bytes));
        decoder.push_unit(0x754C, 1, |bytes| parser.feed(bytes));
        decoder.push_unit(0xD83D, 1, |bytes| parser.feed(bytes));
        assert!(parser.has_queued());
        decoder.push_unit(0xDE00, 2, |bytes| parser.feed(bytes));

        let mut events = Vec::new();
        while let Some(ev) = parser.pop() {
            events.push(ev);
        }
        assert_eq!(
            events,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('界'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(
                    KeyCode::Char('\u{1f600}'),
                    KeyModifiers::NONE
                )),
                Event::Key(KeyEvent::new(
                    KeyCode::Char('\u{1f600}'),
                    KeyModifiers::NONE
                )),
            ]
        );
    }
}
