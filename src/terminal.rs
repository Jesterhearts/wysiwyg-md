use std::io;
use std::sync::Once;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableMouseCapture;
use crossterm::event::Event;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEventKind;
use crossterm::event::PopKeyboardEnhancementFlags;
use crossterm::execute;
use crossterm::queue;
use crossterm::terminal::EnterAlternateScreen;
use crossterm::terminal::LeaveAlternateScreen;
use crossterm::terminal::disable_raw_mode;
use crossterm::terminal::enable_raw_mode;

use crate::editor::is_selection_event;
use crate::images;
use crate::style::Size;

mod probe;
#[cfg(unix)]
mod raw_input;

#[cfg(test)]
pub(crate) use probe::CapabilityProbeActor;
pub use probe::LateProbeFilter;
#[cfg(test)]
pub(crate) use probe::ProbeMode;
pub use probe::detect_kitty_capabilities;
pub use probe::detect_theme_capabilities;
#[cfg(test)]
pub(crate) use probe::is_kitty_graphics_probe_ok;

pub const ENABLE_SHIFT_CLICK: &str = "\x1b[>1s";
pub const DISABLE_SHIFT_CLICK: &str = "\x1b[>0s";
const PUSH_TITLE: &str = "\x1b[22;0t";
const POP_TITLE: &str = "\x1b[23;0t";
const CLEAR_TITLE: &str = "\x1b]0;\x07";

static TITLE_PUSHED: AtomicBool = AtomicBool::new(false);
static TITLE_MODIFIED: AtomicBool = AtomicBool::new(false);

pub struct EnableShiftClick;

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

pub struct DisableShiftClick;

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

struct PushTitle;

