mod find;
mod layout;
mod markdown;
mod render;
mod save_as;
mod selection;
mod tabs;
#[cfg(test)]
mod tests;

use std::cell::OnceCell;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::IsTerminal;
use std::io::Read;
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

const USAGE: &str = concat!(env!("CARGO_PKG_NAME"), " [--kitty|--plain] [FILE|- ...]");

#[derive(Debug, PartialEq)]
enum Input {
    File(PathBuf),
    Stdin,
}

#[derive(Debug, PartialEq)]
enum CliAction {
    Help,
    Open {
        kitty: Option<bool>,
        inputs: Vec<Input>,
    },
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<CliAction> {
    let mut kitty = None;
    let mut inputs = Vec::new();
    let mut literal = false;
    for arg in args {
        if literal {
            inputs.push(Input::File(PathBuf::from(arg)));
            continue;
        }
        match arg.to_str() {
            Some("--") => literal = true,
            Some("-") => inputs.push(Input::Stdin),
            Some("--kitty") => kitty = Some(true),
            Some("--plain") => kitty = Some(false),
            Some("-h" | "--help") => return Ok(CliAction::Help),
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(io::Error::other(format!("Usage: {USAGE}")));
            }
            _ => inputs.push(Input::File(PathBuf::from(arg))),
        }
    }
    Ok(CliAction::Open { kitty, inputs })
}

fn read_stdin() -> io::Result<String> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

fn run_editor(
    tabs: Vec<Tab>,
    kitty: Option<bool>,
) -> io::Result<()> {
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(err) => {
            let _ = ratatui::try_restore();
            return Err(err);
        }
    };
    let result = edit(&mut terminal, tabs, kitty.unwrap_or_else(supports_sizing));
    ratatui::restore();
    result
}

fn main() -> io::Result<()> {
    let CliAction::Open { kitty, inputs } = parse_args(env::args_os().skip(1))? else {
        println!(
            "{USAGE}\nOpen each file in a tab, or read piped stdin. Use - to read stdin \
             explicitly.\nDefault file: untitled.md\nCtrl-N and Ctrl-P switch tabs. Ctrl-W closes \
             a tab.\nCtrl-F finds text. Ctrl-Z undoes. Ctrl-Y redoes. Ctrl-S saves. Ctrl-Q quits."
        );
        return Ok(());
    };
    let tabs = initial_tabs(inputs, io::stdin().is_terminal(), read_stdin)?;
    run_editor(tabs, kitty)
}

