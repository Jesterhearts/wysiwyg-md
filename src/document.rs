use std::cell::OnceCell;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use crop::Rope;
use md_syntax::DocumentTree;
use md_syntax::TextEdit;
use unicode_segmentation::GraphemeCursor;

use crate::editing::EditDelta;
use crate::markdown;
use crate::selection::Selection;

pub const HISTORY_LIMIT: usize = 1000;
pub const TYPING_PAUSE: Duration = Duration::from_millis(750);

#[derive(Debug, PartialEq)]
pub enum SaveOutcome {
    Saved,
    Conflict(String),
}

enum SavePolicy<'a> {
    Standard {
        saved: Option<&'a Rope>,
        confirmed: Option<&'a str>,
    },
    MatchingDisk {
        expected_disk: &'a str,
    },
}

pub fn save(
    path: &Path,
    text: &Rope,
    saved: Option<&Rope>,
    confirmed: Option<&str>,
) -> io::Result<SaveOutcome> {
    save_with_policy(path, text, SavePolicy::Standard { saved, confirmed })
}

/// Writes `text` to `path` via a synced temp file and atomic rename only if
/// `path` still exists and its on-disk contents match `expected_disk`
/// byte-for-byte.
///
/// Unlike [`save`], this never accepts a tab's earlier `saved` baseline and
/// never recreates a file deleted while reviewing a merge. As with [`save`],
/// POSIX `rename(2)` has no atomic content compare-and-swap, so the check runs
/// immediately after `sync_all()` to minimize the window before rename.
pub fn save_matching_disk(
    path: &Path,
    text: &Rope,
    expected_disk: &str,
) -> io::Result<SaveOutcome> {
    save_with_policy(path, text, SavePolicy::MatchingDisk { expected_disk })
}

