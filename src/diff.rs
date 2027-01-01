//! Line-level diff computation and debounced background diff worker for the
//! sidebar gutter.
//!
//! # Design Policy
//!
//! - **Debounced background work without generation tracking**: Edits arm or
//!   push back a [`DIFF_DEBOUNCE`] timer on the UI thread and do not delegate
//!   work until the timer expires. Once due, the editor clones `O(1)`
//!   [`crop::Rope`] snapshots to a single FIFO background worker thread
//!   (`md-edit-diff`) and applies completed [`DiffResponse`]s immediately on
//!   arrival.
//! - **Worker-owned Git `HEAD` cache, refreshed only on document refresh**: The
//!   worker thread owns the per-tab Git `HEAD` baseline map (`HashMap<TabId,
//!   Option<Rope>>`). It probes `git cat-file blob HEAD:./<file>` on initial
//!   load, `Save As` to a new path, or `Ctrl-R` reload, and intentionally does
//!   not poll `.git/HEAD` or refs between explicit refreshes.
//! - **Trusted-local-file / reasonable-document posture**: Matching
//!   `ARCHITECTURE.md`, `git cat-file blob` runs directly on the background
//!   worker thread via `Command::output()` (with `GIT_OPTIONAL_LOCKS=0`,
//!   `GIT_NO_LAZY_FETCH=1`, and `GIT_TERMINAL_PROMPT=0` to avoid common Git
//!   stalls) without a nested timeout-supervisor thread or artificial
//!   blob-byte/line-count caps.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crop::Rope;
use imara_diff::Algorithm;
use imara_diff::Diff;
use imara_diff::InternedInput;
use imara_diff::TokenSource;

use crate::document::Document;
use crate::tabs::TabId;

/// Delay after an edit or load before delegating diff computation to the
/// background worker thread.
pub const DIFF_DEBOUNCE: Duration = Duration::from_millis(150);

/// Repository-selection environment variables cleared when spawning `git` so
/// discovery starts at the opened file's directory rather than an inherited
/// outer repository or hook environment.
const GIT_REPO_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_SUPER_PREFIX",
];

/// Sidebar diff indicator for a displayed source line or collapsed range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffMark {
    /// Line was added (`+`, green).
    Added,
    /// Line was modified (`~`, yellow).
    Modified,
    /// One or more lines were deleted at this position (`-`, red).
    Deleted,
}

impl DiffMark {
    /// Returns the single-cell sidebar symbol for this diff state.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Added => "+",
            Self::Modified => "~",
            Self::Deleted => "-",
        }
    }
}

/// Per-line diff markers indexed by 0-based source line number.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineDiff {
    marks: Vec<Option<DiffMark>>,
}

impl LineDiff {
    /// Creates a clean diff with `line_count` unmarked lines.
    #[cfg(test)]
    pub fn empty(line_count: usize) -> Self {
        Self {
            marks: vec![None; line_count],
        }
    }

    /// Returns the diff marker for 0-based `line`, if any.
    #[cfg(test)]
    pub fn mark_at(
        &self,
        line: usize,
    ) -> Option<DiffMark> {
        self.marks.get(line).copied().flatten()
    }

    /// Aggregates diff markers across the inclusive 0-based source line range
    /// `start_line..=end_line` (for collapsed blocks and multiline spans).
    ///
    /// Returns `Added` when all changed lines in the range are additions,
    /// `Deleted` when all changed lines are deletions, and `Modified` when any
    /// line is modified or both additions and deletions appear in the range.
    pub fn range_mark(
        &self,
        start_line: usize,
        end_line: usize,
    ) -> Option<DiffMark> {
        if self.marks.is_empty() || start_line > end_line {
            return None;
        }
        let end = end_line.min(self.marks.len() - 1);
        if start_line > end {
            return None;
        }
        let mut combined: Option<DiffMark> = None;
        for &slot in &self.marks[start_line..=end] {
            let Some(mark) = slot else {
                continue;
            };
            combined = match (combined, mark) {
                (None, m) => Some(m),
                (Some(a), b) if a == b => Some(a),
                _ => return Some(DiffMark::Modified),
            };
        }
        combined
    }
}

/// Per-tab diff state holding the last applied [`LineDiff`] and debounce timer.
pub struct TabDiff {
    observed_revision: Option<u64>,
    debounce_due: Option<Instant>,
    refresh_baseline: bool,
    current_diff: LineDiff,
}

impl Default for TabDiff {
    fn default() -> Self {
        Self {
            observed_revision: None,
            debounce_due: None,
            refresh_baseline: true,
            current_diff: LineDiff::default(),
        }
    }
}

impl TabDiff {
    /// Returns the most recently applied diff markers for immediate rendering.
    pub fn current(&self) -> &LineDiff {
        &self.current_diff
    }

    /// Returns when the next debounced background diff job becomes due, if any.
    pub fn debounce_deadline(&self) -> Option<Instant> {
        self.debounce_due
    }

    /// Clears displayed diff markers and marks the tab's Git `HEAD` baseline
    /// for refresh on the next debounced background run (called on `Ctrl-R`
    /// reload or `Save As` to a new path).
    pub fn invalidate_baseline(&mut self) {
        self.refresh_baseline = true;
        self.observed_revision = None;
        self.debounce_due = None;
        self.current_diff = LineDiff::default();
    }

    /// Records the document's current revision and arms or pushes back the
    /// debounce timer when the document has changed. Does not perform I/O,
    /// diffing, or rope comparisons.
    pub fn observe(
        &mut self,
        document: &Document,
        now: Instant,
    ) {
        let rev = document.revision();
        if self.observed_revision != Some(rev) {
            self.observed_revision = Some(rev);
            self.debounce_due = Some(now + DIFF_DEBOUNCE);
        }
    }

    /// If the debounce timer has elapsed, consumes it and produces a
    /// [`DiffRequest`] to delegate to [`DiffWorker`].
    pub fn take_due_request(
        &mut self,
        tab_id: TabId,
        path: Option<&Path>,
        document: &Document,
        now: Instant,
    ) -> Option<DiffRequest> {
        let due = self.debounce_due?;
        if due > now {
            return None;
        }
        self.debounce_due = None;
        let refresh_baseline = std::mem::take(&mut self.refresh_baseline);
        Some(DiffRequest {
            target: DiffTarget::Tab(tab_id),
            path: path.map(Path::to_path_buf),
            refresh_baseline,
            clean: document.clean_text().clone(),
            current: document.text.clone(),
        })
    }