fn initial_tabs(
    mut inputs: Vec<Input>,
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> io::Result<String>,
) -> io::Result<Vec<Tab>> {
    if inputs.is_empty() {
        if stdin_is_terminal {
            inputs.push(Input::File(PathBuf::from("untitled.md")));
        } else {
            inputs.push(Input::Stdin);
        }
    }
    let mut seen_paths = HashSet::new();
    let mut seen_stdin = false;
    let mut read_stdin = Some(read_stdin);
    let mut tabs = Vec::new();
    for input in inputs {
        match input {
            Input::Stdin => {
                if seen_stdin {
                    continue;
                }
                seen_stdin = true;
                let text = read_stdin.take().expect("stdin is read at most once")()
                    .map_err(|e| io::Error::new(e.kind(), format!("stdin: {e}")))?;
                tabs.push(Tab::from_stdin(Document::from_stdin(text)));
            }
            Input::File(path) => {
                // Keep the first spelling for display and relative links.
                let key = startup_path_key(&path);
                if !seen_paths.insert(key) {
                    continue;
                }
                let document = match fs::read_to_string(&path) {
                    Ok(text) => Document::new(text),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Document::untitled(),
                    Err(e) => {
                        return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
                    }
                };
                tabs.push(Tab::new(path, document));
            }
        }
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
    clean: Rope,
    undo: VecDeque<Change>,
    redo: Vec<Change>,
    last_typed: Option<Instant>,
    source: OnceCell<String>,
    markdown: OnceCell<markdown::Preview>,
}

impl Document {
    fn untitled() -> Self {
        Self::from_stdin(String::new())
    }

    fn from_stdin(source: String) -> Self {
        Self {
            saved: None,
            ..Self::new(source)
        }
    }

    fn new(source: String) -> Self {
        let text = Rope::from(source.as_str());
        Self {
            saved: Some(text.clone()),
            clean: text.clone(),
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
            self.clean = self.text.clone();
        }
        Ok(outcome)
    }

    fn dirty(&self) -> bool {
        self.text != self.clean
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
        self.snap_boundary(end, true)
    }

    fn snap_boundary(
        &self,
        offset: usize,
        forward: bool,
    ) -> usize {
        // An edit can join neighboring graphemes, for example around a ZWJ.
        let line = self.text.line_of_byte(offset);
        let start = self.text.byte_of_line(line);
        let stop = self.text.byte_of_line((line + 1).min(self.text.line_len()));
        let source = self.text.byte_slice(start..stop).to_string();
        let mut cursor = GraphemeCursor::new(offset - start, source.len(), true);
        if cursor.is_boundary(&source, 0).expect("complete source") {
            offset
        } else if forward {
            start
                + cursor
                    .next_boundary(&source, 0)
                    .expect("complete source")
                    .unwrap_or(source.len())
        } else {
            start
                + cursor
                    .prev_boundary(&source, 0)
                    .expect("complete source")
                    .unwrap_or(0)
        }
    }

    fn snap_range(
        &self,
        range: Range<usize>,
    ) -> Range<usize> {
        self.snap_boundary(range.start, false)..self.snap_boundary(range.end, true)
    }
}

fn active_highlights<'a>(
    find: &'a find::Find,
    tab: &'a Tab,
) -> find::Highlights<'a> {
    let mut highlights = find.highlights();
    if highlights.active.is_none()
        && let Some(matched) = tab.last_match.as_ref()
        && (tab.selection.drag_reveal.is_some() || matched.selection == tab.selection.range())
    {
        highlights.active = Some(&matched.exact);
    }
    highlights
}

#[allow(clippy::too_many_arguments)]
fn apply_find(
    outcome: find::FindOutcome,
    tabs: &mut [Tab],
    active: &mut usize,
    first_visible: &mut Option<usize>,
    find: &mut find::Find,
    follow: &mut bool,
    scrolled: &mut bool,
) {
    match outcome {
        find::FindOutcome::Stay => *follow = false,
        find::FindOutcome::Closed => *follow = !*scrolled,
        find::FindOutcome::Jump(range) => {
            let tab = &mut tabs[*active];
            let snapped = tab.document.snap_range(range.clone());
            tab.selection = Selection {
                anchor: snapped.start,
                cursor: snapped.end,
                drag_reveal: None,
            };
            tab.last_match = Some(find::MatchReveal {
                exact: range,
                selection: snapped,
            });
            tab.preferred_caret = None;
            *follow = true;
            *scrolled = false;
        }
        find::FindOutcome::RestoreOrigin { selection, reveal } => {
            let tab = &mut tabs[*active];
            tab.selection = Selection {
                anchor: tab.document.snap_boundary(selection.anchor, false),
                cursor: tab.document.snap_boundary(selection.cursor, true),
                drag_reveal: None,
            };
            let restored = tab.selection.range();
            tab.last_match = reveal.map(|exact| find::MatchReveal {
                exact,
                selection: restored,
            });
            tab.preferred_caret = None;
            *follow = true;
            *scrolled = false;
        }
        find::FindOutcome::NextTab | find::FindOutcome::PrevTab => {
            let count = tabs.len();
            *first_visible = None;
            *active = if outcome == find::FindOutcome::NextTab {
                (*active + 1) % count
            } else {
                (*active + count - 1) % count
            };
            let tab = &tabs[*active];
            let switched = find.switch_tab(
                &tab.document.text,
                tab.selection,
                tab.active_match().cloned(),
            );
            apply_find(
                switched,
                tabs,
                active,
                first_visible,
                find,
                follow,
                scrolled,
            );
        }
    }
}

struct Conflict {
    path: PathBuf,
    disk: String,
}

