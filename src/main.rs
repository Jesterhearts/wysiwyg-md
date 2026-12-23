mod layout;
mod markdown;
mod render;
mod selection;
mod tabs;
#[cfg(test)]
mod tests;

use std::cell::OnceCell;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io;
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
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
use tabs::Tab;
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
    const USAGE: &str = concat!(env!("CARGO_PKG_NAME"), " [--kitty|--plain] [FILE ...]");
    let mut kitty = None;
    let mut paths = Vec::new();
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some("--kitty") => kitty = Some(true),
            Some("--plain") => kitty = Some(false),
            Some("-h" | "--help") => {
                println!(
                    "{USAGE}\nOpen each file in a tab. Default file: untitled.md\nCtrl-N and \
                     Ctrl-P switch tabs. Ctrl-W closes a tab.\nCtrl-Z undoes. Ctrl-Y redoes. \
                     Ctrl-S saves. Ctrl-Q quits."
                );
                return Ok(());
            }
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(io::Error::other(format!("Usage: {USAGE}")));
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    let tabs = initial_tabs(paths)?;
    ratatui::run(|terminal| edit(terminal, tabs, kitty.unwrap_or_else(supports_sizing)))
}

fn initial_tabs(mut paths: Vec<PathBuf>) -> io::Result<Vec<Tab>> {
    if paths.is_empty() {
        paths.push(PathBuf::from("untitled.md"));
    }
    let mut seen = HashSet::new();
    let mut tabs = Vec::new();
    for path in paths {
        // Keep the first spelling for display and relative links.
        let key = startup_path_key(&path);
        if !seen.insert(key) {
            continue;
        }
        let document = match fs::read_to_string(&path) {
            Ok(text) => Document::new(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Document::untitled(),
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        };
        tabs.push(Tab::new(path, document));
    }
    Ok(tabs)
}

fn startup_path_key(path: &Path) -> PathBuf {
    if let Ok(existing) = path.canonicalize() {
        return existing;
    }
    // A new file may have been named through two paths to the same directory.
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let directory = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(directory) = directory.canonicalize() {
            return directory.join(name);
        }
    }
    path.to_owned()
}

fn supports_sizing() -> bool {
    // Some compatible terminals advertise another program's name. Measure
    // the advance in the alternate screen before drawing the first frame.
    let probe = b"\x1b[H\x1b]66;s=2;X\x1b\\";
    io::stdout().write_all(probe).is_ok() && matches!(crossterm::cursor::position(), Ok((2, 0)))
}

#[derive(Debug, PartialEq)]
enum SaveOutcome {
    Saved,
    Conflict(String),
}

