mod layout;
mod markdown;
mod render;
mod selection;
#[cfg(test)]
mod tests;

use std::env;
use std::fs;
use std::io;
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use crop::Rope;
use crossterm::event;
use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableMouseCapture;
use crossterm::event::EnableBracketedPaste;
use crossterm::event::EnableMouseCapture;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEventKind;
use crossterm::execute;
use ratatui::DefaultTerminal;
use selection::Clicks;
use selection::Selection;
use unicode_segmentation::GraphemeCursor;
use unicode_segmentation::UnicodeSegmentation;

struct Capture;

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            crossterm::cursor::Show
        );
    }
}

fn main() -> io::Result<()> {
    let mut kitty = None;
    let mut path = None;
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some("--kitty") => kitty = Some(true),
            Some("--plain") => kitty = Some(false),
            Some("-h" | "--help") => {
                println!(
                    "{} [--kitty|--plain] [FILE]\nCtrl-S saves. Ctrl-Q quits. Default file: \
                     untitled.md",
                    env!("CARGO_PKG_NAME")
                );
                return Ok(());
            }
            _ if path.is_none() && !arg.to_string_lossy().starts_with('-') => {
                path = Some(PathBuf::from(arg))
            }
            _ => {
                return Err(io::Error::other(concat!(
                    "Usage: ",
                    env!("CARGO_PKG_NAME"),
                    " [--kitty|--plain] [FILE]"
                )));
            }
        }
    }
    let path = path.unwrap_or_else(|| PathBuf::from("untitled.md"));
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    ratatui::run(|terminal| edit(terminal, &path, text, kitty.unwrap_or_else(supports_sizing)))
}

fn supports_sizing() -> bool {
    // Some compatible terminals advertise another program's name. Measure
    // the advance in the alternate screen before drawing the first frame.
    let probe = b"\x1b[H\x1b]66;s=2;X\x1b\\";
    io::stdout().write_all(probe).is_ok() && matches!(crossterm::cursor::position(), Ok((2, 0)))
}