struct Editor {
    tabs: Vec<Tab>,
    active: usize,
    first_visible: Option<usize>,
    clicks: Clicks,
    follow: bool,
    scrolled: bool,
    confirm: Option<char>,
    conflict: Option<Conflict>,
    message: String,
    find: find::Find,
    save_as: save_as::SavePrompt,
    syntax: markdown::SyntaxCache,
    kitty: bool,
}

impl Editor {
    fn new(
        tabs: Vec<Tab>,
        kitty: bool,
    ) -> Self {
        Self {
            tabs,
            active: 0,
            first_visible: None,
            clicks: Clicks::default(),
            follow: true,
            scrolled: false,
            confirm: None,
            conflict: None,
            message: String::new(),
            find: find::Find::default(),
            save_as: save_as::SavePrompt::default(),
            syntax: markdown::SyntaxCache::default(),
            kitty,
        }
    }

    fn status(&self) -> String {
        if let Some(key) = self.confirm {
            if key == 'w' {
                " Unsaved edits. Press Ctrl-W again to discard this tab or Ctrl-S to save.".into()
            } else {
                " Unsaved edits. Press Ctrl-Q again to discard edits in ALL tabs.".into()
            }
        } else if self.message.is_empty() {
            let count = self.tabs.len();
            let indicator = if count > 1 {
                format!("[{}/{count}] ^N Next ^P Prev ^W Close | ", self.active + 1)
            } else {
                String::new()
            };
            let tab = &self.tabs[self.active];
            format!(
                " {indicator}{}{}  |  ^F Find  ^S Save  ^Q Quit  ^Z Undo  ^Y Redo  ^A Select all",
                tab.display_path(),
                if tab.document.dirty() { " *" } else { "" }
            )
        } else {
            self.message.clone()
        }
    }

    fn save_active_to(
        &mut self,
        path: PathBuf,
        confirmed: Option<&str>,
    ) {
        let active = self.active;
        let is_unnamed = self.tabs[active].path.is_none();
        if is_unnamed {
            let target_key = startup_path_key(&path);
            let duplicate = self.tabs.iter().enumerate().any(|(i, tab)| {
                i != active
                    && tab
                        .path
                        .as_deref()
                        .is_some_and(|existing| startup_path_key(existing) == target_key)
            });
            if duplicate {
                self.message = format!(" Already open in another tab: {}", path.display());
                return;
            }
        }
        match self.tabs[active].document.save(&path, confirmed) {
            Ok(SaveOutcome::Saved) => {
                if is_unnamed {
                    self.tabs[active].path = Some(path.clone());
                    self.save_as.reset();
                }
                self.message = format!(" Saved {}", path.display());
            }
            Ok(SaveOutcome::Conflict(disk)) => {
                self.message = if confirmed.is_some() {
                    " File changed again on disk. Ctrl-O to overwrite, Esc to cancel.".into()
                } else if is_unnamed {
                    " File already exists on disk. Ctrl-O to overwrite, Esc to cancel.".into()
                } else {
                    " File changed on disk. Ctrl-O to overwrite, Esc to cancel.".into()
                };
                self.conflict = Some(Conflict { path, disk });
            }
            Err(e) => self.message = format!(" Save failed: {e}"),
        }
    }