impl crossterm::Command for PushTitle {
    fn write_ansi(
        &self,
        f: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        f.write_str(PUSH_TITLE)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

struct PopTitle;

impl crossterm::Command for PopTitle {
    fn write_ansi(
        &self,
        f: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        f.write_str(POP_TITLE)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

struct ClearTitle;

impl crossterm::Command for ClearTitle {
    fn write_ansi(
        &self,
        f: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        f.write_str(CLEAR_TITLE)
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

struct SetWindowTitle<'a>(&'a str);

impl crossterm::Command for SetWindowTitle<'_> {
    fn write_ansi(
        &self,
        f: &mut impl std::fmt::Write,
    ) -> std::fmt::Result {
        write!(f, "\x1b]0;{}\x07", self.0)
    }

    // Skip WinAPI title updates when ANSI escapes are unavailable because
    // PushTitle, ClearTitle, and PopTitle have no matching WinAPI restore path.
    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

pub fn format_window_title(filename: &str) -> String {
    let mut title = String::with_capacity("Editing ".len() + filename.len());
    title.push_str("Editing ");
    let start_len = title.len();
    // Strip control characters so filenames cannot terminate the OSC sequence
    // early and inject arbitrary terminal commands.
    for ch in filename.chars().filter(|c| !c.is_control()) {
        title.push(ch);
    }
    if title.len() == start_len {
        title.truncate("Editing".len());
    }
    title
}

pub(crate) fn sync_window_title_with(
    last_title: &mut Option<String>,
    filename: &str,
    emit: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<bool> {
    let title = format_window_title(filename);
    if last_title.as_deref() == Some(title.as_str()) {
        return Ok(false);
    }
    emit(&title)?;
    *last_title = Some(title);
    Ok(true)
}

pub fn sync_window_title(
    out: &mut impl io::Write,
    last_title: &mut Option<String>,
    filename: &str,
) -> io::Result<bool> {
    sync_window_title_with(last_title, filename, |title| {
        execute!(out, SetWindowTitle(title))
    })
}

pub fn mark_title_modified() {
    TITLE_MODIFIED.store(true, Ordering::Release);
}

pub struct TerminalSession {
    _private: (),
}

impl TerminalSession {
    pub fn enter() -> io::Result<Self> {
        install_panic_restore_hook();
        enable_raw_mode()?;
        if let Err(err) = write_enter_sequences(&mut io::stdout()) {
            restore_terminal();
            return Err(err);
        }
        TITLE_PUSHED.store(true, Ordering::Release);
        TITLE_MODIFIED.store(false, Ordering::Release);
        Ok(Self { _private: () })
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        restore_terminal();
    }
}

pub fn terminal_size() -> io::Result<Size> {
    let (width, height) = crossterm::terminal::size()?;
    Ok(Size::new(width, height))
}

fn write_enter_sequences(out: &mut impl io::Write) -> io::Result<()> {
    execute!(out, EnterAlternateScreen, PushTitle)
}

fn queue_restore_title_sequences(
    out: &mut impl io::Write,
    clear_title: bool,
    pop_title: bool,
) -> io::Result<()> {
    // Clear the title before popping the stack: terminals without CSI 22/23
    // title-stack support (such as st) reset to their default title instead of
    // keeping "Editing <filename>", while terminals with a stack immediately
    // restore the pushed title on top of it.
    if clear_title {
        queue!(out, ClearTitle)?;
    }
    if pop_title {
        queue!(out, PopTitle)?;
    }
    Ok(())
}

fn write_restore_sequences(
    out: &mut impl io::Write,
    clear_title: bool,
    pop_title: bool,
) -> io::Result<()> {
    queue_restore_title_sequences(out, clear_title, pop_title)?;
    execute!(out, LeaveAlternateScreen, crossterm::cursor::Show)
}

fn restore_terminal() {
    // Only clear or pop the title once, even if both the panic hook and Drop
    // run.
    let clear_title = TITLE_MODIFIED.swap(false, Ordering::AcqRel);
    let pop_title = TITLE_PUSHED.swap(false, Ordering::AcqRel);
    let _ = write_restore_sequences(&mut io::stdout(), clear_title, pop_title);
    let _ = disable_raw_mode();
}

fn install_panic_restore_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    });
}

pub struct Capture {
    pub kitty_graphics: bool,
    pub keyboard_enhancement: bool,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TerminalTheme {
    #[default]
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalCapabilities {
    pub sizing: bool,
    pub explicit_width: bool,
    pub graphics: bool,
    pub curly_underlines: bool,
    pub theme: TerminalTheme,
}

impl TerminalCapabilities {
    pub const PLAIN: Self = Self {
        sizing: false,
        explicit_width: false,
        graphics: false,
        curly_underlines: false,
        theme: TerminalTheme::Dark,
    };
}

pub enum LoopEvent {
    Input(Event),
    ImageUpdate,
    DragScrollTick,
    ThemeUpdate(TerminalTheme),
}

#[cfg(test)]
pub(crate) fn poll_next_input_or_image<P, R>(
    images: &mut images::ImageStore,
    defer_images: bool,
    poll_fn: P,
    read_fn: R,
) -> io::Result<Option<Event>>
where
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
{
    match poll_next_event(
        images,
        defer_images,
        None,
        poll_fn,
        read_fn,
        || None,
        Instant::now,
    )? {
        LoopEvent::Input(event) => Ok(Some(event)),
        LoopEvent::ImageUpdate | LoopEvent::DragScrollTick | LoopEvent::ThemeUpdate(_) => Ok(None),
    }
}

pub fn poll_next_event<P, R, T, N>(
    images: &mut images::ImageStore,
    defer_images: bool,
    drag_scroll_at: Option<Instant>,
    mut poll_fn: P,
    mut read_fn: R,
    mut theme_fn: T,
    mut now_fn: N,
) -> io::Result<LoopEvent>
where
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
    T: FnMut() -> Option<TerminalTheme>,
    N: FnMut() -> Instant,
{
    loop {
        if let Some(theme) = theme_fn() {
            return Ok(LoopEvent::ThemeUpdate(theme));
        }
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
        if let Some(theme) = theme_fn() {
            return Ok(LoopEvent::ThemeUpdate(theme));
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
                        MouseEventKind::ScrollUp
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::Down(MouseButton::Right)
                    ) =>
            {
                continue;
            }
            input => return Ok(LoopEvent::Input(input)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::Command;
    use crossterm::execute;

    use super::CLEAR_TITLE;
    use super::ClearTitle;
    use super::POP_TITLE;
    use super::PUSH_TITLE;
    use super::PopTitle;
    use super::PushTitle;
    use super::SetWindowTitle;
    use super::format_window_title;
    use super::poll_next_input_or_image;
    use super::queue_restore_title_sequences;
    use super::sync_window_title;
    use super::sync_window_title_with;
    use super::write_enter_sequences;
    use super::write_restore_sequences;
    use crate::images::ImageStore;

    #[test]
    fn format_window_title_handles_plain_special_and_control_filenames() {
        assert_eq!(format_window_title("notes.md"), "Editing notes.md");
        assert_eq!(format_window_title("my draft.md"), "Editing my draft.md");
        assert_eq!(format_window_title("untitled.md"), "Editing untitled.md");
        assert_eq!(format_window_title("[stdin]"), "Editing [stdin]");
        assert_eq!(format_window_title("界.md"), "Editing 界.md");
        assert_eq!(
            format_window_title("bad\x1b]0;injected\x07\u{9c}\r\n\x7f.md"),
            "Editing bad]0;injected.md"
        );
        assert_eq!(format_window_title(""), "Editing");
        assert_eq!(format_window_title("\x07\x1b\n"), "Editing");
    }

    #[test]
    fn title_commands_encode_expected_ansi_sequences() {
        let mut push = String::new();
        PushTitle.write_ansi(&mut push).unwrap();
        assert_eq!(push, PUSH_TITLE);

        let mut clear = String::new();
        ClearTitle.write_ansi(&mut clear).unwrap();
        assert_eq!(clear, CLEAR_TITLE);

        let mut pop = String::new();
        PopTitle.write_ansi(&mut pop).unwrap();
        assert_eq!(pop, POP_TITLE);

        let mut set = String::new();
        SetWindowTitle("Editing notes.md")
            .write_ansi(&mut set)
            .unwrap();
        assert_eq!(set, "\x1b]0;Editing notes.md\x07");
    }

    #[test]
    fn sync_window_title_emits_only_on_change_and_preserves_cache_on_error() {
        let mut emitted = Vec::new();
        let mut last = None;

        let changed = sync_window_title_with(&mut last, "notes.md", |title| {
            let mut seq = String::new();
            SetWindowTitle(title).write_ansi(&mut seq).unwrap();
            emitted.push(seq);
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing notes.md\x07"]);
        assert_eq!(last.as_deref(), Some("Editing notes.md"));

        // Repeating the same filename emits nothing.
        emitted.clear();
        let changed = sync_window_title_with(&mut last, "notes.md", |_| {
            panic!("unchanged title must not emit")
        })
        .unwrap();
        assert!(!changed);
        assert!(emitted.is_empty());

        // Switching to a different filename emits the new title.
        let changed = sync_window_title_with(&mut last, "draft.md", |title| {
            let mut seq = String::new();
            SetWindowTitle(title).write_ansi(&mut seq).unwrap();
            emitted.push(seq);
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing draft.md\x07"]);
        assert_eq!(last.as_deref(), Some("Editing draft.md"));

        // Control characters are stripped before emitting OSC 0.
        emitted.clear();
        sync_window_title_with(&mut last, "a\x07b\x1bc.md", |title| {
            let mut seq = String::new();
            SetWindowTitle(title).write_ansi(&mut seq).unwrap();
            emitted.push(seq);
            Ok(())
        })
        .unwrap();
        assert_eq!(emitted, vec!["\x1b]0;Editing abc.md\x07"]);

        // An emit error leaves the cached title unchanged so a retry still
        // writes.
        let err = sync_window_title_with(&mut last, "retry.md", |_| {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        });
        assert!(err.is_err());
        assert_eq!(last.as_deref(), Some("Editing abc.md"));
        emitted.clear();
        let changed = sync_window_title_with(&mut last, "retry.md", |title| {
            let mut seq = String::new();
            SetWindowTitle(title).write_ansi(&mut seq).unwrap();
            emitted.push(seq);
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing retry.md\x07"]);
    }

    #[test]
    fn session_and_title_writers_match_active_crossterm_backend() {
        #[cfg(windows)]
        let ansi_supported = PushTitle.is_ansi_code_supported();
        #[cfg(not(windows))]
        let ansi_supported = true;

        let mut push_out = Vec::new();
        execute!(push_out, PushTitle).unwrap();
        let push_out = String::from_utf8(push_out).unwrap();

        let mut set_out = Vec::new();
        let mut last = None;
        let changed = sync_window_title(&mut set_out, &mut last, "notes.md").unwrap();
        assert!(changed);
        let set_out = String::from_utf8(set_out).unwrap();

        let mut restore_title_both = Vec::new();
        queue_restore_title_sequences(&mut restore_title_both, true, true).unwrap();
        let restore_title_both = String::from_utf8(restore_title_both).unwrap();

        if ansi_supported {
            assert_eq!(push_out, PUSH_TITLE);
            assert_eq!(set_out, "\x1b]0;Editing notes.md\x07");
            assert_eq!(restore_title_both, format!("{CLEAR_TITLE}{POP_TITLE}"));

            let mut entered = Vec::new();
            write_enter_sequences(&mut entered).unwrap();
            let entered = String::from_utf8(entered).unwrap();
            assert!(entered.contains(PUSH_TITLE));

            let mut restored_both = Vec::new();
            write_restore_sequences(&mut restored_both, true, true).unwrap();
            let restored_both = String::from_utf8(restored_both).unwrap();
            let clear_pos = restored_both
                .find(CLEAR_TITLE)
                .expect("expected clear title fallback");
            let pop_pos = restored_both
                .find(POP_TITLE)
                .expect("expected pop title sequence");
            assert!(clear_pos < pop_pos);

            let mut restored_pop_only = Vec::new();
            write_restore_sequences(&mut restored_pop_only, false, true).unwrap();
            let restored_pop_only = String::from_utf8(restored_pop_only).unwrap();
            assert!(!restored_pop_only.contains(CLEAR_TITLE));
            assert!(restored_pop_only.contains(POP_TITLE));

            let mut restored_none = Vec::new();
            write_restore_sequences(&mut restored_none, false, false).unwrap();
            let restored_none = String::from_utf8(restored_none).unwrap();
            assert!(!restored_none.contains(CLEAR_TITLE));
            assert!(!restored_none.contains(POP_TITLE));
        } else {
            assert!(push_out.is_empty());
            assert!(set_out.is_empty());
            assert!(restore_title_both.is_empty());
        }
    }

    #[test]
    fn poll_next_input_or_image_honors_expired_retry_deadline_while_pending() {
        let mut store = ImageStore::with_pending_open_and_expired_retry(
            Instant::now() - Duration::from_millis(10),
        );
        assert!(store.has_pending());
        assert!(store.next_retry_at().is_some());
        let mut observed_timeouts = Vec::new();
        let woke = poll_next_input_or_image(
            &mut store,
            false,
            |timeout| {
                observed_timeouts.push(timeout);
                Ok(false)
            },
            || panic!("read_fn must not run when retry deadline is already due"),
        )
        .unwrap();
        assert_eq!(woke, None);
        assert!(
            observed_timeouts.iter().all(|d| d.is_zero()),
            "expired retry deadline must wake immediately even while has_pending() is true"
        );
    }

    #[test]
    fn poll_next_input_passes_right_click_events() {
        use crossterm::event::Event;
        use crossterm::event::KeyModifiers;
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEvent;
        use crossterm::event::MouseEventKind;

        let mut store = ImageStore::default();
        let right = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: 4,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        let received =
            poll_next_input_or_image(&mut store, false, |_| Ok(true), || Ok(right.clone()))
                .unwrap();
        assert_eq!(received, Some(right));
    }
}