    /// Applies a completed background [`DiffResponse`] immediately.
    pub fn apply_response(
        &mut self,
        response: DiffResponse,
    ) {
        self.current_diff = response.diff;
    }
}

/// Destination for a background diff job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffTarget {
    Tab(TabId),
    MergePreview(u64),
}

/// Snapshot delegated to [`DiffWorker`] after the debounce timer expires or
/// when entering Stage 2 merge preview.
pub struct DiffRequest {
    target: DiffTarget,
    path: Option<PathBuf>,
    refresh_baseline: bool,
    clean: Rope,
    current: Rope,
}

/// Completed diff result returned by [`DiffWorker`].
pub struct DiffResponse {
    pub target: DiffTarget,
    pub diff: LineDiff,
}

#[derive(Default)]
struct WorkerQueue {
    pending: VecDeque<DiffRequest>,
    ready: Vec<DiffResponse>,
    evict_tabs: Vec<TabId>,
    preview_generation: u64,
    working: bool,
    shutdown: bool,
}

struct WorkerHandle {
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
}

impl WorkerHandle {
    fn spawn() -> Option<Self> {
        let queue = Arc::new((Mutex::new(WorkerQueue::default()), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        thread::Builder::new()
            .name("md-edit-diff".into())
            .spawn(move || {
                let (lock, cvar) = &*worker_queue;
                let mut baselines: HashMap<TabId, Option<Rope>> = HashMap::new();
                loop {
                    let req = {
                        let Ok(mut state) = lock.lock() else {
                            return;
                        };
                        loop {
                            for tab_id in state.evict_tabs.drain(..) {
                                baselines.remove(&tab_id);
                            }
                            if state.shutdown {
                                return;
                            }
                            if let Some(next) = state.pending.pop_front() {
                                state.working = true;
                                break next;
                            }
                            state = match cvar.wait(state) {
                                Ok(guard) => guard,
                                Err(_) => return,
                            };
                        }
                    };
                    let response = execute_request(&mut baselines, req);
                    if let Ok(mut state) = lock.lock() {
                        let mut discarded = false;
                        for tab_id in state.evict_tabs.drain(..) {
                            baselines.remove(&tab_id);
                            if response.target == DiffTarget::Tab(tab_id) {
                                discarded = true;
                            }
                        }
                        if let DiffTarget::MergePreview(generation) = response.target
                            && generation != state.preview_generation
                        {
                            discarded = true;
                        }
                        if !state.shutdown && !discarded {
                            state.ready.push(response);
                        }
                        state.working = false;
                    }
                }
            })
            .ok()?;
        Some(Self { queue })
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            state.pending.clear();
            state.ready.clear();
            cvar.notify_all();
        }
    }
}

/// Lazily spawned FIFO background worker that caches per-tab Git `HEAD`
/// baselines and runs `imara-diff` computations off the UI thread.
#[derive(Default)]
pub struct DiffWorker {
    handle: Option<WorkerHandle>,
    next_preview_generation: u64,
}

impl DiffWorker {
    /// Queues `request` on the background worker, coalescing any queued
    /// (not yet started) request for the same tab. Degrades gracefully by
    /// dropping the request if the background thread cannot be spawned.
    pub fn submit(
        &mut self,
        request: DiffRequest,
    ) {
        if self.handle.is_none() {
            self.handle = WorkerHandle::spawn();
        }
        let Some(handle) = &self.handle else {
            return;
        };
        let (lock, cvar) = &*handle.queue;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        if let Some(existing) = state
            .pending
            .iter_mut()
            .find(|pending| pending.target == request.target)
        {
            let refresh = existing.refresh_baseline || request.refresh_baseline;
            *existing = request;
            existing.refresh_baseline = refresh;
        } else {
            state.pending.push_back(request);
        }
        cvar.notify_one();
    }

    /// Queues a background buffer-vs-preview diff for Stage 2 merge preview,
    /// replacing any queued or completed preview diff from an earlier
    /// generation. Returns a strictly monotonic generation ID unique across
    /// merge sessions.
    pub fn submit_preview(
        &mut self,
        baseline: Rope,
        current: Rope,
    ) -> u64 {
        self.next_preview_generation = self.next_preview_generation.wrapping_add(1).max(1);
        let generation = self.next_preview_generation;
        if self.handle.is_none() {
            self.handle = WorkerHandle::spawn();
        }
        let Some(handle) = &self.handle else {
            return generation;
        };
        let (lock, cvar) = &*handle.queue;
        let Ok(mut state) = lock.lock() else {
            return generation;
        };
        state.preview_generation = generation;
        state
            .pending
            .retain(|req| !matches!(req.target, DiffTarget::MergePreview(_)));
        state
            .ready
            .retain(|resp| !matches!(resp.target, DiffTarget::MergePreview(_)));
        state.pending.push_back(DiffRequest {
            target: DiffTarget::MergePreview(generation),
            path: None,
            refresh_baseline: false,
            clean: baseline,
            current,
        });
        cvar.notify_one();
        generation
    }

    /// Discards any queued, in-flight, or uncollected Stage 2 merge preview
    /// diff.
    pub fn cancel_preview(&mut self) {
        self.next_preview_generation = self.next_preview_generation.wrapping_add(1).max(1);
        let invalidation = self.next_preview_generation;
        let Some(handle) = &self.handle else {
            return;
        };
        let (lock, cvar) = &*handle.queue;
        if let Ok(mut state) = lock.lock() {
            state.preview_generation = invalidation;
            state
                .pending
                .retain(|req| !matches!(req.target, DiffTarget::MergePreview(_)));
            state
                .ready
                .retain(|resp| !matches!(resp.target, DiffTarget::MergePreview(_)));
            cvar.notify_one();
        }
    }