    fn dispatch(
        &mut self,
        input: Event,
        bar: &render::TabBar,
        view: layout::View,
        page: layout::Page<'_>,
        top: usize,
        now: Instant,
    ) -> bool {
        let count = self.tabs.len();
        let height = view.height;
        let active = self.active;
        let dirty = self.tabs[active].document.dirty();
        if let Event::Mouse(m) = input
            && m.row < bar.height()
        {
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(first) = bar.scroll_target(m.column)
            {
                self.first_visible = Some(first);
                self.clicks = Clicks::default();
                return false;
            }
            if m.kind == MouseEventKind::Up(MouseButton::Left)
                && self.tabs[active].selection.drag_reveal.is_none()
            {
                return false;
            }
        }
        if matches!(input, Event::Resize(..)) {
            self.first_visible = None;
        }
        // Scrolling leaves the editing cursor in place, possibly far outside
        // the displayed window. Keyboard movement needs its neighboring rows.
        let caret_window;
        let caret_page;
        let page = if !self.follow
            && !self.find.is_open()
            && !self.save_as.is_open()
            && matches!(input, Event::Key(_))
        {
            let tab = &self.tabs[active];
            let index = tab.document.preview(&mut self.syntax);
            caret_window = view.window(&tab.document.text, index, tab.selection.cursor);
            let mut next = view.page(
                &caret_window,
                index,
                tab.selection,
                active_highlights(&self.find, tab),
            );
            next.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            caret_page = next;
            &caret_page
        } else {
            &page
        };
        let typed_at = match input {
            Event::Key(k)
                if !self.find.is_open()
                    && !self.save_as.is_open()
                    && matches!(k.code, KeyCode::Char(_))
                    && !k.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                Some(now)
            }
            _ => {
                self.tabs[active].document.last_typed = None;
                None
            }
        };
        if !matches!(input, Event::Mouse(m) if is_selection_event(m.kind)) {
            self.clicks = Clicks::default();
            if !matches!(input, Event::Mouse(_)) {
                self.tabs[active].selection.drag_reveal = None;
            }
        }
        if matches!(
            input,
            Event::Resize(..) | Event::FocusLost | Event::FocusGained
        ) {
            self.follow = true;
            self.scrolled = false;
            return false;
        }
        let quitting = self.confirm.take();
        let pending = self.conflict.take();
        self.message.clear();
        if self.save_as.is_open() {
            match input {
                Event::Key(k) => {
                    if let save_as::SavePromptKey::Handled(outcome) = self.save_as.handle_key(k) {
                        match outcome {
                            save_as::SavePromptOutcome::Stay => self.follow = false,
                            save_as::SavePromptOutcome::Closed => {}
                            save_as::SavePromptOutcome::Submit(path) => {
                                self.save_active_to(path, None);
                            }
                        }
                        return false;
                    }
                }
                Event::Paste(value) => {
                    self.save_as.paste(&value);
                    self.follow = false;
                    return false;
                }
                Event::Mouse(m)
                    if m.row < bar.height()
                        && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    if bar.hit(m.column).is_some() {
                        self.save_as.close();
                    } else {
                        self.follow = false;
                        return false;
                    }
                }
                Event::Mouse(m)
                    if is_selection_event(m.kind)
                        && (m.row >= bar.height() + height
                            || (m.row >= bar.height()
                                && matches!(
                                    m.kind,
                                    MouseEventKind::Drag(MouseButton::Left)
                                        | MouseEventKind::Up(MouseButton::Left)
                                ))) =>
                {
                    self.follow = false;
                    return false;
                }
                Event::Mouse(m)
                    if m.row >= bar.height()
                        && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    self.save_as.close();
                }
                _ => {}
            }
        }
        if self.find.is_open() {
            match input {
                Event::Key(k) => {
                    if let find::FindKey::Handled(outcome) =
                        self.find.handle_key(k, &self.tabs[active].document.text)
                    {
                        apply_find(
                            outcome,
                            &mut self.tabs,
                            &mut self.active,
                            &mut self.first_visible,
                            &mut self.find,
                            &mut self.follow,
                            &mut self.scrolled,
                        );
                        return false;
                    }
                }
                Event::Paste(value) => {
                    let outcome = self.find.paste(&value, &self.tabs[active].document.text);
                    apply_find(
                        outcome,
                        &mut self.tabs,
                        &mut self.active,
                        &mut self.first_visible,
                        &mut self.find,
                        &mut self.follow,
                        &mut self.scrolled,
                    );
                    return false;
                }
                Event::Mouse(m)
                    if is_selection_event(m.kind)
                        && (m.row >= bar.height() + height
                            || (m.row >= bar.height()
                                && matches!(
                                    m.kind,
                                    MouseEventKind::Drag(MouseButton::Left)
                                        | MouseEventKind::Up(MouseButton::Left)
                                ))) =>
                {
                    self.follow = false;
                    return false;
                }
                Event::Mouse(m)
                    if m.row >= bar.height()
                        && m.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    self.find.close();
                }
                _ => {}
            }
        }
        let was_scrolled = self.scrolled;
        self.follow = true;
        self.scrolled = false;
        match input {
            Event::Mouse(m) => match m.kind {
                kind if is_selection_event(kind) => {
                    if m.row < bar.height() && m.kind == MouseEventKind::Down(MouseButton::Left) {
                        self.clicks = Clicks::default();
                        self.tabs[active].selection.drag_reveal = None;
                        if let Some(index) = bar.hit(m.column) {
                            self.first_visible = Some(bar.first);
                            self.active = index;
                            if self.find.is_open() {
                                let tab = &self.tabs[self.active];
                                let outcome = self.find.switch_tab(
                                    &tab.document.text,
                                    tab.selection,
                                    tab.active_match().cloned(),
                                );
                                apply_find(
                                    outcome,
                                    &mut self.tabs,
                                    &mut self.active,
                                    &mut self.first_visible,
                                    &mut self.find,
                                    &mut self.follow,
                                    &mut self.scrolled,
                                );
                            }
                        }
                        return false;
                    }
                    let hit = m
                        .row
                        .checked_sub(bar.height())
                        .and_then(|row| page.hit(m.column, row, top, height));
                    let tab = &mut self.tabs[active];
                    if let Some(index) =
                        tab.selection
                            .mouse(m, hit, tab.document.source(), &mut self.clicks, now)
                    {
                        // Keep any forced find reveal stationary until release,
                        // matching Selection::drag_reveal.
                        if tab.selection.drag_reveal.is_none() {
                            tab.last_match = None;
                        }
                        tab.preferred_caret =
                            Some(page.caret_hint(index, m.column, tab.selection.cursor));
                        if let Some(hit) = hit
                            && let Some(modifiers) = self.clicks.released(m, hit.1)
                            && (modifiers.is_empty() || modifiers == KeyModifiers::CONTROL)
                            && let Some(target) = page.link(m.column, hit).cloned()
                        {
                            self.clicks.followed();
                            self.first_visible = None;
                            if let Err(e) = tabs::follow(
                                &mut self.tabs,
                                &mut self.active,
                                target,
                                modifiers == KeyModifiers::CONTROL,
                            ) {
                                self.message = format!(" Cannot follow link: {e}");
                            }
                        }
                    } else {
                        self.follow = false;
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.follow = false;
                    self.scrolled = true;
                    self.tabs[active].top = page.anchor(if m.kind == MouseEventKind::ScrollUp {
                        top.saturating_sub(3)
                    } else {
                        (top + 3).min(page.first_visible_above(page.rows.len() - 1, height))
                    });
                }
                _ => {}
            },
            Event::Paste(value) => {
                let tab = &mut self.tabs[active];
                let normalized = value
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .replace('\n', tab.newline);
                tab.selection = Selection::at(tab.document.replace(
                    tab.selection,
                    tab.selection.range(),
                    &normalized,
                    None,
                ));
                tab.last_match = None;
                tab.preferred_caret = None;
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::Home | KeyCode::End) =>
            {
                let tab = &mut self.tabs[active];
                let offset = if k.code == KeyCode::Home {
                    0
                } else {
                    tab.document.text.byte_len()
                };
                tab.selection
                    .move_to(offset, k.modifiers.contains(KeyModifiers::SHIFT));
                tab.last_match = None;
                tab.preferred_caret = None;
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::F(3) =>
            {
                let forward = !k.modifiers.contains(KeyModifiers::SHIFT);
                let tab = &mut self.tabs[active];
                if let Some((range, index, total)) = self.find.step_closed(
                    &tab.document.text,
                    tab.selection,
                    tab.active_match(),
                    forward,
                ) {
                    let snapped = tab.document.snap_range(range.clone());
                    tab.selection = Selection {
                        anchor: snapped.start,
                        cursor: snapped.end,
                        drag_reveal: None,
                    };
                    tab.last_match = Some(find::MatchReveal {
                        exact: range,
                        selection: snapped,
                    });
                    tab.preferred_caret = None;
                    self.message = format!(" Match {index}/{total}");
                } else if self.find.has_query() {
                    self.message = " No matches".into();
                }
            }
            Event::Key(k)
                if !k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) =>
            {
                let tab = &mut self.tabs[active];
                let (row, x) = page.page_jump(k.code == KeyCode::PageDown, height);
                let offset = page.rows[row].hit(x);
                tab.selection
                    .move_to(offset, k.modifiers.contains(KeyModifiers::SHIFT));
                tab.last_match = None;
                tab.preferred_caret = Some(page.caret_hint(row, x, tab.selection.cursor));
            }
            Event::Key(k)
                if k.modifiers.contains(KeyModifiers::CONTROL)
                    && !matches!(k.code, KeyCode::Left | KeyCode::Right) =>
            {
                match k.code {
                    KeyCode::Char('q' | 'c') => {
                        if quitting == Some('q') || !self.tabs.iter().any(|t| t.document.dirty()) {
                            return true;
                        }
                        self.confirm = Some('q');
                    }
                    KeyCode::Char('n') | KeyCode::Tab => {
                        self.first_visible = None;
                        self.active = (active + 1) % count;
                    }
                    KeyCode::Char('p') | KeyCode::BackTab => {
                        self.first_visible = None;
                        self.active = (active + count - 1) % count;
                    }
                    KeyCode::Char('w') => {
                        if dirty && quitting != Some('w') {
                            self.confirm = Some('w');
                        } else if count == 1 {
                            return true;
                        } else {
                            self.tabs.remove(active);
                            self.first_visible = None;
                            self.active = active.min(self.tabs.len() - 1);
                        }
                    }
                    KeyCode::Char('f' | 'F') => {
                        self.scrolled = was_scrolled;
                        let tab = &self.tabs[active];
                        let outcome = self.find.open(
                            &tab.document.text,
                            tab.selection,
                            tab.active_match().cloned(),
                        );
                        apply_find(
                            outcome,
                            &mut self.tabs,
                            &mut self.active,
                            &mut self.first_visible,
                            &mut self.find,
                            &mut self.follow,
                            &mut self.scrolled,
                        );
                    }
                    KeyCode::Char('a' | 'A') => {
                        let tab = &mut self.tabs[active];
                        tab.selection = Selection {
                            cursor: tab.document.text.byte_len(),
                            ..Selection::default()
                        };
                        tab.last_match = None;
                        tab.preferred_caret = None;
                    }
                    KeyCode::Char(c @ ('z' | 'Z' | 'y' | 'Y')) => {
                        let tab = &mut self.tabs[active];
                        let direction = if c == 'z' && !k.modifiers.contains(KeyModifiers::SHIFT) {
                            History::Undo
                        } else {
                            History::Redo
                        };
                        if let Some(restored) = tab.document.restore(direction) {
                            tab.selection = restored;
                            tab.last_match = None;
                            tab.preferred_caret = None;
                        }
                    }
                    KeyCode::Char('o') if pending.is_none() => {}
                    KeyCode::Char('o') => {
                        let conflict = pending.expect("checked above");
                        self.save_active_to(conflict.path, Some(&conflict.disk));
                    }
                    KeyCode::Char('s') => {
                        if let Some(path) = self.tabs[active].path.clone() {
                            self.save_active_to(path, None);
                        } else {
                            self.save_as.open();
                            self.follow = false;
                        }
                    }
                    _ => {}
                }
            }
            Event::Key(k) => {
                let tab = &mut self.tabs[active];
                match key_action(
                    k.code,
                    page,
                    || tab.document.source(),
                    tab.selection,
                    tab.newline,
                    k.modifiers,
                ) {
                    Action::Ignore => {}
                    Action::Move(offset) => {
                        let (row, x) = page.caret;
                        tab.preferred_caret = match k.code {
                            KeyCode::Home => Some((row, 0)),
                            KeyCode::End => Some((row, u16::MAX)),
                            KeyCode::Up => row.checked_sub(1).map(|i| (i, x)),
                            KeyCode::Down => (row + 1 < page.rows.len()).then_some((row + 1, x)),
                            _ => None,
                        }
                        .map(|(i, col)| page.caret_hint(i, col, offset));
                        tab.selection.move_to(
                            offset,
                            k.modifiers.contains(KeyModifiers::SHIFT) && k.code != KeyCode::Esc,
                        );
                        tab.last_match = None;
                    }
                    Action::Replace(range, value) => {
                        tab.preferred_caret = None;
                        tab.last_match = None;
                        tab.selection = Selection::at(tab.document.replace(
                            tab.selection,
                            range,
                            &value,
                            typed_at,
                        ));
                    }
                }
            }
            _ => {}
        }
        false
    }

    #[cfg(test)]
    fn send(
        &mut self,
        input: Event,
        width: u16,
        height: u16,
        now: Instant,
    ) -> bool {
        let bar = render::TabBar::new(&self.tabs, self.active, self.first_visible, width, height);
        let body_height = height.saturating_sub(1 + bar.height());
        let view = layout::View {
            width,
            height: body_height,
            kitty: self.kitty,
        };
        let window;
        let mut page;
        let top;
        {
            let tab = &mut self.tabs[self.active];
            let index = tab.document.preview(&mut self.syntax);
            let focus = if self.follow {
                tab.selection.cursor
            } else {
                tab.top.offset
            };
            window = view.window(&tab.document.text, index, focus);
            page = view.page(
                &window,
                index,
                tab.selection,
                active_highlights(&self.find, tab),
            );
            page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            let mut resolved = page.resolve(tab.top);
            if self.follow {
                resolved = if self.find.is_open() {
                    page.follow_match(resolved, body_height)
                } else {
                    page.follow(resolved, body_height)
                };
            }
            tab.top = page.anchor(resolved);
            top = resolved;
        }
        self.dispatch(input, &bar, view, page, top, now)
    }
}

