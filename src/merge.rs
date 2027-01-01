//! Interactive buffer-vs-disk merge editor state machine.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crop::Rope;
use md_syntax::DocumentTree;

use crate::diff::LineDiff;
use crate::format::FormatError;
use crate::layout::Anchor;
use crate::layout::Page;
use crate::markdown;
use crate::tabs::TabId;
use crate::terminal::event::KeyCode;
use crate::terminal::event::KeyEvent;
use crate::terminal::event::KeyModifiers;
use crate::terminal::event::MouseButton;
use crate::terminal::event::MouseEvent;
use crate::terminal::event::MouseEventKind;

pub mod layout;
pub mod model;

pub use layout::DiffLayout;
pub use layout::HitTarget;
pub use layout::LayoutMode;
pub use layout::LineTone;
pub use layout::PaneCell;
pub use layout::RowKind;
pub use model::CellSpanKind;
pub use model::DecisionCounts;
pub use model::DiffSide;
pub use model::HunkChoice;
pub use model::HunkDecision;
pub use model::MergeModel;

const SCROLL_WHEEL_LINES: i32 = 3;

/// Returns `(header_rows, body_height)` for Stage 2 preview chrome at
/// `screen_height`.
pub(crate) const fn preview_chrome_heights(screen_height: u16) -> (u16, u16) {
    let header = if screen_height >= 2 { 1 } else { 0 };
    let footer = if screen_height >= 1 { 1 } else { 0 };
    (header, screen_height.saturating_sub(header + footer))
}

/// Tracks whether `format_on_save` has already been evaluated for an apply
/// action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeFormatStatus {
    /// Stage 1 direct save: Editor should run `format_on_save` if enabled.
    Pending,
    /// Stage 2 preview save: `text` is already the exact formatted (or
    /// format-skipped) candidate shown to the user; do not re-run formatting.
    Prepared {
        formatted: bool,
        format_skipped: Option<FormatError>,
    },
}

/// Result returned by [`MergeEditor::handle_key`],
/// [`MergeEditor::handle_mouse`], [`MergeEditor::handle_preview_key`], and
/// [`MergeEditor::handle_preview_mouse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeAction {
    Stay,
    Cancel,
    OpenHunkMenu {
        hunk_index: usize,
        current: HunkDecision,
        anchor: (u16, u16),
    },
    EnterPreview {
        merged_text: String,
    },
    ExitPreview,
    ApplyToBuffer {
        text: String,
    },
    ApplyAndSave {
        text: String,
        path: PathBuf,
        confirmed_disk: String,
        format_status: MergeFormatStatus,
    },
}

/// Scroll target for Stage 2 preview.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PreviewScroll {
    /// Positioned at a wrap-independent source anchor.
    At(Anchor),
    /// Explicit jump to the end of the document, resolved against the final
    /// rendered row once the EOF window is laid out.
    ToEnd,
}

impl PreviewScroll {
    pub fn focus_offset(
        self,
        doc_len: usize,
    ) -> usize {
        match self {
            Self::At(anchor) => anchor.offset,
            Self::ToEnd => doc_len,
        }
    }
}

/// Resolved document rendered in Stage 2 read-only WYSIWYG preview.
pub struct PreviewDocument {
    pub text: String,
    pub rope: Rope,
    pub tree: DocumentTree,
    pub diff: LineDiff,
    pub diff_generation: Option<u64>,
    pub formatted: bool,
    pub format_skipped: Option<FormatError>,
    pub counts: DecisionCounts,
    pub scroll: PreviewScroll,
    pub details_open: HashMap<usize, bool>,
}

/// Active stage of the two-stage merge workflow.
pub enum MergeStage {
    Diff,
    Preview(Box<PreviewDocument>),
}

/// Header and footer metadata for rendering Stage 2 preview chrome.
pub struct MergePreviewChrome<'a> {
    pub title: &'a str,
    pub counts: DecisionCounts,
    pub formatted: bool,
    pub format_skipped: bool,
    pub notice: Option<&'a str>,
}

/// Renderable snapshot of the Stage 1 diff/merge view.
pub struct MergeView<'a> {
    pub title: &'a str,
    pub layout: &'a DiffLayout,
    pub decisions: &'a [HunkDecision],
    pub scroll: usize,
    pub active_hunk: usize,
    pub active_fold: Option<usize>,
    pub hunk_count: usize,
    pub undecided_count: usize,
    pub notice: Option<&'a str>,
}

/// Interactive merge editor modal owned by [`crate::editor::Editor`].
pub struct MergeEditor {
    tab_id: TabId,
    target_path: PathBuf,
    title: String,
    tab_newline: &'static str,
    disk_snapshot: String,
    model: MergeModel,
    stage: MergeStage,
    scroll: usize,
    needs_initial_scroll: bool,
    last_height: Option<u16>,
    active_hunk: usize,
    active_fold: Option<usize>,
    notice: Option<String>,
    layout_version: u64,
    cached_layout: Option<(u16, u64, DiffLayout)>,
}

