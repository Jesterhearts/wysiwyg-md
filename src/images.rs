//! Local image and math preview store, caching, and background decode queue.
//!
//! Trusted-local-image assumptions:
//! - Referenced local images are trusted user files, not adversarial polyglots
//!   or decompression bombs. Decode memory budgets and file, dimension, or
//!   pixel caps are intentionally omitted so large local photos decode without
//!   artificial limits.
//! - Header dimensions and EXIF orientation are probed upfront with bounded
//!   header reads and cached by `FileStamp` so images reserve their true layout
//!   size on first load without reflowing from a single placeholder row.
//! - Decode or I/O failures are cached until the file's `FileStamp` changes or
//!   the user refreshes images (`ImageStore::refresh`), rather than scheduling
//!   background transient retry backoff timers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;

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
pub(crate) use types::AdmitOutcome;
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
pub(crate) use types::PlannedDisplay;
pub use types::ReadyImage;
pub use types::ResolvedSource;
use types::WORKER_RESPONSE_BOUND;
use worker::DecodeQueue;
use worker::DecodeResponse;
use worker::WorkerHandle;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PlanSource {
    File {
        src: String,
        alt: String,
        size: ImageSizeHint,
        base_dir: Option<PathBuf>,
    },
    Math {
        latex: String,
        display: bool,
        ink: [u8; 3],
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PlanCacheKey {
    source: PlanSource,
    mode: ImageMode,
    viewport: (u16, u16),
    cell: CellSize,
    kitty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MathProbeKey {
    latex: String,
    display: bool,
}

struct CachedMathHeader {
    metrics: Result<MathMetrics, String>,
    last_used: u64,
}

#[derive(Clone, Default)]
struct PlanPins {
    stamp_pin: Option<(OsString, Result<FileStamp, StampError>)>,
    header_pin: Option<FileStamp>,
    math_header_pin: Option<MathProbeKey>,
    failed_pins: Vec<DecodeKey>,
}

#[derive(Clone)]
struct CachedPlan {
    display: PlannedDisplay,
    pins: PlanPins,
}

struct CachedHeader {
    header: Result<ProbedHeader, String>,
    last_used: u64,
}

struct FailedEntry {
    reason: String,
    last_used: u64,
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

pub struct ImageStore {
    next_id: u32,
    clock: u64,
    max_cached_images: usize,
    max_cached_bytes: usize,
    max_header_entries: usize,
    max_failed_entries: usize,
    headers: HashMap<FileStamp, CachedHeader>,
    frame_headers: HashSet<FileStamp>,
    math_headers: HashMap<MathProbeKey, CachedMathHeader>,
    frame_math_headers: HashSet<MathProbeKey>,
    decoded: HashMap<DecodeKey, CachedImage>,
    by_id: HashMap<u32, DecodeKey>,
    failed: HashMap<DecodeKey, FailedEntry>,
    frame_failed: HashSet<DecodeKey>,
    gesture_frozen: bool,
    last_frame_plans: HashMap<PlanCacheKey, CachedPlan>,
    curr_frame_plans: HashMap<PlanCacheKey, CachedPlan>,
    last_frame_stamps: HashMap<OsString, Result<FileStamp, StampError>>,
    curr_frame_stamps: HashMap<OsString, Result<FileStamp, StampError>>,
    in_flight: HashSet<DecodeKey>,
    deferred_responses: VecDeque<DecodeResponse>,
    frame_keys: HashSet<DecodeKey>,
    frame_order: Vec<DecodeKey>,
    frame_bytes: usize,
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
            clock: 0,
            max_cached_images: MAX_CACHED_IMAGES,
            max_cached_bytes: MAX_CACHED_BYTES,
            max_header_entries: MAX_HEADER_ENTRIES,
            max_failed_entries: MAX_FAILED_ENTRIES,
            headers: HashMap::new(),
            frame_headers: HashSet::new(),
            math_headers: HashMap::new(),
            frame_math_headers: HashSet::new(),
            decoded: HashMap::new(),
            by_id: HashMap::new(),
            failed: HashMap::new(),
            frame_failed: HashSet::new(),
            gesture_frozen: false,
            last_frame_plans: HashMap::new(),
            curr_frame_plans: HashMap::new(),
            last_frame_stamps: HashMap::new(),
            curr_frame_stamps: HashMap::new(),
            in_flight: HashSet::new(),
            deferred_responses: VecDeque::new(),
            frame_keys: HashSet::new(),
            frame_order: Vec::new(),
            frame_bytes: 0,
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
        // Always clear per-frame pins so images that leave the viewport during
        // a frozen gesture or queued-input burst are released immediately;
        // reused frozen plans reapply their own pins.
        self.frame_headers.clear();
        self.frame_math_headers.clear();
        self.frame_failed.clear();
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
        self.evict_math_headers_if_needed();
        self.evict_failed_if_needed();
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
        // Retain only the active frame's plans and stamps as the next frame's
        // frozen lookup baseline so queued-input bursts never accumulate dead
        // intermediate plans.
        std::mem::swap(&mut self.last_frame_plans, &mut self.curr_frame_plans);
        self.curr_frame_plans.clear();
        std::mem::swap(&mut self.last_frame_stamps, &mut self.curr_frame_stamps);
        self.curr_frame_stamps.clear();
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

    /// Marks every cached image as not yet transmitted to the terminal.
    ///
    /// Call this whenever terminal image memory is cleared (for example when
    /// disabling Kitty graphics mid-session) so re-enabling Kitty mode later
    /// retransmits cached RGBA canvases.
    pub fn mark_all_untransmitted(&mut self) {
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
        self.math_headers.clear();
        self.frame_math_headers.clear();
        self.decoded.clear();
        self.by_id.clear();
        self.failed.clear();
        self.frame_failed.clear();
        self.last_frame_plans.clear();
        self.curr_frame_plans.clear();
        self.last_frame_stamps.clear();
        self.curr_frame_stamps.clear();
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
            source: PlanSource::File {
                src: src.to_owned(),
                alt: alt.to_owned(),
                size,
                base_dir: base_dir.map(Path::to_path_buf),
            },
            mode,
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
        if let Some(math_key) = &pins.math_header_pin {
            self.frame_math_headers.insert(math_key.clone());
        }
        for key in &pins.failed_pins {
            self.frame_failed.insert(key.clone());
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
                let stamp_res =
                    if let Some(cached) = self.curr_frame_stamps.get(&stamp_key).cloned() {
                        cached
                    } else if self.gesture_frozen
                        && let Some(cached) = self.last_frame_stamps.get(&stamp_key).cloned()
                    {
                        self.curr_frame_stamps
                            .insert(stamp_key.clone(), cached.clone());
                        cached
                    } else {
                        let fresh = file_stamp(&path);
                        self.curr_frame_stamps
                            .insert(stamp_key.clone(), fresh.clone());
                        fresh
                    };
                pins.stamp_pin = Some((stamp_key, stamp_res.clone()));
                let stamp = match stamp_res {
                    Ok(stamp) => stamp,
                    Err(err) => {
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
                    Ok(header) => header,
                    Err(err) => {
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
                if let Some(entry) = self.failed.get_mut(&key) {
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
                if let Some(entry) = self.decoded.get(&key) {
                    return CachedPlan {
                        display: PlannedDisplay::Ready(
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
                        ),
                        pins,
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
        };
        CachedPlan { display, pins }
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
        let plan_key = PlanCacheKey {
            source: PlanSource::Math {
                latex: latex.to_owned(),
                display: display_style,
                ink,
            },
            mode,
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
            self.plan_math_geometry_uncached(latex, display_style, mode, viewport, cell, kitty, ink)
        };
        let display = cached.display.clone();
        self.curr_frame_plans.insert(plan_key, cached);
        display
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_math_geometry_uncached(
        &mut self,
        latex: &str,
        display_style: bool,
        mode: ImageMode,
        viewport: (u16, u16),
        cell: CellSize,
        kitty: bool,
        ink: [u8; 3],
    ) -> CachedPlan {
        let mut pins = PlanPins::default();
        if !kitty {
            return CachedPlan {
                display: PlannedDisplay::Fallback(FallbackImage {
                    label: sanitize_text(latex),
                    kind: FallbackKind::Plain,
                    open_target: None,
                }),
                pins,
            };
        }
        let probe_key = MathProbeKey {
            latex: latex.to_owned(),
            display: display_style,
        };
        pins.math_header_pin = Some(probe_key.clone());
        let metrics = match self.read_math_header(&probe_key) {
            Ok(metrics) => metrics,
            Err(reason) => {
                let label = match mode {
                    ImageMode::Inline => format!("[math err: {reason}]"),
                    ImageMode::Block => format!("[Math error: {reason}]"),
                };
                return CachedPlan {
                    display: PlannedDisplay::Fallback(FallbackImage {
                        label,
                        kind: FallbackKind::Error,
                        open_target: None,
                    }),
                    pins,
                };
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
        if let Some(entry) = self.failed.get_mut(&key) {
            self.clock += 1;
            entry.last_used = self.clock;
            let reason = entry.reason.clone();
            pins.failed_pins.push(key.clone());
            self.frame_failed.insert(key);
            let label = match mode {
                ImageMode::Inline => format!("[math err: {reason}]"),
                ImageMode::Block => format!("[Math error: {reason}]"),
            };
            return CachedPlan {
                display: PlannedDisplay::Fallback(FallbackImage {
                    label,
                    kind: FallbackKind::Error,
                    open_target: None,
                }),
                pins,
            };
        }
        if let Some(entry) = self.decoded.get(&key) {
            return CachedPlan {
                display: PlannedDisplay::Ready(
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
                ),
                pins,
            };
        }
        CachedPlan {
            display: PlannedDisplay::Pending {
                key,
                cols: layout.display.cols,
                rows: layout.display.rows,
                caption: None,
                open_target: None,
            },
            pins,
        }
    }

    /// Stage 2: Admit a planned image into the active frame budget and enqueue
    /// pixel decoding if needed. Callers invoke this in visibility priority
    /// order (visible rows before offscreen margins).
    pub(crate) fn admit_and_request(
        &mut self,
        key: &DecodeKey,
    ) -> AdmitOutcome {
        if let Some(entry) = self.failed.get_mut(key) {
            self.clock += 1;
            entry.last_used = self.clock;
            let reason = entry.reason.clone();
            self.frame_failed.insert(key.clone());
            return AdmitOutcome::Failed(reason);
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
            self.clock += 1;
            self.frame_failed.insert(key.clone());
            self.failed.insert(
                key.clone(),
                FailedEntry {
                    reason: reason.clone(),
                    last_used: self.clock,
                    allow_open: true,
                },
            );
            self.evict_failed_if_needed();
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
            PlannedDisplay::Ready(ready, key) => {
                let cap = ready.caption.as_deref().unwrap_or("image");
                match self.admit_and_request(&key) {
                    AdmitOutcome::Ready { id, px_w, px_h } => ImageDisplay::Ready(ReadyImage {
                        id,
                        px_w,
                        px_h,
                        ..ready
                    }),
                    AdmitOutcome::Loading => ImageDisplay::Loading(LoadingImage {
                        cols: ready.cols,
                        rows: ready.rows,
                        caption: Some(format!("Loading {cap}...")),
                        open_target: ready.open_target,
                    }),
                    AdmitOutcome::Deferred => ImageDisplay::Fallback(FallbackImage {
                        label: format_badge(mode, "Image", cap, None),
                        kind: FallbackKind::Plain,
                        open_target: ready.open_target,
                    }),
                    AdmitOutcome::Failed(reason) => ImageDisplay::Fallback(FallbackImage {
                        label: format_badge(mode, "Unreadable image", cap, Some(&reason)),
                        kind: FallbackKind::Error,
                        open_target: None,
                    }),
                }
            }
            PlannedDisplay::Pending {
                key,
                cols,
                rows,
                caption,
                open_target,
            } => {
                let cap = caption.as_deref().unwrap_or("image");
                match self.admit_and_request(&key) {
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
                        caption: Some(format!("Loading {cap}...")),
                        open_target,
                    }),
                    AdmitOutcome::Deferred => ImageDisplay::Fallback(FallbackImage {
                        label: format_badge(mode, "Image", cap, None),
                        kind: FallbackKind::Plain,
                        open_target,
                    }),
                    AdmitOutcome::Failed(reason) => ImageDisplay::Fallback(FallbackImage {
                        label: format_badge(mode, "Unreadable image", cap, Some(&reason)),
                        kind: FallbackKind::Error,
                        open_target: None,
                    }),
                }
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
                    caption: None,
                    open_target: None,
                }),
                AdmitOutcome::Deferred => ImageDisplay::Fallback(FallbackImage {
                    label: sanitize_text(latex),
                    kind: FallbackKind::Plain,
                    open_target: None,
                }),
                AdmitOutcome::Failed(reason) => ImageDisplay::Fallback(FallbackImage {
                    label: format!("[Math error: {reason}]"),
                    kind: FallbackKind::Error,
                    open_target: None,
                }),
            },
            PlannedDisplay::Pending {
                key, cols, rows, ..
            } => match self.admit_and_request(&key) {
                AdmitOutcome::Ready { id, px_w, px_h } => ImageDisplay::Ready(ReadyImage {
                    id,
                    cols,
                    rows,
                    px_w,
                    px_h,
                    caption: None,
                    open_target: None,
                }),
                AdmitOutcome::Loading => ImageDisplay::Loading(LoadingImage {
                    cols,
                    rows,
                    caption: None,
                    open_target: None,
                }),
                AdmitOutcome::Deferred => ImageDisplay::Fallback(FallbackImage {
                    label: sanitize_text(latex),
                    kind: FallbackKind::Plain,
                    open_target: None,
                }),
                AdmitOutcome::Failed(reason) => ImageDisplay::Fallback(FallbackImage {
                    label: format!("[Math error: {reason}]"),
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

    fn read_math_header(
        &mut self,
        key: &MathProbeKey,
    ) -> Result<MathMetrics, String> {
        self.frame_math_headers.insert(key.clone());
        if let Some(cached) = self.math_headers.get_mut(key) {
            self.clock += 1;
            cached.last_used = self.clock;
            return cached.metrics.clone();
        }
        let metrics = probe_math(&key.latex, key.display);
        self.clock += 1;
        self.math_headers.insert(
            key.clone(),
            CachedMathHeader {
                metrics: metrics.clone(),
                last_used: self.clock,
            },
        );
        if self.math_headers.len() >= self.max_header_entries.saturating_mul(2) {
            self.evict_math_headers_if_needed();
        }
        metrics
    }

    fn evict_math_headers_if_needed(&mut self) {
        let excess = self
            .math_headers
            .len()
            .saturating_sub(self.max_header_entries);
        if excess == 0 || self.math_headers.len() <= self.frame_math_headers.len() {
            return;
        }
        let mut candidates: Vec<(u64, MathProbeKey)> = self
            .math_headers
            .iter()
            .filter(|(k, _)| !self.frame_math_headers.contains(*k))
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
            self.math_headers.remove(&key);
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
                self.failed.remove(&response.key);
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
            Err(DecodeError::Changed) => {
                // The file was replaced or modified while queued; drop the
                // stale header and trigger a redraw so the new file is probed
                // and decoded cleanly without recording a failure.
                if let Some(stamp) = response.key.file_stamp() {
                    self.headers.remove(stamp);
                }
                self.failed.remove(&response.key);
                return true;
            }
            Err(DecodeError::Failed(reason)) => {
                self.clock += 1;
                self.frame_failed.insert(response.key.clone());
                self.failed.insert(
                    response.key,
                    FailedEntry {
                        reason,
                        last_used: self.clock,
                        allow_open: false,
                    },
                );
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
    fn cache_budget_and_failure_cache_enforce_limits_without_thrashing() {
        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbaImage::from_pixel(20, 20, image::Rgba([1, 2, 3, 255]));
        for i in 0..3 {
            img.save(dir.path().join(format!("img{i}.png"))).unwrap();
        }
        let mut store = ImageStore::with_limits(2, MAX_CACHED_BYTES);
        store.sync_decode = true;

        // First populate B and C (2 cached images).
        store.begin_frame();
        assert!(matches!(
            store.resolve(
                "img1.png",
                "1",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            ),
            ImageDisplay::Ready(_)
        ));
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

        // Now request A, B, C in order: A and B fit in budget, C falls back and
        // is evicted so decoded count stays strictly <= 2.
        store.begin_frame();
        let d0 = store.resolve(
            "img0.png",
            "0",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let d1 = store.resolve(
            "img1.png",
            "1",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        let d2 = store.resolve(
            "img2.png",
            "2",
            ImageSizeHint::default(),
            ImageMode::Block,
            Some(dir.path()),
            (60, 20),
            CellSize::default(),
            true,
        );
        store.end_frame();
        assert!(matches!(d0, ImageDisplay::Ready(_)));
        assert!(matches!(d1, ImageDisplay::Ready(_)));
        assert!(matches!(d2, ImageDisplay::Fallback(_)));
        assert!(store.decoded.len() <= 2);

        // Failure cache does not clear active entries and loop when exceeding
        // limit.
        let mut fail_store = ImageStore::with_limits(4, MAX_CACHED_BYTES);
        fail_store.max_failed_entries = 2;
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

                fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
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

        // Frame 1 pins 4 headers and 4 failures above the limit of 2.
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

        // Switching to an image-free frame clears pins and trims both caches
        // back to their limits immediately.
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
        assert!(matches!(
            reprio.admit_and_request(&keys[2]),
            AdmitOutcome::Loading
        ));
        assert!(matches!(
            reprio.admit_and_request(&keys[3]),
            AdmitOutcome::Loading
        ));
        assert!(matches!(
            reprio.admit_and_request(&keys[1]),
            AdmitOutcome::Loading
        ));
        reprio.end_frame();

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
        assert!(matches!(
            store.admit_and_request(&k1),
            AdmitOutcome::Loading
        ));
        store.end_frame();
        assert!(!store.in_flight.contains(&k0));
        assert!(store.in_flight.contains(&k1));
        assert_eq!(store.deferred_response_count(), 1);
        assert!(store.decoded.is_empty());

        store.begin_frame();
        store.end_frame();
        assert_eq!(store.deferred_response_count(), 0);
        assert!(!store.has_pending());
    }

    #[test]
    fn within_frame_plan_reuse_resets_on_begin_frame() {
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
    fn trailing_separator_and_memory_limit_fallback_open_target() {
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
    fn frozen_plan_bounds_pin_eviction_worker_spawn_failure_and_truncated_files() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Repeated frozen frames editing a large alt string keep only the
        //    active frame's plan instead of accumulating intermediate edits.
        let bmp_path = dir.path().join("flip.bmp");
        image::RgbImage::from_pixel(40, 80, image::Rgb([10, 80, 160]))
            .save(&bmp_path)
            .unwrap();
        let mut frozen_store = ImageStore::default();
        frozen_store.set_gesture_frozen(true);
        let base_alt = "x".repeat(4096);
        for i in 0..200 {
            frozen_store.begin_frame();
            let alt = format!("{base_alt}_{i}");
            let _ = frozen_store.plan_geometry(
                "flip.bmp",
                &alt,
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                false,
            );
            frozen_store.end_frame();
        }
        assert!(
            frozen_store.last_frame_plans.len() <= 1 && frozen_store.curr_frame_plans.is_empty(),
            "frozen frames must not accumulate stale intermediate plans (got last={}, curr={})",
            frozen_store.last_frame_plans.len(),
            frozen_store.curr_frame_plans.len()
        );

        // 2. Across 50 frozen frames each showing a different image, obsolete
        //    header pins are released on every frame.
        let mut frozen_pin_store = ImageStore::default().with_header_limit(4);
        let dormant = Arc::new((Mutex::new(DecodeQueue::default()), Condvar::new()));
        let (_tx, rx) = mpsc::channel::<DecodeResponse>();
        frozen_pin_store.worker = Some(WorkerHandle {
            queue: Arc::clone(&dormant),
            rx,
        });
        frozen_pin_store.set_gesture_frozen(true);
        for i in 0..50 {
            let name = format!("frozen_{i}.svg");
            let p = dir.path().join(&name);
            fs::write(&p, b"<svg></svg>").unwrap();
            frozen_pin_store.begin_frame();
            let _ = frozen_pin_store.plan_geometry(
                &name,
                "s",
                ImageSizeHint::default(),
                ImageMode::Block,
                Some(dir.path()),
                (60, 20),
                CellSize::default(),
                true,
            );
            frozen_pin_store.end_frame();
        }
        assert!(
            frozen_pin_store.headers.len() <= 4,
            "frozen frames must release obsolete header pins (got {})",
            frozen_pin_store.headers.len()
        );
        assert_eq!(frozen_pin_store.frame_headers.len(), 1);
        assert_eq!(frozen_pin_store.last_frame_plans.len(), 1);

        // 3. Worker thread startup failures degrade cleanly.
        let fail_png = dir.path().join("worker_fail.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 40, 60, 255]))
            .save(&fail_png)
            .unwrap();
        let mut fail_worker_store = ImageStore {
            fail_worker_spawn: true,
            ..ImageStore::default()
        };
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
            panic!("expected Pending before admit");
        };
        let outcome = fail_worker_store.admit_and_request(&fkey);
        assert!(
            matches!(outcome, AdmitOutcome::Failed(ref msg) if msg.contains("image worker unavailable")),
            "decode worker spawn failure must return AdmitOutcome::Failed (got {outcome:?})"
        );
        fail_worker_store.end_frame();
        assert!(!fail_worker_store.has_pending());
        assert!(fail_worker_store.failed.contains_key(&fkey));

        // 4. Reusing a frozen plan carries its file stamp forward.
        let dup_png = dir.path().join("frozen_dup.png");
        image::RgbaImage::from_pixel(20, 20, image::Rgba([30, 90, 150, 255]))
            .save(&dup_png)
            .unwrap();
        let mut dup_store = ImageStore::synchronous();
        for _ in 0..2 {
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
        }
        fs::remove_file(&dup_png).unwrap();
        dup_store.set_gesture_frozen(true);
        dup_store.begin_frame();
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
            PlannedDisplay::Ready(_, _)
        ));
        dup_store.end_frame();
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
            "differently captioned reference to same path must reuse carried frozen stamp"
        );

        // 5. Truncated PNG and BMP fail cleanly with FallbackKind::Error.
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
