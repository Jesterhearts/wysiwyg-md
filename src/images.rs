//! Local image and math preview store, caching, and background decode queue.
//!
//! Trusted-local-image assumptions:
//! - Referenced local images are trusted user files, not adversarial polyglots
//!   or decompression bombs. Decode memory budgets and file, dimension, or
//!   pixel caps are intentionally omitted so large local photos decode without
//!   artificial limits.
//! - Header dimensions and EXIF orientation are probed upfront and cached by
//!   `FileStamp` so images reserve their true layout size on first load without
//!   reflowing from a single placeholder row.
//! - Decoded RGBA canvases use a soft `lru::LruCache`: visible images are
//!   always admitted (a terminal viewport naturally bounds how many images fit
//!   on screen), offscreen margin images prefetch while soft cache capacity
//!   remains, and non-visible entries evict from the LRU tail after each frame.
//! - Header, math-metric, and failure caches use unbounded `lru::LruCache`
//!   instances tagged with the last-used frame number so active-frame entries
//!   are never evicted mid-frame, and pause eviction during mouse drag gestures
//!   alongside a `FrameFsCache` of resolved paths, file stamps, and transient
//!   header probe errors.
//! - Decode or I/O failures are cached until the file's `FileStamp` changes or
//!   the user refreshes images (`ImageStore::refresh`), rather than scheduling
//!   background transient retry backoff timers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::hash::Hash;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;

use lru::LruCache;

use crate::markdown::ImageSizeHint;
#[cfg(test)]
use crate::theme::default_math_ink;

mod decode;
mod kitty;
mod math;
mod probe;
mod source;
mod svg;
mod types;
mod worker;

use decode::DecodeError;
pub use decode::compute_display_layout;
#[cfg(test)]
use decode::decode_canvas;
pub use kitty::KittyPlacement;
pub use kitty::write_delete_all;
pub use kitty::write_delete_placements;
pub use kitty::write_free_image;
pub use kitty::write_place_image;
pub use kitty::write_transmit_rgba;
use math::MathMetrics;
use math::compute_math_layout;
use math::probe_math;
use probe::ProbeError;
use probe::ProbedHeader;
use probe::probe_header;
use source::FileStamp;
use source::StampError;
use source::caption_for;
use source::file_stamp;
use source::format_badge;
pub use source::local_image_open_target;
pub use source::resolve_source;
pub use source::sanitize_text;
pub use types::CellSize;
pub(crate) use types::DecodeKey;
use types::DecodeSource;
pub use types::DisplayLayout;
pub use types::FallbackImage;
pub use types::FallbackKind;
use types::FileDecodeSource;
#[cfg(test)]
pub use types::ImageDisplay;
pub use types::ImageMode;
#[cfg(test)]
pub use types::LoadingImage;
use types::MAX_CACHED_BYTES;
use types::MAX_CACHED_IMAGES;
use types::MAX_FAILED_ENTRIES;
use types::MAX_HEADER_ENTRIES;
use types::MathDecodeSource;
pub use types::OpenTarget;
pub use types::PlacementMode;
pub use types::PlacementSizing;
pub(crate) use types::PlannedDisplay;
pub use types::ReadyImage;
pub use types::ResolvedSource;
use types::WORKER_RESPONSE_BOUND;
use worker::DecodeQueue;
use worker::DecodeResponse;
use worker::WorkerHandle;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MathProbeKey {
    latex: String,
    display: bool,
}

struct FailedEntry {
    reason: String,
    allow_open: bool,
}

struct CachedImage {
    id: u32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    transmitted: bool,
}

/// Per-frame filesystem lookup cache (path resolution, file stamps, and
/// transient header I/O errors). Cleared on each non-frozen `begin_frame()`
/// and retained across frames while `gesture_frozen` is true so filesystem
/// changes cannot shift image geometry or mouse targets mid-drag.
#[derive(Default)]
struct FrameFsCache {
    resolved: HashMap<(String, Option<PathBuf>), ResolvedSource>,
    stamps: HashMap<OsString, Result<FileStamp, StampError>>,
    transient_header_errors: HashMap<FileStamp, String>,
}

impl FrameFsCache {
    fn clear(&mut self) {
        self.resolved.clear();
        self.stamps.clear();
        self.transient_header_errors.clear();
    }
}

fn evict_lru_before<K: Eq + Hash, V>(
    cache: &mut LruCache<K, (V, u64)>,
    max_entries: usize,
    frame_id: u64,
) {
    while cache.len() > max_entries && cache.peek_lru().is_some_and(|(_, (_, f))| *f != frame_id) {
        cache.pop_lru();
    }
}

pub struct ImageStore {
    next_id: u32,
    frame_id: u64,
    max_cached_images: usize,
    max_cached_bytes: usize,
    max_header_entries: usize,
    max_failed_entries: usize,
    headers: LruCache<FileStamp, (Result<ProbedHeader, String>, u64)>,
    math_headers: LruCache<MathProbeKey, (Result<MathMetrics, String>, u64)>,
    failed: LruCache<DecodeKey, (FailedEntry, u64)>,
    decoded: LruCache<DecodeKey, CachedImage>,
    by_id: HashMap<u32, DecodeKey>,
    fs_cache: FrameFsCache,
    gesture_frozen: bool,
    in_flight: HashSet<DecodeKey>,
    deferred_responses: VecDeque<DecodeResponse>,
    frame_keys: HashSet<DecodeKey>,
    frame_order: Vec<DecodeKey>,
    pinned_ids: HashSet<u32>,
    pending_deletes: Vec<u32>,
    total_bytes: usize,
    worker: Option<WorkerHandle>,
    #[cfg(test)]
    sync_decode: bool,
    #[cfg(test)]
    fail_worker_spawn: bool,
}