impl MergeEditor {
    pub fn open(
        tab_id: TabId,
        target_path: PathBuf,
        tab_newline: &'static str,
        buffer: Rope,
        buffer_tree: Option<&DocumentTree>,
        disk: String,
    ) -> Self {
        let title = target_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| target_path.display().to_string());
        let disk_rope = Rope::from(disk.as_str());
        let model = MergeModel::new(buffer, disk_rope, buffer_tree);
        let active_fold = (!model.folds.is_empty()).then_some(0);
        Self {
            tab_id,
            target_path,
            title,
            tab_newline,
            disk_snapshot: disk,
            model,
            stage: MergeStage::Diff,
            scroll: 0,
            needs_initial_scroll: true,
            last_height: None,
            active_hunk: 0,
            active_fold,
            notice: None,
            layout_version: 0,
            cached_layout: None,
        }
    }

    pub fn hunk_count(&self) -> usize {
        self.model.hunk_count()
    }

    pub fn tab_id(&self) -> TabId {
        self.tab_id
    }

    pub fn target_path(&self) -> &Path {
        &self.target_path
    }

    pub fn reviewed_disk(&self) -> &Rope {
        &self.model.disk
    }

    pub fn tab_newline(&self) -> &'static str {
        self.tab_newline
    }

    pub fn is_preview(&self) -> bool {
        matches!(self.stage, MergeStage::Preview(_))
    }

    pub fn preview(&self) -> Option<&PreviewDocument> {
        match &self.stage {
            MergeStage::Diff => None,
            MergeStage::Preview(doc) => Some(doc),
        }
    }

    pub fn preview_mut(&mut self) -> Option<&mut PreviewDocument> {
        match &mut self.stage {
            MergeStage::Diff => None,
            MergeStage::Preview(doc) => Some(doc),
        }
    }

    pub fn preview_chrome(&self) -> Option<MergePreviewChrome<'_>> {
        let doc = self.preview()?;
        Some(MergePreviewChrome {
            title: &self.title,
            counts: doc.counts,
            formatted: doc.formatted,
            format_skipped: doc.format_skipped.is_some(),
            notice: self.notice.as_deref(),
        })
    }

    /// Transitions from Stage 1 into Stage 2 read-only WYSIWYG preview for the
    /// prepared candidate `text` (already formatted when `format_on_save` is
    /// enabled).
    ///
    /// Returns `(buffer_rope, preview_rope)` so the caller can compute preview
    /// sidebar diff indicators off the UI thread when enabled and record the
    /// worker-allocated generation via [`Self::set_preview_diff_generation`].
    pub fn enter_preview(
        &mut self,
        text: String,
        formatted: bool,
        format_skipped: Option<FormatError>,
    ) -> (Rope, Rope) {
        let rope = Rope::from(text.as_str());
        let tree = DocumentTree::new(
            markdown::OwnedRopeSource(rope.clone()),
            markdown::md_syntax_options(),
        );
        let counts = self.model.decision_counts();
        self.notice = format_skipped
            .as_ref()
            .map(|err| format!(" Format skipped: {err} (preview shows unformatted merge)"));
        let buffer_rope = self.model.buffer.clone();
        let preview_rope = rope.clone();
        self.stage = MergeStage::Preview(Box::new(PreviewDocument {
            text,
            rope,
            tree,
            diff: LineDiff::default(),
            diff_generation: None,
            formatted,
            format_skipped,
            counts,
            scroll: PreviewScroll::At(Anchor::default()),
            details_open: HashMap::new(),
        }));
        (buffer_rope, preview_rope)
    }

    /// Records the worker-allocated background diff generation for the active
    /// Stage 2 preview.
    pub fn set_preview_diff_generation(
        &mut self,
        generation: u64,
    ) {
        if let Some(doc) = self.preview_mut() {
            doc.diff_generation = Some(generation);
        }
    }

    /// Applies a completed background sidebar diff if the editor is still
    /// showing the matching preview `generation`.
    pub fn apply_preview_diff(
        &mut self,
        generation: u64,
        diff: LineDiff,
    ) {
        if let Some(doc) = self.preview_mut()
            && doc.diff_generation == Some(generation)
        {
            doc.diff = diff;
        }
    }

    /// Returns from Stage 2 preview back to Stage 1 diff, preserving all
    /// Stage 1 decisions, folds, and scroll state.
    pub fn exit_preview(&mut self) {
        self.stage = MergeStage::Diff;
        self.notice = None;
    }

    pub fn handle_preview_key(
        &mut self,
        key: KeyEvent,
        page: &Page<'_>,
        top: usize,
        body_height: u16,
    ) -> MergeAction {
        if !self.is_preview() {
            return MergeAction::Stay;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if alt {
            return MergeAction::Stay;
        }
        self.notice = None;
        if ctrl {
            return match key.code {
                KeyCode::Char('s') if !shift => self.preview_save_action(),
                _ => MergeAction::Stay,
            };
        }
        match key.code {
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('b' | 'B') => {
                self.exit_preview();
                MergeAction::ExitPreview
            }
            KeyCode::Char('a' | 'A') => {
                let text = self.preview().expect("preview").text.clone();
                MergeAction::ApplyToBuffer { text }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_preview(page, top, body_height, -1);
                MergeAction::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_preview(page, top, body_height, 1);
                MergeAction::Stay
            }
            KeyCode::PageUp => {
                self.page_preview(page, top, body_height, false);
                MergeAction::Stay
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.page_preview(page, top, body_height, true);
                MergeAction::Stay
            }
            KeyCode::Home | KeyCode::Char('g') => {
                if let Some(doc) = self.preview_mut() {
                    doc.scroll = PreviewScroll::At(Anchor::default());
                }
                MergeAction::Stay
            }
            KeyCode::End | KeyCode::Char('G') => {
                if let Some(doc) = self.preview_mut() {
                    let at_eof = page.start + page.source.len() == doc.rope.byte_len();
                    if at_eof && !page.rows.is_empty() {
                        let target = page.first_visible_above(page.rows.len() - 1, body_height);
                        doc.scroll = PreviewScroll::At(page.wrap_anchor(target));
                    } else {
                        doc.scroll = PreviewScroll::ToEnd;
                    }
                }
                MergeAction::Stay
            }
            _ => MergeAction::Stay,
        }
    }

    fn preview_save_action(&self) -> MergeAction {
        let Some(doc) = self.preview() else {
            return MergeAction::Stay;
        };
        MergeAction::ApplyAndSave {
            text: doc.text.clone(),
            path: self.target_path.clone(),
            confirmed_disk: self.disk_snapshot.clone(),
            format_status: MergeFormatStatus::Prepared {
                formatted: doc.formatted,
                format_skipped: doc.format_skipped,
            },
        }
    }

    pub fn handle_preview_mouse(
        &mut self,
        mouse: MouseEvent,
        page: &Page<'_>,
        top: usize,
        header_rows: u16,
        body_height: u16,
    ) -> MergeAction {
        if !self.is_preview() {
            return MergeAction::Stay;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.notice = None;
                self.scroll_preview(page, top, body_height, -SCROLL_WHEEL_LINES);
                MergeAction::Stay
            }
            MouseEventKind::ScrollDown => {
                self.notice = None;
                self.scroll_preview(page, top, body_height, SCROLL_WHEEL_LINES);
                MergeAction::Stay
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(body_row) = mouse.row.checked_sub(header_rows) else {
                    return MergeAction::Stay;
                };
                if body_row >= body_height {
                    return MergeAction::Stay;
                }
                if let Some(row_idx) = page.hit_row(body_row, top, body_height)
                    && page.rows[row_idx].contains_column(mouse.column)
                    && let Some((open_tag_start, default_open, currently_open)) =
                        page.details_header_at(row_idx)
                    && let Some(doc) = self.preview_mut()
                {
                    let next_open = !currently_open;
                    if next_open == default_open {
                        doc.details_open.remove(&open_tag_start);
                    } else {
                        doc.details_open.insert(open_tag_start, next_open);
                    }
                    if row_idx == top {
                        doc.scroll = PreviewScroll::At(page.anchor(top));
                    }
                }
                MergeAction::Stay
            }
            _ => MergeAction::Stay,
        }
    }

    fn page_preview(
        &mut self,
        page: &Page<'_>,
        top: usize,
        body_height: u16,
        down: bool,
    ) {
        let Some(doc) = self.preview_mut() else {
            return;
        };
        if page.rows.is_empty() {
            return;
        }
        if down {
            let visible_count = page.visible(top, body_height).count().max(1);
            let at_eof = page.start + page.source.len() == doc.rope.byte_len();
            let max_top = if at_eof {
                page.first_visible_above(page.rows.len() - 1, body_height)
            } else {
                page.rows.len().saturating_sub(1)
            };
            doc.scroll =
                PreviewScroll::At(page.wrap_anchor(top.saturating_add(visible_count).min(max_top)));
        } else if top == 0 {
            if page.start > 0 {
                doc.scroll = PreviewScroll::At(Anchor::at_offset(page.start.saturating_sub(1)));
            }
        } else {
            let target = page.first_visible_above(top - 1, body_height);
            doc.scroll = PreviewScroll::At(page.wrap_anchor(target));
        }
    }

    fn scroll_preview(
        &mut self,
        page: &Page<'_>,
        top: usize,
        body_height: u16,
        delta: i32,
    ) {
        let Some(doc) = self.preview_mut() else {
            return;
        };
        if page.rows.is_empty() {
            return;
        }
        if delta < 0 {
            let step = delta.unsigned_abs() as usize;
            if top == 0 && page.start > 0 {
                doc.scroll = PreviewScroll::At(Anchor::at_offset(page.start.saturating_sub(1)));
            } else {
                doc.scroll = PreviewScroll::At(page.wrap_anchor(top.saturating_sub(step)));
            }
        } else {
            let step = delta as usize;
            let at_eof = page.start + page.source.len() == doc.rope.byte_len();
            let max_top = if at_eof {
                page.first_visible_above(page.rows.len() - 1, body_height)
            } else {
                page.rows.len().saturating_sub(1)
            };
            doc.scroll = PreviewScroll::At(page.wrap_anchor(top.saturating_add(step).min(max_top)));
        }
    }

    pub fn set_notice(
        &mut self,
        message: impl Into<String>,
    ) {
        self.notice = Some(message.into());
    }

    fn invalidate_layout(&mut self) {
        self.layout_version = self.layout_version.wrapping_add(1);
    }

    fn ensure_layout(
        &mut self,
        width: u16,
    ) -> &DiffLayout {
        let needs_rebuild = !matches!(
            &self.cached_layout,
            Some((w, v, _)) if *w == width && *v == self.layout_version
        );
        if needs_rebuild {
            let built = layout::build_layout(&self.model, width);
            self.cached_layout = Some((width, self.layout_version, built));
        }
        &self.cached_layout.as_ref().expect("layout populated").2
    }

    fn sync_viewport(
        &mut self,
        width: u16,
        height: u16,
    ) {
        let active = self.active_hunk;
        let scroll = self.scroll;
        let initial = self.needs_initial_scroll;
        let width_changed = matches!(&self.cached_layout, Some((w, _, _)) if *w != width);
        let height_changed = self.last_height.is_some_and(|h| h != height);
        let prev_height = self.last_height.unwrap_or(height);
        let active_was_visible = self
            .cached_layout
            .as_ref()
            .and_then(|(_, _, old)| {
                let row = *old.hunk_first_row.get(active)?;
                let body = usize::from(old.body_height(prev_height));
                Some(row >= scroll && row < scroll.saturating_add(body))
            })
            .unwrap_or(false);
        let layout = self.ensure_layout(width);
        let max_scroll = layout.max_scroll(height);
        if initial {
            self.scroll = layout.scroll_for_hunk(active, 0, height);
            self.needs_initial_scroll = false;
        } else if (width_changed || height_changed) && active_was_visible {
            self.scroll = layout.scroll_for_hunk(active, scroll, height);
        } else {
            self.scroll = scroll.min(max_scroll);
        }
        self.last_height = Some(height);
    }

    /// Produces a renderable view for the current terminal `(width, height)`,
    /// scrolling the first active hunk into view on initial display and
    /// clamping scroll to valid bounds.
    pub fn view(
        &mut self,
        width: u16,
        height: u16,
    ) -> MergeView<'_> {
        self.sync_viewport(width, height);
        let layout = &self.cached_layout.as_ref().expect("layout populated").2;
        MergeView {
            title: &self.title,
            layout,
            decisions: &self.model.decisions,
            scroll: self.scroll,
            active_hunk: self.active_hunk,
            active_fold: self.active_fold,
            hunk_count: self.model.hunk_count(),
            undecided_count: self.model.undecided_count(),
            notice: self.notice.as_deref(),
        }
    }

    /// Applies a hunk resolution chosen from a floating right-click menu.
    pub fn apply_hunk_choice(
        &mut self,
        hunk_index: usize,
        choice: HunkChoice,
    ) {
        if hunk_index >= self.model.hunk_count() {
            return;
        }
        self.notice = None;
        self.active_hunk = hunk_index;
        self.model.set_decision(hunk_index, choice);
    }

    /// Handles a mouse event in the Stage 1 diff view:
    /// - Left-click a diff side to focus that hunk and pick Buffer or Disk.
    /// - Left-click a hunk header to focus that hunk.
    /// - Right-click anywhere on a hunk to focus it and open the 4-option menu.
    /// - Left-click a fold bar to toggle that section anchored in place.
    /// - Scroll wheel to scroll both panes together.
    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        width: u16,
        height: u16,
    ) -> MergeAction {
        self.sync_viewport(width, height);
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.notice = None;
                self.scroll_by(-SCROLL_WHEEL_LINES, width, height);
                MergeAction::Stay
            }
            MouseEventKind::ScrollDown => {
                self.notice = None;
                self.scroll_by(SCROLL_WHEEL_LINES, width, height);
                MergeAction::Stay
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let scroll = self.scroll;
                let hit =
                    self.ensure_layout(width)
                        .hit_test(mouse.column, mouse.row, scroll, height);
                match hit {
                    Some(HitTarget::HunkSide { hunk_index, side }) => {
                        self.notice = None;
                        self.active_hunk = hunk_index;
                        let choice = match side {
                            DiffSide::Buffer => HunkChoice::Buffer,
                            DiffSide::Disk => HunkChoice::Disk,
                        };
                        self.model.set_decision(hunk_index, choice);
                    }
                    Some(HitTarget::HunkHeader { hunk_index }) => {
                        self.notice = None;
                        self.active_hunk = hunk_index;
                    }
                    Some(HitTarget::FoldBar { fold_id }) => {
                        self.notice = None;
                        self.active_fold = Some(fold_id);
                        self.toggle_fold(fold_id, width, height);
                    }
                    None => {}
                }
                MergeAction::Stay
            }
            MouseEventKind::Down(MouseButton::Right) => {
                let scroll = self.scroll;
                let hit =
                    self.ensure_layout(width)
                        .hit_test(mouse.column, mouse.row, scroll, height);
                match hit {
                    Some(HitTarget::HunkSide { hunk_index, .. })
                    | Some(HitTarget::HunkHeader { hunk_index }) => {
                        self.notice = None;
                        self.active_hunk = hunk_index;
                        MergeAction::OpenHunkMenu {
                            hunk_index,
                            current: self.model.decision(hunk_index),
                            anchor: (mouse.column, mouse.row),
                        }
                    }
                    Some(HitTarget::FoldBar { .. }) | None => MergeAction::Stay,
                }
            }
            _ => MergeAction::Stay,
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        width: u16,
        height: u16,
    ) -> MergeAction {
        self.notice = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if alt {
            return MergeAction::Stay;
        }
        if ctrl {
            return match key.code {
                // Ignore Ctrl-Shift-S so the Save As shortcut never silently
                // overwrites the existing merge target.
                KeyCode::Char('s') if !shift => self.try_apply(true, width, height),
                _ => MergeAction::Stay,
            };
        }
        match key.code {
            KeyCode::Esc => MergeAction::Cancel,
            KeyCode::Tab | KeyCode::Char('n') => {
                self.step_hunk(true, width, height);
                MergeAction::Stay
            }
            KeyCode::BackTab | KeyCode::Char('p') => {
                self.step_hunk(false, width, height);
                MergeAction::Stay
            }
            KeyCode::Char('1') => {
                self.decide_active(HunkChoice::Buffer);
                MergeAction::Stay
            }
            KeyCode::Char('2') => {
                self.decide_active(HunkChoice::Disk);
                MergeAction::Stay
            }
            KeyCode::Char('3') => {
                self.decide_active(HunkChoice::BothBufferFirst);
                MergeAction::Stay
            }
            KeyCode::Char('4') => {
                self.decide_active(HunkChoice::BothDiskFirst);
                MergeAction::Stay
            }
            KeyCode::Char('!') => {
                self.model.set_all(HunkChoice::Buffer);
                MergeAction::Stay
            }
            KeyCode::Char('@') => {
                self.model.set_all(HunkChoice::Disk);
                MergeAction::Stay
            }
            KeyCode::Char(']') => {
                self.step_fold(true, width, height);
                MergeAction::Stay
            }
            KeyCode::Char('[') => {
                self.step_fold(false, width, height);
                MergeAction::Stay
            }
            KeyCode::Char('f') => {
                self.toggle_active_fold(width, height);
                MergeAction::Stay
            }
            KeyCode::Char('F') => {
                if self.model.toggle_all_folds() {
                    self.needs_initial_scroll = false;
                    let active = self.active_hunk;
                    self.invalidate_layout();
                    let layout = self.ensure_layout(width);
                    self.scroll = layout.scroll_for_hunk(active, 0, height);
                }
                MergeAction::Stay
            }
            KeyCode::Up => {
                self.scroll_by(-1, width, height);
                MergeAction::Stay
            }
            KeyCode::Down => {
                self.scroll_by(1, width, height);
                MergeAction::Stay
            }
            KeyCode::PageUp => {
                let page = i32::from(self.ensure_layout(width).body_height(height).max(1));
                self.scroll_by(-page, width, height);
                MergeAction::Stay
            }
            KeyCode::PageDown => {
                let page = i32::from(self.ensure_layout(width).body_height(height).max(1));
                self.scroll_by(page, width, height);
                MergeAction::Stay
            }
            KeyCode::Home => {
                self.needs_initial_scroll = false;
                self.scroll = 0;
                MergeAction::Stay
            }
            KeyCode::End => {
                self.needs_initial_scroll = false;
                self.scroll = self.ensure_layout(width).max_scroll(height);
                MergeAction::Stay
            }
            KeyCode::Enter | KeyCode::Char('P') => self.try_enter_preview(width, height),
            KeyCode::Char('a' | 'A') => self.try_apply(false, width, height),
            _ => MergeAction::Stay,
        }
    }

    fn decide_active(
        &mut self,
        choice: HunkChoice,
    ) {
        self.model.set_decision(self.active_hunk, choice);
    }

    fn step_hunk(
        &mut self,
        forward: bool,
        width: u16,
        height: u16,
    ) {
        let count = self.model.hunk_count();
        if count == 0 {
            return;
        }
        self.needs_initial_scroll = false;
        self.active_hunk = if forward {
            (self.active_hunk + 1) % count
        } else {
            (self.active_hunk + count - 1) % count
        };
        let active = self.active_hunk;
        let scroll = self.scroll;
        self.scroll = self
            .ensure_layout(width)
            .scroll_for_hunk(active, scroll, height);
    }

    fn scroll_by(
        &mut self,
        delta: i32,
        width: u16,
        height: u16,
    ) {
        self.needs_initial_scroll = false;
        let max_scroll = self.ensure_layout(width).max_scroll(height);
        if delta < 0 {
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs() as usize);
        } else {
            self.scroll = self.scroll.saturating_add(delta as usize).min(max_scroll);
        }
    }

    fn step_fold(
        &mut self,
        forward: bool,
        width: u16,
        height: u16,
    ) {
        let count = self.model.folds.len();
        if count == 0 {
            return;
        }
        self.needs_initial_scroll = false;
        let next = match self.active_fold {
            Some(cur) if forward => (cur + 1) % count,
            Some(cur) => (cur + count - 1) % count,
            None => 0,
        };
        self.active_fold = Some(next);
        let scroll = self.scroll;
        self.scroll = self
            .ensure_layout(width)
            .scroll_for_fold(next, scroll, height);
    }

    fn toggle_active_fold(
        &mut self,
        width: u16,
        height: u16,
    ) {
        let Some(fold_id) = self.active_fold else {
            return;
        };
        self.toggle_fold(fold_id, width, height);
    }

    fn toggle_fold(
        &mut self,
        fold_id: usize,
        width: u16,
        height: u16,
    ) {
        self.needs_initial_scroll = false;
        let scroll = self.scroll;
        let old_row = self.ensure_layout(width).fold_row.get(fold_id).copied();
        let body = usize::from(self.ensure_layout(width).body_height(height));
        let screen_offset = old_row
            .and_then(|r| (r >= scroll && r < scroll.saturating_add(body)).then(|| r - scroll));
        if self.model.toggle_fold(fold_id) {
            self.invalidate_layout();
            let layout = self.ensure_layout(width);
            let max_scroll = layout.max_scroll(height);
            if let (Some(new_row), Some(offset)) =
                (layout.fold_row.get(fold_id).copied(), screen_offset)
            {
                self.scroll = new_row.saturating_sub(offset).min(max_scroll);
            } else {
                self.scroll = layout.scroll_for_fold(fold_id, scroll, height);
            }
        }
    }

    fn try_enter_preview(
        &mut self,
        width: u16,
        height: u16,
    ) -> MergeAction {
        if let Some(merged_text) = self.model.try_merge(self.tab_newline) {
            return MergeAction::EnterPreview { merged_text };
        }
        self.focus_next_undecided(width, height, "previewing")
    }

    fn try_apply(
        &mut self,
        save: bool,
        width: u16,
        height: u16,
    ) -> MergeAction {
        if let Some(text) = self.model.try_merge(self.tab_newline) {
            return if save {
                MergeAction::ApplyAndSave {
                    text,
                    path: self.target_path.clone(),
                    confirmed_disk: self.disk_snapshot.clone(),
                    format_status: MergeFormatStatus::Pending,
                }
            } else {
                MergeAction::ApplyToBuffer { text }
            };
        }
        self.focus_next_undecided(width, height, "applying")
    }

    fn focus_next_undecided(
        &mut self,
        width: u16,
        height: u16,
        verb: &str,
    ) -> MergeAction {
        let remaining = self.model.undecided_count();
        if let Some(next) = self.model.next_undecided(self.active_hunk) {
            self.needs_initial_scroll = false;
            self.active_hunk = next;
            let scroll = self.scroll;
            self.scroll = self
                .ensure_layout(width)
                .scroll_for_hunk(next, scroll, height);
        }
        let noun = if remaining == 1 { "hunk" } else { "hunks" };
        self.notice = Some(format!(
            " {remaining} undecided {noun} remaining -- choose 1-4 before {verb}"
        ));
        MergeAction::Stay
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crop::Rope;

    use super::MergeAction;
    use super::MergeEditor;
    use crate::tabs::TabId;
    use crate::terminal::event::KeyCode;
    use crate::terminal::event::KeyEvent;
    use crate::terminal::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn undecided_hunks_block_apply_and_jump_to_undecided_hunk() {
        let mut editor = MergeEditor::open(
            TabId::for_test(1),
            PathBuf::from("notes.md"),
            "\n",
            Rope::from("a\nold1\nb\nold2\nc\n"),
            None,
            "a\nnew1\nb\nnew2\nc\n".into(),
        );
        // Decide hunk 0, leave hunk 1 undecided.
        assert_eq!(
            editor.handle_key(key(KeyCode::Char('2')), 100, 24),
            MergeAction::Stay
        );
        assert_eq!(
            editor.handle_key(
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
                100,
                24
            ),
            MergeAction::Stay
        );
        let view = editor.view(100, 24);
        assert_eq!(view.active_hunk, 1);
        assert_eq!(view.undecided_count, 1);
        assert!(view.notice.unwrap().contains("1 undecided hunk"));

        // Decide hunk 1 as Buffer, then Apply & Save succeeds.
        assert_eq!(
            editor.handle_key(key(KeyCode::Char('1')), 100, 24),
            MergeAction::Stay
        );
        let action = editor.handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            100,
            24,
        );
        assert_eq!(
            action,
            MergeAction::ApplyAndSave {
                text: "a\nnew1\nb\nold2\nc\n".into(),
                path: PathBuf::from("notes.md"),
                confirmed_disk: "a\nnew1\nb\nnew2\nc\n".into(),
                format_status: super::MergeFormatStatus::Pending,
            }
        );
    }

    #[test]
    fn keyboard_navigation_bulk_choices_and_folds_work() {
        let mut buf = String::new();
        for i in 1..=20 {
            buf.push_str(&format!("line {i}\n"));
        }
        buf.push_str("old\n");
        let disk = buf.replace("old\n", "new\n");
        let mut editor = MergeEditor::open(
            TabId::for_test(1),
            PathBuf::from("notes.md"),
            "\n",
            Rope::from(buf.as_str()),
            None,
            disk,
        );
        let before_rows = editor.view(100, 24).layout.rows.len();
        editor.handle_key(key(KeyCode::Char('f')), 100, 24);
        let expanded_rows = editor.view(100, 24).layout.rows.len();
        assert!(expanded_rows > before_rows);

        editor.handle_key(key(KeyCode::Char('f')), 100, 24);
        assert_eq!(editor.view(100, 24).layout.rows.len(), before_rows);

        editor.handle_key(key(KeyCode::Char('3')), 100, 24);
        let action = editor.handle_key(key(KeyCode::Char('a')), 100, 24);
        match action {
            MergeAction::ApplyToBuffer { text } => {
                assert!(text.ends_with("old\nnew\n"));
            }
            other => panic!("expected ApplyToBuffer, got {other:?}"),
        }
    }

    #[test]
    fn initial_view_scrolls_first_hunk_into_view_and_navigation_reuses_layout() {
        let long_prefix = format!("{}\n{}\n", "x".repeat(120), "y".repeat(120));
        let buf = format!("{long_prefix}old1\nmid\nold2\n");
        let disk = format!("{long_prefix}new1\nmid\nnew2\n");
        let mut editor = MergeEditor::open(
            TabId::for_test(1),
            PathBuf::from("notes.md"),
            "\n",
            Rope::from(buf.as_str()),
            None,
            disk,
        );
        // Short viewport where wrapped prefix would otherwise push hunk 0
        // off-screen.
        let view = editor.view(80, 7);
        let body = usize::from(view.layout.body_height(7));
        let first_hunk_row = view.layout.hunk_first_row[0];
        assert!(first_hunk_row >= view.scroll && first_hunk_row < view.scroll + body);

        let initial_version = editor.layout_version;
        editor.handle_key(key(KeyCode::Tab), 80, 7);
        editor.handle_key(key(KeyCode::Char('1')), 80, 7);
        editor.handle_key(key(KeyCode::BackTab), 80, 7);
        assert_eq!(editor.layout_version, initial_version);
    }

    #[test]
    fn ctrl_shift_s_does_not_save_and_bracket_keys_target_individual_folds() {
        let mut buf = String::new();
        for i in 1..=10 {
            buf.push_str(&format!("top {i}\n"));
        }
        buf.push_str("old\n");
        for i in 1..=10 {
            buf.push_str(&format!("bot {i}\n"));
        }
        let disk = buf.replace("old\n", "new\n");
        let mut editor = MergeEditor::open(
            TabId::for_test(1),
            PathBuf::from("notes.md"),
            "\n",
            Rope::from(buf.as_str()),
            None,
            disk,
        );
        // Decide the only hunk, then verify Ctrl-Shift-S is ignored.
        editor.handle_key(key(KeyCode::Char('2')), 100, 40);
        let shift_save = editor.handle_key(
            KeyEvent::new(
                KeyCode::Char('S'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            100,
            40,
        );
        assert_eq!(shift_save, MergeAction::Stay);

        // Even when both folds fit on one tall screen (max_scroll == 0), `]`
        // selects the second fold and `f` toggles only it.
        assert_eq!(editor.view(100, 40).active_fold, Some(0));
        editor.handle_key(key(KeyCode::Char(']')), 100, 40);
        assert_eq!(editor.view(100, 40).active_fold, Some(1));
        editor.handle_key(key(KeyCode::Char('f')), 100, 40);
        assert!(!editor.model.is_fold_expanded(0));
        assert!(editor.model.is_fold_expanded(1));

        // Toggling an offscreen fold above the current scroll offset must not
        // underflow or panic, and brings the toggled fold into view.
        editor.handle_key(key(KeyCode::Char('F')), 80, 8);
        editor.handle_key(key(KeyCode::End), 80, 8);
        editor.handle_key(key(KeyCode::Char('[')), 80, 8); // back to fold 0
        editor.handle_key(key(KeyCode::End), 80, 8); // scroll below fold 0
        editor.handle_key(key(KeyCode::Char('f')), 80, 8);

        // Resizing from side-by-side to unified keeps the active hunk visible.
        let wide_view = editor.view(100, 10);
        let wide_body = usize::from(wide_view.layout.body_height(10));
        let wide_hunk = wide_view.layout.hunk_first_row[0];
        if !(wide_hunk >= wide_view.scroll && wide_hunk < wide_view.scroll + wide_body) {
            editor.handle_key(key(KeyCode::Tab), 100, 10);
        }
        let narrow_view = editor.view(60, 10);
        let narrow_body = usize::from(narrow_view.layout.body_height(10));
        let narrow_hunk = narrow_view.layout.hunk_first_row[narrow_view.active_hunk];
        assert!(
            narrow_hunk >= narrow_view.scroll && narrow_hunk < narrow_view.scroll + narrow_body
        );

        // Decreasing height without changing width also keeps the visible
        // active hunk in view.
        let shorter = editor.view(60, 6);
        let shorter_body = usize::from(shorter.layout.body_height(6));
        let shorter_hunk = shorter.layout.hunk_first_row[shorter.active_hunk];
        assert!(shorter_hunk >= shorter.scroll && shorter_hunk < shorter.scroll + shorter_body);
    }

    #[test]
    fn mouse_clicks_select_sides_open_menu_toggle_folds_and_scroll() {
        use super::HunkChoice;
        use super::HunkDecision;
        use super::LayoutMode;
        use crate::terminal::event::MouseButton;
        use crate::terminal::event::MouseEvent;
        use crate::terminal::event::MouseEventKind;

        let mut buf = String::new();
        for i in 1..=12 {
            buf.push_str(&format!("line {i}\n"));
        }
        buf.push_str("buffer hunk\n");
        let disk = buf.replace("buffer hunk\n", "disk hunk\n");
        let mut editor = MergeEditor::open(
            TabId::for_test(9),
            PathBuf::from("mouse.md"),
            "\n",
            Rope::from(buf.as_str()),
            None,
            disk,
        );

        let view = editor.view(100, 24);
        let LayoutMode::SideBySide { divider_x, .. } = view.layout.mode else {
            panic!("expected side-by-side");
        };
        let header_rows = view.layout.header_rows(24);
        let scroll = view.scroll;
        let fold_y = header_rows + (view.layout.fold_row[0] - scroll) as u16;
        let hunk_line_y = header_rows + (view.layout.hunk_first_row[0] + 1 - scroll) as u16;

        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // Left-click right pane selects Disk.
        let res = editor.handle_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                divider_x + 4,
                hunk_line_y,
            ),
            100,
            24,
        );
        assert_eq!(res, MergeAction::Stay);
        assert_eq!(
            editor.model.decision(0),
            HunkDecision::Decided(HunkChoice::Disk)
        );

        // Right-click left pane requests the 4-option hunk menu with current
        // decision reflected.
        let res = editor.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), 4, hunk_line_y),
            100,
            24,
        );
        assert_eq!(
            res,
            MergeAction::OpenHunkMenu {
                hunk_index: 0,
                current: HunkDecision::Decided(HunkChoice::Disk),
                anchor: (4, hunk_line_y),
            }
        );

        // Left-click fold bar expands it anchored in place.
        assert!(!editor.model.is_fold_expanded(0));
        editor.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 5, fold_y),
            100,
            24,
        );
        assert!(editor.model.is_fold_expanded(0));

        // Scroll wheel up moves toward the top; scroll wheel down advances
        // back.
        let before = editor.view(100, 12).scroll;
        assert!(before > 0);
        editor.handle_mouse(mouse(MouseEventKind::ScrollUp, 5, 5), 100, 12);
        let after_up = editor.view(100, 12).scroll;
        assert!(after_up < before);
        editor.handle_mouse(mouse(MouseEventKind::ScrollDown, 5, 5), 100, 12);
        assert!(editor.view(100, 12).scroll > after_up);
    }

    #[test]
    fn preview_paging_accounts_for_scaled_heading_rows() {
        use crate::layout::ProseMode;
        use crate::layout::View;
        use crate::selection::Selection;
        use crate::theme::DEFAULT_THEME;

        let mut disk = String::from("# Big Heading\n\n");
        for i in 1..=12 {
            disk.push_str(&format!("line {i}\n"));
        }
        let mut editor = MergeEditor::open(
            TabId::for_test(11),
            PathBuf::from("scaled.md"),
            "\n",
            Rope::from("old\n"),
            None,
            disk.clone(),
        );
        editor.enter_preview(disk, false, None);
        let view = View {
            width: 80,
            height: 6,
            kitty: true,
            explicit_width: false,
            prose: ProseMode::FullWidth,
        };
        let preview = editor.preview().unwrap();
        let window =
            view.window_with_state(&preview.rope, &preview.tree, 0, None, &preview.details_open);
        let page = view.page_with_gutter(
            &window,
            &preview.tree,
            None,
            Selection::at(usize::MAX),
            crate::find::Highlights::default(),
            None,
            None,
            None,
            &DEFAULT_THEME,
            0,
        );
        // Row 0 is H1 with scale 3 in Kitty mode, so only 4 logical rows fit
        // in 6 terminal cells (scale 3 + 1 + 1 + 1 = 6).
        assert_eq!(page.rows[0].scale, 3);
        let visible_first = page.visible(0, 6).count();
        assert_eq!(visible_first, 4);

        editor.handle_preview_key(key(KeyCode::PageDown), &page, 0, 6);
        let super::PreviewScroll::At(down_anchor) = editor.preview().unwrap().scroll else {
            panic!("expected anchor after PageDown");
        };
        let after_down = page.resolve(down_anchor);
        assert_eq!(after_down, visible_first);

        editor.handle_preview_key(key(KeyCode::PageUp), &page, after_down, 6);
        let super::PreviewScroll::At(up_anchor) = editor.preview().unwrap().scroll else {
            panic!("expected anchor after PageUp");
        };
        let after_up = page.resolve(up_anchor);
        assert_eq!(after_up, 0);
    }
}