    /// Discards queued requests, uncollected responses, and any cached Git
    /// baseline for `tab_id` (called when closing, replacing, reloading, or
    /// Save-As-ing a tab).
    pub fn cancel_tab(
        &mut self,
        tab_id: TabId,
    ) {
        let Some(handle) = &self.handle else {
            return;
        };
        let (lock, cvar) = &*handle.queue;
        if let Ok(mut state) = lock.lock() {
            state
                .pending
                .retain(|req| req.target != DiffTarget::Tab(tab_id));
            state
                .ready
                .retain(|resp| resp.target != DiffTarget::Tab(tab_id));
            state.evict_tabs.push(tab_id);
            cvar.notify_one();
        }
    }

    /// Returns `true` when at least one completed [`DiffResponse`] is ready to
    /// apply.
    pub fn has_ready(&self) -> bool {
        self.handle
            .as_ref()
            .and_then(|handle| handle.queue.0.lock().ok())
            .is_some_and(|state| !state.ready.is_empty())
    }

    /// Returns `true` when the background worker has queued, in-flight, or
    /// uncollected completed work.
    pub fn has_pending(&self) -> bool {
        self.handle
            .as_ref()
            .and_then(|handle| handle.queue.0.lock().ok())
            .is_some_and(|state| {
                state.working || !state.pending.is_empty() || !state.ready.is_empty()
            })
    }

    /// Drains all completed [`DiffResponse`]s for immediate application.
    pub fn take_ready(&mut self) -> Vec<DiffResponse> {
        let mut out = Vec::new();
        if let Some(handle) = &self.handle
            && let Ok(mut state) = handle.queue.0.lock()
        {
            out.append(&mut state.ready);
        }
        out
    }
}

fn execute_request(
    baselines: &mut HashMap<TabId, Option<Rope>>,
    req: DiffRequest,
) -> DiffResponse {
    let diff = match req.target {
        DiffTarget::Tab(tab_id) => {
            if req.refresh_baseline || !baselines.contains_key(&tab_id) {
                let head = req
                    .path
                    .as_deref()
                    .and_then(load_git_head)
                    .map(|content| Rope::from(content.as_str()));
                baselines.insert(tab_id, head);
            }
            let baseline = baselines
                .get(&tab_id)
                .and_then(Option::as_ref)
                .unwrap_or(&req.clean);
            diff_ropes(baseline, &req.current)
        }
        DiffTarget::MergePreview(_) => diff_ropes(&req.clean, &req.current),
    };
    DiffResponse {
        target: req.target,
        diff,
    }
}

/// Loads the committed `HEAD` blob contents of `path` using `git cat-file
/// blob`, returning `None` when `git` is unavailable, `path` is outside a
/// repository, or `HEAD` does not contain a UTF-8 blob at that path (for
/// example, untracked files or tree entries).
///
/// Existing paths (including symlinks) are canonicalized first so a document
/// opened through a symlink compares against the committed contents of its
/// target file rather than the symlink's stored link path.
pub fn load_git_head(path: &Path) -> Option<String> {
    let resolved = resolve_git_target_path(path)?;
    let file_name = resolved.file_name()?;
    let work_dir = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !work_dir.is_dir() || !has_enclosing_git_dir(work_dir) {
        return None;
    }
    let mut spec = OsString::from("HEAD:./");
    spec.push(file_name);
    let mut cmd = Command::new("git");
    for var in GIT_REPO_ENV_VARS {
        cmd.env_remove(var);
    }
    let output = cmd
        .arg("-C")
        .arg(work_dir)
        .arg("cat-file")
        .arg("blob")
        .arg(&spec)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn has_enclosing_git_dir(dir: &Path) -> bool {
    dir.ancestors()
        .any(|ancestor| ancestor.join(".git").exists())
}

fn resolve_git_target_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = path.canonicalize() {
        return Some(canonical);
    }
    let file_name = path.file_name()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return None;
    }
    let work_dir = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    Some(work_dir.join(file_name))
}

/// Strips a trailing `\r\n` or `\n` line terminator while preserving any
/// standalone trailing `\r` that is not paired with `\n`.
fn strip_line_ending(line: &[u8]) -> &[u8] {
    if let Some(without_lf) = line.strip_suffix(b"\n") {
        without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
    } else {
        line
    }
}

fn rope_ends_with_lf(rope: &Rope) -> bool {
    let len = rope.byte_len();
    len > 0 && rope.byte(len - 1) == b'\n'
}

struct RopeLines<'a>(&'a Rope);

struct RopeLinesIter<'a>(crop::iter::RawLines<'a>);

impl<'a> Iterator for RopeLinesIter<'a> {
    type Item = Cow<'a, [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        let slice = self.0.next()?;
        let mut chunks = slice.chunks();
        if let Some(first) = chunks.next()
            && first.len() == slice.byte_len()
        {
            return Some(Cow::Borrowed(strip_line_ending(first.as_bytes())));
        }
        let mut owned = slice.to_string().into_bytes();
        let trimmed_len = strip_line_ending(&owned).len();
        owned.truncate(trimmed_len);
        Some(Cow::Owned(owned))
    }
}

impl<'a> TokenSource for RopeLines<'a> {
    type Token = Cow<'a, [u8]>;
    type Tokenizer = RopeLinesIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        RopeLinesIter(self.0.raw_lines())
    }

    fn estimate_tokens(&self) -> u32 {
        u32::try_from(self.0.line_len()).unwrap_or(u32::MAX)
    }
}

/// Returns the number of lines yielded by [`Rope::raw_lines`].
pub(crate) fn raw_line_count(rope: &Rope) -> usize {
    rope.line_len()
}

/// Alternating unchanged or changed 0-based line ranges partitioning a
/// buffer-vs-disk comparison.
///
/// Design policy (see `ARCHITECTURE.md`):
/// - Comparison normalizes `\r\n` and `\n` line endings using [`RopeLines`],
///   matching the sidebar diff. Merged output always uses the active tab's
///   newline convention rather than preserving mixed or line-ending-only diffs.
/// - `Unchanged` segments satisfy `buffer.len() == disk.len() > 0`.
/// - `Hunk` segments satisfy `!buffer.is_empty() || !disk.is_empty()` and carry
///   dense sequential `index` values starting at `0`.
/// - All segments partition `0..raw_line_count(buffer)` and
///   `0..raw_line_count(disk)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffSegment {
    Unchanged {
        buffer: Range<usize>,
        disk: Range<usize>,
    },
    Hunk {
        index: usize,
        buffer: Range<usize>,
        disk: Range<usize>,
    },
}