impl Default for ImageStore {
    fn default() -> Self {
        Self {
            next_id: 1,
            frame_id: 0,
            max_cached_images: MAX_CACHED_IMAGES,
            max_cached_bytes: MAX_CACHED_BYTES,
            max_header_entries: MAX_HEADER_ENTRIES,
            max_failed_entries: MAX_FAILED_ENTRIES,
            headers: LruCache::unbounded(),
            math_headers: LruCache::unbounded(),
            failed: LruCache::unbounded(),
            decoded: LruCache::unbounded(),
            by_id: HashMap::new(),
            fs_cache: FrameFsCache::default(),
            gesture_frozen: false,
            in_flight: HashSet::new(),
            deferred_responses: VecDeque::new(),
            frame_keys: HashSet::new(),
            frame_order: Vec::new(),
            pinned_ids: HashSet::new(),
            pending_deletes: Vec::new(),
            total_bytes: 0,
            worker: None,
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
    pub fn decoded_count(&self) -> usize {
        self.decoded.len()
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
                    .filter_map(|key| key.file_stamp().map(|stamp| stamp.path.clone()))
                    .collect()
            },
        )
    }

    #[cfg(test)]
    pub fn deferred_response_count(&self) -> usize {
        self.deferred_responses.len()
    }

    /// Freeze image geometry lookups for the duration of a mouse drag gesture
    /// so filesystem changes cannot shift rows under the pointer before
    /// MouseUp resolves.
    pub fn set_gesture_frozen(
        &mut self,
        frozen: bool,
    ) {
        self.gesture_frozen = frozen;
        if !frozen {
            self.fs_cache.clear();
            evict_lru_before(&mut self.headers, self.max_header_entries, self.frame_id);
            evict_lru_before(
                &mut self.math_headers,
                self.max_header_entries,
                self.frame_id,
            );
            evict_lru_before(&mut self.failed, self.max_failed_entries, self.frame_id);
        }
    }

    /// Reset per-frame tracking before a layout pass begins geometry planning.
    pub fn begin_frame(&mut self) {
        self.frame_id = self.frame_id.wrapping_add(1);
        self.frame_keys.clear();
        self.frame_order.clear();
        self.pinned_ids.clear();
        if !self.gesture_frozen {
            self.fs_cache.clear();
        }
    }

    /// Synchronize active frame decodes in visibility priority order.
    ///
    /// Visible images are always admitted into the soft LRU cache; offscreen
    /// margin images prefetch while soft cache capacity remains; and
    /// `retained_ids` protects decoded image IDs still displayed by visible
    /// retained preview slices while a replacement decodes or syntax is
    /// temporarily incomplete.
    pub(crate) fn sync_frame_decodes(
        &mut self,
        visible: &[&DecodeKey],
        margin: &[&DecodeKey],
        retained_ids: &[u32],
    ) {
        self.frame_keys.clear();
        self.frame_order.clear();
        self.pinned_ids.clear();
        let mut active_bytes = 0usize;
        for &key in visible {
            if self.activate_key(key) {
                active_bytes = active_bytes.saturating_add(key.canvas_bytes());
            }
        }
        let mut extra_retained_count = 0usize;
        for &id in retained_ids {
            if let Some(key) = self.by_id.get(&id)
                && let Some(entry) = self.decoded.get_mut(key)
            {
                // Count retained previews whose key is not already in
                // `frame_keys` against the prefetch budget so offscreen margins
                // cannot exceed the soft cap on top of retained pixels.
                if self.pinned_ids.insert(id) && !self.frame_keys.contains(key) {
                    extra_retained_count += 1;
                    active_bytes = active_bytes.saturating_add(entry.rgba.len());
                }
            }
        }
        for &key in margin {
            if self.frame_keys.contains(key)
                || self
                    .decoded
                    .peek(key)
                    .is_some_and(|entry| self.pinned_ids.contains(&entry.id))
            {
                continue;
            }
            let bytes = key.canvas_bytes();
            if self.frame_keys.len().saturating_add(extra_retained_count) >= self.max_cached_images
                || active_bytes.saturating_add(bytes) > self.max_cached_bytes
            {
                continue;
            }
            if self.activate_key(key) {
                active_bytes = active_bytes.saturating_add(bytes);
            }
        }
        self.end_frame();
    }