fn save(
    path: &Path,
    text: &Rope,
) -> io::Result<()> {
    let target = if path.try_exists()? {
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
    if !target.try_exists()? {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    for chunk in text.chunks() {
        file.write_all(chunk.as_bytes())?;
    }
    if target.try_exists()? {
        file.as_file()
            .set_permissions(fs::metadata(&target)?.permissions())?;
    }
    file.as_file().sync_all()?;
    file.persist(target)?;
    Ok(())
}

struct Document {
    text: Rope,
    // The Markdown parser needs contiguous text. Reuse it until the next edit.
    source: String,
}

impl Document {
    fn new(source: String) -> Self {
        Self {
            text: Rope::from(source.as_str()),
            source,
        }
    }

    fn replace(
        &mut self,
        range: Range<usize>,
        insert: &str,
    ) -> usize {
        let end = range.start + insert.len();
        self.text.replace(range, insert);
        self.source.clear();
        self.source.extend(self.text.chunks());
        // An edit can join neighboring graphemes, for example around a ZWJ.
        let mut cursor = GraphemeCursor::new(end, self.source.len(), true);
        if cursor
            .is_boundary(&self.source, 0)
            .expect("complete source")
        {
            end
        } else {
            cursor
                .next_boundary(&self.source, 0)
                .expect("complete source")
                .unwrap_or(self.source.len())
        }
    }
}

fn edit(
    terminal: &mut DefaultTerminal,
    path: &Path,
    text: String,
    kitty: bool,
) -> io::Result<()> {
    let _capture = Capture;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut document = Document::new(text);
    let mut selection = Selection::default();
    let mut clicks = Clicks::default();
    let mut preferred_row = None;
    let mut top = 0;
    let mut follow = true;
    let mut dirty = false;
    let mut confirm = false;
    let mut message = String::new();
    loop {
        let size = terminal.size()?;
        let height = size.height.saturating_sub(1);
        let mut page = layout::layout(&document.source, selection, size.width, height, kitty);
        if let Some(index) = preferred_row {
            page.prefer_row(index, selection.cursor);
        }
        if follow {
            top = page.follow(top, height);
        }
        let status = if confirm {
            " Unsaved edits. Press Ctrl-Q again to discard or Ctrl-S to save.".into()
        } else if message.is_empty() {
            format!(
                " {}{}  |  ^S Save  ^Q Quit  ^A Select all",
                path.display(),
                if dirty { " *" } else { "" }
            )
        } else {
            std::mem::take(&mut message)
        };
        render::draw(terminal, &page, top, height, &status)?;
        let input = read_input()?;
        if !matches!(input, Event::Mouse(m) if is_selection_event(m.kind)) {
            clicks = Clicks::default();
            if !matches!(input, Event::Mouse(_)) {
                selection.drag_reveal = None;
            }
        }
        if matches!(
            input,
            Event::Resize(..) | Event::FocusLost | Event::FocusGained
        ) {
            follow = true;
            continue;
        }
        let quitting = std::mem::take(&mut confirm);
        follow = true;
        match input {
            Event::Mouse(m) => match m.kind {
                kind if is_selection_event(kind) => {
                    let hit = page.hit(m.column, m.row, top, height);
                    if let Some(index) =
                        selection.mouse(m, hit, &document.source, &mut clicks, Instant::now())
                    {
                        preferred_row = Some(index);
                    } else {
                        follow = false;
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    follow = false;
                    top = if m.kind == MouseEventKind::ScrollUp {
                        top.saturating_sub(3)
                    } else {
                        (top + 3).min(page.first_visible_above(page.rows.len() - 1, height))
                    };
                }
                _ => {}
            },
            Event::Paste(value) => {
                let normalized = value
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .replace('\n', newline);
                selection = Selection::at(document.replace(selection.range(), &normalized));
                preferred_row = None;
                dirty = true;
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && !matches!(k.code, KeyCode::Left | KeyCode::Right) =>
            {
                match k.code {
                    KeyCode::Char('q' | 'c') => {
                        if !dirty || quitting {
                            return Ok(());
                        }
                        confirm = true;
                    }
                    KeyCode::Char('a' | 'A') => {
                        selection = Selection {
                            cursor: document.text.byte_len(),
                            ..Selection::default()
                        };
                        preferred_row = None;
                    }
                    KeyCode::Char('s') => match save(path, &document.text) {
                        Ok(()) => {
                            dirty = false;
                            message = format!(" Saved {}", path.display());
                        }
                        Err(e) => message = format!(" Save failed: {e}"),
                    },
                    _ => {}
                }
            }
            Event::Key(k) => match key_action(
                k.code,
                &page,
                &document.source,
                selection,
                newline,
                k.modifiers,
            ) {
                Action::Ignore => {}
                Action::Move(offset) => {
                    preferred_row = match k.code {
                        KeyCode::End => Some(page.caret.0),
                        KeyCode::Up => page.caret.0.checked_sub(1),
                        KeyCode::Down => Some(page.caret.0 + 1),
                        _ => None,
                    };
                    if k.modifiers.contains(KeyModifiers::SHIFT) && k.code != KeyCode::Esc {
                        selection.cursor = offset;
                    } else {
                        selection = Selection::at(offset);
                    }
                }
                Action::Replace(range, value) => {
                    preferred_row = None;
                    selection = Selection::at(document.replace(range, &value));
                    dirty = true;
                }
            },
            _ => {}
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

fn read_input() -> io::Result<Event> {
    loop {
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Release => continue,
            Event::Key(k)
                if !(KeyModifiers::SHIFT | KeyModifiers::CONTROL).contains(k.modifiers) =>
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
            input => return Ok(input),
        }
    }
}

enum Action {
    Ignore,
    Move(usize),
    Replace(Range<usize>, String),
}

fn key_action(
    code: KeyCode,
    page: &layout::Page,
    text: &str,
    selection: Selection,
    newline: &str,
    modifiers: KeyModifiers,
) -> Action {
    let extend = modifiers.contains(KeyModifiers::SHIFT);
    let cursor = selection.cursor;
    let range = selection.range();
    let (index, x) = page.caret;
    let row = &page.rows[index];
    let previous = || {
        text[..cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    };
    let next = || cursor + text[cursor..].graphemes(true).next().map_or(0, str::len);
    match code {
        KeyCode::Left | KeyCode::Right if modifiers.contains(KeyModifiers::CONTROL) => {
            Action::Move(selection::word_jump(text, cursor, code == KeyCode::Right))
        }
        KeyCode::Esc => Action::Move(cursor),
        KeyCode::Left if !extend && !range.is_empty() => Action::Move(range.start),
        KeyCode::Right if !extend && !range.is_empty() => Action::Move(range.end),
        KeyCode::Left => Action::Move(previous()),
        KeyCode::Right => Action::Move(next()),
        KeyCode::Up if index > 0 => Action::Move(page.rows[index - 1].hit(x)),
        KeyCode::Down if index + 1 < page.rows.len() => Action::Move(page.rows[index + 1].hit(x)),
        KeyCode::Home => Action::Move(row.hit(0)),
        KeyCode::End => Action::Move(row.hit(u16::MAX)),
        KeyCode::Backspace | KeyCode::Delete if !range.is_empty() => {
            Action::Replace(range, String::new())
        }
        KeyCode::Backspace if cursor > 0 => Action::Replace(previous()..cursor, String::new()),
        KeyCode::Delete if cursor < text.len() => Action::Replace(cursor..next(), String::new()),
        KeyCode::Char(c) if !c.is_control() => Action::Replace(range, c.to_string()),
        KeyCode::Enter => Action::Replace(range, newline.into()),
        KeyCode::Tab => Action::Replace(range, "\t".into()),
        _ => Action::Ignore,
    }
}