/// Computes an ordered sequence of [`DiffSegment`]s partitioning `buffer` and
/// `disk` by normalized lines (`\r\n` and `\n` treated equivalently).
pub fn diff_segments(
    buffer: &Rope,
    disk: &Rope,
) -> Vec<DiffSegment> {
    let buffer_lines = raw_line_count(buffer);
    let disk_lines = raw_line_count(disk);
    if buffer == disk {
        if buffer_lines == 0 {
            return Vec::new();
        }
        return vec![DiffSegment::Unchanged {
            buffer: 0..buffer_lines,
            disk: 0..disk_lines,
        }];
    }

    let input = InternedInput::new(RopeLines(buffer), RopeLines(disk));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut segments = Vec::new();
    let mut buf_pos = 0usize;
    let mut disk_pos = 0usize;

    for (hunk_index, hunk) in diff.hunks().enumerate() {
        let b_start = hunk.before.start as usize;
        let b_end = hunk.before.end as usize;
        let d_start = hunk.after.start as usize;
        let d_end = hunk.after.end as usize;
        if b_start > buf_pos || d_start > disk_pos {
            segments.push(DiffSegment::Unchanged {
                buffer: buf_pos..b_start,
                disk: disk_pos..d_start,
            });
        }
        segments.push(DiffSegment::Hunk {
            index: hunk_index,
            buffer: b_start..b_end,
            disk: d_start..d_end,
        });
        buf_pos = b_end;
        disk_pos = d_end;
    }

    if buf_pos < buffer_lines || disk_pos < disk_lines {
        segments.push(DiffSegment::Unchanged {
            buffer: buf_pos..buffer_lines,
            disk: disk_pos..disk_lines,
        });
    }

    segments
}

const MAX_INTRALINE_TOKENS: usize = 2048;

struct StrTokens<'a>(&'a [(Range<usize>, &'a str)]);

impl<'a> TokenSource for StrTokens<'a> {
    type Token = &'a str;
    type Tokenizer = std::iter::Map<
        std::slice::Iter<'a, (Range<usize>, &'a str)>,
        fn(&'a (Range<usize>, &'a str)) -> &'a str,
    >;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().map(|(_, s)| *s)
    }

    fn estimate_tokens(&self) -> u32 {
        u32::try_from(self.0.len()).unwrap_or(u32::MAX)
    }
}

fn is_word_grapheme(grapheme: &str) -> bool {
    grapheme
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

fn is_space_grapheme(grapheme: &str) -> bool {
    grapheme == " " || grapheme == "\t"
}

fn tokenize_intraline(
    line: &str,
    max_tokens: usize,
) -> Option<Vec<(Range<usize>, &str)>> {
    use unicode_segmentation::UnicodeSegmentation;

    let mut tokens = Vec::new();
    let mut graphemes = line.grapheme_indices(true).peekable();
    while let Some((start, g)) = graphemes.next() {
        if tokens.len() >= max_tokens {
            return None;
        }
        let mut end = start + g.len();
        if is_word_grapheme(g) {
            while let Some(&(next_i, next_g)) = graphemes.peek() {
                if is_word_grapheme(next_g) {
                    end = next_i + next_g.len();
                    graphemes.next();
                } else {
                    break;
                }
            }
        } else if is_space_grapheme(g) {
            while let Some(&(next_i, next_g)) = graphemes.peek() {
                if is_space_grapheme(next_g) {
                    end = next_i + next_g.len();
                    graphemes.next();
                } else {
                    break;
                }
            }
        }
        tokens.push((start..end, &line[start..end]));
    }
    Some(tokens)
}

fn push_merged_range(
    ranges: &mut Vec<Range<usize>>,
    range: Range<usize>,
) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end >= range.start
    {
        last.end = last.end.max(range.end);
    } else {
        ranges.push(range);
    }
}

/// Computes word- and punctuation-level changed byte ranges between two paired
/// single-line strings.
///
/// Returns empty vectors when either side is empty, token counts exceed
/// [`MAX_INTRALINE_TOKENS`], or more than 60% of both lines changed (avoiding
/// noisy partial highlights on completely rewritten lines).
pub(crate) fn intraline_diff(
    left: &str,
    right: &str,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if left.is_empty() || right.is_empty() || left == right {
        return (Vec::new(), Vec::new());
    }
    let Some(left_tokens) = tokenize_intraline(left, MAX_INTRALINE_TOKENS) else {
        return (Vec::new(), Vec::new());
    };
    let Some(right_tokens) = tokenize_intraline(
        right,
        MAX_INTRALINE_TOKENS.saturating_sub(left_tokens.len()),
    ) else {
        return (Vec::new(), Vec::new());
    };
    let input = InternedInput::new(StrTokens(&left_tokens), StrTokens(&right_tokens));
    let diff = Diff::compute(Algorithm::Histogram, &input);

    let mut left_ranges = Vec::new();
    let mut right_ranges = Vec::new();
    for hunk in diff.hunks() {
        let b_start = hunk.before.start as usize;
        let b_end = hunk.before.end as usize;
        if b_start < b_end {
            push_merged_range(
                &mut left_ranges,
                left_tokens[b_start].0.start..left_tokens[b_end - 1].0.end,
            );
        }
        let a_start = hunk.after.start as usize;
        let a_end = hunk.after.end as usize;
        if a_start < a_end {
            push_merged_range(
                &mut right_ranges,
                right_tokens[a_start].0.start..right_tokens[a_end - 1].0.end,
            );
        }
    }

    let left_changed: usize = left_ranges.iter().map(|r| r.len()).sum();
    let right_changed: usize = right_ranges.iter().map(|r| r.len()).sum();
    if left_changed * 10 > left.len() * 6 && right_changed * 10 > right.len() * 6 {
        return (Vec::new(), Vec::new());
    }
    (left_ranges, right_ranges)
}