    /// Prune obsolete queued decodes, reprioritize pending work to match the
    /// latest visibility order, drain obsolete completed buffers, and evict
    /// non-visible LRU entries.
    pub fn end_frame(&mut self) {
        if !self.gesture_frozen {
            evict_lru_before(&mut self.headers, self.max_header_entries, self.frame_id);
            evict_lru_before(
                &mut self.math_headers,
                self.max_header_entries,
                self.frame_id,
            );
            evict_lru_before(&mut self.failed, self.max_failed_entries, self.frame_id);
        }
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
        if let Some(worker) = self.worker.as_ref() {
            // Drain the bounded worker channel during end_frame in exact FIFO
            // order so obsolete completed buffers from scrolled-away viewports
            // are freed immediately.
            while let Ok(resp) = worker.rx.try_recv() {
                if self.frame_keys.contains(&resp.key) {
                    self.deferred_responses.push_back(resp);
                } else {
                    self.in_flight.remove(&resp.key);
                }
            }
            let (lock, cvar) = &*worker.queue;
            if let Ok(mut queue) = lock.lock() {
                let pending = &mut queue.pending;
                let mut remaining: HashSet<DecodeKey> = pending.drain(..).collect();
                for key in &self.frame_order {
                    if remaining.remove(key) {
                        pending.push_back(key.clone());
                    }
                }
                for obsolete in remaining {
                    self.in_flight.remove(&obsolete);
                }
                if !pending.is_empty() {
                    cvar.notify_one();
                }
            }
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.in_flight.is_empty()
    }

    pub fn poll_finished(&mut self) -> bool {
        let mut changed = false;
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
        if changed && !self.gesture_frozen {
            self.fs_cache.clear();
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
        let entry = self.decoded.peek(key)?;
        Some((entry.width, entry.height, &entry.rgba, entry.transmitted))
    }

    pub fn mark_transmitted(
        &mut self,
        id: u32,
    ) {
        if let Some(key) = self.by_id.get(&id)
            && let Some(entry) = self.decoded.peek_mut(key)
        {
            entry.transmitted = true;
        }
    }

    /// Marks every cached image as not yet transmitted to the terminal.
    ///
    /// Call this whenever terminal image memory is cleared (for example when
    /// disabling Kitty graphics mid-session) so re-enabling Kitty mode later
    /// retransmits cached RGBA canvases.
    pub fn mark_all_untransmitted(&mut self) {
        for (_, entry) in self.decoded.iter_mut() {
            entry.transmitted = false;
        }
        self.pending_deletes.clear();
    }

    /// Drop all cached image headers, decoded canvases, and failures so the
    /// next frame reloads fresh images from disk and frees old terminal data.
    pub fn refresh(&mut self) {
        for (_, entry) in self.decoded.iter() {
            if entry.transmitted {
                self.pending_deletes.push(entry.id);
            }
        }
        // Drop the worker handle so any in-flight decode from before the reload
        // cannot deliver stale pixels into the refreshed cache.
        self.worker = None;
        self.headers.clear();
        self.math_headers.clear();
        self.failed.clear();
        self.decoded.clear();
        self.by_id.clear();
        self.fs_cache.clear();
        self.in_flight.clear();
        self.deferred_responses.clear();
        self.frame_keys.clear();
        self.frame_order.clear();
        self.pinned_ids.clear();
        self.total_bytes = 0;
    }

    /// Stage 1: Resolve path, header dimensions, and layout geometry without
    /// enqueueing background decodes yet.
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
        let resolve_key = (src.to_owned(), base_dir.map(Path::to_path_buf));
        let resolved = self
            .fs_cache
            .resolved
            .entry(resolve_key)
            .or_insert_with(|| resolve_source(src, base_dir))
            .clone();
        let caption_text = caption_for(alt, src);
        match resolved {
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
                    return PlannedDisplay::Fallback(FallbackImage {
                        label: format_badge(mode, "Image", &caption_text, None),
                        kind: FallbackKind::Plain,
                        open_target: Some(open_target),
                    });
                }
                // Reuse file stamps across differently captioned references to
                // the same exact path spelling within a frame (or across frames
                // while `gesture_frozen`), keyed by OsString so `photo.png/`
                // and `photo.png` stay distinct.
                let stamp_key = path.as_os_str().to_os_string();
                let stamp_res = self
                    .fs_cache
                    .stamps
                    .entry(stamp_key.clone())
                    .or_insert_with(|| file_stamp(&path))
                    .clone();
                let stamp = match stamp_res {
                    Ok(stamp) => stamp,
                    Err(err) => {
                        let prefix = if err.kind == FallbackKind::Missing {
                            "Missing image"
                        } else {
                            "Unreadable image"
                        };
                        return PlannedDisplay::Fallback(FallbackImage {
                            label: format_badge(mode, prefix, &caption_text, Some(&err.message)),
                            kind: err.kind,
                            open_target: None,
                        });
                    }
                };
                let probed = match self.read_header(&stamp) {
                    Ok(header) => header,
                    Err(err) => {
                        return PlannedDisplay::Fallback(FallbackImage {
                            label: format_badge(
                                mode,
                                "Unreadable image",
                                &caption_text,
                                Some(&err.message),
                            ),
                            kind: FallbackKind::Error,
                            open_target: None,
                        });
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
                    source: DecodeSource::File(FileDecodeSource {
                        stamp,
                        format: probed.format,
                        orientation: probed.orientation,
                    }),
                    canvas_w: layout.canvas_w,
                    canvas_h: layout.canvas_h,
                    draw_w: layout.draw_w,
                    draw_h: layout.draw_h,
                    center_y: mode == ImageMode::Inline,
                };
                if let Some((entry, last_frame)) = self.failed.get_mut(&key) {
                    *last_frame = self.frame_id;
                    let reason = entry.reason.clone();
                    let open = entry.allow_open.then_some(open_target);
                    return PlannedDisplay::Fallback(FallbackImage {
                        label: format_badge(mode, "Unreadable image", &caption_text, Some(&reason)),
                        kind: FallbackKind::Error,
                        open_target: open,
                    });
                }
                if let Some(entry) = self.decoded.peek(&key) {
                    return PlannedDisplay::Ready(
                        ReadyImage {
                            id: entry.id,
                            cols: layout.cols,
                            rows: layout.rows,
                            px_w: entry.width,
                            px_h: entry.height,
                            caption: Some(caption_text),
                            open_target: Some(open_target),
                        },
                        key,
                    );
                }
                #[cfg(test)]
                if self.sync_decode {
                    return match decode_canvas(&key) {
                        Ok(rgba) => {
                            let id = self.insert_decoded(key.clone(), rgba);
                            PlannedDisplay::Ready(
                                ReadyImage {
                                    id,
                                    cols: layout.cols,
                                    rows: layout.rows,
                                    px_w: layout.canvas_w,
                                    px_h: layout.canvas_h,
                                    caption: Some(caption_text),
                                    open_target: Some(open_target),
                                },
                                key,
                            )
                        }
                        Err(DecodeError::Changed) => {
                            if let Some(stamp) = key.file_stamp() {
                                self.headers.pop(stamp);
                            }
                            self.fs_cache.stamps.remove(&stamp_key);
                            PlannedDisplay::Pending {
                                key,
                                cols: layout.cols,
                                rows: layout.rows,
                                caption: Some(caption_text),
                                open_target: Some(open_target),
                            }
                        }
                        Err(
                            DecodeError::Failed(reason) | DecodeError::WorkerUnavailable(reason),
                        ) => {
                            self.failed.put(
                                key,
                                (
                                    FailedEntry {
                                        reason: reason.clone(),
                                        allow_open: false,
                                    },
                                    self.frame_id,
                                ),
                            );
                            PlannedDisplay::Fallback(FallbackImage {
                                label: format_badge(
                                    mode,
                                    "Unreadable image",
                                    &caption_text,
                                    Some(&reason),
                                ),
                                kind: FallbackKind::Error,
                                open_target: None,
                            })
                        }
                    };
                }
                PlannedDisplay::Pending {
                    key,
                    cols: layout.cols,
                    rows: layout.rows,
                    caption: Some(caption_text),
                    open_target: Some(open_target),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_math_geometry(
        &mut self,
        latex: &str,
        display_style: bool,
        mode: ImageMode,
        viewport: (u16, u16),
        cell: CellSize,
        kitty: bool,
        ink: [u8; 3],
    ) -> PlannedDisplay {
        if !kitty {
            return PlannedDisplay::Fallback(FallbackImage {
                label: sanitize_text(latex),
                kind: FallbackKind::Plain,
                open_target: None,
            });
        }
        let probe_key = MathProbeKey {
            latex: latex.to_owned(),
            display: display_style,
        };
        let metrics = match self.read_math_header(&probe_key) {
            Ok(metrics) => metrics,
            Err(reason) => {
                let label = match mode {
                    ImageMode::Inline => format!("[math err: {reason}]"),
                    ImageMode::Block => format!("[Math error: {reason}]"),
                };
                return PlannedDisplay::Fallback(FallbackImage {
                    label,
                    kind: FallbackKind::Error,
                    open_target: None,
                });
            }
        };
        let layout = compute_math_layout(metrics, mode, viewport, cell);
        let key = DecodeKey {
            source: DecodeSource::Math(MathDecodeSource {
                latex: latex.to_owned(),
                display: display_style,
                ink,
                font_size_milli: layout.font_size_milli,
                padding_milli: layout.padding_milli,
                y_offset: layout.y_offset,
            }),
            canvas_w: layout.display.canvas_w,
            canvas_h: layout.display.canvas_h,
            draw_w: layout.display.draw_w,
            draw_h: layout.display.draw_h,
            center_y: false,
        };
        if let Some((entry, last_frame)) = self.failed.get_mut(&key) {
            *last_frame = self.frame_id;
            let reason = entry.reason.clone();
            let label = match mode {
                ImageMode::Inline => format!("[math err: {reason}]"),
                ImageMode::Block => format!("[Math error: {reason}]"),
            };
            return PlannedDisplay::Fallback(FallbackImage {
                label,
                kind: FallbackKind::Error,
                open_target: None,
            });
        }
        if let Some(entry) = self.decoded.peek(&key) {
            return PlannedDisplay::Ready(
                ReadyImage {
                    id: entry.id,
                    cols: layout.display.cols,
                    rows: layout.display.rows,
                    px_w: entry.width,
                    px_h: entry.height,
                    caption: None,
                    open_target: None,
                },
                key,
            );
        }
        #[cfg(test)]
        if self.sync_decode {
            return match decode_canvas(&key) {
                Ok(rgba) => {
                    let id = self.insert_decoded(key.clone(), rgba);
                    PlannedDisplay::Ready(
                        ReadyImage {
                            id,
                            cols: layout.display.cols,
                            rows: layout.display.rows,
                            px_w: layout.display.canvas_w,
                            px_h: layout.display.canvas_h,
                            caption: None,
                            open_target: None,
                        },
                        key,
                    )
                }
                Err(DecodeError::Changed) => PlannedDisplay::Pending {
                    key,
                    cols: layout.display.cols,
                    rows: layout.display.rows,
                    caption: None,
                    open_target: None,
                },
                Err(DecodeError::Failed(reason) | DecodeError::WorkerUnavailable(reason)) => {
                    self.failed.put(
                        key,
                        (
                            FailedEntry {
                                reason: reason.clone(),
                                allow_open: false,
                            },
                            self.frame_id,
                        ),
                    );
                    let label = match mode {
                        ImageMode::Inline => format!("[math err: {reason}]"),
                        ImageMode::Block => format!("[Math error: {reason}]"),
                    };
                    PlannedDisplay::Fallback(FallbackImage {
                        label,
                        kind: FallbackKind::Error,
                        open_target: None,
                    })
                }
            };
        }
        PlannedDisplay::Pending {
            key,
            cols: layout.display.cols,
            rows: layout.display.rows,
            caption: None,
            open_target: None,
        }
    }

    fn activate_key(
        &mut self,
        key: &DecodeKey,
    ) -> bool {
        if let Some((_, last_frame)) = self.failed.get_mut(key) {
            *last_frame = self.frame_id;
            return false;
        }
        if self.decoded.get_mut(key).is_none()
            && !self.in_flight.contains(key)
            && let Err(reason) = self.enqueue_decode(key.clone())
        {
            // Defer applying worker-startup failures until `poll_finished` runs
            // outside drags/input bursts so image geometry stays frozen while
            // `gesture_frozen` is active.
            self.in_flight.insert(key.clone());
            self.deferred_responses.push_back(DecodeResponse {
                key: key.clone(),
                result: Err(DecodeError::WorkerUnavailable(reason)),
            });
        }
        if self.frame_keys.insert(key.clone()) {
            self.frame_order.push(key.clone());
            true
        } else {
            false
        }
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
            PlannedDisplay::Ready(ready, key) => {
                self.activate_key(&key);
                ImageDisplay::Ready(ready)
            }
            PlannedDisplay::Pending {
                key,
                cols,
                rows,
                caption,
                open_target,
            } => {
                self.activate_key(&key);
                let cap = caption.as_deref().unwrap_or("image");
                ImageDisplay::Loading(LoadingImage {
                    cols,
                    rows,
                    caption: Some(format!("Loading {cap}...")),
                    open_target,
                })
            }
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_math(
        &mut self,
        latex: &str,
        display_style: bool,
        mode: ImageMode,
        viewport: (u16, u16),
        cell: CellSize,
        kitty: bool,
        theme: crate::terminal::TerminalTheme,
    ) -> ImageDisplay {
        match self.plan_math_geometry(
            latex,
            display_style,
            mode,
            viewport,
            cell,
            kitty,
            default_math_ink(theme),
        ) {
            PlannedDisplay::Fallback(fb) => ImageDisplay::Fallback(fb),
            PlannedDisplay::Ready(ready, key) => {
                self.activate_key(&key);
                ImageDisplay::Ready(ready)
            }
            PlannedDisplay::Pending {
                key, cols, rows, ..
            } => {
                self.activate_key(&key);
                ImageDisplay::Loading(LoadingImage {
                    cols,
                    rows,
                    caption: None,
                    open_target: None,
                })
            }
        }
    }

    fn read_header(
        &mut self,
        stamp: &FileStamp,
    ) -> Result<ProbedHeader, ProbeError> {
        if let Some((cached, last_frame)) = self.headers.get_mut(stamp) {
            *last_frame = self.frame_id;
            return cached.clone().map_err(ProbeError::format);
        }
        if let Some(message) = self.fs_cache.transient_header_errors.get(stamp) {
            return Err(ProbeError {
                message: message.clone(),
                cacheable: false,
            });
        }
        match probe_header(&stamp.path) {
            Ok(header) => {
                self.headers.put(stamp.clone(), (Ok(header), self.frame_id));
                Ok(header)
            }
            Err(err) => {
                if err.cacheable {
                    self.headers
                        .put(stamp.clone(), (Err(err.message.clone()), self.frame_id));
                } else {
                    self.fs_cache
                        .transient_header_errors
                        .insert(stamp.clone(), err.message.clone());
                }
                Err(err)
            }
        }
    }

    fn read_math_header(
        &mut self,
        key: &MathProbeKey,
    ) -> Result<MathMetrics, String> {
        if let Some((cached, last_frame)) = self.math_headers.get_mut(key) {
            *last_frame = self.frame_id;
            return cached.clone();
        }
        let metrics = probe_math(&key.latex, key.display);
        self.math_headers
            .put(key.clone(), (metrics.clone(), self.frame_id));
        metrics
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
            self.worker = Some(WorkerHandle::spawn()?);
        }
        Ok(Arc::clone(
            &self.worker.as_ref().expect("worker spawned").queue,
        ))
    }

    fn insert_decoded(
        &mut self,
        key: DecodeKey,
        rgba: Vec<u8>,
    ) -> u32 {
        self.failed.pop(&key);
        let bytes = rgba.len();
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        let entry = CachedImage {
            id,
            width: key.canvas_w,
            height: key.canvas_h,
            rgba,
            transmitted: false,
        };
        if let Some(old) = self.decoded.put(key.clone(), entry) {
            self.total_bytes = self.total_bytes.saturating_sub(old.rgba.len());
            self.by_id.remove(&old.id);
            if old.transmitted {
                self.pending_deletes.push(old.id);
            }
        }
        self.by_id.insert(id, key);
        self.total_bytes += bytes;
        id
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
                self.insert_decoded(response.key, rgba);
                self.evict_if_needed();
            }
            Err(DecodeError::Changed) => {
                // The file was replaced or modified while queued; drop the
                // stale header and trigger a redraw so the new file is probed
                // and decoded cleanly without recording a failure.
                if let Some(stamp) = response.key.file_stamp() {
                    self.headers.pop(stamp);
                }
                self.failed.pop(&response.key);
                return true;
            }
            Err(DecodeError::Failed(reason)) => {
                self.failed.put(
                    response.key,
                    (
                        FailedEntry {
                            reason,
                            allow_open: false,
                        },
                        self.frame_id,
                    ),
                );
            }
            Err(DecodeError::WorkerUnavailable(reason)) => {
                self.failed.put(
                    response.key,
                    (
                        FailedEntry {
                            reason,
                            allow_open: true,
                        },
                        self.frame_id,
                    ),
                );
            }
        }
        true
    }

    fn evict_if_needed(&mut self) {
        while (self.decoded.len() > self.max_cached_images
            || self.total_bytes > self.max_cached_bytes)
            && self.decoded.peek_lru().is_some_and(|(key, entry)| {
                !self.frame_keys.contains(key) && !self.pinned_ids.contains(&entry.id)
            })
        {
            if let Some((_, old)) = self.decoded.pop_lru() {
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
pub(crate) fn write_test_png(
    path: &Path,
    width: u32,
    height: u32,
    rgba: [u8; 4],
) {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    img.save(path).unwrap();
}

/// Writes a PNG with a valid IHDR chunk (so header probing succeeds and
/// reserves layout geometry) and a truncated image body (so pixel decoding
/// fails asynchronously).
#[cfg(test)]
pub(crate) fn write_truncated_test_png(
    path: &Path,
    width: u32,
    height: u32,
) {
    let mut img = image::RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            img.put_pixel(
                x,
                y,
                image::Rgba([(x * 7) as u8, (y * 13) as u8, (x ^ y) as u8, 255]),
            );
        }
    }
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    let keep = (buf.len() / 2).max(41).min(buf.len() - 12);
    std::fs::write(path, &buf[..keep]).unwrap();
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::Condvar;
    use std::sync::Mutex;
    use std::sync::mpsc;

    use image::metadata::Orientation;

    use super::*;
    use crate::images::probe::SupportedFormat;

    #[test]
    fn soft_lru_admits_visible_images_and_evicts_non_visible_without_thrashing() {
        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(20, 20, image::Rgba([1, 2, 3, 255]));
        for i in 0..3 {
            img.save(dir.path().join(format!("img{i}.png"))).unwrap();
        }
        let mut store = ImageStore::with_limits(2, MAX_CACHED_BYTES);
        store.sync_decode = true;

        // Visible images are always admitted even when a frame temporarily
        // exceeds the soft 2-image cache cap.
        store.begin_frame();
        for i in 0..3 {
            let d = store.resolve(
                &format!("img{i}.png"),
                "img",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            assert!(matches!(d, ImageDisplay::Ready(_)));
        }
        store.end_frame();
        assert_eq!(store.decoded.len(), 3);

        // Once img0 and img1 leave the active frame, end_frame evicts oldest
        // non-visible entries back down to the soft cap of 2.
        store.begin_frame();
        assert!(matches!(
            store.resolve(
                "img2.png",
                "2",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            ),
            ImageDisplay::Ready(_)
        ));
        store.end_frame();
        assert_eq!(store.decoded.len(), 2);

        // Failure cache protects active-frame entries via frame_id and trims
        // back to cap once scrolled away.
        let mut fail_store = ImageStore::with_limits(4, MAX_CACHED_BYTES).with_failed_limit(2);
        fail_store.sync_decode = true;
        for i in 0..4 {
            write_truncated_test_png(&dir.path().join(format!("bad{i}.png")), 20, 20);
        }
        for round in 0..3 {
            fail_store.begin_frame();
            for i in 0..4 {
                let d = fail_store.resolve(
                    &format!("bad{i}.png"),
                    "bad",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                assert!(matches!(d, ImageDisplay::Fallback(_)));
            }
            fail_store.end_frame();
            assert_eq!(fail_store.failed.len(), 4, "round {round}");
        }
        fail_store.begin_frame();
        fail_store.end_frame();
        assert_eq!(fail_store.failed.len(), 2);
    }

    #[test]
    fn cache_invalidates_on_same_size_same_mtime_replacement_and_recovers_after_chmod() {
        let dir = tempfile::tempdir().unwrap();
        let red_path = dir.path().join("photo.bmp");
        let blue_path = dir.path().join("replacement.bmp");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([255, 0, 0, 255]))
            .save(&red_path)
            .unwrap();
        image::RgbaImage::from_pixel(20, 20, image::Rgba([0, 0, 255, 255]))
            .save(&blue_path)
            .unwrap();
        let mtime = fs::metadata(&red_path).unwrap().modified().unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&blue_path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(
            fs::metadata(&red_path).unwrap().len(),
            fs::metadata(&blue_path).unwrap().len()
        );

        let mut store = ImageStore::synchronous();
        store.begin_frame();
        let first = store.resolve(
            "photo.bmp",
            "Photo",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        store.end_frame();
        let ImageDisplay::Ready(first) = first else {
            panic!("expected Ready");
        };
        let (_, _, rgba1, _) = store.image_data(first.id).unwrap();
        assert_eq!(&rgba1[0..4], &[255, 0, 0, 255]);

        // Replace file with a different inode that has the exact same length
        // and modification timestamp.
        fs::rename(&blue_path, &red_path).unwrap();
        store.begin_frame();
        let second = store.resolve(
            "photo.bmp",
            "Photo",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        store.end_frame();
        let ImageDisplay::Ready(second) = second else {
            panic!("expected Ready after replacement");
        };
        let (_, _, rgba2, _) = store.image_data(second.id).unwrap();
        assert_eq!(&rgba2[0..4], &[0, 0, 255, 255]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm_path = dir.path().join("locked.png");
            image::RgbaImage::from_pixel(20, 20, image::Rgba([0, 200, 0, 255]))
                .save(&perm_path)
                .unwrap();
            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::File::open(&perm_path).is_err() {
                store.begin_frame();
                let denied = store.resolve(
                    "locked.png",
                    "Locked",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                store.end_frame();
                assert!(matches!(denied, ImageDisplay::Fallback(_)));

                // Transient header I/O errors stay frozen while dragging, then
                // recover immediately after unfreezing.
                store.set_gesture_frozen(true);
                fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
                store.begin_frame();
                let frozen_denied = store.plan_geometry(
                    "locked.png",
                    "Locked",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                store.end_frame();
                assert!(matches!(frozen_denied, PlannedDisplay::Fallback(_)));

                store.set_gesture_frozen(false);
                store.begin_frame();
                let recovered = store.resolve(
                    "locked.png",
                    "Locked",
                    ImageSizeHint::default(),
                    ImageMode::Block,
                    Some(dir.path()),
                    (60, 20),
                    CellSize::default(),
                    true,
                );
                store.end_frame();
                assert!(matches!(recovered, ImageDisplay::Ready(_)));
            } else {
                fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
    }

    #[test]
    fn end_frame_reprioritizes_pending_queue_and_trims_oversized_caches() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..4 {
            write_truncated_test_png(&dir.path().join(format!("bad{i}.png")), 20, 20);
        }

        // Frame 1 tags 4 headers and 4 failures above the limit of 2.
        let mut store = ImageStore::with_limits(4, MAX_CACHED_BYTES)
            .with_header_limit(2)
            .with_failed_limit(2);
        store.sync_decode = true;
        store.begin_frame();
        for i in 0..4 {
            let _ = store.resolve(
                &format!("bad{i}.png"),
                "bad",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
        }
        store.end_frame();
        assert_eq!(store.header_count(), 4);
        assert_eq!(store.failed_count(), 4);

        // Switching to an image-free frame advances frame_id and trims both
        // caches back to their limits immediately.
        store.begin_frame();
        store.end_frame();
        assert_eq!(store.header_count(), 2);
        assert_eq!(store.failed_count(), 2);

        // Deterministic pending-queue reprioritization test without a racing
        // worker thread.
        let mut reprio = ImageStore::default();
        let queue = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
        let (_tx, rx) = mpsc::channel::<DecodeResponse>();
        reprio.worker = Some(WorkerHandle {
            queue: Arc::clone(&queue),
            rx,
        });
        let make_key = |name: &str| {
            let p = dir.path().join(name);
            DecodeKey {
                source: DecodeSource::File(FileDecodeSource {
                    stamp: file_stamp(&p).unwrap(),
                    format: SupportedFormat::Png,
                    orientation: Orientation::NoTransforms,
                }),
                canvas_w: 20,
                canvas_h: 20,
                draw_w: 20,
                draw_h: 20,
                center_y: false,
            }
        };
        let keys: Vec<DecodeKey> = (0..4).map(|i| make_key(&format!("bad{i}.png"))).collect();
        {
            let mut state = queue.0.lock().unwrap();
            for k in &keys {
                state.pending.push_back(k.clone());
                reprio.in_flight.insert(k.clone());
            }
        }
        reprio.begin_frame();
        reprio.sync_frame_decodes(&[&keys[2], &keys[3], &keys[1]], &[], &[]);

        assert_eq!(
            reprio.queued_decode_paths(),
            vec![
                keys[2].file_stamp().unwrap().path.clone(),
                keys[3].file_stamp().unwrap().path.clone(),
                keys[1].file_stamp().unwrap().path.clone(),
            ]
        );
        assert!(!reprio.in_flight.contains(&keys[0]));
        assert!(reprio.in_flight.contains(&keys[1]));
    }

    #[test]
    fn deferred_responses_drain_obsolete_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let p0 = dir.path().join("a.png");
        let p1 = dir.path().join("b.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&p0)
            .unwrap();
        image::RgbaImage::from_pixel(20, 20, image::Rgba([40, 50, 60, 255]))
            .save(&p1)
            .unwrap();

        let mut store = ImageStore::default();
        let queue = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
        let (tx, rx) = mpsc::sync_channel::<DecodeResponse>(WORKER_RESPONSE_BOUND);
        store.worker = Some(WorkerHandle { queue, rx });
        let k0 = DecodeKey {
            source: DecodeSource::File(FileDecodeSource {
                stamp: file_stamp(&p0).unwrap(),
                format: SupportedFormat::Png,
                orientation: Orientation::NoTransforms,
            }),
            canvas_w: 20,
            canvas_h: 20,
            draw_w: 20,
            draw_h: 20,
            center_y: false,
        };
        let k1 = DecodeKey {
            source: DecodeSource::File(FileDecodeSource {
                stamp: file_stamp(&p1).unwrap(),
                format: SupportedFormat::Png,
                orientation: Orientation::NoTransforms,
            }),
            canvas_w: 20,
            canvas_h: 20,
            draw_w: 20,
            draw_h: 20,
            center_y: false,
        };
        store.in_flight.insert(k0.clone());
        store.in_flight.insert(k1.clone());
        tx.send(DecodeResponse {
            key: k0.clone(),
            result: Ok(vec![0; 20 * 20 * 4]),
        })
        .unwrap();
        tx.send(DecodeResponse {
            key: k1.clone(),
            result: Ok(vec![0; 20 * 20 * 4]),
        })
        .unwrap();

        store.begin_frame();
        store.sync_frame_decodes(&[&k1], &[], &[]);
        assert!(!store.in_flight.contains(&k0));
        assert!(store.in_flight.contains(&k1));
        assert_eq!(store.deferred_response_count(), 1);
        assert!(store.decoded.is_empty());

        store.begin_frame();
        store.sync_frame_decodes(&[], &[], &[]);
        assert_eq!(store.deferred_response_count(), 0);
        assert!(!store.has_pending());
    }

    #[test]
    fn within_frame_stamp_reuse_resets_on_begin_frame() {
        let dir = tempfile::tempdir().unwrap();
        let dup_path = dir.path().join("dup.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([10, 20, 30, 255]))
            .save(&dup_path)
            .unwrap();
        let mut store = ImageStore::default();
        store.begin_frame();
        let first = store.plan_geometry(
            "dup.png",
            "dup",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        image::RgbaImage::from_pixel(160, 120, image::Rgba([200, 10, 10, 255]))
            .save(&dup_path)
            .unwrap();
        let second = store.plan_geometry(
            "dup.png",
            "dup",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        assert_eq!(first, second);
        let diff_caption = store.plan_geometry(
            "dup.png",
            "different caption",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let (first_cols, first_rows) = match &first {
            PlannedDisplay::Pending { cols, rows, .. } => (*cols, *rows),
            other => panic!("expected Pending, got {other:?}"),
        };
        let (diff_cols, diff_rows) = match &diff_caption {
            PlannedDisplay::Pending { cols, rows, .. } => (*cols, *rows),
            other => panic!("expected Pending, got {other:?}"),
        };
        assert_eq!((first_cols, first_rows), (diff_cols, diff_rows));

        store.begin_frame();
        let next_frame = store.plan_geometry(
            "dup.png",
            "dup",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        assert_ne!(first, next_frame);
    }

    #[test]
    fn trailing_separator_stays_distinct_in_stamp_cache() {
        let dir = tempfile::tempdir().unwrap();

        #[cfg(unix)]
        {
            let good_png = dir.path().join("sep_target.png");
            image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
                .save(&good_png)
                .unwrap();
            let mut sep_store = ImageStore::default();
            sep_store.begin_frame();
            let bad = sep_store.plan_geometry(
                "sep_target.png/",
                "bad",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            let good = sep_store.plan_geometry(
                "sep_target.png",
                "good",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            sep_store.end_frame();
            assert!(matches!(bad, PlannedDisplay::Fallback(_)));
            assert!(matches!(good, PlannedDisplay::Pending { .. }));
        }
    }

    #[test]
    fn gesture_freeze_worker_spawn_failure_and_truncated_files() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Gesture freeze pauses header eviction and preserves cached file
        //    stamps across frames (including differently captioned references
        //    to the same path), then clears stamps and trims stale headers on
        //    unfreeze.
        let dup_png = dir.path().join("frozen_dup.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([30, 90, 150, 255]))
            .save(&dup_png)
            .unwrap();
        let mut dup_store = ImageStore::synchronous().with_header_limit(2);
        dup_store.begin_frame();
        assert!(matches!(
            dup_store.resolve(
                "frozen_dup.png",
                "cap A",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            ),
            ImageDisplay::Ready(_)
        ));
        dup_store.end_frame();

        fs::remove_file(&dup_png).unwrap();
        dup_store.set_gesture_frozen(true);
        dup_store.begin_frame();
        let plan_a = dup_store.plan_geometry(
            "frozen_dup.png",
            "cap A",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let plan_b = dup_store.plan_geometry(
            "frozen_dup.png",
            "cap B",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        dup_store.end_frame();
        assert!(matches!(plan_a, PlannedDisplay::Ready(_, _)));
        assert!(
            matches!(plan_b, PlannedDisplay::Ready(_, _)),
            "differently captioned reference to same path must reuse frozen stamp"
        );

        // Unfreezing clears cached path resolutions and stamps so changes on
        // disk (including ambiguous query-string filenames like
        // `photo.png?v=1`) take effect on the next frame, while remaining
        // frozen during a drag.
        let ambig_decoded = dir.path().join("ambig name.png");
        let ambig_lit = dir.path().join("ambig%20name.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 20, 30, 255]))
            .save(&ambig_lit)
            .unwrap();
        dup_store.set_gesture_frozen(false);
        dup_store.begin_frame();
        let before_ambig = dup_store.plan_geometry(
            "ambig%20name.png",
            "ambig",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        dup_store.end_frame();
        dup_store.set_gesture_frozen(true);
        image::RgbaImage::from_pixel(120, 80, image::Rgba([200, 10, 10, 255]))
            .save(&ambig_decoded)
            .unwrap();
        dup_store.begin_frame();
        let frozen_ambig = dup_store.plan_geometry(
            "ambig%20name.png",
            "ambig",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        dup_store.end_frame();
        assert_eq!(before_ambig, frozen_ambig);

        dup_store.set_gesture_frozen(false);
        dup_store.begin_frame();
        let unfrozen_ambig = dup_store.plan_geometry(
            "ambig%20name.png",
            "ambig",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        assert_ne!(before_ambig, unfrozen_ambig);
        assert!(matches!(
            dup_store.plan_geometry(
                "frozen_dup.png",
                "cap A",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            ),
            PlannedDisplay::Fallback(FallbackImage {
                kind: FallbackKind::Missing,
                ..
            })
        ));
        dup_store.end_frame();

        // 2. Worker thread startup failures stay deferred while gesture_frozen
        //    so geometry cannot shift mid-drag, then record `allow_open: true`
        //    when `poll_finished` runs.
        let fail_png = dir.path().join("worker_fail.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 40, 60, 255]))
            .save(&fail_png)
            .unwrap();
        let mut fail_worker_store = ImageStore {
            fail_worker_spawn: true,
            ..ImageStore::default()
        };
        fail_worker_store.set_gesture_frozen(true);
        fail_worker_store.begin_frame();
        let PlannedDisplay::Pending { key: fkey, .. } = fail_worker_store.plan_geometry(
            "worker_fail.png",
            "w",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        ) else {
            panic!("expected Pending before sync_frame_decodes");
        };
        fail_worker_store.sync_frame_decodes(&[&fkey], &[], &[]);
        // A second frozen frame before `poll_finished` keeps Pending geometry
        // intact instead of collapsing to a 1-row error label mid-gesture.
        fail_worker_store.begin_frame();
        let still_pending = fail_worker_store.plan_geometry(
            "worker_fail.png",
            "w",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        assert!(matches!(still_pending, PlannedDisplay::Pending { .. }));
        fail_worker_store.sync_frame_decodes(&[&fkey], &[], &[]);
        assert_eq!(fail_worker_store.deferred_response_count(), 1);

        fail_worker_store.set_gesture_frozen(false);
        assert!(
            fail_worker_store.poll_finished(),
            "worker spawn failure must request a redraw"
        );
        assert!(!fail_worker_store.has_pending());
        assert!(fail_worker_store.failed.contains(&fkey));
        fail_worker_store.begin_frame();
        let after = fail_worker_store.plan_geometry(
            "worker_fail.png",
            "w",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        assert!(matches!(
            after,
            PlannedDisplay::Fallback(FallbackImage {
                kind: FallbackKind::Error,
                open_target: Some(_),
                ..
            })
        ));
        fail_worker_store.end_frame();

        // 3. Truncated PNG and BMP fail cleanly with FallbackKind::Error.
        let trunc_png = dir.path().join("truncated.png");
        image::RgbaImage::from_pixel(200, 200, image::Rgba([20, 40, 60, 255]))
            .save(&trunc_png)
            .unwrap();
        let full_png = fs::read(&trunc_png).unwrap();
        fs::write(&trunc_png, &full_png[..full_png.len() / 2]).unwrap();

        let trunc_bmp = dir.path().join("truncated.bmp");
        image::RgbaImage::from_pixel(200, 200, image::Rgba([20, 40, 60, 255]))
            .save(&trunc_bmp)
            .unwrap();
        let full_bmp = fs::read(&trunc_bmp).unwrap();
        fs::write(&trunc_bmp, &full_bmp[..full_bmp.len() / 2]).unwrap();

        let mut trunc_store = ImageStore::synchronous();
        for name in ["truncated.png", "truncated.bmp"] {
            trunc_store.begin_frame();
            let display = trunc_store.resolve(
                name,
                "img",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            trunc_store.end_frame();
            assert!(
                matches!(
                    display,
                    ImageDisplay::Fallback(FallbackImage {
                        kind: FallbackKind::Error,
                        ..
                    })
                ),
                "{name} should fail decode"
            );
        }
    }
}