fn save_with_policy(
    path: &Path,
    text: &Rope,
    policy: SavePolicy<'_>,
) -> io::Result<SaveOutcome> {
    let require_existing = matches!(policy, SavePolicy::MatchingDisk { .. });
    let exists = path.try_exists()?;
    if require_existing && !exists {
        return Ok(SaveOutcome::Conflict(String::new()));
    }
    let target = if exists {
        match path.canonicalize() {
            Ok(target) => target,
            Err(err) if require_existing && err.kind() == io::ErrorKind::NotFound => {
                return Ok(SaveOutcome::Conflict(String::new()));
            }
            Err(err) => return Err(err),
        }
    } else {
        path.to_owned()
    };
    let directory = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg_attr(not(unix), allow(unused_mut))]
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
        let permissions = match fs::metadata(&target) {
            Ok(meta) => meta.permissions(),
            Err(err) if require_existing && err.kind() == io::ErrorKind::NotFound => {
                return Ok(SaveOutcome::Conflict(String::new()));
            }
            Err(err) => return Err(err),
        };
        file.as_file().set_permissions(permissions)?;
    }
    file.as_file().sync_all()?;
    if !exists {
        file.persist_noclobber(target)?;
        return Ok(SaveOutcome::Saved);
    }

    // Check after syncing to minimize the time between comparison and rename.
    let disk = match fs::read_to_string(&target) {
        Ok(disk) => disk,
        Err(err) if require_existing && err.kind() == io::ErrorKind::NotFound => {
            return Ok(SaveOutcome::Conflict(String::new()));
        }
        Err(err) => return Err(err),
    };
    let conflict = match policy {
        SavePolicy::Standard { saved, confirmed } => {
            !saved.is_some_and(|previous| previous == disk.as_str())
                && confirmed != Some(disk.as_str())
                && text != disk.as_str()
        }
        SavePolicy::MatchingDisk { expected_disk } => disk.as_str() != expected_disk,
    };
    if conflict {
        return Ok(SaveOutcome::Conflict(disk));
    }
    file.persist(target)?;
    Ok(SaveOutcome::Saved)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditBurstKind {
    Insert,
    Backspace,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EditBurst {
    kind: EditBurstKind,
    at: Instant,
}

fn classify_edit_burst(
    selection: Selection,
    range: &Range<usize>,
    insert: &str,
) -> Option<EditBurstKind> {
    if !insert.is_empty() {
        return Some(EditBurstKind::Insert);
    }
    if range.is_empty() || !selection.range().is_empty() {
        return None;
    }
    if range.end == selection.cursor {
        Some(EditBurstKind::Backspace)
    } else if range.start == selection.cursor {
        Some(EditBurstKind::Delete)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn try_coalesce_change(
    change: &mut Change,
    kind: EditBurstKind,
    selection: Selection,
    range: &Range<usize>,
    insert_len: usize,
    after: &Rope,
    after_tree: Option<DocumentTree>,
    after_selection: Selection,
) -> bool {
    if change.deltas.len() != 1 || change.after_selection != selection {
        return false;
    }
    let delta = &mut change.deltas[0];
    match kind {
        EditBurstKind::Insert => {
            if !range.is_empty()
                || !selection.range().is_empty()
                || range.start != delta.start + delta.inserted_len
            {
                return false;
            }
            delta.inserted_len += insert_len;
        }
        EditBurstKind::Backspace => {
            if insert_len != 0
                || range.is_empty()
                || !selection.range().is_empty()
                || delta.inserted_len != 0
                || range.end != delta.start
            {
                return false;
            }
            delta.start = range.start;
            delta.removed_len += range.len();
        }
        EditBurstKind::Delete => {
            if insert_len != 0
                || range.is_empty()
                || !selection.range().is_empty()
                || delta.inserted_len != 0
                || range.start != delta.start
            {
                return false;
            }
            delta.removed_len += range.len();
        }
    }
    change.after = after.clone();
    change.after_tree = after_tree;
    change.after_selection = after_selection;
    true
}

struct Change {
    before: Rope,
    before_tree: Option<DocumentTree>,
    selection: Selection,
    after: Rope,
    after_tree: Option<DocumentTree>,
    after_selection: Selection,
    deltas: Vec<EditDelta>,
    newline_transition: Option<(&'static str, &'static str)>,
}

/// Result returned by [`Document::restore_with_deltas`].
pub struct RestoredHistory {
    pub selection: Selection,
    pub deltas: Vec<EditDelta>,
    pub newline: Option<&'static str>,
}

pub enum History {
    Undo,
    Redo,
}

enum CleanBaseline {
    /// Buffer is clean when `Document::text` equals this snapshot.
    Snapshot(Rope),
    /// On-disk state diverged or disappeared (for example, the file changed
    /// again or was deleted during merge review), so the buffer stays dirty
    /// until saved while retaining `diff_base` for the sidebar diff gutter.
    Detached { diff_base: Rope },
}

pub struct Document {
    pub text: Rope,
    pub(crate) saved: Option<Rope>,
    clean: CleanBaseline,
    revision: u64,
    undo: VecDeque<Change>,
    redo: Vec<Change>,
    edit_burst: Option<EditBurst>,
    pub(crate) source: OnceCell<String>,
    tree: OnceCell<DocumentTree>,
}

impl Document {
    pub fn untitled() -> Self {
        Self::from_stdin(String::new())
    }

    pub fn from_stdin(source: String) -> Self {
        Self {
            saved: None,
            ..Self::new(source)
        }
    }

    pub fn new(source: String) -> Self {
        let text = Rope::from(source.as_str());
        Self {
            saved: Some(text.clone()),
            clean: CleanBaseline::Snapshot(text.clone()),
            revision: 0,
            text,
            undo: VecDeque::new(),
            redo: Vec::new(),
            edit_burst: None,
            source: OnceCell::from(source),
            tree: OnceCell::new(),
        }
    }

    /// Monotonic counter bumped whenever buffer contents or clean baseline
    /// state change.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the document's last clean/saved text snapshot.
    pub fn clean_text(&self) -> &Rope {
        match &self.clean {
            CleanBaseline::Snapshot(clean) | CleanBaseline::Detached { diff_base: clean } => clean,
        }
    }

    pub fn source(&self) -> &str {
        self.source.get_or_init(|| self.text.to_string())
    }

    pub fn tree(&self) -> &DocumentTree {
        self.tree.get_or_init(|| {
            DocumentTree::new(
                markdown::OwnedRopeSource(self.text.clone()),
                markdown::md_syntax_options(),
            )
        })
    }

    pub fn details_blocks_if_present(&self) -> Vec<markdown::DetailsBlock> {
        if let Some(tree) = self.tree.get() {
            return markdown::details_blocks(tree);
        }
        let mut prefix = [0u8; 3];
        let mut filled = 0usize;
        for chunk in self.text.chunks() {
            for &b in chunk.as_bytes() {
                if filled < 3 {
                    prefix[filled] = b;
                    filled += 1;
                } else {
                    break;
                }
            }
            if filled == 3 {
                break;
            }
        }
        let has_frontmatter = filled == 3 && (prefix == *b"---" || prefix == *b"+++");
        if has_frontmatter || self.text.chunks().any(|c| c.contains('<')) {
            return markdown::details_blocks(self.tree());
        }
        Vec::new()
    }

    pub fn save(
        &mut self,
        path: &Path,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.save_with_baseline(path, true, confirmed)
    }

    pub fn save_as(
        &mut self,
        path: &Path,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.save_with_baseline(path, false, confirmed)
    }

    /// Writes `candidate` to `path` using this document's saved baseline for
    /// conflict detection, without updating the buffer or clean/saved state.
    /// Call [`Document::mark_saved`] after committing `candidate` to the
    /// buffer when this returns [`SaveOutcome::Saved`].
    pub fn save_candidate(
        &mut self,
        path: &Path,
        candidate: &Rope,
        use_saved: bool,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.edit_burst = None;
        let baseline = use_saved.then_some(self.saved.as_ref()).flatten();
        save(path, candidate, baseline, confirmed)
    }

    /// Writes `candidate` to `path` only if `path` still exists and matches
    /// `expected_disk`, without modifying the buffer or clean/saved state.
    pub fn save_matching_disk(
        &mut self,
        path: &Path,
        candidate: &Rope,
        expected_disk: &str,
    ) -> io::Result<SaveOutcome> {
        self.edit_burst = None;
        save_matching_disk(path, candidate, expected_disk)
    }

    /// Marks the current buffer text as saved and clean.
    pub fn mark_saved(&mut self) {
        self.edit_burst = None;
        self.saved = Some(self.text.clone());
        self.clean = CleanBaseline::Snapshot(self.text.clone());
        self.revision = self.revision.wrapping_add(1);
    }

    /// Replaces the buffer contents with a restored cached draft while keeping
    /// the on-disk baseline intact so the document stays dirty relative to disk
    /// and can be undone back to the on-disk text and `before_selection` while
    /// the restored draft starts at byte 0.
    ///
    /// Preserves `before_newline` when `cached_text` contains no line breaks,
    /// and records any newline transition on the undo entry so undoing or
    /// redoing recovery restores the matching line-ending convention in O(1)
    /// without scanning the document.
    pub fn restore_cached(
        &mut self,
        cached_text: &str,
        before_selection: Selection,
        before_newline: &'static str,
    ) -> &'static str {
        let after_newline = if cached_text.contains("\r\n") {
            "\r\n"
        } else if cached_text.contains('\n') {
            "\n"
        } else {
            before_newline
        };
        if self.text == cached_text {
            return after_newline;
        }
        let len = self.text.byte_len();
        let _ = self.replace_with_selection(
            before_selection,
            0..len,
            cached_text,
            Some(Selection::at(0)),
            None,
        );
        if before_newline != after_newline
            && let Some(change) = self.undo.back_mut()
        {
            change.newline_transition = Some((before_newline, after_newline));
        }
        after_newline
    }

    /// Records `disk` as the verified on-disk baseline without changing the
    /// buffer text or undo history.
    ///
    /// Used when a same-file merge resolution is applied to the buffer while
    /// disk still matches the reviewed snapshot so [`Self::dirty`] compares
    /// against disk rather than an earlier pre-conflict snapshot.
    pub fn set_disk_baseline(
        &mut self,
        disk: Rope,
    ) {
        self.edit_burst = None;
        self.saved = Some(disk.clone());
        self.clean = CleanBaseline::Snapshot(disk);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Marks the document dirty with no trusted on-disk baseline while keeping
    /// `diff_base` for the sidebar diff gutter.
    ///
    /// Used when a same-file merge is applied to the buffer after disk changed
    /// again or was removed during review so closing/quitting still prompts and
    /// subsequent saves preserve overwrite protection.
    pub fn mark_disk_diverged(
        &mut self,
        diff_base: Rope,
    ) {
        self.edit_burst = None;
        self.saved = None;
        self.clean = CleanBaseline::Detached { diff_base };
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn break_edit_group(&mut self) {
        self.edit_burst = None;
    }

    fn save_with_baseline(
        &mut self,
        path: &Path,
        use_saved: bool,
        confirmed: Option<&str>,
    ) -> io::Result<SaveOutcome> {
        self.edit_burst = None;
        let baseline = use_saved.then_some(self.saved.as_ref()).flatten();
        let outcome = save(path, &self.text, baseline, confirmed)?;
        if outcome == SaveOutcome::Saved {
            self.saved = Some(self.text.clone());
            self.clean = CleanBaseline::Snapshot(self.text.clone());
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(outcome)
    }

    pub fn dirty(&self) -> bool {
        match &self.clean {
            CleanBaseline::Snapshot(clean) => self.text != *clean,
            CleanBaseline::Detached { .. } => true,
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    #[cfg(test)]
    pub fn restore(
        &mut self,
        direction: History,
    ) -> Option<Selection> {
        self.restore_with_deltas(direction).map(|r| r.selection)
    }

    pub fn restore_with_deltas(
        &mut self,
        direction: History,
    ) -> Option<RestoredHistory> {
        self.edit_burst = None;
        let (selection, adjustments, restored_tree, newline) = match direction {
            History::Undo => {
                let mut change = self.undo.pop_back()?;
                if change.after_tree.is_none() {
                    change.after_tree = self.tree.get().map(DocumentTree::without_derived_caches);
                }
                self.text = change.before.clone();
                let restored_tree = change
                    .before_tree
                    .as_ref()
                    .map(DocumentTree::without_derived_caches);
                let selection = change.selection;
                let newline = change.newline_transition.map(|(before, _)| before);
                let mut shift: isize = 0;
                let mut adjustments = Vec::with_capacity(change.deltas.len());
                for d in &change.deltas {
                    let after_start = d.start.saturating_add_signed(shift);
                    adjustments.push(EditDelta {
                        start: after_start,
                        removed_len: d.inserted_len,
                        inserted_len: d.removed_len,
                    });
                    shift += d.inserted_len as isize - d.removed_len as isize;
                }
                adjustments.reverse();
                self.redo.push(change);
                (selection, adjustments, restored_tree, newline)
            }
            History::Redo => {
                let mut change = self.redo.pop()?;
                if change.before_tree.is_none() {
                    change.before_tree = self.tree.get().map(DocumentTree::without_derived_caches);
                }
                self.text = change.after.clone();
                let restored_tree = change
                    .after_tree
                    .as_ref()
                    .map(DocumentTree::without_derived_caches);
                let selection = change.after_selection;
                let newline = change.newline_transition.map(|(_, after)| after);
                let adjustments = change.deltas.iter().rev().cloned().collect();
                self.undo.push_back(change);
                (selection, adjustments, restored_tree, newline)
            }
        };
        self.source.take();
        self.revision = self.revision.wrapping_add(1);
        self.tree = match restored_tree {
            Some(tree) => OnceCell::from(tree),
            None => OnceCell::new(),
        };
        Some(RestoredHistory {
            selection,
            deltas: adjustments,
            newline,
        })
    }

    pub fn replace(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        typed_at: Option<Instant>,
    ) -> usize {
        self.replace_with_selection(selection, range, insert, None, typed_at)
            .cursor
    }

    pub fn replace_with_deltas(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        deltas: Vec<EditDelta>,
    ) -> usize {
        self.replace_inner(selection, range, insert, None, None, Some(deltas))
            .cursor
    }

    pub fn replace_with_selection_and_deltas(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        after_selection: Option<Selection>,
        deltas: Vec<EditDelta>,
    ) -> Selection {
        self.replace_inner(
            selection,
            range,
            insert,
            after_selection,
            None,
            Some(deltas),
        )
    }

    fn snap_selection(
        &self,
        sel: Selection,
    ) -> Selection {
        let len = self.text.byte_len();
        let a = sel.anchor.min(len);
        let c = sel.cursor.min(len);
        if a == c {
            return Selection::at(self.snap_cursor(c));
        }
        if a < c {
            Selection {
                anchor: self.snap_boundary(a, false),
                cursor: self.snap_boundary(c, true),
                drag_reveal: None,
            }
        } else {
            Selection {
                anchor: self.snap_boundary(a, true),
                cursor: self.snap_boundary(c, false),
                drag_reveal: None,
            }
        }
    }

    pub fn replace_with_selection(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        after_selection: Option<Selection>,
        typed_at: Option<Instant>,
    ) -> Selection {
        self.replace_inner(selection, range, insert, after_selection, typed_at, None)
    }

    fn replace_inner(
        &mut self,
        selection: Selection,
        range: Range<usize>,
        insert: &str,
        after_selection: Option<Selection>,
        typed_at: Option<Instant>,
        explicit_deltas: Option<Vec<EditDelta>>,
    ) -> Selection {
        let previous = self.edit_burst.take();
        let end = range.start + insert.len();
        if self.text.byte_slice(range.clone()) == insert {
            return after_selection
                .map(|s| self.snap_selection(s))
                .unwrap_or_else(|| Selection::at(self.snap_cursor(end)));
        }
        let current_burst = (explicit_deltas.is_none() && after_selection.is_none())
            .then(|| {
                let at = typed_at?;
                let kind = classify_edit_burst(selection, &range, insert)?;
                Some(EditBurst { kind, at })
            })
            .flatten();
        let continuing = previous.zip(current_burst).is_some_and(|(last, current)| {
            last.kind == current.kind
                && current
                    .at
                    .checked_duration_since(last.at)
                    .is_some_and(|elapsed| elapsed < TYPING_PAUSE)
        });
        self.edit_burst = current_burst;
        let before = self.text.clone();
        let old_tree = self.tree.take();
        self.text.replace(range.clone(), insert);
        self.source.take();
        self.revision = self.revision.wrapping_add(1);
        let before_tree = old_tree.as_ref().map(DocumentTree::without_derived_caches);
        if let Some(old_tree) = old_tree {
            let edit = TextEdit::new(range.clone(), insert.len());
            let (next_tree, _) =
                old_tree.apply_edit(edit, markdown::OwnedRopeSource(self.text.clone()));
            self.tree = OnceCell::from(next_tree);
        }
        let cursor = self.snap_cursor(end);
        let final_selection = after_selection
            .map(|s| self.snap_selection(s))
            .unwrap_or_else(|| Selection::at(cursor));
        self.redo.clear();
        let after_tree = self.tree.get().map(DocumentTree::without_derived_caches);
        if continuing
            && let Some(burst) = current_burst
            && let Some(change) = self.undo.back_mut()
            && try_coalesce_change(
                change,
                burst.kind,
                selection,
                &range,
                insert.len(),
                &self.text,
                after_tree.clone(),
                final_selection,
            )
        {
            return final_selection;
        }
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        let deltas = explicit_deltas.unwrap_or_else(|| {
            vec![EditDelta {
                start: range.start,
                removed_len: range.len(),
                inserted_len: insert.len(),
            }]
        });
        self.undo.push_back(Change {
            before,
            before_tree,
            selection,
            after: self.text.clone(),
            after_tree,
            after_selection: final_selection,
            deltas,
            newline_transition: None,
        });
        final_selection
    }

    pub fn snap_cursor(
        &self,
        end: usize,
    ) -> usize {
        self.snap_boundary(end, true)
    }

    pub fn floor_char_boundary(
        &self,
        offset: usize,
    ) -> usize {
        let mut clamped = offset.min(self.text.byte_len());
        while clamped > 0 && !self.text.is_char_boundary(clamped) {
            clamped -= 1;
        }
        clamped
    }

    pub fn snap_clamped_cursor(
        &self,
        offset: usize,
    ) -> usize {
        self.snap_cursor(self.floor_char_boundary(offset))
    }

    pub fn line_distance(
        &self,
        a: usize,
        b: usize,
    ) -> usize {
        let line_a = self.text.line_of_byte(self.floor_char_boundary(a));
        let line_b = self.text.line_of_byte(self.floor_char_boundary(b));
        line_a.abs_diff(line_b)
    }

    pub fn snap_boundary(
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

    pub fn snap_range(
        &self,
        range: Range<usize>,
    ) -> Range<usize> {
        self.snap_boundary(range.start, false)..self.snap_boundary(range.end, true)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use super::Document;
    use super::History;
    use super::SaveOutcome;
    use crate::editor::Action;
    use crate::editor::key_action;
    use crate::selection::Selection;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyModifiers;

    #[test]
    fn typing_and_backspacing_in_the_middle_use_only_local_text() {
        let side = "A **paragraph** with some text.\r\n\r\n".repeat(5000);
        let original = format!("{side}abc\r\n\r\n{side}");
        let mut document = Document::new(original.clone());
        let view = crate::layout::View {
            width: 72,
            height: 12,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let mut selection = Selection::at(side.len() + 1);
        for code in [
            KeyCode::Char('x'),
            KeyCode::Char('界'),
            KeyCode::Backspace,
            KeyCode::Backspace,
        ] {
            let tree = document.tree();
            let window = view.window(&document.text, tree, selection.cursor);
            let page = view.page(&window, tree, selection, Default::default());
            assert_eq!(page.rows[page.caret.0].hit(page.caret.1), selection.cursor);
            let Action::Replace(range, value) = key_action(
                code,
                &page,
                || document.source(),
                selection,
                "\r\n",
                KeyModifiers::NONE,
            ) else {
                panic!("expected an edit");
            };
            selection = Selection::at(document.replace(selection, range, &value, None));
            let _ = document.tree();
            assert!(document.source.get().is_none(), "rebuilt the whole note");
        }
        assert_eq!(document.text, original.as_str());
        assert!(!document.dirty());
    }

    #[test]
    fn ctrl_word_deletes_in_the_middle_use_only_local_text() {
        let side = "A **paragraph** with some text.\r\n\r\n".repeat(5000);
        let original = format!("{side}hello world\r\n\r\n{side}");
        let mut document = Document::new(original);
        let view = crate::layout::View {
            width: 72,
            height: 12,
            kitty: false,
            explicit_width: false,
            prose: crate::layout::ProseMode::FullWidth,
        };
        let mut selection = Selection::at(side.len() + 5);
        for (code, expected_middle) in [
            (KeyCode::Backspace, " world\r\n\r\n"),
            (KeyCode::Delete, "\r\n\r\n"),
        ] {
            let tree = document.tree();
            let window = view.window(&document.text, tree, selection.cursor);
            let page = view.page(&window, tree, selection, Default::default());
            let Action::Replace(range, value) = key_action(
                code,
                &page,
                || panic!("word delete must not materialize the full document"),
                selection,
                "\r\n",
                KeyModifiers::CONTROL,
            ) else {
                panic!("expected a word delete edit");
            };
            selection = Selection::at(document.replace(selection, range, &value, None));
            let _ = document.tree();
            assert!(document.source.get().is_none(), "rebuilt the whole note");
            let middle_end = document.text.byte_len() - side.len();
            assert_eq!(
                document.text.byte_slice(side.len()..middle_end),
                expected_middle
            );
        }
    }

    #[test]
    fn editing_a_distant_fence_and_restoring_history_updates_the_preview() {
        let mut document = Document::new(format!("```\n{}**word**", "text\n".repeat(200)));
        let preview = |doc: &mut Document| {
            let tree = doc.tree();
            let view = crate::layout::View {
                width: 30,
                height: 8,
                kitty: false,
                explicit_width: false,
                prose: crate::layout::ProseMode::FullWidth,
            };
            let window = view.window(&doc.text, tree, doc.text.byte_len());
            let page = view.page(&window, tree, Selection::default(), Default::default());
            page.rows
                .last()
                .unwrap()
                .glyphs
                .iter()
                .map(|g| g.text)
                .collect::<String>()
        };
        assert_eq!(preview(&mut document), "**word**");
        document.replace(Selection::default(), 0..3, "abc", None);
        assert_eq!(preview(&mut document), "word");
        document.restore(History::Undo).unwrap();
        assert_eq!(preview(&mut document), "**word**");
        document.restore(History::Redo).unwrap();
        assert_eq!(preview(&mut document), "word");
    }

    #[test]
    fn rope_edit_across_chunks_snaps_to_the_joined_grapheme() {
        let mut document = Document::new(format!("a{}\n\u{301}b", "界".repeat(5000)));
        assert!(document.text.chunks().count() > 1);
        let cursor = document.replace(Selection::at(15002), 1..15002, "", None);
        assert_eq!(document.source(), "a\u{301}b");
        assert_eq!(document.text, document.source());
        assert_eq!(cursor, "a\u{301}".len());
        assert_eq!(document.restore(History::Undo).unwrap().cursor, 15002);
        assert!(!document.dirty());
        assert_eq!(document.restore(History::Redo).unwrap().cursor, cursor);
        assert_eq!(document.source(), "a\u{301}b");
    }

    #[test]
    fn typing_pause_is_measured_from_the_last_character() {
        let mut doc = Document::new("old".into());
        let start = Instant::now();
        let mut selection = Selection {
            anchor: 3,
            cursor: 0,
            drag_reveal: None,
        };
        for (ms, value) in [(0, "a"), (500, " "), (1000, "界"), (1750, "!")] {
            let now = start + Duration::from_millis(ms);
            let cursor = doc.replace(selection, selection.range(), value, Some(now));
            selection = Selection::at(cursor);
        }
        assert_eq!(doc.source(), "a 界!");
        assert_eq!(doc.restore(History::Undo).unwrap().cursor, "a 界".len());
        assert_eq!(doc.source(), "a 界");
        let restored = doc.restore(History::Undo).unwrap();
        assert_eq!((restored.anchor, restored.cursor), (3, 0));
        assert_eq!(doc.source(), "old");
        assert_eq!(doc.restore(History::Redo).unwrap().cursor, "a 界".len());
        assert_eq!(doc.source(), "a 界");
        assert_eq!(doc.restore(History::Redo).unwrap().cursor, "a 界!".len());
        assert_eq!(doc.source(), "a 界!");
    }

    #[test]
    fn backspace_pause_is_measured_from_the_last_deletion() {
        let mut doc = Document::new("a 界!".into());
        let start = Instant::now();
        let mut cursor = doc.text.byte_len();
        for (ms, removed) in [(0, "!"), (500, "界"), (1000, " "), (1750, "a")] {
            let now = start + Duration::from_millis(ms);
            let next = cursor - removed.len();
            cursor = doc.replace(Selection::at(cursor), next..cursor, "", Some(now));
        }
        assert_eq!(doc.source(), "");
        assert_eq!(cursor, 0);

        let restored = doc.restore_with_deltas(History::Undo).unwrap();
        assert_eq!(restored.selection, Selection::at(1));
        assert_eq!(doc.source(), "a");
        assert_eq!(
            restored.deltas,
            vec![crate::editing::EditDelta {
                start: 0,
                removed_len: 0,
                inserted_len: 1,
            }]
        );

        let restored = doc.restore_with_deltas(History::Undo).unwrap();
        assert_eq!(restored.selection, Selection::at("a 界!".len()));
        assert_eq!(doc.source(), "a 界!");
        assert!(!doc.dirty());
        assert_eq!(
            restored.deltas,
            vec![crate::editing::EditDelta {
                start: 1,
                removed_len: 0,
                inserted_len: " 界!".len(),
            }]
        );

        assert_eq!(doc.restore(History::Redo).unwrap().cursor, 1);
        assert_eq!(doc.source(), "a");
        assert_eq!(doc.restore(History::Redo).unwrap().cursor, 0);
        assert_eq!(doc.source(), "");
    }

    #[test]
    fn delete_pause_is_measured_from_the_last_deletion() {
        let mut doc = Document::new("a 界!".into());
        let start = Instant::now();
        for (ms, removed) in [(0, "a"), (500, " "), (1000, "界"), (1750, "!")] {
            let now = start + Duration::from_millis(ms);
            let cursor = doc.replace(Selection::at(0), 0..removed.len(), "", Some(now));
            assert_eq!(cursor, 0);
        }
        assert_eq!(doc.source(), "");

        let restored = doc.restore_with_deltas(History::Undo).unwrap();
        assert_eq!(restored.selection, Selection::at(0));
        assert_eq!(doc.source(), "!");
        assert_eq!(
            restored.deltas,
            vec![crate::editing::EditDelta {
                start: 0,
                removed_len: 0,
                inserted_len: 1,
            }]
        );

        let restored = doc.restore_with_deltas(History::Undo).unwrap();
        assert_eq!(restored.selection, Selection::at(0));
        assert_eq!(doc.source(), "a 界!");
        assert!(!doc.dirty());
        assert_eq!(
            restored.deltas,
            vec![crate::editing::EditDelta {
                start: 0,
                removed_len: 0,
                inserted_len: "a 界".len(),
            }]
        );

        assert_eq!(doc.restore(History::Redo).unwrap().cursor, 0);
        assert_eq!(doc.source(), "!");
        assert_eq!(doc.restore(History::Redo).unwrap().cursor, 0);
        assert_eq!(doc.source(), "");
    }

    #[test]
    fn typing_backspace_delete_and_selection_deletes_do_not_merge_across_kinds() {
        let mut doc = Document::new("abXYcd".into());
        let start = Instant::now();
        let at = |ms| Some(start + Duration::from_millis(ms));

        // 1. Insert burst at offset 2: "ab12XYcd"
        doc.replace(Selection::at(2), 2..2, "1", at(0));
        doc.replace(Selection::at(3), 3..3, "2", at(100));
        assert_eq!(doc.source(), "ab12XYcd");

        // 2. Backspace burst immediately after insert: "abXYcd"
        doc.replace(Selection::at(4), 3..4, "", at(200));
        doc.replace(Selection::at(3), 2..3, "", at(300));
        assert_eq!(doc.source(), "abXYcd");

        // 3. Forward delete burst immediately after backspace: "abcd"
        doc.replace(Selection::at(2), 2..3, "", at(400));
        doc.replace(Selection::at(2), 2..3, "", at(500));
        assert_eq!(doc.source(), "abcd");

        // 4. Selection delete ("cd") does not merge with a following backspace.
        let sel = Selection {
            anchor: 2,
            cursor: 4,
            drag_reveal: None,
        };
        doc.replace(sel, 2..4, "", at(600));
        assert_eq!(doc.source(), "ab");
        doc.replace(Selection::at(2), 1..2, "", at(700));
        assert_eq!(doc.source(), "a");

        // Undo walks back through each distinct group in reverse order.
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(2));
        assert_eq!(doc.source(), "ab");
        assert_eq!(doc.restore(History::Undo).unwrap(), sel);
        assert_eq!(doc.source(), "abcd");
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(2));
        assert_eq!(doc.source(), "abXYcd");
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(4));
        assert_eq!(doc.source(), "ab12XYcd");
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(2));
        assert_eq!(doc.source(), "abXYcd");
        assert!(!doc.dirty());
    }

    #[test]
    fn backspace_joining_a_grapheme_starts_a_new_undo_step_on_next_delete() {
        let mut doc = Document::new("xa\n\u{301}b".into());
        let start = Instant::now();
        let at = |ms| Some(start + Duration::from_millis(ms));

        // Deleting '\n' joins 'a' and '\u{301}', snapping cursor forward to 4.
        let cursor = doc.replace(Selection::at(3), 2..3, "", at(0));
        assert_eq!(doc.source(), "xa\u{301}b");
        assert_eq!(cursor, "xa\u{301}".len());

        // Next backspace removes the joined grapheme "a\u{301}" (1..4), which
        // spans past the previous delta start (2) and starts a new undo step.
        let cursor = doc.replace(Selection::at(cursor), 1..cursor, "", at(100));
        assert_eq!(doc.source(), "xb");
        assert_eq!(cursor, 1);

        // Deleting 'x' (0..1) is contiguous with 1..4 and coalesces with it.
        let cursor = doc.replace(Selection::at(cursor), 0..1, "", at(200));
        assert_eq!(doc.source(), "b");
        assert_eq!(cursor, 0);

        assert_eq!(
            doc.restore(History::Undo).unwrap(),
            Selection::at("xa\u{301}".len())
        );
        assert_eq!(doc.source(), "xa\u{301}b");
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(3));
        assert_eq!(doc.source(), "xa\n\u{301}b");
        assert!(!doc.dirty());
    }

    #[test]
    fn saving_and_breaking_groups_end_backspace_bursts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let mut doc = Document::new("abcd".into());
        let now = Some(Instant::now());

        doc.replace(Selection::at(4), 3..4, "", now);
        doc.save(&path, None).unwrap();
        doc.replace(Selection::at(3), 2..3, "", now);
        doc.break_edit_group();
        doc.replace(Selection::at(2), 1..2, "", now);
        assert_eq!(doc.source(), "a");

        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(2));
        assert_eq!(doc.source(), "ab");
        assert!(doc.dirty());
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(3));
        assert_eq!(doc.source(), "abc");
        assert!(!doc.dirty());
        assert_eq!(doc.restore(History::Undo).unwrap(), Selection::at(4));
        assert_eq!(doc.source(), "abcd");
    }

    #[test]
    fn saving_pasting_and_restoring_end_typing_groups() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = Document::new(String::new());
        let now = Some(Instant::now());
        doc.replace(Selection::at(0), 0..0, "a", now);
        doc.save(&dir.path().join("notes.md"), None).unwrap();
        doc.replace(Selection::at(1), 1..1, "b", now);
        doc.replace(Selection::at(2), 2..2, "paste", None);
        doc.replace(Selection::at(7), 7..7, "c", now);
        assert!(doc.restore(History::Undo).is_some());
        assert_eq!(doc.source(), "abpaste");
        assert!(doc.restore(History::Undo).is_some());
        assert_eq!(doc.source(), "ab");
        assert!(doc.restore(History::Undo).is_some());
        assert!(!doc.dirty());
        assert!(doc.restore(History::Redo).is_some());
        doc.replace(Selection::at(2), 2..2, "d", now);
        assert!(doc.restore(History::Undo).is_some());
        assert_eq!(doc.source(), "ab");
    }

    #[test]
    fn history_tracks_saved_text_across_undo_redo_and_new_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let mut doc = Document::new(String::new());
        assert!(doc.restore(History::Undo).is_none());
        doc.replace(Selection::at(0), 0..0, "a", Some(Instant::now()));
        doc.save(&path, None).unwrap();
        doc.replace(Selection::at(1), 1..1, "\r\n**paste**", None);
        assert!(doc.save(&dir.path().join("missing/file"), None).is_err());
        assert!(doc.dirty());
        assert_eq!(doc.restore(History::Undo).unwrap().cursor, 1);
        assert_eq!(doc.source(), "a");
        assert!(!doc.dirty());
        assert_eq!(doc.restore(History::Undo).unwrap().cursor, 0);
        assert!(doc.dirty());
        doc.replace(Selection::at(0), 0..0, "", None);
        assert_eq!(doc.restore(History::Redo).unwrap().cursor, 1);
        assert!(!doc.dirty());
        assert!(doc.restore(History::Redo).is_some());
        assert_eq!(doc.source(), "a\r\n**paste**");
        assert!(doc.restore(History::Undo).is_some());
        assert!(doc.restore(History::Undo).is_some());
        doc.replace(Selection::at(0), 0..0, "b", None);
        assert!(doc.dirty());
        assert!(doc.restore(History::Redo).is_none());
        assert_eq!(doc.source(), "b");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "a");
    }

    #[test]
    fn history_discards_the_oldest_edit_at_capacity() {
        let mut doc = Document::new(String::new());
        for i in 0..=crate::document::HISTORY_LIMIT {
            doc.replace(Selection::at(i), i..i, "x", None);
        }
        while doc.restore(History::Undo).is_some() {}
        assert_eq!(doc.source(), "x");
        assert!(doc.dirty());
    }

    #[test]
    fn saving_keeps_source_markers_and_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.md");
        let mut doc = Document::new("before".into());
        assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
        let source = "# Hello\r\n_**world**_\r\n";
        doc.replace(Selection::at(0), 0..6, source, None);
        assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
        assert_eq!(std::fs::read_to_string(path).unwrap(), source);
    }

    #[test]
    fn overwrite_confirmation_only_applies_to_the_version_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let mut doc = Document::new("old".into());
        doc.replace(Selection::at(0), 0..3, "local", None);
        std::fs::write(&path, "one").unwrap();
        assert_eq!(
            doc.save(&path, None).unwrap(),
            SaveOutcome::Conflict("one".into())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        assert!(doc.dirty());
        std::fs::write(&path, "two").unwrap();
        assert_eq!(
            doc.save(&path, Some("one")).unwrap(),
            SaveOutcome::Conflict("two".into())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(doc.save(&path, Some("two")).unwrap(), SaveOutcome::Saved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "local");
        assert!(!doc.dirty());
        doc.restore(History::Undo).unwrap();
        assert!(doc.dirty());
        assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
    }

    #[test]
    fn save_preserves_unreadable_text_and_accepts_matching_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let mut doc = Document::new("old".into());
        doc.replace(Selection::at(0), 0..3, "local", None);
        std::fs::write(&path, [0xff]).unwrap();
        let error = doc.save(&path, None).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&path).unwrap(), [0xff]);
        assert!(doc.dirty());

        std::fs::write(&path, "local").unwrap();
        assert_eq!(doc.save(&path, None).unwrap(), SaveOutcome::Saved);
        assert!(!doc.dirty());
    }

    #[test]
    fn first_save_protects_even_an_empty_file_created_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let mut doc = Document::untitled();
        assert!(!doc.dirty());
        doc.replace(Selection::at(0), 0..0, "local", None);
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            doc.save(&path, None).unwrap(),
            SaveOutcome::Conflict(String::new())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert!(doc.dirty());
    }

    #[test]
    fn stdin_document_stays_clean_until_edited_and_protects_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.md");
        std::fs::write(&path, "piped").unwrap();

        let mut doc = Document::from_stdin("piped".into());
        assert!(!doc.dirty());

        // Editing marks dirty; undoing back to piped text restores clean state.
        doc.replace(Selection::at(5), 5..5, " edit", None);
        assert!(doc.dirty());
        // Existing file with original stdin text is still protected because it
        // was not loaded from disk.
        assert_eq!(
            doc.save(&path, None).unwrap(),
            SaveOutcome::Conflict("piped".into())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "piped");

        doc.restore(History::Undo).unwrap();
        assert!(!doc.dirty());

        // Saving unedited stdin content to a brand-new file writes all piped
        // text.
        let fresh = dir.path().join("fresh.md");
        assert_eq!(doc.save(&fresh, None).unwrap(), SaveOutcome::Saved);
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "piped");
        assert!(!doc.dirty());
        assert!(doc.saved.is_some());
    }

    use crate::tabs::Tab;

    #[test]
    fn redo_preserves_custom_post_edit_selection() {
        use crate::terminal::event::Event;
        use crate::terminal::event::KeyEvent;

        let now = Instant::now();
        let press = |editor: &mut crate::editor::Editor, code: KeyCode, mods: KeyModifiers| {
            editor.send(Event::Key(KeyEvent::new(code, mods)), 60, 10, now);
        };

        // 6. Redo preserves custom post-edit selection (caret inside **** and
        //    link placeholder).
        let mut editor = crate::editor::Editor::new(
            vec![Tab::new("redo.md".into(), Document::new(String::new()))],
            false,
        );
        press(&mut editor, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "****");
        assert_eq!(editor.tabs[0].selection, Selection::at(2));
        press(&mut editor, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "");
        press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(editor.tabs[0].document.source(), "****");
        assert_eq!(editor.tabs[0].selection, Selection::at(2));
    }

    #[test]
    fn document_tree_updates_incrementally_and_restores_snapshots_on_undo_redo() {
        let mut doc = Document::new("# Heading\n\nFirst paragraph.\n\nSecond paragraph.\n".into());
        let root0_id = doc.tree().root().id();
        let second0_id = doc.tree().root().child(2).unwrap().id();

        let pos = doc.source().find("First").unwrap();
        doc.replace(Selection::at(pos), pos..pos + 5, "Edited", None);
        let root1_id = doc.tree().root().id();
        assert_ne!(root1_id, root0_id);
        assert_eq!(doc.tree().root().child(2).unwrap().id(), second0_id);

        doc.restore(History::Undo).unwrap();
        assert_eq!(doc.tree().root().id(), root0_id);
        assert_eq!(doc.tree().root().child(2).unwrap().id(), second0_id);

        doc.restore(History::Redo).unwrap();
        assert_eq!(doc.tree().root().id(), root1_id);
        assert_eq!(doc.tree().root().child(2).unwrap().id(), second0_id);
    }
}