fn edit(
    terminal: &mut DefaultTerminal,
    tabs: Vec<Tab>,
    kitty: bool,
) -> io::Result<()> {
    let _capture = Capture;
    execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let mut editor = Editor::new(tabs, kitty);
    loop {
        let size = terminal.size()?;
        let bar = render::TabBar::new(
            &editor.tabs,
            editor.active,
            editor.first_visible,
            size.width,
            size.height,
        );
        let height = size.height.saturating_sub(1 + bar.height());
        let view = layout::View {
            width: size.width,
            height,
            kitty: editor.kitty,
        };
        let window;
        let mut page;
        let top;
        {
            let tab = &mut editor.tabs[editor.active];
            let index = tab.document.preview(&mut editor.syntax);
            let focus = if editor.follow {
                tab.selection.cursor
            } else {
                tab.top.offset
            };
            window = view.window(&tab.document.text, index, focus);
            page = view.page(
                &window,
                index,
                tab.selection,
                active_highlights(&editor.find, tab),
            );
            page.prefer_hint(tab.preferred_caret, tab.selection.cursor);
            let mut resolved = page.resolve(tab.top);
            if editor.follow {
                resolved = if editor.find.is_open() {
                    page.follow_match(resolved, height)
                } else {
                    page.follow(resolved, height)
                };
            }
            tab.top = page.anchor(resolved);
            top = resolved;
        }
        if editor.save_as.is_open() {
            let save_bar = render::SaveBar::new(&editor.save_as.view(), size.width);
            render::draw(
                terminal,
                &page,
                top,
                height,
                render::Footer::Save(&save_bar),
                &bar,
            )?;
        } else if editor.find.is_open() {
            let find_bar = render::FindBar::new(&editor.find.view(), size.width);
            render::draw(
                terminal,
                &page,
                top,
                height,
                render::Footer::Find(&find_bar),
                &bar,
            )?;
        } else {
            let status = editor.status();
            render::draw(
                terminal,
                &page,
                top,
                height,
                render::Footer::Status(&status),
                &bar,
            )?;
        }
        let input = read_input()?;
        if editor.dispatch(input, &bar, view, page, top, Instant::now()) {
            return Ok(());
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
        KeyCode::Home => Action::Move(row.home()),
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
