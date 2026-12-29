use std::io;
use std::sync::Once;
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

pub struct TerminalSession {
    _private: (),
}

impl TerminalSession {
    pub fn enter() -> io::Result<Self> {
        install_panic_restore_hook();
        enable_raw_mode()?;
        if let Err(err) = execute!(io::stdout(), EnterAlternateScreen) {
            restore_terminal();
            return Err(err);
        }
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

fn restore_terminal() {
    let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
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
    use std::time::Duration;
    use std::time::Instant;

    use super::poll_next_input_or_image;
    use crate::images::ImageStore;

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