/// Computes per-line diff indicators transforming `baseline` into `current`.
///
/// Line endings (`\r\n` and `\n`) are normalized so CRLF/LF differences do not
/// mark untouched lines as modified, while standalone trailing `\r` bytes and
/// final newline additions/removals remain visible.
pub fn diff_ropes(
    baseline: &Rope,
    current: &Rope,
) -> LineDiff {
    let line_count = crate::sidebar::total_source_lines(current);
    let mut marks = vec![None; line_count];

    if baseline == current {
        return LineDiff { marks };
    }

    let input = InternedInput::new(RopeLines(baseline), RopeLines(current));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    for hunk in diff.hunks() {
        apply_hunk(
            &mut marks,
            hunk.before.start as usize..hunk.before.end as usize,
            hunk.after.start as usize..hunk.after.end as usize,
        );
    }

    if baseline.byte_len() > 0
        && current.byte_len() > 0
        && rope_ends_with_lf(baseline) != rope_ends_with_lf(current)
        && let Some(last) = marks.last_mut()
        && last.is_none()
    {
        *last = Some(if rope_ends_with_lf(current) {
            DiffMark::Added
        } else {
            DiffMark::Modified
        });
    }

    LineDiff { marks }
}

/// Convenience wrapper for diffing string slices in tests.
#[cfg(test)]
pub fn diff_lines(
    baseline: &str,
    current: &str,
) -> LineDiff {
    diff_ropes(&Rope::from(baseline), &Rope::from(current))
}

fn mark_deletion_boundary(
    marks: &mut [Option<DiffMark>],
    boundary_line: usize,
) {
    if marks.is_empty() {
        return;
    }
    let target = boundary_line.min(marks.len() - 1);
    if marks[target].is_none() {
        marks[target] = Some(DiffMark::Deleted);
    }
}

