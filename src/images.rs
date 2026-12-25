use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use image::metadata::Orientation;

use crate::markdown::ImageSizeHint;

mod decode;
mod kitty;
mod probe;
mod source;
mod svg;
#[cfg(test)]
mod tests;

use decode::DecodeError;
pub use decode::compute_display_layout;
use decode::decode_canvas;
pub use kitty::KittyPlacement;
pub use kitty::write_delete_all;
pub use kitty::write_delete_placements;
pub use kitty::write_free_image;
pub use kitty::write_place_image;
pub use kitty::write_transmit_rgba;
use probe::DecoderWorkBuffers;
use probe::ProbeError;
use probe::ProbedHeader;
use probe::probe_header;
use source::FileStamp;
use source::StampError;
use source::caption_for;
use source::file_stamp;
use source::format_badge;
use source::format_for_extension;
use source::is_network_path_buf;
pub use source::local_image_open_target;
pub use source::resolve_source;
pub use source::sanitize_text;
use source::stable_path_key;

pub(super) const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub(super) const MAX_IMAGE_DIM: u32 = 16_384;
pub(super) const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub(super) const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
const MAX_HEADER_ENTRIES: usize = 256;
const MAX_FAILED_ENTRIES: usize = 256;
const MAX_CACHED_IMAGES: usize = 64;
const MAX_CACHED_BYTES: usize = 32 * 1024 * 1024;
const MAX_TRANSIENT_RETRIES: u8 = 3;
const TRANSIENT_RETRY_BASE_MS: u64 = 500;
const WORKER_RESPONSE_BOUND: usize = 4;
const MAX_PENDING_OPENS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellSize {
    pub width: u16,
    pub height: u16,
}

impl Default for CellSize {
    fn default() -> Self {
        Self {
            width: 10,
            height: 20,
        }
    }
}

