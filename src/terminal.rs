use std::io;
use std::io::Write;
use std::sync::Once;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::cache::RecoveryDialogView;
use crate::context_menu::ContextMenuView;
use crate::diff;
use crate::editor::is_selection_event;
use crate::images;

pub mod event;
mod input;
mod probe;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use event::Event;
use event::KeyEventKind;
use event::KeyModifiers;
use event::MouseButton;
use event::MouseEventKind;
pub use platform::terminal_geometry;
pub use platform::window_pixels;
pub use probe::ProbeOutcome;
pub use probe::detect_kitty_capabilities;
pub use probe::detect_theme_capabilities;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub type TerminalInput = input::TerminalInput<platform::RawInput>;

impl TerminalInput {
    pub fn open() -> io::Result<Self> {
        Ok(Self::new(platform::RawInput::open()?))
    }
}

const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
const LEAVE_ALT_SCREEN: &str = "\x1b[?1049l";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";
const CLEAR_ALL: &str = "\x1b[2J";
const CLEAR_CURRENT_LINE: &str = "\x1b[2K";
const BEGIN_SYNC_UPDATE: &str = "\x1b[?2026h";
const END_SYNC_UPDATE: &str = "\x1b[?2026l";
const PUSH_KITTY_KEYBOARD: &str = "\x1b[>1u";
const POP_KITTY_KEYBOARD: &str = "\x1b[<u";
const ENABLE_SGR_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const DISABLE_SGR_MOUSE: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
const ENABLE_MOUSE_MOTION: &str = "\x1b[?1003h";
// Disabling 1003 resets mouse tracking on terminals that store 1000/1002/1003
// as mutually exclusive modes, so re-enable button-event SGR tracking right
// after turning off any-event motion tracking.
const DISABLE_MOUSE_MOTION: &str = "\x1b[?1003l\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const ENABLE_BRACKETED_PASTE: &str = "\x1b[?2004h";
const DISABLE_BRACKETED_PASTE: &str = "\x1b[?2004l";
const ENABLE_IN_BAND_RESIZE: &str = "\x1b[?2048h";
const DISABLE_IN_BAND_RESIZE: &str = "\x1b[?2048l";

pub const ENABLE_SHIFT_CLICK: &str = "\x1b[>1s";
pub const DISABLE_SHIFT_CLICK: &str = "\x1b[>0s";
const PUSH_TITLE: &str = "\x1b[22;0t";
const POP_TITLE: &str = "\x1b[23;0t";
const CLEAR_TITLE: &str = "\x1b]0;\x07";

static TITLE_PUSHED: AtomicBool = AtomicBool::new(false);
static TITLE_MODIFIED: AtomicBool = AtomicBool::new(false);
static INPUT_MODES_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_GRAPHICS_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn write_move_to(
    out: &mut impl Write,
    col: u16,
    row: u16,
) -> io::Result<()> {
    write!(out, "\x1b[{};{}H", u32::from(row) + 1, u32::from(col) + 1)
}

pub fn write_hide_cursor(out: &mut impl Write) -> io::Result<()> {
    out.write_all(HIDE_CURSOR.as_bytes())
}

pub fn write_show_cursor(out: &mut impl Write) -> io::Result<()> {
    out.write_all(SHOW_CURSOR.as_bytes())
}

pub fn write_clear_all(out: &mut impl Write) -> io::Result<()> {
    out.write_all(CLEAR_ALL.as_bytes())
}

pub fn write_clear_current_line(out: &mut impl Write) -> io::Result<()> {
    out.write_all(CLEAR_CURRENT_LINE.as_bytes())
}

pub fn write_sync_update<W: Write>(
    out: &mut W,
    draw: impl FnOnce(&mut W) -> io::Result<()>,
) -> io::Result<()> {
    out.write_all(BEGIN_SYNC_UPDATE.as_bytes())?;
    let result = draw(out);
    let end_result = out.write_all(END_SYNC_UPDATE.as_bytes());
    let flush_result = out.flush();
    result?;
    end_result?;
    flush_result
}

pub fn enable_input_modes(out: &mut impl Write) -> io::Result<()> {
    write!(
        out,
        "{PUSH_KITTY_KEYBOARD}{ENABLE_SGR_MOUSE}{ENABLE_SHIFT_CLICK}{ENABLE_BRACKETED_PASTE}{ENABLE_IN_BAND_RESIZE}"
    )?;
    out.flush()
}

pub fn disable_input_modes(out: &mut impl Write) -> io::Result<()> {
    write!(
        out,
        "{POP_KITTY_KEYBOARD}{DISABLE_IN_BAND_RESIZE}{DISABLE_SHIFT_CLICK}{DISABLE_SGR_MOUSE}{DISABLE_BRACKETED_PASTE}{SHOW_CURSOR}"
    )?;
    out.flush()
}

pub fn format_window_title(
    filename: &str,
    dirty: bool,
) -> String {
    let mut title = String::with_capacity("Editing ".len() + filename.len() + usize::from(dirty));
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
    if dirty {
        title.push('*');
    }
    title
}

pub(crate) fn sync_window_title_with(
    last_title: &mut Option<String>,
    filename: &str,
    dirty: bool,
    emit: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<bool> {
    let title = format_window_title(filename, dirty);
    if last_title.as_deref() == Some(title.as_str()) {
        return Ok(false);
    }
    emit(&title)?;
    *last_title = Some(title);
    Ok(true)
}

pub fn sync_window_title(
    out: &mut impl Write,
    last_title: &mut Option<String>,
    filename: &str,
    dirty: bool,
) -> io::Result<bool> {
    sync_window_title_with(last_title, filename, dirty, |title| {
        write!(out, "\x1b]0;{title}\x07")?;
        out.flush()
    })
}

pub(crate) fn sync_mouse_motion_with(
    active: &mut bool,
    enabled: bool,
    emit: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<bool> {
    if *active == enabled {
        return Ok(false);
    }
    let seq = if enabled {
        ENABLE_MOUSE_MOTION
    } else {
        DISABLE_MOUSE_MOTION
    };
    emit(seq)?;
    *active = enabled;
    Ok(true)
}

pub fn sync_mouse_motion(
    out: &mut impl Write,
    active: &mut bool,
    enabled: bool,
) -> io::Result<bool> {
    sync_mouse_motion_with(active, enabled, |seq| {
        out.write_all(seq.as_bytes())?;
        out.flush()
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
        platform::enable_raw_mode()?;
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

fn write_enter_sequences(out: &mut impl Write) -> io::Result<()> {
    write!(out, "{ENTER_ALT_SCREEN}{PUSH_TITLE}")?;
    out.flush()
}

fn write_restore_title_sequences(
    out: &mut impl Write,
    clear_title: bool,
    pop_title: bool,
) -> io::Result<()> {
    // Clear the title before popping the stack: terminals without CSI 22/23
    // title-stack support reset to their default title instead of keeping
    // "Editing <filename>", while terminals with a stack immediately restore
    // the pushed title on top of it.
    if clear_title {
        out.write_all(CLEAR_TITLE.as_bytes())?;
    }
    if pop_title {
        out.write_all(POP_TITLE.as_bytes())?;
    }
    Ok(())
}

fn write_restore_sequences(
    out: &mut impl Write,
    clear_title: bool,
    pop_title: bool,
) -> io::Result<()> {
    write_restore_title_sequences(out, clear_title, pop_title)?;
    write!(out, "{LEAVE_ALT_SCREEN}{SHOW_CURSOR}")?;
    out.flush()
}

fn cleanup_capture_modes(out: &mut impl Write) {
    if KITTY_GRAPHICS_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = images::write_delete_all(out);
    }
    if INPUT_MODES_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = disable_input_modes(out);
    }
}

fn restore_terminal() {
    let mut out = io::stdout();
    // Clean up Kitty graphics and input modes before leaving the alternate
    // screen and disabling raw mode, even when triggered from the panic hook.
    cleanup_capture_modes(&mut out);
    // Only clear or pop the title once, even if both the panic hook and Drop
    // run.
    let clear_title = TITLE_MODIFIED.swap(false, Ordering::AcqRel);
    let pop_title = TITLE_PUSHED.swap(false, Ordering::AcqRel);
    let _ = write_restore_sequences(&mut out, clear_title, pop_title);
    let _ = platform::disable_raw_mode();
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
    _private: (),
}

impl Capture {
    pub fn enter(kitty_graphics: bool) -> io::Result<Self> {
        KITTY_GRAPHICS_ACTIVE.store(kitty_graphics, Ordering::Release);
        INPUT_MODES_ACTIVE.store(true, Ordering::Release);
        if let Err(err) = enable_input_modes(&mut io::stdout()) {
            cleanup_capture_modes(&mut io::stdout());
            return Err(err);
        }
        Ok(Self { _private: () })
    }

    pub fn mark_kitty_graphics(&mut self) {
        KITTY_GRAPHICS_ACTIVE.store(true, Ordering::Release);
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        cleanup_capture_modes(&mut io::stdout());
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
    DiffUpdate,
    CacheFlush,
    DragScrollTick,
    StatusTimeout,
}

/// Active popup that supports mouse-hover highlighting.
#[derive(Clone, Copy)]
pub enum PopupHover<'a> {
    ContextMenu(&'a ContextMenuView),
    Recovery(&'a RecoveryDialogView),
}

impl PopupHover<'_> {
    fn has_hover_change(
        self,
        column: u16,
        row: u16,
    ) -> bool {
        match self {
            Self::ContextMenu(menu) => menu.hover_target(column, row).is_some(),
            Self::Recovery(dialog) => dialog.hover_target(column, row).is_some(),
        }
    }
}

pub trait EventSource {
    fn poll(
        &mut self,
        timeout: Duration,
    ) -> io::Result<bool>;

    fn read(&mut self) -> io::Result<Event>;
}

impl EventSource for TerminalInput {
    fn poll(
        &mut self,
        timeout: Duration,
    ) -> io::Result<bool> {
        TerminalInput::poll(self, timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        TerminalInput::read(self)
    }
}

#[cfg(test)]
pub struct FnEventSource<P, R> {
    pub poll_fn: P,
    pub read_fn: R,
}

#[cfg(test)]
impl<P, R> EventSource for FnEventSource<P, R>
where
    P: FnMut(Duration) -> io::Result<bool>,
    R: FnMut() -> io::Result<Event>,
{
    fn poll(
        &mut self,
        timeout: Duration,
    ) -> io::Result<bool> {
        (self.poll_fn)(timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        (self.read_fn)()
    }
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
    let mut source = FnEventSource { poll_fn, read_fn };
    let mut diffs = diff::DiffWorker::default();
    match poll_next_event_from(
        images,
        &mut diffs,
        defer_images,
        None,
        None,
        None,
        None,
        None,
        &mut source,
        Instant::now,
    )? {
        LoopEvent::Input(event) => Ok(Some(event)),
        LoopEvent::ImageUpdate
        | LoopEvent::DiffUpdate
        | LoopEvent::CacheFlush
        | LoopEvent::DragScrollTick
        | LoopEvent::StatusTimeout => Ok(None),
    }
}

fn should_dispatch_mouse(
    m: event::MouseEvent,
    hover_popup: Option<PopupHover<'_>>,
) -> bool {
    if is_selection_event(m.kind) {
        return true;
    }
    match m.kind {
        MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::Down(MouseButton::Right)
        | MouseEventKind::Down(MouseButton::Back)
        | MouseEventKind::Down(MouseButton::Forward) => true,
        MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Right) => {
            hover_popup.is_some_and(|popup| popup.has_hover_change(m.column, m.row))
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn poll_next_event_from<S, N>(
    images: &mut images::ImageStore,
    diffs: &mut diff::DiffWorker,
    defer_images: bool,
    drag_scroll_at: Option<Instant>,
    status_timeout_at: Option<Instant>,
    diff_debounce_at: Option<Instant>,
    cache_debounce_at: Option<Instant>,
    hover_popup: Option<PopupHover<'_>>,
    source: &mut S,
    mut now_fn: N,
) -> io::Result<LoopEvent>
where
    S: EventSource + ?Sized,
    N: FnMut() -> Instant,
{
    loop {
        // Always drain already-queued terminal input before applying completed
        // or failed background image updates, diff updates, cache flushes,
        // drag-scroll ticks, or status message timeouts so a mouse release or
        // move targets the rendered rows it was issued against and rapid typing
        // is never delayed.
        if !source.poll(Duration::ZERO)? {
            if !defer_images && drag_scroll_at.is_none() && images.poll_finished() {
                return Ok(LoopEvent::ImageUpdate);
            }
            if diffs.has_ready() {
                return Ok(LoopEvent::DiffUpdate);
            }
            let now = (drag_scroll_at.is_some()
                || status_timeout_at.is_some()
                || diff_debounce_at.is_some()
                || cache_debounce_at.is_some())
            .then(&mut now_fn);
            if let Some(now) = now {
                if drag_scroll_at.is_some_and(|d| d <= now) {
                    return Ok(LoopEvent::DragScrollTick);
                }
                if status_timeout_at.is_some_and(|d| d <= now) {
                    return Ok(LoopEvent::StatusTimeout);
                }
                if diff_debounce_at.is_some_and(|d| d <= now) {
                    return Ok(LoopEvent::DiffUpdate);
                }
                if cache_debounce_at.is_some_and(|d| d <= now) {
                    return Ok(LoopEvent::CacheFlush);
                }
            }
            let image_wait = (!defer_images && drag_scroll_at.is_none() && images.has_pending())
                .then_some(Duration::from_millis(16));
            let diff_in_flight_wait = diffs.has_pending().then_some(Duration::from_millis(16));
            let drag_wait =
                drag_scroll_at.map(|d| d.saturating_duration_since(now.expect("sampled")));
            let status_wait =
                status_timeout_at.map(|d| d.saturating_duration_since(now.expect("sampled")));
            let diff_debounce_wait =
                diff_debounce_at.map(|d| d.saturating_duration_since(now.expect("sampled")));
            let cache_debounce_wait =
                cache_debounce_at.map(|d| d.saturating_duration_since(now.expect("sampled")));
            let wait = [
                drag_wait,
                status_wait,
                diff_debounce_wait,
                cache_debounce_wait,
                image_wait,
                diff_in_flight_wait,
            ]
            .into_iter()
            .flatten()
            .min();
            if let Some(wait) = wait
                && !source.poll(wait)?
            {
                continue;
            }
        }
        match source.read()? {
            Event::Key(k) if k.kind == KeyEventKind::Release => continue,
            Event::Key(k)
                if !(KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::ALT)
                    .contains(k.modifiers) =>
            {
                continue;
            }
            Event::Mouse(m) if !should_dispatch_mouse(m, hover_popup) => continue,
            input => return Ok(LoopEvent::Input(input)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Instant;

    use super::CLEAR_TITLE;
    use super::DISABLE_BRACKETED_PASTE;
    use super::DISABLE_IN_BAND_RESIZE;
    use super::DISABLE_MOUSE_MOTION;
    use super::DISABLE_SGR_MOUSE;
    use super::DISABLE_SHIFT_CLICK;
    use super::ENABLE_BRACKETED_PASTE;
    use super::ENABLE_IN_BAND_RESIZE;
    use super::ENABLE_MOUSE_MOTION;
    use super::ENABLE_SGR_MOUSE;
    use super::ENABLE_SHIFT_CLICK;
    use super::FnEventSource;
    use super::LoopEvent;
    use super::POP_KITTY_KEYBOARD;
    use super::POP_TITLE;
    use super::PUSH_KITTY_KEYBOARD;
    use super::PUSH_TITLE;
    use super::PopupHover;
    use super::disable_input_modes;
    use super::enable_input_modes;
    use super::event::Event;
    use super::event::KeyModifiers;
    use super::event::MouseButton;
    use super::event::MouseEvent;
    use super::event::MouseEventKind;
    use super::format_window_title;
    use super::poll_next_event_from;
    use super::poll_next_input_or_image;
    use super::sync_mouse_motion;
    use super::sync_mouse_motion_with;
    use super::sync_window_title;
    use super::sync_window_title_with;
    use super::write_enter_sequences;
    use super::write_restore_sequences;
    use super::write_restore_title_sequences;
    use crate::context_menu::ContextMenu;
    use crate::diff::DiffWorker;
    use crate::images::ImageStore;

    #[test]
    fn format_window_title_handles_plain_special_and_control_filenames() {
        assert_eq!(format_window_title("notes.md", false), "Editing notes.md");
        assert_eq!(format_window_title("GEMINI.md", true), "Editing GEMINI.md*");
        assert_eq!(
            format_window_title("my draft.md", false),
            "Editing my draft.md"
        );
        assert_eq!(
            format_window_title("my draft.md", true),
            "Editing my draft.md*"
        );
        assert_eq!(
            format_window_title("untitled.md", false),
            "Editing untitled.md"
        );
        assert_eq!(
            format_window_title("untitled.md", true),
            "Editing untitled.md*"
        );
        assert_eq!(format_window_title("[stdin]", false), "Editing [stdin]");
        assert_eq!(format_window_title("[stdin]", true), "Editing [stdin]*");
        assert_eq!(format_window_title("界.md", false), "Editing 界.md");
        assert_eq!(format_window_title("界.md", true), "Editing 界.md*");
        assert_eq!(
            format_window_title("bad\x1b]0;injected\x07\u{9c}\r\n\x7f.md", false),
            "Editing bad]0;injected.md"
        );
        assert_eq!(
            format_window_title("bad\x1b]0;injected\x07\u{9c}\r\n\x7f.md", true),
            "Editing bad]0;injected.md*"
        );
        assert_eq!(format_window_title("", false), "Editing");
        assert_eq!(format_window_title("", true), "Editing*");
        assert_eq!(format_window_title("\x07\x1b\n", false), "Editing");
        assert_eq!(format_window_title("\x07\x1b\n", true), "Editing*");
    }

    #[test]
    fn input_mode_writers_emit_modern_protocols_and_cleanup() {
        let mut enabled = Vec::new();
        enable_input_modes(&mut enabled).unwrap();
        let enabled = String::from_utf8(enabled).unwrap();
        assert!(enabled.contains(PUSH_KITTY_KEYBOARD));
        assert!(enabled.contains(ENABLE_SGR_MOUSE));
        assert!(enabled.contains(ENABLE_SHIFT_CLICK));
        assert!(enabled.contains(ENABLE_BRACKETED_PASTE));
        assert!(enabled.contains(ENABLE_IN_BAND_RESIZE));

        let mut disabled = Vec::new();
        disable_input_modes(&mut disabled).unwrap();
        let disabled = String::from_utf8(disabled).unwrap();
        assert!(disabled.contains(POP_KITTY_KEYBOARD));
        assert!(disabled.contains(DISABLE_IN_BAND_RESIZE));
        assert!(disabled.contains(DISABLE_SHIFT_CLICK));
        assert!(disabled.contains(DISABLE_SGR_MOUSE));
        assert!(disabled.contains("\x1b[?1003l"));
        assert!(disabled.contains(DISABLE_BRACKETED_PASTE));
    }

    #[test]
    fn sync_mouse_motion_toggles_only_on_change_and_preserves_state_on_error() {
        let mut active = false;
        let mut out = Vec::new();

        assert!(!sync_mouse_motion(&mut out, &mut active, false).unwrap());
        assert!(out.is_empty());

        assert!(sync_mouse_motion(&mut out, &mut active, true).unwrap());
        assert!(active);
        assert_eq!(String::from_utf8(out.clone()).unwrap(), ENABLE_MOUSE_MOTION);

        out.clear();
        assert!(!sync_mouse_motion(&mut out, &mut active, true).unwrap());
        assert!(out.is_empty());

        let err = sync_mouse_motion_with(&mut active, false, |_| {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        });
        assert!(err.is_err());
        assert!(active);

        assert!(sync_mouse_motion(&mut out, &mut active, false).unwrap());
        assert!(!active);
        assert_eq!(String::from_utf8(out).unwrap(), DISABLE_MOUSE_MOTION);
    }

    #[test]
    fn sync_window_title_emits_only_on_change_and_preserves_cache_on_error() {
        let mut emitted = Vec::new();
        let mut last = None;

        let changed = sync_window_title_with(&mut last, "notes.md", false, |title| {
            emitted.push(format!("\x1b]0;{title}\x07"));
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing notes.md\x07"]);
        assert_eq!(last.as_deref(), Some("Editing notes.md"));

        emitted.clear();
        let changed = sync_window_title_with(&mut last, "notes.md", false, |_| {
            panic!("unchanged title must not emit")
        })
        .unwrap();
        assert!(!changed);
        assert!(emitted.is_empty());

        let changed = sync_window_title_with(&mut last, "notes.md", true, |title| {
            emitted.push(format!("\x1b]0;{title}\x07"));
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing notes.md*\x07"]);
        assert_eq!(last.as_deref(), Some("Editing notes.md*"));

        emitted.clear();
        let changed = sync_window_title_with(&mut last, "notes.md", true, |_| {
            panic!("unchanged dirty title must not emit")
        })
        .unwrap();
        assert!(!changed);
        assert!(emitted.is_empty());

        let changed = sync_window_title_with(&mut last, "notes.md", false, |title| {
            emitted.push(format!("\x1b]0;{title}\x07"));
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing notes.md\x07"]);
        assert_eq!(last.as_deref(), Some("Editing notes.md"));

        emitted.clear();
        let changed = sync_window_title_with(&mut last, "draft.md", false, |title| {
            emitted.push(format!("\x1b]0;{title}\x07"));
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing draft.md\x07"]);
        assert_eq!(last.as_deref(), Some("Editing draft.md"));

        emitted.clear();
        sync_window_title_with(&mut last, "a\x07b\x1bc.md", false, |title| {
            emitted.push(format!("\x1b]0;{title}\x07"));
            Ok(())
        })
        .unwrap();
        assert_eq!(emitted, vec!["\x1b]0;Editing abc.md\x07"]);

        let err = sync_window_title_with(&mut last, "retry.md", true, |_| {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        });
        assert!(err.is_err());
        assert_eq!(last.as_deref(), Some("Editing abc.md"));
        emitted.clear();
        let changed = sync_window_title_with(&mut last, "retry.md", true, |title| {
            emitted.push(format!("\x1b]0;{title}\x07"));
            Ok(())
        })
        .unwrap();
        assert!(changed);
        assert_eq!(emitted, vec!["\x1b]0;Editing retry.md*\x07"]);
    }

    #[test]
    fn session_and_title_writers_emit_expected_ansi_sequences() {
        let mut set_out = Vec::new();
        let mut last = None;
        let changed = sync_window_title(&mut set_out, &mut last, "notes.md", false).unwrap();
        assert!(changed);
        assert_eq!(
            String::from_utf8(set_out).unwrap(),
            "\x1b]0;Editing notes.md\x07"
        );

        let mut dirty_out = Vec::new();
        let changed = sync_window_title(&mut dirty_out, &mut last, "notes.md", true).unwrap();
        assert!(changed);
        assert_eq!(
            String::from_utf8(dirty_out).unwrap(),
            "\x1b]0;Editing notes.md*\x07"
        );

        let mut restore_title_both = Vec::new();
        write_restore_title_sequences(&mut restore_title_both, true, true).unwrap();
        assert_eq!(
            String::from_utf8(restore_title_both).unwrap(),
            format!("{CLEAR_TITLE}{POP_TITLE}")
        );

        let mut entered = Vec::new();
        write_enter_sequences(&mut entered).unwrap();
        assert!(String::from_utf8(entered).unwrap().contains(PUSH_TITLE));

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
    }

    #[test]
    fn poll_next_input_passes_right_back_and_forward_click_events() {
        let mut store = ImageStore::default();
        for button in [MouseButton::Right, MouseButton::Back, MouseButton::Forward] {
            let click = Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(button),
                column: 4,
                row: 2,
                modifiers: KeyModifiers::NONE,
            });
            let received =
                poll_next_input_or_image(&mut store, false, |_| Ok(true), || Ok(click.clone()))
                    .unwrap();
            assert_eq!(received, Some(click));
        }
    }

    #[test]
    fn poll_next_event_from_filters_mouse_motion_against_hover_menu() {
        use std::collections::VecDeque;

        let mut store = ImageStore::default();
        let mut menu = ContextMenu::default();
        // Rows: 0=Paste(selected), 1=Save, 2=Separator, 3=Undo(disabled),
        // 4=Redo(enabled).
        menu.open_general(false, true, (4, 2));
        let view = menu.view(80, 24).unwrap();
        let ev = |kind: MouseEventKind, column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        let target_move = ev(MouseEventKind::Moved, view.rect.x + 2, view.rect.y + 1 + 1);
        let mut queue = VecDeque::from([
            ev(
                MouseEventKind::Moved,
                view.rect.x + view.rect.width + 1,
                view.rect.y,
            ),
            ev(MouseEventKind::Moved, view.rect.x + 2, view.rect.y + 1),
            ev(MouseEventKind::Moved, view.rect.x + 2, view.rect.y + 1 + 2),
            ev(MouseEventKind::Moved, view.rect.x + 2, view.rect.y + 1 + 3),
            target_move.clone(),
        ]);
        let mut source = FnEventSource {
            poll_fn: |_| Ok(true),
            read_fn: || Ok(queue.pop_front().expect("queued event")),
        };
        let mut diffs = DiffWorker::default();
        let received = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            None,
            None,
            None,
            None,
            Some(PopupHover::ContextMenu(&view)),
            &mut source,
            Instant::now,
        )
        .unwrap();
        assert!(matches!(received, LoopEvent::Input(e) if e == target_move));
        assert!(queue.is_empty());

        // Without an open hover menu, both Moved and Right-Drag are skipped.
        let click = ev(MouseEventKind::Down(MouseButton::Right), 4, 2);
        let mut closed_queue = VecDeque::from([
            ev(MouseEventKind::Moved, view.rect.x + 2, view.rect.y + 1 + 1),
            ev(
                MouseEventKind::Drag(MouseButton::Right),
                view.rect.x + 2,
                view.rect.y + 1 + 4,
            ),
            click.clone(),
        ]);
        let mut closed_source = FnEventSource {
            poll_fn: |_| Ok(true),
            read_fn: || Ok(closed_queue.pop_front().expect("queued event")),
        };
        let received = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            None,
            None,
            None,
            None,
            None,
            &mut closed_source,
            Instant::now,
        )
        .unwrap();
        assert!(matches!(received, LoopEvent::Input(e) if e == click));
        assert!(closed_queue.is_empty());
    }

    #[test]
    fn poll_next_event_from_handles_status_timeout_filtered_events_and_deadline_priority() {
        use std::cell::Cell;
        use std::cell::RefCell;
        use std::collections::VecDeque;
        use std::time::Duration;

        use super::event::KeyCode;
        use super::event::KeyEvent;
        use super::event::KeyEventKind;

        let mut store = ImageStore::default();
        let mut diffs = DiffWorker::default();
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let deadline = t0 + Duration::from_secs(4);

        // Filtered KeyRelease after 1s is skipped, and the next poll waits only
        // the remaining 3s before returning StatusTimeout.
        let release = Event::Key(KeyEvent {
            code: KeyCode::Char('s'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Release,
        });
        let queue = RefCell::new(VecDeque::new());
        let mut polls = Vec::new();
        let mut sent_release = false;
        let mut source = FnEventSource {
            poll_fn: |timeout: Duration| {
                if !queue.borrow().is_empty() {
                    return Ok(true);
                }
                if timeout.is_zero() {
                    return Ok(false);
                }
                polls.push(timeout);
                if !sent_release {
                    sent_release = true;
                    clock.set(clock.get() + Duration::from_secs(1));
                    queue.borrow_mut().push_back(release.clone());
                    return Ok(true);
                }
                clock.set(clock.get() + timeout);
                Ok(false)
            },
            read_fn: || Ok(queue.borrow_mut().pop_front().expect("queued release")),
        };
        let event = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            None,
            Some(deadline),
            None,
            None,
            None,
            &mut source,
            || clock.get(),
        )
        .unwrap();
        assert!(matches!(event, LoopEvent::StatusTimeout));
        assert_eq!(polls, vec![Duration::from_secs(4), Duration::from_secs(3)]);

        // Queued real input drains ahead of an already-elapsed status timeout.
        let key = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let queued = RefCell::new(VecDeque::from([key.clone()]));
        let mut queued_source = FnEventSource {
            poll_fn: |_| Ok(!queued.borrow().is_empty()),
            read_fn: || Ok(queued.borrow_mut().pop_front().expect("queued key")),
        };
        let event = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            None,
            Some(t0),
            None,
            None,
            None,
            &mut queued_source,
            || t0 + Duration::from_secs(10),
        )
        .unwrap();
        assert!(matches!(event, LoopEvent::Input(e) if e == key));

        // When both drag-scroll and status deadlines exist, the earlier one
        // governs the poll timeout and fires first.
        let drag_clock = Cell::new(t0);
        let mut drag_polls = Vec::new();
        let mut drag_source = FnEventSource {
            poll_fn: |timeout: Duration| {
                if !timeout.is_zero() {
                    drag_polls.push(timeout);
                    drag_clock.set(drag_clock.get() + timeout);
                }
                Ok(false)
            },
            read_fn: || panic!("no input expected"),
        };
        let event = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            Some(t0 + Duration::from_millis(50)),
            Some(t0 + Duration::from_secs(4)),
            None,
            None,
            None,
            &mut drag_source,
            || drag_clock.get(),
        )
        .unwrap();
        assert!(matches!(event, LoopEvent::DragScrollTick));
        assert_eq!(drag_polls, vec![Duration::from_millis(50)]);
    }

    #[test]
    fn poll_next_event_from_handles_cache_flush_and_recovery_dialog_hover() {
        use std::cell::Cell;
        use std::collections::VecDeque;
        use std::path::PathBuf;
        use std::time::Duration;

        use crate::cache::PendingRecovery;
        use crate::cache::RecoveryDialog;
        use crate::tabs::TabId;

        let mut store = ImageStore::default();
        let mut diffs = DiffWorker::default();
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let cache_deadline = t0 + Duration::from_secs(1);
        let mut polls = Vec::new();
        let mut source = FnEventSource {
            poll_fn: |timeout: Duration| {
                if !timeout.is_zero() {
                    polls.push(timeout);
                    clock.set(clock.get() + timeout);
                }
                Ok(false)
            },
            read_fn: || panic!("no input expected"),
        };
        let event = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            None,
            None,
            None,
            Some(cache_deadline),
            None,
            &mut source,
            || clock.get(),
        )
        .unwrap();
        assert!(matches!(event, LoopEvent::CacheFlush));
        assert_eq!(polls, vec![Duration::from_secs(1)]);

        // Hover filtering dispatches Moved only when hovering a different
        // option.
        let mut dialog = RecoveryDialog::default();
        dialog.enqueue(
            PendingRecovery {
                tab_id: TabId::for_test(1),
                path: PathBuf::from("notes.md"),
                cached_text: "draft".into(),
            },
            None,
        );
        let view = dialog.view(80, 24).unwrap();
        let ev = |kind: MouseEventKind, column: u16, row: u16| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let move_to_opt1 = ev(
            MouseEventKind::Moved,
            view.rect.x + 2,
            view.options_top_y + 1,
        );
        let mut queue = VecDeque::from([
            ev(MouseEventKind::Moved, view.rect.x + 2, view.options_top_y),
            ev(MouseEventKind::Moved, 0, 0),
            move_to_opt1.clone(),
        ]);
        let mut hover_source = FnEventSource {
            poll_fn: |_| Ok(true),
            read_fn: || Ok(queue.pop_front().expect("queued event")),
        };
        let received = poll_next_event_from(
            &mut store,
            &mut diffs,
            false,
            None,
            None,
            None,
            None,
            Some(PopupHover::Recovery(&view)),
            &mut hover_source,
            Instant::now,
        )
        .unwrap();
        assert!(matches!(received, LoopEvent::Input(e) if e == move_to_opt1));
        assert!(queue.is_empty());
    }
}