fn apply_hunk(
    marks: &mut [Option<DiffMark>],
    old_range: Range<usize>,
    new_range: Range<usize>,
) {
    let old_len = old_range.len();
    let new_len = new_range.len();
    if old_len == 0 && new_len > 0 {
        for slot in &mut marks[new_range] {
            *slot = Some(DiffMark::Added);
        }
    } else if old_len > 0 && new_len == 0 {
        mark_deletion_boundary(marks, new_range.start);
    } else if old_len > 0 && new_len > 0 {
        let modified = old_len.min(new_len);
        for slot in &mut marks[new_range.start..new_range.start + modified] {
            *slot = Some(DiffMark::Modified);
        }
        if new_len > old_len {
            for slot in &mut marks[new_range.start + modified..new_range.end] {
                *slot = Some(DiffMark::Added);
            }
        } else if old_len > new_len {
            // Preserve excess deleted lines at the boundary immediately after
            // the modified lines.
            mark_deletion_boundary(marks, new_range.end);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::process::Command;
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use crop::Rope;

    use super::DIFF_DEBOUNCE;
    use super::DiffMark;
    use super::DiffRequest;
    use super::DiffResponse;
    use super::DiffWorker;
    use super::GIT_REPO_ENV_VARS;
    use super::LineDiff;
    use super::TabDiff;
    use super::WorkerHandle;
    use super::WorkerQueue;
    use super::diff_lines;
    use super::execute_request;
    use super::load_git_head;
    use crate::document::Document;
    use crate::selection::Selection;
    use crate::tabs::TabId;

    fn wait_for_response(worker: &mut DiffWorker) -> Vec<DiffResponse> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.has_ready() {
            assert!(Instant::now() < deadline, "diff worker timed out");
            thread::sleep(Duration::from_millis(5));
        }
        worker.take_ready()
    }

    #[test]
    fn diff_lines_classifies_added_modified_deleted_and_mixed_hunks() {
        // Identical or CRLF-only differences produce no marks.
        let clean = diff_lines("a\nb\nc\n", "a\r\nb\r\nc\r\n");
        assert_eq!(clean.mark_at(0), None);
        assert_eq!(clean.mark_at(1), None);
        assert_eq!(clean.mark_at(2), None);
        assert_eq!(clean.mark_at(3), None);

        // Pure insertion in the middle.
        let inserted = diff_lines("a\nc\n", "a\nb\nc\n");
        assert_eq!(inserted.mark_at(0), None);
        assert_eq!(inserted.mark_at(1), Some(DiffMark::Added));
        assert_eq!(inserted.mark_at(2), None);
        assert_eq!(inserted.mark_at(3), None);

        // Appending a line after a trailing newline classifies as Added, not
        // Modified, and deleting that line back classifies as Deleted.
        let appended = diff_lines("a\n", "a\nb");
        assert_eq!(appended.mark_at(0), None);
        assert_eq!(appended.mark_at(1), Some(DiffMark::Added));

        let removed_back = diff_lines("a\nb", "a\n");
        assert_eq!(removed_back.mark_at(0), None);
        assert_eq!(removed_back.mark_at(1), Some(DiffMark::Deleted));

        // Adding or removing only a trailing newline is still surfaced as a
        // diff indicator while CRLF vs LF stays clean.
        let removed_nl = diff_lines("text\n", "text");
        assert_eq!(removed_nl.mark_at(0), Some(DiffMark::Modified));

        let added_nl = diff_lines("text", "text\n");
        assert_eq!(added_nl.mark_at(0), None);
        assert_eq!(added_nl.mark_at(1), Some(DiffMark::Added));

        let crlf_only = diff_lines("text\r\n", "text\n");
        assert_eq!(crlf_only.mark_at(0), None);
        assert_eq!(crlf_only.mark_at(1), None);

        // Standalone trailing CR (not paired with LF) is a real modification.
        let standalone_cr = diff_lines("text", "text\r");
        assert_eq!(standalone_cr.mark_at(0), Some(DiffMark::Modified));

        // Final newline changes are preserved even alongside unrelated edits.
        let edit_and_drop_nl = diff_lines("a\nb\n", "A\nb");
        assert_eq!(edit_and_drop_nl.mark_at(0), Some(DiffMark::Modified));
        assert_eq!(edit_and_drop_nl.mark_at(1), Some(DiffMark::Modified));

        let edit_and_add_nl = diff_lines("a\nb", "A\nb\n");
        assert_eq!(edit_and_add_nl.mark_at(0), Some(DiffMark::Modified));
        assert_eq!(edit_and_add_nl.mark_at(1), None);
        assert_eq!(edit_and_add_nl.mark_at(2), Some(DiffMark::Added));

        // Pure deletion in the middle marks the line at the deletion boundary.
        let deleted = diff_lines("a\nb\nc\n", "a\nc\n");
        assert_eq!(deleted.mark_at(0), None);
        assert_eq!(deleted.mark_at(1), Some(DiffMark::Deleted));
        assert_eq!(deleted.mark_at(2), None);

        // Pure deletion at EOF marks the trailing line.
        let deleted_eof = diff_lines("a\nb", "a");
        assert_eq!(deleted_eof.mark_at(0), Some(DiffMark::Deleted));

        // Modification replacing 1 line with 2 marks the first as Modified and
        // the extra line as Added.
        let expanded = diff_lines("a\nb\nc\n", "a\nB\nB2\nc\n");
        assert_eq!(expanded.mark_at(0), None);
        assert_eq!(expanded.mark_at(1), Some(DiffMark::Modified));
        assert_eq!(expanded.mark_at(2), Some(DiffMark::Added));
        assert_eq!(expanded.mark_at(3), None);

        // Shrinking replacement (2 old lines replaced by 1 new line) marks the
        // paired line Modified and preserves the excess deletion at the next
        // boundary line.
        let shrunk = diff_lines("a\nb\nc\nd\n", "a\nB\nd\n");
        assert_eq!(shrunk.mark_at(0), None);
        assert_eq!(shrunk.mark_at(1), Some(DiffMark::Modified));
        assert_eq!(shrunk.mark_at(2), Some(DiffMark::Deleted));
        assert_eq!(shrunk.mark_at(3), None);

        // Empty baseline to non-empty content marks content lines Added while
        // leaving the trailing empty EOF line unmarked.
        let fresh = diff_lines("", "one\ntwo\n");
        assert_eq!(fresh.mark_at(0), Some(DiffMark::Added));
        assert_eq!(fresh.mark_at(1), Some(DiffMark::Added));
        assert_eq!(fresh.mark_at(2), None);

        // Non-empty baseline cleared to empty marks line 0 Deleted.
        let cleared = diff_lines("gone\n", "");
        assert_eq!(cleared.mark_at(0), Some(DiffMark::Deleted));
    }

    #[test]
    fn range_mark_aggregates_collapsed_line_ranges() {
        let diff = diff_lines("a\nb\nc\nd\ne\n", "a\nb_added\nb\nd\ne\n");
        // Line 1 is Added (`b_added`), line 3 (`d`) is Deleted (`c` removed).
        assert_eq!(diff.mark_at(1), Some(DiffMark::Added));
        assert_eq!(diff.mark_at(3), Some(DiffMark::Deleted));

        assert_eq!(diff.range_mark(0, 0), None);
        assert_eq!(diff.range_mark(0, 2), Some(DiffMark::Added));
        assert_eq!(diff.range_mark(2, 4), Some(DiffMark::Deleted));
        assert_eq!(diff.range_mark(0, 4), Some(DiffMark::Modified));
    }

    #[test]
    fn background_diff_debounces_until_timeout_and_preserves_lazy_source() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        fs::write(&file, "line1\nline2\n").unwrap();

        let tab_id = TabId::for_test(1);
        let mut doc = Document::new("line1\nline2\n".into());
        let mut tab_diff = TabDiff::default();
        let mut worker = DiffWorker::default();
        let t0 = Instant::now();

        // Initial observe arms debounce without delegating immediately.
        tab_diff.observe(&doc, t0);
        assert_eq!(tab_diff.debounce_deadline(), Some(t0 + DIFF_DEBOUNCE));
        assert!(
            tab_diff
                .take_due_request(tab_id, Some(&file), &doc, t0 + DIFF_DEBOUNCE / 2)
                .is_none()
        );
        assert!(!worker.has_pending());

        // Edit before debounce expires pushes deadline forward without spawning
        // work.
        let t1 = t0 + Duration::from_millis(100);
        doc.replace(Selection::at(6), 6..11, "LINE2", None);
        assert!(doc.source.get().is_none());
        tab_diff.observe(&doc, t1);
        assert_eq!(tab_diff.debounce_deadline(), Some(t1 + DIFF_DEBOUNCE));
        assert!(
            tab_diff
                .take_due_request(tab_id, Some(&file), &doc, t0 + DIFF_DEBOUNCE)
                .is_none()
        );
        assert!(!worker.has_pending());

        // Once the pushed debounce deadline passes, delegate to background
        // worker and apply the result asynchronously.
        let t2 = t1 + DIFF_DEBOUNCE;
        let req = tab_diff
            .take_due_request(tab_id, Some(&file), &doc, t2)
            .expect("debounced request should be due");
        assert_eq!(tab_diff.debounce_deadline(), None);
        worker.submit(req);
        for resp in wait_for_response(&mut worker) {
            tab_diff.apply_response(resp);
        }
        assert!(doc.source.get().is_none());
        assert_eq!(tab_diff.current().mark_at(0), None);
        assert_eq!(tab_diff.current().mark_at(1), Some(DiffMark::Modified));

        // Saving updates the clean baseline and clears indicators after the
        // debounced background run.
        doc.save(&file, None).unwrap();
        let t3 = t2 + Duration::from_millis(10);
        tab_diff.observe(&doc, t3);
        let req = tab_diff
            .take_due_request(tab_id, Some(&file), &doc, t3 + DIFF_DEBOUNCE)
            .expect("save should schedule a debounced diff");
        worker.submit(req);
        for resp in wait_for_response(&mut worker) {
            tab_diff.apply_response(resp);
        }
        assert_eq!(tab_diff.current().mark_at(1), None);
    }

    #[test]
    fn load_git_head_tracks_uncommitted_changes_and_refreshes_on_invalidation() {
        match Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {}
            _ => return,
        }
        let dir = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            for var in GIT_REPO_ENV_VARS {
                cmd.env_remove(var);
            }
            let status = cmd
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("git command should run");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        let sub = dir.path().join("docs");
        fs::create_dir(&sub).unwrap();
        let tracked = sub.join("guide.md");
        let untracked = sub.join("draft.md");
        fs::write(&tracked, "one\ntwo\nthree\n").unwrap();
        fs::write(&untracked, "draft\n").unwrap();
        run_git(&["add", "docs/guide.md"]);
        run_git(&["commit", "-q", "-m", "initial"]);

        assert_eq!(
            load_git_head(&tracked).as_deref(),
            Some("one\ntwo\nthree\n")
        );
        assert_eq!(load_git_head(&untracked), None);

        // Modify on disk and verify async worker reports changes against HEAD
        // even when the buffer is clean relative to disk.
        let modified_disk = "one\nTWO\nthree\nfour\n";
        fs::write(&tracked, modified_disk).unwrap();
        let tab_id = TabId::for_test(2);
        let mut doc = Document::new(modified_disk.into());
        let mut tab_diff = TabDiff::default();
        let mut worker = DiffWorker::default();
        let t0 = Instant::now();

        tab_diff.observe(&doc, t0);
        let req = tab_diff
            .take_due_request(tab_id, Some(&tracked), &doc, t0 + DIFF_DEBOUNCE)
            .expect("request due");
        worker.submit(req);
        for resp in wait_for_response(&mut worker) {
            tab_diff.apply_response(resp);
        }
        assert_eq!(tab_diff.current().mark_at(0), None);
        assert_eq!(tab_diff.current().mark_at(1), Some(DiffMark::Modified));
        assert_eq!(tab_diff.current().mark_at(2), None);
        assert_eq!(tab_diff.current().mark_at(3), Some(DiffMark::Added));

        // Saving keeps the cached Git HEAD diff intact without re-probing.
        doc.save(&tracked, None).unwrap();
        let t1 = t0 + DIFF_DEBOUNCE * 2;
        tab_diff.observe(&doc, t1);
        let req = tab_diff
            .take_due_request(tab_id, Some(&tracked), &doc, t1 + DIFF_DEBOUNCE)
            .expect("request due");
        assert!(!req.refresh_baseline);
        worker.submit(req);
        for resp in wait_for_response(&mut worker) {
            tab_diff.apply_response(resp);
        }
        assert_eq!(tab_diff.current().mark_at(1), Some(DiffMark::Modified));
        assert_eq!(tab_diff.current().mark_at(3), Some(DiffMark::Added));

        // Explicit baseline invalidation (Ctrl-R reload / Save As) picks up a
        // new Git HEAD commit.
        run_git(&["add", "docs/guide.md"]);
        run_git(&["commit", "-q", "-m", "update guide"]);
        tab_diff.invalidate_baseline();
        worker.cancel_tab(tab_id);
        let t2 = t1 + DIFF_DEBOUNCE * 2;
        tab_diff.observe(&doc, t2);
        let req = tab_diff
            .take_due_request(tab_id, Some(&tracked), &doc, t2 + DIFF_DEBOUNCE)
            .expect("request due");
        assert!(req.refresh_baseline);
        worker.submit(req);
        for resp in wait_for_response(&mut worker) {
            tab_diff.apply_response(resp);
        }
        assert_eq!(tab_diff.current().mark_at(1), None);
        assert_eq!(tab_diff.current().mark_at(3), None);

        // A tracked tree (directory) replaced by a regular file in the working
        // tree must not return the tree listing as a file baseline.
        let dir_to_file = dir.path().join("replaced");
        fs::create_dir(&dir_to_file).unwrap();
        fs::write(dir_to_file.join("child.md"), "child\n").unwrap();
        run_git(&["add", "replaced/child.md"]);
        run_git(&["commit", "-q", "-m", "add directory"]);
        fs::remove_dir_all(&dir_to_file).unwrap();
        fs::write(&dir_to_file, "now a regular file\n").unwrap();
        assert_eq!(load_git_head(&dir_to_file), None);

        // Opening a tracked file through a tracked symlink resolves the target
        // file's committed contents instead of the symlink's stored link path,
        // and non-UTF-8 filenames on Unix still resolve their Git HEAD blob.
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;

            let link = sub.join("alias.md");
            std::os::unix::fs::symlink("guide.md", &link).unwrap();
            run_git(&["add", "docs/alias.md"]);
            run_git(&["commit", "-q", "-m", "add symlink"]);
            assert_eq!(load_git_head(&link).as_deref(), Some(modified_disk));

            let non_utf8 = sub.join(OsStr::from_bytes(b"note-\xff.md"));
            fs::write(&non_utf8, "valid utf8 body\n").unwrap();
            let mut add = Command::new("git");
            for var in GIT_REPO_ENV_VARS {
                add.env_remove(var);
            }
            assert!(
                add.arg("-C")
                    .arg(dir.path())
                    .arg("add")
                    .arg(&non_utf8)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .status()
                    .unwrap()
                    .success()
            );
            run_git(&["commit", "-q", "-m", "add non-utf8 filename"]);
            assert_eq!(
                load_git_head(&non_utf8).as_deref(),
                Some("valid utf8 body\n")
            );
        }
    }

    #[test]
    fn follow_up_edits_reuse_worker_cached_baseline_without_reprobing() {
        let tab_id = TabId::for_test(7);
        let mut baselines: HashMap<TabId, Option<Rope>> = HashMap::new();
        baselines.insert(tab_id, Some(Rope::from("one\ntwo\n")));

        let mut doc = Document::new("one\ntwo\n".into());
        let mut tab_diff = TabDiff::default();
        let t0 = Instant::now();

        // First due request requests a baseline refresh.
        tab_diff.observe(&doc, t0);
        let first = tab_diff
            .take_due_request(tab_id, None, &doc, t0 + DIFF_DEBOUNCE)
            .expect("initial request");
        assert!(first.refresh_baseline);

        // Subsequent edits set refresh_baseline=false and reuse the cached
        // baseline inside the worker without re-probing Git.
        doc.replace(Selection::at(4), 4..7, "TWO", None);
        let t1 = t0 + DIFF_DEBOUNCE * 2;
        tab_diff.observe(&doc, t1);
        let second = tab_diff
            .take_due_request(tab_id, None, &doc, t1 + DIFF_DEBOUNCE)
            .expect("follow-up request");
        assert!(!second.refresh_baseline);

        let resp = execute_request(&mut baselines, second);
        tab_diff.apply_response(resp);
        assert_eq!(tab_diff.current().mark_at(0), None);
        assert_eq!(tab_diff.current().mark_at(1), Some(DiffMark::Modified));
    }

    #[test]
    fn cancel_tab_removes_queued_requests_ready_responses_and_queues_eviction() {
        let tab_closed = TabId::for_test(11);
        let tab_open = TabId::for_test(12);
        let queue = std::sync::Arc::new((
            std::sync::Mutex::new(WorkerQueue::default()),
            std::sync::Condvar::new(),
        ));
        {
            let mut state = queue.0.lock().unwrap();
            state.pending.push_back(DiffRequest {
                target: super::DiffTarget::Tab(tab_closed),
                path: None,
                refresh_baseline: true,
                clean: Rope::from("a\n"),
                current: Rope::from("b\n"),
            });
            state.pending.push_back(DiffRequest {
                target: super::DiffTarget::Tab(tab_open),
                path: None,
                refresh_baseline: false,
                clean: Rope::from("x\n"),
                current: Rope::from("y\n"),
            });
            state.ready.push(DiffResponse {
                target: super::DiffTarget::Tab(tab_closed),
                diff: LineDiff::empty(1),
            });
            state.ready.push(DiffResponse {
                target: super::DiffTarget::Tab(tab_open),
                diff: LineDiff::empty(1),
            });
        }
        let mut worker = DiffWorker {
            handle: Some(WorkerHandle { queue }),
            next_preview_generation: 0,
        };

        worker.cancel_tab(tab_closed);
        let ready = worker.take_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].target, super::DiffTarget::Tab(tab_open));

        let state = worker.handle.as_ref().unwrap().queue.0.lock().unwrap();
        let pending_targets: Vec<super::DiffTarget> =
            state.pending.iter().map(|req| req.target).collect();
        assert_eq!(pending_targets, vec![super::DiffTarget::Tab(tab_open)]);
        assert_eq!(state.evict_tabs, vec![tab_closed]);

        drop(state);
        let mut live = DiffWorker::default();
        let gen1 = live.submit_preview(Rope::from("a\nold\n"), Rope::from("a\nnew\n"));
        let responses = wait_for_response(&mut live);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].target, super::DiffTarget::MergePreview(gen1));
        assert_eq!(responses[0].diff.mark_at(0), None);
        assert_eq!(responses[0].diff.mark_at(1), Some(DiffMark::Modified));

        live.cancel_preview();
        let gen2 = live.submit_preview(Rope::from("x\n"), Rope::from("y\n"));
        assert!(gen2 > gen1);
        let _ = wait_for_response(&mut live);
    }

    #[test]
    fn diff_segments_partitions_normalized_lines_and_handles_empty_inputs() {
        for sample in ["", "\n", "\r\n", "a", "a\n", "a\nb", "a\nb\n", "a\r\nb\r\n"] {
            let rope = Rope::from(sample);
            assert_eq!(
                super::raw_line_count(&rope),
                rope.raw_lines().count(),
                "sample={sample:?}"
            );
        }

        // Line-ending-only differences normalize away and emit no hunks.
        let segs = super::diff_segments(&Rope::from("a\nb\n"), &Rope::from("a\r\nb\r\n"));
        assert_eq!(
            segs,
            vec![super::DiffSegment::Unchanged {
                buffer: 0..2,
                disk: 0..2,
            }]
        );

        // Content changes split into alternating unchanged and hunk segments.
        let segs =
            super::diff_segments(&Rope::from("a\nold\nc\n"), &Rope::from("a\r\nnew\r\nc\r\n"));
        assert_eq!(
            segs,
            vec![
                super::DiffSegment::Unchanged {
                    buffer: 0..1,
                    disk: 0..1,
                },
                super::DiffSegment::Hunk {
                    index: 0,
                    buffer: 1..2,
                    disk: 1..2,
                },
                super::DiffSegment::Unchanged {
                    buffer: 2..3,
                    disk: 2..3,
                },
            ]
        );

        // Empty vs non-empty produces a pure insertion hunk.
        let segs = super::diff_segments(&Rope::from(""), &Rope::from("hello\n"));
        assert_eq!(
            segs,
            vec![super::DiffSegment::Hunk {
                index: 0,
                buffer: 0..0,
                disk: 0..1,
            }]
        );
    }

    #[test]
    fn intraline_diff_highlights_changed_words_utf8_and_suppresses_noisy_rewrites() {
        let (left, right) = super::intraline_diff("hello old world", "hello new world");
        assert_eq!(left, vec![6..9]);
        assert_eq!(right, vec![6..9]);

        // Pure insertion keeps emphasis even when the inserted tail is long.
        let (left, right) = super::intraline_diff("hello", "hello wonderful world");
        assert!(left.is_empty());
        assert_eq!(right, vec![5..21]);

        // Multibyte UTF-8 tokens stay on char boundaries.
        let l = "café noir";
        let r = "café crème";
        let (left, right) = super::intraline_diff(l, r);
        assert_eq!(left, vec![l.find("noir").unwrap()..l.len()]);
        assert_eq!(right, vec![r.find("crème").unwrap()..r.len()]);

        // Combining marks stay attached to their base word token instead of
        // splitting a grapheme cluster.
        let l = "drink cafe today";
        let r = "drink cafe\u{0301} today";
        let (left, right) = super::intraline_diff(l, r);
        assert_eq!(left, vec![6..10]);
        assert_eq!(right, vec![6..12]);

        // Completely rewritten lines (>60% changed on both sides) skip noisy
        // word highlights.
        let (left, right) = super::intraline_diff("alpha beta gamma", "one two three");
        assert!(left.is_empty());
        assert!(right.is_empty());

        // Lines exceeding the token budget bail out early without highlights.
        let many_punct_l = "!".repeat(super::MAX_INTRALINE_TOKENS + 10);
        let many_punct_r = "?".repeat(super::MAX_INTRALINE_TOKENS + 10);
        let (left, right) = super::intraline_diff(&many_punct_l, &many_punct_r);
        assert!(left.is_empty());
        assert!(right.is_empty());
    }
}