fn save(
    path: &Path,
    text: &Rope,
    saved: Option<&Rope>,
    confirmed: Option<&str>,
) -> io::Result<SaveOutcome> {
    let exists = path.try_exists()?;
    let target = if exists {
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
    if !exists {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    for chunk in text.chunks() {
        file.write_all(chunk.as_bytes())?;
    }
    if exists {
        file.as_file()
            .set_permissions(fs::metadata(&target)?.permissions())?;
    }
    file.as_file().sync_all()?;
    if !exists {
        file.persist_noclobber(target)?;
        return Ok(SaveOutcome::Saved);
    }

    // Check after syncing to minimize the time between comparison and rename.
    let disk = fs::read_to_string(&target)?;
    if !saved.is_some_and(|previous| previous == disk.as_str())
        && confirmed != Some(disk.as_str())
        && text != disk.as_str()
    {
        return Ok(SaveOutcome::Conflict(disk));
    }
    file.persist(target)?;
    Ok(SaveOutcome::Saved)
}

const HISTORY_LIMIT: usize = 1000;
const TYPING_PAUSE: Duration = Duration::from_millis(750);

struct Change {
    before: Rope,
    selection: Selection,
    after: Rope,
    cursor: usize,
}

enum History {
    Undo,
    Redo,
}

struct Document {
    text: Rope,
    saved: Option<Rope>,
    undo: VecDeque<Change>,
    redo: Vec<Change>,
    last_typed: Option<Instant>,
    source: OnceCell<String>,
    markdown: OnceCell<markdown::Preview>,
}

impl Document {
    fn untitled() -> Self {
        Self {
            saved: None,
            ..Self::new(String::new())
        }
    }

    fn new(source: String) -> Self {
        let text = Rope::from(source.as_str());
        Self {
            saved: Some(text.clone()),
            text,
            undo: VecDeque::new(),
            redo: Vec::new(),
            last_typed: None,
            source: OnceCell::from(source),
            markdown: OnceCell::new(),
        }
    }

    fn source(&self) -> &str {
        self.source.get_or_init(|| self.text.to_string())
    }

    fn preview(
        &self,
        syntax: &mut markdown::SyntaxCache,
    ) -> &markdown::Preview {
        self.markdown
            .get_or_init(|| markdown::Preview::new(self.source(), syntax))
    }

    fn save(
        &mut self,
        path: &Path,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.last_typed = None;
        let outcome = save(path, &self.text, self.saved.as_ref(), confirmed)?;
        if outcome == SaveOutcome::Saved {
            self.saved = Some(self.text.clone());
        }
        Ok(outcome)
    }

    fn dirty(&self) -> bool {
        match &self.saved {
            Some(saved) => self.text != *saved,
            None => self.text.byte_len() != 0,
        }
    }

    fn restore(
        &mut self,
        direction: History,
    ) -> Option<Selection> {
        self.last_typed = None;
        let selection = match direction {
            History::Undo => {
                let change = self.undo.pop_back()?;
                self.text = change.before.clone();
                let selection = change.selection;
                self.redo.push(change);
                selection
            }
            History::Redo => {
                let change = self.redo.pop()?;
                self.text = change.after.clone();
                let selection = Selection::at(change.cursor);
                self.undo.push_back(change);
                selection
            }
        };
        self.source.take();
        self.markdown.take();
        Some(selection)
    }

    fn replace(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        typed_at: Option<Instant>,
    ) -> usize {
        let previous = self.last_typed.take();
        let end = range.start + insert.len();
        if self.text.byte_slice(range.clone()) == insert {
            return end;
        }
        let continuing = range.is_empty()
            && previous
                .zip(typed_at)
                .is_some_and(|(last, now)| now.duration_since(last) < TYPING_PAUSE);
        self.last_typed = typed_at;
        let before = self.text.clone();
        self.text.replace(range.clone(), insert);
        self.source.take();
        if let Some(preview) = self.markdown.get_mut()
            && !preview.update(&before, &self.text, range, insert.len())
        {
            self.markdown.take();
        }
        let cursor = self.snap_cursor(end);
        self.redo.clear();
        if continuing
            && let Some(change) = self.undo.back_mut()
            && change.cursor == selection.cursor
        {
            change.after = self.text.clone();
            change.cursor = cursor;
            return cursor;
        }
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back(Change {
            before,
            selection,
            after: self.text.clone(),
            cursor,
        });
        cursor
    }

    fn snap_cursor(
        &self,
        end: usize,
    ) -> usize {
        // An edit can join neighboring graphemes, for example around a ZWJ.
        let line = self.text.line_of_byte(end);
        let start = self.text.byte_of_line(line);
        let stop = self.text.byte_of_line((line + 1).min(self.text.line_len()));
        let source = self.text.byte_slice(start..stop).to_string();
        let mut cursor = GraphemeCursor::new(end - start, source.len(), true);
        if cursor.is_boundary(&source, 0).expect("complete source") {
            end
        } else {
            start
                + cursor
                    .next_boundary(&source, 0)
                    .expect("complete source")
                    .unwrap_or(source.len())
        }
    }
}

fn edit(
    terminal: &mut DefaultTerminal,
    mut tabs: Vec<Tab>,
    kitty: bool,
) -> io::Result<()> {
    let _capture = Capture;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let mut active = 0;
    let mut first_visible = None;
    let mut clicks = Clicks::default();
    let mut follow = true;
    let mut confirm = None;
    let mut conflict = None;
    let mut message = String::new();
    let mut syntax = markdown::SyntaxCache::default();
    loop {
        let count = tabs.len();
        let size = terminal.size()?;
        let bar = render::TabBar::new(&tabs, active, first_visible, size.width, size.height);
        let tab = &mut tabs[active];
        let path = &tab.path;
        let document = &mut tab.document;
        let newline = tab.newline;
        let selection = &mut tab.selection;
        let height = size.height.saturating_sub(1 + bar.height());
        let dirty = document.dirty();
        let index = document.preview(&mut syntax);
        let view = layout::View {
            width: size.width,
            height,
            kitty,
        };
        let focus = if follow {
            selection.cursor
        } else {
            tab.top.offset
        };
        let window = view.window(&document.text, index, focus);
        let mut page = view.page(&window, index, *selection);
        page.prefer_anchor(tab.preferred_caret, selection.cursor);
        let mut top = page.resolve(tab.top);
        if follow {
            top = page.follow(top, height);
        }
        tab.top = page.anchor(top);
        let status = if let Some(key) = confirm {
            if key == 'w' {
                " Unsaved edits. Press Ctrl-W again to discard this tab or Ctrl-S to save.".into()
            } else {
                " Unsaved edits. Press Ctrl-Q again to discard edits in ALL tabs.".into()
            }
        } else if message.is_empty() {
            let indicator = if count > 1 {
                format!("[{}/{count}] ^N Next ^P Prev ^W Close | ", active + 1)
            } else {
                String::new()
            };
            format!(
                " {indicator}{}{}  |  ^S Save  ^Q Quit  ^Z Undo  ^Y Redo  ^A Select all",
                path.display(),
                if dirty { " *" } else { "" }
            )
        } else {
            message.clone()
        };
        render::draw(terminal, &page, top, height, &status, &bar)?;
        let input = read_input()?;
        if let Event::Mouse(m) = input
            && m.row < bar.height()
        {
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(first) = bar.scroll_target(m.column)
            {
                first_visible = Some(first);
                clicks = Clicks::default();
                continue;
            }
            if m.kind == MouseEventKind::Up(MouseButton::Left) && selection.drag_reveal.is_none() {
                continue;
            }
        }
        if matches!(input, Event::Resize(..)) {
            first_visible = None;
        }
        // Scrolling leaves the editing cursor in place, possibly far outside
        // the displayed window. Keyboard movement needs its neighboring rows.
        let caret_window;
        if !follow && matches!(input, Event::Key(_)) {
            caret_window = view.window(&document.text, index, selection.cursor);
            page = view.page(&caret_window, index, *selection);
            page.prefer_anchor(tab.preferred_caret, selection.cursor);
        }
        let typed_at = match input {
            Event::Key(k)
                if matches!(k.code, KeyCode::Char(_))
                    && !k.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                Some(Instant::now())
            }
            _ => {
                document.last_typed = None;
                None
            }
        };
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
        let quitting = confirm.take();
        let pending = conflict.take();
        message.clear();
        follow = true;
        match input {
            Event::Mouse(m) => match m.kind {
                kind if is_selection_event(kind) => {
                    if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Left) {
                        clicks = Clicks::default();
                        selection.drag_reveal = None;
                        if let Some(index) = bar.hit(m.column) {
                            first_visible = Some(bar.first);
                            active = index;
                        }
                        continue;
                    }
                    let hit = m
                        .row
                        .checked_sub(bar.height())
                        .and_then(|row| page.hit(m.column, row, top, height));
                    if let Some(index) =
                        selection.mouse(m, hit, document.source(), &mut clicks, Instant::now())
                    {
                        tab.preferred_caret = Some((page.anchor(index), m.column));
                        if let Some(hit) = hit
                            && let Some(modifiers) = clicks.released(m, hit.1)
                            && (modifiers.is_empty() || modifiers == KeyModifiers::CONTROL)
                            && let Some(target) = page.link(m.column, hit).cloned()
                        {
                            clicks.followed();
                            first_visible = None;
                            if let Err(e) = tabs::follow(
                                &mut tabs,
                                &mut active,
                                target,
                                modifiers == KeyModifiers::CONTROL,
                            ) {
                                message = format!(" Cannot follow link: {e}");
                            }
                        }
                    } else {
                        follow = false;
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    follow = false;
                    tab.top = page.anchor(if m.kind == MouseEventKind::ScrollUp {
                        top.saturating_sub(3)
                    } else {
                        (top + 3).min(page.first_visible_above(page.rows.len() - 1, height))
                    });
                }
                _ => {}
            },
            Event::Paste(value) => {
                let normalized = value
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .replace('\n', newline);
                *selection = Selection::at(document.replace(
                    *selection,
                    selection.range(),
                    &normalized,
                    None,
                ));
                tab.preferred_caret = None;
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::Home | KeyCode::End) =>
            {
                let offset = if k.code == KeyCode::Home {
                    0
                } else {
                    document.text.byte_len()
                };
                selection.move_to(offset, k.modifiers.contains(KeyModifiers::SHIFT));
                tab.preferred_caret = None;
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) =>
            {
                let (row, x) = page.page_jump(k.code == KeyCode::PageDown, height);
                selection.move_to(
                    page.rows[row].hit(x),
                    k.modifiers.contains(KeyModifiers::SHIFT),
                );
                tab.preferred_caret = Some((page.anchor(row), x));
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && !matches!(k.code, KeyCode::Left | KeyCode::Right) =>
            {
                match k.code {
                    KeyCode::Char('q' | 'c') => {
                        if quitting == Some('q') || !tabs.iter().any(|t| t.document.dirty()) {
                            return Ok(());
                        }
                        confirm = Some('q');
                    }
                    KeyCode::Char('n') | KeyCode::Tab => {
                        first_visible = None;
                        active = (active + 1) % count;
                    }
                    KeyCode::Char('p') | KeyCode::BackTab => {
                        first_visible = None;
                        active = (active + count - 1) % count;
                    }
                    KeyCode::Char('w') => {
                        if dirty && quitting != Some('w') {
                            confirm = Some('w');
                        } else if count == 1 {
                            return Ok(());
                        } else {
                            tabs.remove(active);
                            first_visible = None;
                            active = active.min(tabs.len() - 1);
                        }
                    }
                    KeyCode::Char('a' | 'A') => {
                        *selection = Selection {
                            cursor: document.text.byte_len(),
                            ..Selection::default()
                        };
                        tab.preferred_caret = None;
                    }
                    KeyCode::Char(c @ ('z' | 'Z' | 'y' | 'Y')) => {
                        let direction = if c == 'z' && !k.modifiers.contains(KeyModifiers::SHIFT) {
                            History::Undo
                        } else {
                            History::Redo
                        };
                        if let Some(restored) = document.restore(direction) {
                            *selection = restored;
                            tab.preferred_caret = None;
                        }
                    }
                    KeyCode::Char('o') if pending.is_none() => {}
                    KeyCode::Char('s' | 'o') => {
                        let confirmed = pending.as_deref().filter(|_| k.code == KeyCode::Char('o'));
                        match document.save(path, confirmed) {
                            Ok(SaveOutcome::Saved) => {
                                message = format!(" Saved {}", path.display())
                            }
                            Ok(SaveOutcome::Conflict(disk)) => {
                                let again = if confirmed.is_some() { " again" } else { "" };
                                message = format!(
                                    " File changed{again} on disk. Ctrl-O to overwrite, Esc to \
                                     cancel."
                                );
                                conflict = Some(disk);
                            }
                            Err(e) => message = format!(" Save failed: {e}"),
                        }
                    }
                    _ => {}
                }
            }
            Event::Key(k) => match key_action(
                k.code,
                &page,
                || document.source(),
                *selection,
                newline,
                k.modifiers,
            ) {
                Action::Ignore => {}
                Action::Move(offset) => {
                    let (row, x) = page.caret;
                    tab.preferred_caret = match k.code {
                        KeyCode::Home => Some((row, 0)),
                        KeyCode::End => Some((row, u16::MAX)),
                        KeyCode::Up => row.checked_sub(1).map(|i| (i, x)),
                        KeyCode::Down => Some((row + 1, x)),
                        _ => None,
                    }
                    .map(|(i, x)| (page.anchor(i), x));
                    selection.move_to(
                        offset,
                        k.modifiers.contains(KeyModifiers::SHIFT) && k.code != KeyCode::Esc,
                    );
                }
                Action::Replace(range, value) => {
                    tab.preferred_caret = None;
                    *selection =
                        Selection::at(document.replace(*selection, range, &value, typed_at));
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

fn key_action<'a>(
    code: KeyCode,
    page: &layout::Page,
    source: impl FnOnce() -> &'a str,
    selection: Selection,
    newline: &str,
    modifiers: KeyModifiers,
) -> Action {
    let extend = modifiers.contains(KeyModifiers::SHIFT);
    let cursor = selection.cursor;
    let range = selection.range();
    let (index, x) = page.caret;
    let row = &page.rows[index];
    let text = page.source;
    debug_assert!(page.contains_cursor);
    let local = cursor - page.start;
    debug_assert!(local > 0 || page.start == 0);
    let previous = || {
        text[..local]
            .grapheme_indices(true)
            .next_back()
            .map_or(page.start, |(i, _)| page.start + i)
    };
    let next = || cursor + text[local..].graphemes(true).next().map_or(0, str::len);
    match code {
        KeyCode::Left | KeyCode::Right if modifiers.contains(KeyModifiers::CONTROL) => {
            Action::Move(selection::word_jump(
                source(),
                cursor,
                code == KeyCode::Right,
            ))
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
        KeyCode::Delete if local < text.len() => Action::Replace(cursor..next(), String::new()),
        KeyCode::Char(c) if !c.is_control() => Action::Replace(range, c.to_string()),
        KeyCode::Enter => Action::Replace(range, newline.into()),
        KeyCode::Tab => Action::Replace(range, "\t".into()),
        _ => Action::Ignore,
    }
}