impl CellSize {
    pub fn detect() -> Self {
        let Ok(ws) = crossterm::terminal::window_size() else {
            return Self::default();
        };
        if ws.columns == 0 || ws.rows == 0 || ws.width == 0 || ws.height == 0 {
            return Self::default();
        }
        let width = (ws.width / ws.columns).clamp(4, 64);
        let height = (ws.height / ws.rows).clamp(6, 128);
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageMode {
    Block,
    Inline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    Local(PathBuf),
    Remote(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedSource {
    Local(PathBuf),
    Remote(String),
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackKind {
    Plain,
    Remote,
    Missing,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyImage {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
    pub px_w: u32,
    pub px_h: u32,
    pub caption: String,
    pub open_target: OpenTarget,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadingImage {
    pub cols: u16,
    pub rows: u16,
    pub caption: String,
    pub open_target: OpenTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackImage {
    pub label: String,
    pub kind: FallbackKind,
    pub open_target: Option<OpenTarget>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageDisplay {
    Ready(ReadyImage),
    Loading(LoadingImage),
    Fallback(FallbackImage),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedDisplay {
    Ready(ReadyImage, DecodeKey),
    Pending {
        key: DecodeKey,
        cols: u16,
        rows: u16,
        caption: String,
        open_target: OpenTarget,
    },
    Fallback(FallbackImage),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmitOutcome {
    Ready { id: u32, px_w: u32, px_h: u32 },
    Loading,
    Deferred,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayLayout {
    pub cols: u16,
    pub rows: u16,
    pub canvas_w: u32,
    pub canvas_h: u32,
    pub draw_w: u32,
    pub draw_h: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DecodeKey {
    stamp: FileStamp,
    probed_dims: (u32, u32),
    orientation: Orientation,
    decoder_buffers: DecoderWorkBuffers,
    canvas_w: u32,
    canvas_h: u32,
    draw_w: u32,
    draw_h: u32,
    center_y: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PlanCacheKey {
    src: String,
    alt: String,
    size: ImageSizeHint,
    mode: ImageMode,
    base_dir: Option<PathBuf>,
    viewport: (u16, u16),
    cell: CellSize,
    kitty: bool,
}

#[derive(Clone, Default)]
struct PlanPins {
    stamp_pin: Option<(OsString, Result<FileStamp, StampError>)>,
    header_pin: Option<FileStamp>,
    failed_pins: Vec<DecodeKey>,
    probe_retry_pin: Option<OsString>,
    retry_at: Option<Instant>,
}

impl PlanPins {
    fn note_retry_at(
        &mut self,
        deadline: Instant,
    ) {
        self.retry_at = Some(self.retry_at.map_or(deadline, |cur| cur.min(deadline)));
    }
}

#[derive(Clone)]
struct CachedPlan {
    display: PlannedDisplay,
    pins: PlanPins,
}

struct ProbeRetry {
    last_used: u64,
    retry_after: Option<Instant>,
    attempts: u8,
}

struct CachedHeader {
    header: Result<ProbedHeader, String>,
    last_used: u64,
}

struct FailedEntry {
    reason: String,
    last_used: u64,
    retry_after: Option<Instant>,
    attempts: u8,
    source_path: Option<PathBuf>,
    allow_open: bool,
}

struct CachedImage {
    id: u32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    transmitted: bool,
    last_used: u64,
}

#[derive(Default)]
struct DecodeQueue {
    pending: VecDeque<DecodeKey>,
    active: HashSet<DecodeKey>,
    shutdown: bool,
}

struct WorkerHandle {
    queue: Arc<(Mutex<DecodeQueue>, Condvar)>,
    rx: mpsc::Receiver<DecodeResponse>,
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut queue) = lock.lock() {
            queue.shutdown = true;
            queue.pending.clear();
            cvar.notify_all();
        }
    }
}

#[derive(Default)]
struct OpenQueue {
    pending: VecDeque<OpenTarget>,
    shutdown: bool,
}

struct OpenWorkerHandle {
    queue: Arc<(Mutex<OpenQueue>, Condvar)>,
    rx: mpsc::Receiver<Result<(), String>>,
}

impl Drop for OpenWorkerHandle {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut queue) = lock.lock() {
            queue.shutdown = true;
            queue.pending.clear();
            cvar.notify_all();
        }
    }
}

struct DecodeResponse {
    key: DecodeKey,
    result: Result<Vec<u8>, DecodeError>,
}

pub struct ImageStore {
    next_id: u32,
    clock: u64,
    max_cached_images: usize,
    max_cached_bytes: usize,
    max_header_entries: usize,
    max_failed_entries: usize,
    headers: HashMap<FileStamp, CachedHeader>,
    frame_headers: HashSet<FileStamp>,
    decoded: HashMap<DecodeKey, CachedImage>,
    by_id: HashMap<u32, DecodeKey>,
    failed: HashMap<DecodeKey, FailedEntry>,
    retry_failed_by_path: HashMap<PathBuf, Vec<DecodeKey>>,
    retry_failed_filenames: HashSet<OsString>,
    retry_failed_index_dirty: bool,
    frame_failed: HashSet<DecodeKey>,
    probe_retries: HashMap<OsString, ProbeRetry>,
    frame_probe_retries: HashSet<OsString>,
    frame_retry_at: Option<Instant>,
    gesture_frozen: bool,
    last_frame_plans: HashMap<PlanCacheKey, CachedPlan>,
    curr_frame_plans: HashMap<PlanCacheKey, CachedPlan>,
    last_frame_stamps: HashMap<OsString, Result<FileStamp, StampError>>,
    curr_frame_stamps: HashMap<OsString, Result<FileStamp, StampError>>,
    pending_paths: HashMap<DecodeKey, PathBuf>,
    in_flight: HashSet<DecodeKey>,
    deferred_responses: VecDeque<DecodeResponse>,
    frame_keys: HashSet<DecodeKey>,
    frame_order: Vec<DecodeKey>,
    frame_bytes: usize,
    pending_deletes: Vec<u32>,
    total_bytes: usize,
    worker: Option<WorkerHandle>,
    open_worker: Option<OpenWorkerHandle>,
    in_flight_opens: usize,
    pending_open_error: Option<String>,
    #[cfg(test)]
    sync_decode: bool,
    #[cfg(test)]
    fail_worker_spawn: bool,
}

impl Default for ImageStore {
    fn default() -> Self {
        Self {
            next_id: 1,
            clock: 0,
            max_cached_images: MAX_CACHED_IMAGES,
            max_cached_bytes: MAX_CACHED_BYTES,
            max_header_entries: MAX_HEADER_ENTRIES,
            max_failed_entries: MAX_FAILED_ENTRIES,
            headers: HashMap::new(),
            frame_headers: HashSet::new(),
            decoded: HashMap::new(),
            by_id: HashMap::new(),
            failed: HashMap::new(),
            retry_failed_by_path: HashMap::new(),
            retry_failed_filenames: HashSet::new(),
            retry_failed_index_dirty: false,
            frame_failed: HashSet::new(),
            probe_retries: HashMap::new(),
            frame_probe_retries: HashSet::new(),
            frame_retry_at: None,
            gesture_frozen: false,
            last_frame_plans: HashMap::new(),
            curr_frame_plans: HashMap::new(),
            last_frame_stamps: HashMap::new(),
            curr_frame_stamps: HashMap::new(),
            pending_paths: HashMap::new(),
            in_flight: HashSet::new(),
            deferred_responses: VecDeque::new(),
            frame_keys: HashSet::new(),
            frame_order: Vec::new(),
            frame_bytes: 0,
            pending_deletes: Vec::new(),
            total_bytes: 0,
            worker: None,
            open_worker: None,
            in_flight_opens: 0,
            pending_open_error: None,
            #[cfg(test)]
            sync_decode: false,
            #[cfg(test)]
            fail_worker_spawn: false,
        }
    }
}

impl ImageStore {
    #[cfg(test)]
    pub fn synchronous() -> Self {
        Self {
            sync_decode: true,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_limits(
        max_cached_images: usize,
        max_cached_bytes: usize,
    ) -> Self {
        Self {
            max_cached_images,
            max_cached_bytes,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_failed_limit(
        mut self,
        max_failed_entries: usize,
    ) -> Self {
        self.max_failed_entries = max_failed_entries;
        self
    }

    #[cfg(test)]
    pub fn with_header_limit(
        mut self,
        max_header_entries: usize,
    ) -> Self {
        self.max_header_entries = max_header_entries;
        self
    }

    #[cfg(test)]
    pub fn header_count(&self) -> usize {
        self.headers.len()
    }

    #[cfg(test)]
    pub fn failed_count(&self) -> usize {
        self.failed.len()
    }

    #[cfg(test)]
    pub fn queued_decode_count(&self) -> usize {
        let Some(worker) = self.worker.as_ref() else {
            return 0;
        };
        let (lock, _) = &*worker.queue;
        lock.lock().map_or(0, |queue| queue.pending.len())
    }

    #[cfg(test)]
    pub fn queued_decode_paths(&self) -> Vec<PathBuf> {
        let Some(worker) = self.worker.as_ref() else {
            return Vec::new();
        };
        let (lock, _) = &*worker.queue;
        lock.lock().map_or_else(
            |_| Vec::new(),
            |queue| {
                queue
                    .pending
                    .iter()
                    .map(|key| key.stamp.path.clone())
                    .collect()
            },
        )
    }

    #[cfg(test)]
    pub fn deferred_response_count(&self) -> usize {
        self.deferred_responses.len()
    }

    #[cfg(test)]
    pub fn pending_path_count(&self) -> usize {
        self.pending_paths.len()
    }

    #[cfg(test)]
    pub fn expire_transient_failures(&mut self) {
        let past = Instant::now() - Duration::from_secs(1);
        for entry in self.failed.values_mut() {
            if entry.retry_after.is_some() {
                entry.retry_after = Some(past);
            }
        }
        self.retry_failed_index_dirty = true;
        for entry in self.probe_retries.values_mut() {
            if entry.retry_after.is_some() {
                entry.retry_after = Some(past);
            }
        }
    }

    /// Freeze image geometry lookups for the duration of a mouse drag gesture
    /// so filesystem changes or retry expirations cannot shift rows under the
    /// pointer before MouseUp resolves.
    pub fn set_gesture_frozen(
        &mut self,
        frozen: bool,
    ) {
        if !frozen {
            self.last_frame_plans.clear();
            self.curr_frame_plans.clear();
            self.last_frame_stamps.clear();
            self.curr_frame_stamps.clear();
        }
        self.gesture_frozen = frozen;
    }

    /// Reset all per-frame tracking before a layout pass begins geometry
    /// planning.
    pub fn begin_frame(&mut self) {
        self.frame_keys.clear();
        self.frame_order.clear();
        self.frame_bytes = 0;
        // Always clear per-frame pins and retry bookkeeping so images that
        // leave the viewport during a frozen gesture or queued-input burst are
        // released immediately; reused frozen plans reapply their own pins.
        self.frame_headers.clear();
        self.frame_failed.clear();
        self.frame_probe_retries.clear();
        self.frame_retry_at = None;
        if !self.gesture_frozen {
            self.last_frame_plans.clear();
            self.curr_frame_plans.clear();
            self.last_frame_stamps.clear();
            self.curr_frame_stamps.clear();
        } else if !self.curr_frame_plans.is_empty() {
            std::mem::swap(&mut self.last_frame_plans, &mut self.curr_frame_plans);
            self.curr_frame_plans.clear();
            std::mem::swap(&mut self.last_frame_stamps, &mut self.curr_frame_stamps);
            self.curr_frame_stamps.clear();
        }
    }

    /// Reset only decode-admission tracking before Stage 2
    /// (`admit_and_request`) so header and failure pins recorded during Stage 1
    /// (`plan_geometry`) remain intact.
    pub(crate) fn begin_admit(&mut self) {
        self.frame_keys.clear();
        self.frame_order.clear();
        self.frame_bytes = 0;
    }

    /// Prune obsolete queued decodes, reprioritize pending work to match the
    /// latest visibility order, drain obsolete completed buffers, and trim any
    /// oversized caches whose previous frame pins have expired.
    pub fn end_frame(&mut self) {
        self.evict_headers_if_needed();
        self.evict_failed_if_needed();
        self.evict_probe_retries_if_needed();
        self.evict_if_needed();
        let mut stale_decodes = Vec::new();
        self.deferred_responses.retain(|resp| {
            let keep = self.frame_keys.contains(&resp.key);
            if !keep {
                stale_decodes.push(resp.key.clone());
            }
            keep
        });
        for key in stale_decodes {
            self.in_flight.remove(&key);
        }
        self.pending_paths
            .retain(|key, _| self.frame_keys.contains(key) || self.in_flight.contains(key));
        if let Some(worker) = self.worker.as_ref() {
            // Drain the bounded worker channel during end_frame in exact FIFO
            // order so obsolete completed buffers from scrolled-away viewports
            // are freed immediately.
            while let Ok(resp) = worker.rx.try_recv() {
                if self.frame_keys.contains(&resp.key) {
                    self.deferred_responses.push_back(resp);
                } else {
                    self.in_flight.remove(&resp.key);
                    self.pending_paths.remove(&resp.key);
                }
            }
            let (lock, cvar) = &*worker.queue;
            if let Ok(mut queue) = lock.lock() {
                let DecodeQueue {
                    pending, active, ..
                } = &mut *queue;
                *active = self.frame_keys.clone();
                let mut remaining: HashSet<DecodeKey> = pending.drain(..).collect();
                for key in &self.frame_order {
                    if remaining.remove(key) {
                        pending.push_back(key.clone());
                    }
                }
                for obsolete in remaining {
                    self.in_flight.remove(&obsolete);
                    self.pending_paths.remove(&obsolete);
                }
                if !pending.is_empty() {
                    cvar.notify_one();
                }
            }
        }
        // Retain only the active frame's plans and stamps as the next frame's
        // frozen lookup baseline so queued-input bursts never accumulate dead
        // intermediate plans.
        std::mem::swap(&mut self.last_frame_plans, &mut self.curr_frame_plans);
        self.curr_frame_plans.clear();
        std::mem::swap(&mut self.last_frame_stamps, &mut self.curr_frame_stamps);
        self.curr_frame_stamps.clear();
    }

    pub fn has_pending(&self) -> bool {
        !self.in_flight.is_empty() || self.in_flight_opens > 0
    }

    /// Queue an external image open request onto a bounded background worker so
    /// full image validation (such as `JpegDecoder::new` reading up to 50 MiB)
    /// and OS launcher spawning never block the editor input loop.
    pub fn request_open(
        &mut self,
        target: OpenTarget,
    ) -> Result<(), String> {
        match &target {
            OpenTarget::Local(path) => {
                if is_network_path_buf(path) {
                    return Err("network paths are not supported".into());
                }
                if format_for_extension(path).is_none() {
                    return Err("unsupported image file extension".into());
                }
            }
            OpenTarget::Remote(url) => {
                let lower = url.to_ascii_lowercase();
                if !lower.starts_with("http://") && !lower.starts_with("https://") {
                    return Err("unsupported remote URL".into());
                }
            }
        }
        if self.in_flight_opens >= MAX_PENDING_OPENS {
            return Err("too many pending image open requests".into());
        }
        let queue_pair = self.ensure_open_worker()?;
        let (lock, cvar) = &*queue_pair;
        let Ok(mut queue) = lock.lock() else {
            return Err("image opener unavailable".into());
        };
        queue.pending.push_back(target);
        self.in_flight_opens += 1;
        cvar.notify_one();
        Ok(())
    }

    pub fn take_open_error(&mut self) -> Option<String> {
        self.pending_open_error.take()
    }

    fn ensure_open_worker(&mut self) -> Result<Arc<(Mutex<OpenQueue>, Condvar)>, String> {
        if self.open_worker.is_none() {
            #[cfg(test)]
            if self.fail_worker_spawn {
                return Err("image opener unavailable: simulated thread spawn failure".into());
            }
            let queue = Arc::new((Mutex::new(OpenQueue::default()), Condvar::new()));
            let worker_queue = Arc::clone(&queue);
            let (res_tx, res_rx) = mpsc::channel::<Result<(), String>>();
            thread::Builder::new()
                .name("md-edit-img-open".into())
                .spawn(move || {
                    let (lock, cvar) = &*worker_queue;
                    loop {
                        let target = {
                            let Ok(mut state) = lock.lock() else {
                                break;
                            };
                            loop {
                                if state.shutdown {
                                    return;
                                }
                                if let Some(target) = state.pending.pop_front() {
                                    break target;
                                }
                                state = match cvar.wait(state) {
                                    Ok(guard) => guard,
                                    Err(_) => return,
                                };
                            }
                        };
                        let outcome = target.open_detached().map_err(|e| e.to_string());
                        if res_tx.send(outcome).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|err| format!("image opener unavailable: {err}"))?;
            self.open_worker = Some(OpenWorkerHandle {
                queue: Arc::clone(&queue),
                rx: res_rx,
            });
            return Ok(queue);
        }
        Ok(Arc::clone(
            &self.open_worker.as_ref().expect("open worker").queue,
        ))
    }

    /// Returns the earliest retry deadline among transient I/O failures still
    /// referenced by the active frame so the event loop wakes once it is due.
    pub fn next_retry_at(&self) -> Option<Instant> {
        let from_failed = self
            .frame_failed
            .iter()
            .filter(|key| !self.in_flight.contains(*key))
            .filter_map(|key| self.failed.get(key).and_then(|entry| entry.retry_after))
            .min();
        [self.frame_retry_at, from_failed]
            .into_iter()
            .flatten()
            .min()
    }

    fn note_retry_deadline(
        &mut self,
        deadline: Instant,
    ) {
        self.frame_retry_at = Some(
            self.frame_retry_at
                .map_or(deadline, |cur| cur.min(deadline)),
        );
    }

    fn clear_probe_retry(
        &mut self,
        path: &Path,
        canonical: Option<&Path>,
    ) {
        if self.probe_retries.is_empty() {
            return;
        }
        self.probe_retries.remove(path.as_os_str());
        self.probe_retries.remove(stable_path_key(path).as_os_str());
        if let Some(canon) = canonical {
            self.probe_retries.remove(canon.as_os_str());
        }
    }

    fn schedule_probe_retry(
        &mut self,
        path: &Path,
        pins: &mut PlanPins,
    ) {
        self.preserve_transient_retry(path, pins);
        let key = stable_path_key(path).into_os_string();
        let now = Instant::now();
        self.clock += 1;
        let next_deadline = if let Some(entry) = self.probe_retries.get_mut(&key) {
            entry.last_used = self.clock;
            match entry.retry_after {
                Some(deadline) if now < deadline => Some(deadline),
                Some(_) => {
                    let next_attempts = entry.attempts.saturating_add(1);
                    entry.attempts = next_attempts;
                    if next_attempts < MAX_TRANSIENT_RETRIES {
                        let delay_ms = TRANSIENT_RETRY_BASE_MS << (next_attempts - 1);
                        let next = now + Duration::from_millis(delay_ms);
                        entry.retry_after = Some(next);
                        Some(next)
                    } else {
                        entry.retry_after = None;
                        None
                    }
                }
                None => None,
            }
        } else {
            let deadline = now + Duration::from_millis(TRANSIENT_RETRY_BASE_MS);
            self.probe_retries.insert(
                key.clone(),
                ProbeRetry {
                    last_used: self.clock,
                    retry_after: Some(deadline),
                    attempts: 1,
                },
            );
            Some(deadline)
        };
        pins.probe_retry_pin = Some(key.clone());
        self.frame_probe_retries.insert(key);
        if let Some(at) = next_deadline {
            pins.note_retry_at(at);
            self.note_retry_deadline(at);
        }
    }

    fn sync_retry_failed_index(&mut self) {
        if !self.retry_failed_index_dirty {
            return;
        }
        self.retry_failed_index_dirty = false;
        self.retry_failed_by_path.clear();
        self.retry_failed_filenames.clear();
        for (key, entry) in &self.failed {
            if entry.retry_after.is_none() {
                continue;
            }
            let mut insert_path = |p: PathBuf| {
                if let Some(name) = p.file_name() {
                    self.retry_failed_filenames.insert(name.to_os_string());
                }
                let list = self.retry_failed_by_path.entry(p).or_default();
                if !list.contains(key) {
                    list.push(key.clone());
                }
            };
            insert_path(key.stamp.path.clone());
            if let Some(source) = &entry.source_path {
                insert_path(source.clone());
                let stable = stable_path_key(source);
                if stable != *source && stable != key.stamp.path {
                    insert_path(stable);
                }
            }
        }
    }

    fn attach_existing_retry_pins(
        &mut self,
        path: &Path,
        pins: &mut PlanPins,
    ) {
        if !self.probe_retries.is_empty() {
            let key = stable_path_key(path).into_os_string();
            if let Some(entry) = self.probe_retries.get(&key) {
                let retry_after = entry.retry_after;
                pins.probe_retry_pin = Some(key.clone());
                self.frame_probe_retries.insert(key);
                if let Some(at) = retry_after {
                    pins.note_retry_at(at);
                    self.note_retry_deadline(at);
                }
            }
        }
        self.sync_retry_failed_index();
        if self.retry_failed_by_path.is_empty() {
            return;
        }
        let mut matching_keys = self
            .retry_failed_by_path
            .get(path)
            .cloned()
            .unwrap_or_default();
        if matching_keys.is_empty()
            && path
                .file_name()
                .is_some_and(|name| self.retry_failed_filenames.contains(name))
        {
            let stable = stable_path_key(path);
            if let Some(keys) = self.retry_failed_by_path.get(&stable) {
                matching_keys.extend(keys.iter().cloned());
            }
        }
        for key in matching_keys {
            if let Some(entry) = self.failed.get(&key)
                && let Some(at) = entry.retry_after
            {
                pins.failed_pins.push(key.clone());
                self.frame_failed.insert(key);
                pins.note_retry_at(at);
                self.note_retry_deadline(at);
            }
        }
    }

    fn preserve_transient_retry(
        &mut self,
        path: &Path,
        pins: &mut PlanPins,
    ) {
        self.sync_retry_failed_index();
        if self.retry_failed_by_path.is_empty() {
            return;
        }
        let mut matching_keys = self
            .retry_failed_by_path
            .get(path)
            .cloned()
            .unwrap_or_default();
        // Only canonicalize `path` when its filename matches an active
        // retryable failure so unrelated missing paths stay O(1) with zero
        // filesystem syscalls.
        if matching_keys.is_empty()
            && path
                .file_name()
                .is_some_and(|name| self.retry_failed_filenames.contains(name))
        {
            let stable = stable_path_key(path);
            if let Some(keys) = self.retry_failed_by_path.get(&stable) {
                matching_keys.extend(keys.iter().cloned());
            }
        }
        if matching_keys.is_empty() {
            return;
        }
        let now = Instant::now();
        for key in matching_keys {
            if let Some(entry) = self.failed.get_mut(&key)
                && let Some(deadline) = entry.retry_after
            {
                self.clock += 1;
                entry.last_used = self.clock;
                let next_deadline = if now < deadline {
                    Some(deadline)
                } else {
                    let next_attempts = entry.attempts.saturating_add(1);
                    entry.attempts = next_attempts;
                    if next_attempts < MAX_TRANSIENT_RETRIES {
                        let delay_ms = TRANSIENT_RETRY_BASE_MS << (next_attempts - 1);
                        let next = now + Duration::from_millis(delay_ms);
                        entry.retry_after = Some(next);
                        Some(next)
                    } else {
                        entry.retry_after = None;
                        self.retry_failed_index_dirty = true;
                        None
                    }
                };
                pins.failed_pins.push(key.clone());
                self.frame_failed.insert(key);
                if let Some(at) = next_deadline {
                    pins.note_retry_at(at);
                    self.note_retry_deadline(at);
                }
            }
        }
    }

    pub fn poll_finished(&mut self) -> bool {
        let mut changed = false;
        if let Some(open_worker) = self.open_worker.as_ref() {
            while let Ok(outcome) = open_worker.rx.try_recv() {
                self.in_flight_opens = self.in_flight_opens.saturating_sub(1);
                if let Err(err) = outcome {
                    self.pending_open_error = Some(err);
                    changed = true;
                }
            }
        }
        let mut responses = Vec::new();
        while let Some(resp) = self.deferred_responses.pop_front() {
            responses.push(resp);
        }
        if let Some(worker) = self.worker.as_ref() {
            while let Ok(resp) = worker.rx.try_recv() {
                responses.push(resp);
            }
        }
        for response in responses {
            if self.finish_decode(response) {
                changed = true;
            }
        }
        if changed {
            self.last_frame_plans.clear();
            self.curr_frame_plans.clear();
            self.last_frame_stamps.clear();
            self.curr_frame_stamps.clear();
        }
        changed
    }

    pub fn take_pending_deletes(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.pending_deletes)
    }

    pub fn image_data(
        &self,
        id: u32,
    ) -> Option<(u32, u32, &[u8], bool)> {
        let key = self.by_id.get(&id)?;
        let entry = self.decoded.get(key)?;
        Some((entry.width, entry.height, &entry.rgba, entry.transmitted))
    }

    pub fn mark_transmitted(
        &mut self,
        id: u32,
    ) {
        if let Some(key) = self.by_id.get(&id)
            && let Some(entry) = self.decoded.get_mut(key)
        {
            entry.transmitted = true;
        }
    }

    /// Mark all cached images as untransmitted after a full terminal screen
    /// clear (such as Ratatui's fullscreen autoresize emitting CSI 2J, which
    /// frees stored image data in Kitty).
    pub fn invalidate_transmitted(&mut self) {
        for entry in self.decoded.values_mut() {
            entry.transmitted = false;
        }
        self.pending_deletes.clear();
    }

    /// Drop all cached image headers, decoded canvases, and failures so the
    /// next frame reloads fresh images from disk and frees old terminal data.
    pub fn refresh(&mut self) {
        for entry in self.decoded.values() {
            if entry.transmitted {
                self.pending_deletes.push(entry.id);
            }
        }
        // Drop the worker handle so any in-flight decode from before the reload
        // cannot deliver stale pixels into the refreshed cache.
        self.worker = None;
        self.headers.clear();
        self.frame_headers.clear();
        self.decoded.clear();
        self.by_id.clear();
        self.failed.clear();
        self.retry_failed_by_path.clear();
        self.retry_failed_filenames.clear();
        self.retry_failed_index_dirty = false;
        self.frame_failed.clear();
        self.probe_retries.clear();
        self.frame_probe_retries.clear();
        self.frame_retry_at = None;
        self.last_frame_plans.clear();
        self.curr_frame_plans.clear();
        self.last_frame_stamps.clear();
        self.curr_frame_stamps.clear();
        self.pending_paths.clear();
        self.in_flight.clear();
        self.deferred_responses.clear();
        self.frame_keys.clear();
        self.frame_order.clear();
        self.frame_bytes = 0;
        self.total_bytes = 0;
    }

    /// Stage 1: Resolve path, header dimensions, and layout geometry without
    /// consuming decode cache capacity yet.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_geometry(
        &mut self,
        src: &str,
        alt: &str,
        size: ImageSizeHint,
        mode: ImageMode,
        base_dir: Option<&Path>,
        viewport: (u16, u16),
        cell: CellSize,
        kitty: bool,
    ) -> PlannedDisplay {
        let plan_key = PlanCacheKey {
            src: src.to_owned(),
            alt: alt.to_owned(),
            size,
            mode,
            base_dir: base_dir.map(Path::to_path_buf),
            viewport,
            cell,
            kitty,
        };
        if let Some(cached) = self.curr_frame_plans.get(&plan_key) {
            return cached.display.clone();
        }
        let cached = if self.gesture_frozen
            && let Some(prev) = self.last_frame_plans.get(&plan_key).cloned()
        {
            self.reapply_cached_plan_pins(&prev.pins);
            prev
        } else {
            self.plan_geometry_uncached(src, alt, size, mode, base_dir, viewport, cell, kitty)
        };
        let display = cached.display.clone();
        self.curr_frame_plans.insert(plan_key, cached);
        display
    }

    fn reapply_cached_plan_pins(
        &mut self,
        pins: &PlanPins,
    ) {
        if let Some((stamp_key, stamp_res)) = &pins.stamp_pin {
            self.curr_frame_stamps
                .entry(stamp_key.clone())
                .or_insert_with(|| stamp_res.clone());
        }
        if let Some(stamp) = &pins.header_pin {
            self.frame_headers.insert(stamp.clone());
        }
        for key in &pins.failed_pins {
            self.frame_failed.insert(key.clone());
        }
        if let Some(path) = &pins.probe_retry_pin {
            self.frame_probe_retries.insert(path.clone());
        }
        if let Some(at) = pins.retry_at {
            self.note_retry_deadline(at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_geometry_uncached(
        &mut self,
        src: &str,
        alt: &str,
        size: ImageSizeHint,
        mode: ImageMode,
        base_dir: Option<&Path>,
        viewport: (u16, u16),
        cell: CellSize,
        kitty: bool,
    ) -> CachedPlan {
        let mut pins = PlanPins::default();
        let resolved = resolve_source(src, base_dir);
        let caption_text = caption_for(alt, src);
        let display = match resolved {
            ResolvedSource::Invalid(reason) => PlannedDisplay::Fallback(FallbackImage {
                label: format_badge(mode, "Invalid image", &caption_text, Some(&reason)),
                kind: FallbackKind::Error,
                open_target: None,
            }),
            ResolvedSource::Remote(url) => PlannedDisplay::Fallback(FallbackImage {
                label: format_badge(mode, "Remote image", &caption_text, None),
                kind: FallbackKind::Remote,
                open_target: Some(OpenTarget::Remote(url)),
            }),
            ResolvedSource::Local(path) => {
                let open_target = OpenTarget::Local(path.clone());
                if !kitty {
                    return CachedPlan {
                        display: PlannedDisplay::Fallback(FallbackImage {
                            label: format_badge(mode, "Image", &caption_text, None),
                            kind: FallbackKind::Plain,
                            open_target: Some(open_target),
                        }),
                        pins,
                    };
                }
                // Reuse file stamps across differently captioned references to
                // the same exact path spelling within a frame (keyed by
                // OsString so `photo.png/` and `photo.png` stay distinct).
                let stamp_key = path.as_os_str().to_os_string();
                let (stamp_res, freshly_probed) =
                    if let Some(cached) = self.curr_frame_stamps.get(&stamp_key).cloned() {
                        (cached, false)
                    } else if self.gesture_frozen
                        && let Some(cached) = self.last_frame_stamps.get(&stamp_key).cloned()
                    {
                        self.curr_frame_stamps
                            .insert(stamp_key.clone(), cached.clone());
                        (cached, false)
                    } else {
                        let fresh = file_stamp(&path);
                        self.curr_frame_stamps
                            .insert(stamp_key.clone(), fresh.clone());
                        (fresh, true)
                    };
                pins.stamp_pin = Some((stamp_key, stamp_res.clone()));
                let stamp = match stamp_res {
                    Ok(stamp) => stamp,
                    Err(err) => {
                        if freshly_probed {
                            if err.transient_io {
                                self.schedule_probe_retry(&path, &mut pins);
                            } else {
                                self.clear_probe_retry(&path, None);
                                self.preserve_transient_retry(&path, &mut pins);
                            }
                        } else {
                            self.attach_existing_retry_pins(&path, &mut pins);
                        }
                        let prefix = if err.kind == FallbackKind::Missing {
                            "Missing image"
                        } else {
                            "Unreadable image"
                        };
                        return CachedPlan {
                            display: PlannedDisplay::Fallback(FallbackImage {
                                label: format_badge(
                                    mode,
                                    prefix,
                                    &caption_text,
                                    Some(&err.message),
                                ),
                                kind: err.kind,
                                open_target: None,
                            }),
                            pins,
                        };
                    }
                };
                pins.header_pin = Some(stamp.clone());
                let probed = match self.read_header(&stamp) {
                    Ok(header) => {
                        if freshly_probed {
                            self.clear_probe_retry(&path, Some(&stamp.path));
                        }
                        header
                    }
                    Err(err) => {
                        if !err.cacheable {
                            if freshly_probed {
                                self.schedule_probe_retry(&path, &mut pins);
                            } else {
                                self.attach_existing_retry_pins(&path, &mut pins);
                            }
                        } else if freshly_probed {
                            self.clear_probe_retry(&path, Some(&stamp.path));
                            self.preserve_transient_retry(&stamp.path, &mut pins);
                        } else {
                            self.attach_existing_retry_pins(&stamp.path, &mut pins);
                        }
                        return CachedPlan {
                            display: PlannedDisplay::Fallback(FallbackImage {
                                label: format_badge(
                                    mode,
                                    "Unreadable image",
                                    &caption_text,
                                    Some(&err.message),
                                ),
                                kind: FallbackKind::Error,
                                open_target: None,
                            }),
                            pins,
                        };
                    }
                };
                let layout = compute_display_layout(
                    (probed.width, probed.height),
                    size,
                    mode,
                    viewport,
                    cell,
                );
                let key = DecodeKey {
                    stamp,
                    probed_dims: (probed.width, probed.height),
                    orientation: probed.orientation,
                    decoder_buffers: probed.decoder_buffers,
                    canvas_w: layout.canvas_w,
                    canvas_h: layout.canvas_h,
                    draw_w: layout.draw_w,
                    draw_h: layout.draw_h,
                    center_y: mode == ImageMode::Inline,
                };
                if let Some(entry) = self.failed.get_mut(&key) {
                    if entry.source_path.is_none() {
                        entry.source_path = Some(path.clone());
                        if entry.retry_after.is_some() {
                            self.retry_failed_index_dirty = true;
                        }
                    }
                    let ready_to_retry = entry.retry_after.is_some_and(|at| Instant::now() >= at);
                    if !ready_to_retry {
                        self.clock += 1;
                        entry.last_used = self.clock;
                        let reason = entry.reason.clone();
                        let open = entry.allow_open.then_some(open_target);
                        pins.failed_pins.push(key.clone());
                        self.frame_failed.insert(key);
                        return CachedPlan {
                            display: PlannedDisplay::Fallback(FallbackImage {
                                label: format_badge(
                                    mode,
                                    "Unreadable image",
                                    &caption_text,
                                    Some(&reason),
                                ),
                                kind: FallbackKind::Error,
                                open_target: open,
                            }),
                            pins,
                        };
                    }
                }
                if let Some(entry) = self.decoded.get(&key) {
                    return CachedPlan {
                        display: PlannedDisplay::Ready(
                            ReadyImage {
                                id: entry.id,
                                cols: layout.cols,
                                rows: layout.rows,
                                px_w: entry.width,
                                px_h: entry.height,
                                caption: caption_text,
                                open_target,
                            },
                            key,
                        ),
                        pins,
                    };
                }
                self.pending_paths.insert(key.clone(), path);
                PlannedDisplay::Pending {
                    key,
                    cols: layout.cols,
                    rows: layout.rows,
                    caption: caption_text,
                    open_target,
                }
            }
        };
        CachedPlan { display, pins }
    }

    /// Stage 2: Admit a planned image into the active frame budget and enqueue
    /// pixel decoding if needed. Callers invoke this in visibility priority
    /// order (visible rows before offscreen margins).
    pub(crate) fn admit_and_request(
        &mut self,
        key: &DecodeKey,
    ) -> AdmitOutcome {
        if let Some(entry) = self.failed.get_mut(key) {
            let ready_to_retry = entry.retry_after.is_some_and(|at| Instant::now() >= at);
            if !ready_to_retry {
                self.clock += 1;
                entry.last_used = self.clock;
                let reason = entry.reason.clone();
                self.frame_failed.insert(key.clone());
                return AdmitOutcome::Failed(reason);
            }
        }
        let canvas_bytes = (key.canvas_w as usize)
            .saturating_mul(key.canvas_h as usize)
            .saturating_mul(4);
        if !self.admit_frame_key(key, canvas_bytes) {
            return AdmitOutcome::Deferred;
        }
        if let Some(entry) = self.decoded.get_mut(key) {
            self.clock += 1;
            entry.last_used = self.clock;
            return AdmitOutcome::Ready {
                id: entry.id,
                px_w: entry.width,
                px_h: entry.height,
            };
        }
        if self.in_flight.contains(key) {
            return AdmitOutcome::Loading;
        }
        #[cfg(test)]
        if self.sync_decode {
            let result = decode_canvas(key);
            self.finish_decode(DecodeResponse {
                key: key.clone(),
                result,
            });
            if let Some(entry) = self.decoded.get(key) {
                return AdmitOutcome::Ready {
                    id: entry.id,
                    px_w: entry.width,
                    px_h: entry.height,
                };
            }
            let reason = self
                .failed
                .get(key)
                .map_or("decode failed", |entry| entry.reason.as_str())
                .to_owned();
            return AdmitOutcome::Failed(reason);
        }
        if let Err(reason) = self.enqueue_decode(key.clone()) {
            self.finish_decode(DecodeResponse {
                key: key.clone(),
                result: Err(DecodeError {
                    message: reason.clone(),
                    is_io: true,
                    changed: false,
                    allow_open: true,
                }),
            });
            return AdmitOutcome::Failed(reason);
        }
        AdmitOutcome::Loading
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn resolve(
        &mut self,
        src: &str,
        alt: &str,
        size: ImageSizeHint,
        mode: ImageMode,
        base_dir: Option<&Path>,
        viewport: (u16, u16),
        cell: CellSize,
        kitty: bool,
    ) -> ImageDisplay {
        match self.plan_geometry(src, alt, size, mode, base_dir, viewport, cell, kitty) {
            PlannedDisplay::Fallback(fb) => ImageDisplay::Fallback(fb),
            PlannedDisplay::Ready(ready, key) => match self.admit_and_request(&key) {
                AdmitOutcome::Ready { id, px_w, px_h } => ImageDisplay::Ready(ReadyImage {
                    id,
                    px_w,
                    px_h,
                    ..ready
                }),
                AdmitOutcome::Loading => ImageDisplay::Loading(LoadingImage {
                    cols: ready.cols,
                    rows: ready.rows,
                    caption: format!("Loading {}...", ready.caption),
                    open_target: ready.open_target,
                }),
                AdmitOutcome::Deferred => ImageDisplay::Fallback(FallbackImage {
                    label: format_badge(mode, "Image", &ready.caption, None),
                    kind: FallbackKind::Plain,
                    open_target: Some(ready.open_target),
                }),
                AdmitOutcome::Failed(reason) => ImageDisplay::Fallback(FallbackImage {
                    label: format_badge(mode, "Unreadable image", &ready.caption, Some(&reason)),
                    kind: FallbackKind::Error,
                    open_target: None,
                }),
            },
            PlannedDisplay::Pending {
                key,
                cols,
                rows,
                caption,
                open_target,
            } => match self.admit_and_request(&key) {
                AdmitOutcome::Ready { id, px_w, px_h } => ImageDisplay::Ready(ReadyImage {
                    id,
                    cols,
                    rows,
                    px_w,
                    px_h,
                    caption,
                    open_target,
                }),
                AdmitOutcome::Loading => ImageDisplay::Loading(LoadingImage {
                    cols,
                    rows,
                    caption: format!("Loading {caption}..."),
                    open_target,
                }),
                AdmitOutcome::Deferred => ImageDisplay::Fallback(FallbackImage {
                    label: format_badge(mode, "Image", &caption, None),
                    kind: FallbackKind::Plain,
                    open_target: Some(open_target),
                }),
                AdmitOutcome::Failed(reason) => ImageDisplay::Fallback(FallbackImage {
                    label: format_badge(mode, "Unreadable image", &caption, Some(&reason)),
                    kind: FallbackKind::Error,
                    open_target: None,
                }),
            },
        }
    }

    fn admit_frame_key(
        &mut self,
        key: &DecodeKey,
        canvas_bytes: usize,
    ) -> bool {
        if self.frame_keys.contains(key) {
            return true;
        }
        if self.frame_keys.len() >= self.max_cached_images
            || self.frame_bytes.saturating_add(canvas_bytes) > self.max_cached_bytes
        {
            return false;
        }
        self.frame_keys.insert(key.clone());
        self.frame_order.push(key.clone());
        self.frame_bytes = self.frame_bytes.saturating_add(canvas_bytes);
        true
    }

    fn read_header(
        &mut self,
        stamp: &FileStamp,
    ) -> Result<ProbedHeader, ProbeError> {
        self.frame_headers.insert(stamp.clone());
        if let Some(cached) = self.headers.get_mut(stamp) {
            self.clock += 1;
            cached.last_used = self.clock;
            return cached.header.clone().map_err(ProbeError::format);
        }
        match probe_header(&stamp.path) {
            Ok(header) => {
                self.clock += 1;
                self.headers.insert(
                    stamp.clone(),
                    CachedHeader {
                        header: Ok(header),
                        last_used: self.clock,
                    },
                );
                if self.headers.len() >= self.max_header_entries.saturating_mul(2) {
                    self.evict_headers_if_needed();
                }
                Ok(header)
            }
            Err(err) => {
                if err.cacheable {
                    self.clock += 1;
                    self.headers.insert(
                        stamp.clone(),
                        CachedHeader {
                            header: Err(err.message.clone()),
                            last_used: self.clock,
                        },
                    );
                    if self.headers.len() >= self.max_header_entries.saturating_mul(2) {
                        self.evict_headers_if_needed();
                    }
                }
                Err(err)
            }
        }
    }

    fn evict_headers_if_needed(&mut self) {
        let excess = self.headers.len().saturating_sub(self.max_header_entries);
        if excess == 0 || self.headers.len() <= self.frame_headers.len() {
            return;
        }
        let mut candidates: Vec<(u64, FileStamp)> = self
            .headers
            .iter()
            .filter(|(k, _)| !self.frame_headers.contains(*k))
            .map(|(k, entry)| (entry.last_used, k.clone()))
            .collect();
        let to_remove = excess.min(candidates.len());
        if to_remove == 0 {
            return;
        }
        if to_remove < candidates.len() {
            candidates.select_nth_unstable_by_key(to_remove, |(ts, _)| *ts);
        }
        for (_, key) in candidates.into_iter().take(to_remove) {
            self.headers.remove(&key);
        }
    }

    fn evict_failed_if_needed(&mut self) {
        let excess = self.failed.len().saturating_sub(self.max_failed_entries);
        if excess == 0 {
            return;
        }
        let mut candidates: Vec<(u64, DecodeKey)> = self
            .failed
            .iter()
            .filter(|(k, _)| {
                !self.frame_failed.contains(*k)
                    && !self.frame_keys.contains(*k)
                    && !self.in_flight.contains(*k)
            })
            .map(|(k, entry)| (entry.last_used, k.clone()))
            .collect();
        let to_remove = excess.min(candidates.len());
        if to_remove == 0 {
            return;
        }
        if to_remove < candidates.len() {
            candidates.select_nth_unstable_by_key(to_remove, |(ts, _)| *ts);
        }
        for (_, key) in candidates.into_iter().take(to_remove) {
            self.failed.remove(&key);
        }
        self.retry_failed_index_dirty = true;
    }

    fn evict_probe_retries_if_needed(&mut self) {
        let excess = self
            .probe_retries
            .len()
            .saturating_sub(self.max_failed_entries);
        if excess == 0 || self.probe_retries.len() <= self.frame_probe_retries.len() {
            return;
        }
        let mut candidates: Vec<(u64, OsString)> = self
            .probe_retries
            .iter()
            .filter(|(k, _)| !self.frame_probe_retries.contains(*k))
            .map(|(k, entry)| (entry.last_used, k.clone()))
            .collect();
        let to_remove = excess.min(candidates.len());
        if to_remove == 0 {
            return;
        }
        if to_remove < candidates.len() {
            candidates.select_nth_unstable_by_key(to_remove, |(ts, _)| *ts);
        }
        for (_, key) in candidates.into_iter().take(to_remove) {
            self.probe_retries.remove(&key);
        }
    }

    fn enqueue_decode(
        &mut self,
        key: DecodeKey,
    ) -> Result<(), String> {
        if !self.in_flight.insert(key.clone()) {
            return Ok(());
        }
        let queue_pair = match self.ensure_worker() {
            Ok(queue_pair) => queue_pair,
            Err(err) => {
                self.in_flight.remove(&key);
                return Err(err);
            }
        };
        let (lock, cvar) = &*queue_pair;
        if let Ok(mut queue) = lock.lock() {
            queue.active.insert(key.clone());
            queue.pending.push_back(key);
            cvar.notify_one();
            Ok(())
        } else {
            self.in_flight.remove(&key);
            Err("image worker unavailable".into())
        }
    }

    fn ensure_worker(&mut self) -> Result<Arc<(Mutex<DecodeQueue>, Condvar)>, String> {
        if self.worker.is_none() {
            #[cfg(test)]
            if self.fail_worker_spawn {
                return Err("image worker unavailable: simulated thread spawn failure".into());
            }
            let queue = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
            let worker_queue = Arc::clone(&queue);
            let (res_tx, res_rx) = mpsc::sync_channel::<DecodeResponse>(WORKER_RESPONSE_BOUND);
            thread::Builder::new()
                .name("md-edit-img-decode".into())
                .spawn(move || {
                    let (lock, cvar) = &*worker_queue;
                    loop {
                        let next_key = {
                            let Ok(mut state) = lock.lock() else {
                                break;
                            };
                            loop {
                                if state.shutdown {
                                    return;
                                }
                                if let Some(key) = state.pending.pop_front() {
                                    if state.active.contains(&key) {
                                        break key;
                                    }
                                    continue;
                                }
                                state = match cvar.wait(state) {
                                    Ok(guard) => guard,
                                    Err(_) => return,
                                };
                            }
                        };
                        let result = decode_canvas(&next_key);
                        if res_tx
                            .send(DecodeResponse {
                                key: next_key,
                                result,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .map_err(|err| format!("image worker unavailable: {err}"))?;
            self.worker = Some(WorkerHandle { queue, rx: res_rx });
        }
        Ok(Arc::clone(
            &self.worker.as_ref().expect("worker spawned").queue,
        ))
    }

    fn finish_decode(
        &mut self,
        response: DecodeResponse,
    ) -> bool {
        self.in_flight.remove(&response.key);
        // Discard results superseded by newer layouts (including frames with no
        // images) so obsolete decodes neither displace active entries nor cause
        // redundant redraws.
        if !self.frame_keys.contains(&response.key) {
            return false;
        }
        match response.result {
            Ok(rgba) => {
                if self.failed.remove(&response.key).is_some() {
                    self.retry_failed_index_dirty = true;
                }
                self.pending_paths.remove(&response.key);
                let bytes = rgba.len();
                let id = self.next_id;
                self.next_id = self.next_id.checked_add(1).unwrap_or(1);
                self.clock += 1;
                let entry = CachedImage {
                    id,
                    width: response.key.canvas_w,
                    height: response.key.canvas_h,
                    rgba,
                    transmitted: false,
                    last_used: self.clock,
                };
                if let Some(old) = self.decoded.insert(response.key.clone(), entry) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.rgba.len());
                    self.by_id.remove(&old.id);
                    if old.transmitted {
                        self.pending_deletes.push(old.id);
                    }
                }
                self.by_id.insert(id, response.key);
                self.total_bytes += bytes;
                self.evict_if_needed();
            }
            Err(err) => {
                if err.changed {
                    // The file was replaced or modified while queued; drop the
                    // stale header and trigger a redraw so the new file is
                    // probed and decoded cleanly without recording a failure.
                    self.headers.remove(&response.key.stamp);
                    if self.failed.remove(&response.key).is_some() {
                        self.retry_failed_index_dirty = true;
                    }
                    return true;
                }
                if err.is_io {
                    // Drop any stale cached header so a subsequent permission
                    // or replacement change is re-probed cleanly.
                    self.headers.remove(&response.key.stamp);
                }
                self.clock += 1;
                let prev_attempts = self.failed.get(&response.key).map_or(0, |e| e.attempts);
                let (attempts, retry_after) = if err.is_io {
                    let next = prev_attempts.saturating_add(1);
                    if next < MAX_TRANSIENT_RETRIES {
                        let delay_ms = TRANSIENT_RETRY_BASE_MS << (next - 1);
                        (next, Some(Instant::now() + Duration::from_millis(delay_ms)))
                    } else {
                        (next, None)
                    }
                } else {
                    (MAX_TRANSIENT_RETRIES, None)
                };
                let source_path = self.pending_paths.remove(&response.key).or_else(|| {
                    self.failed
                        .get(&response.key)
                        .and_then(|e| e.source_path.clone())
                });
                self.frame_failed.insert(response.key.clone());
                self.failed.insert(
                    response.key,
                    FailedEntry {
                        reason: err.message,
                        last_used: self.clock,
                        retry_after,
                        attempts,
                        source_path,
                        allow_open: err.allow_open,
                    },
                );
                self.retry_failed_index_dirty = true;
                self.evict_failed_if_needed();
            }
        }
        true
    }

    fn evict_if_needed(&mut self) {
        while self.decoded.len() > self.max_cached_images
            || self.total_bytes > self.max_cached_bytes
        {
            let Some(oldest_key) = self
                .decoded
                .iter()
                .filter(|(key, _)| !self.frame_keys.contains(*key))
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(old) = self.decoded.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.rgba.len());
                self.by_id.remove(&old.id);
                if old.transmitted {
                    self.pending_deletes.push(old.id);
                }
            }
        }
    }
}

#[cfg(test)]
use std::fs;
