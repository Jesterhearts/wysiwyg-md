//! In-progress changes caching and startup/open recovery dialog.
//!
//! # Design Policy
//!
//! - **Debounced fire-and-forget blind writes, no locking:** Unsaved edits arm
//!   or push back a [`CACHE_DEBOUNCE`] timer per tab. When the timer expires,
//!   an `O(1)` `crop::Rope` clone is sent to a single FIFO background worker
//!   thread that writes the full plain Markdown text to a unique temporary file
//!   in the cache directory and atomically replaces the cache entry via
//!   `persist`. Writes are blind without locking or disk conflict checks;
//!   multiple processes trampling each other's cache is accepted because users
//!   expect their most recently edited document in the cache.
//! - **Best-effort cleanup without warning queues or cross-process locks:**
//!   [`TabCache`] uses 3 states (`Disabled`, `PendingRecovery`, `Active`) and
//!   tracks a single `has_entry` flag so untouched tabs and tabs that chose
//!   `(C)ontinue without caching` never remove existing cache files. Background
//!   write and cleanup errors are intentionally best-effort and silent.
//! - **On-demand path resolution (no pinned cache paths):** Cache keys are
//!   computed from the tab's path via [`crate::cli::startup_path_key`] when
//!   opening, flushing, saving, reloading, or discarding. Externally
//!   retargeting a symlink on disk while open in a tab is an accepted edge
//!   case.
//! - **Plain Markdown text only:** Cache files store only raw document text
//!   with no serialized editor metadata. Restoring a cached draft always starts
//!   at the top of the document (byte 0).

use std::time::Duration;
use std::time::Instant;

mod dialog;
mod sha256;
mod store;

pub use dialog::MIN_DIALOG_HEIGHT;
pub use dialog::MIN_DIALOG_WIDTH;
pub use dialog::PendingRecovery;
pub use dialog::RecoveryChoice;
pub use dialog::RecoveryDialog;
pub use dialog::RecoveryDialogView;
pub use dialog::RecoveryKeyOutcome;
pub use dialog::RecoveryOptionView;
pub use store::CacheStore;

/// Delay after the last document edit before writing the full document to the
/// in-progress changes cache.
pub const CACHE_DEBOUNCE: Duration = Duration::from_secs(1);

/// Disk action requested by [`TabCache::step`] or [`TabCache::observe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheSyncAction {
    None,
    Write,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabCacheState {
    /// Caching is disabled for this tab because the user chose
    /// "(C)ontinue without caching" or an existing cache entry was unreadable
    /// or could not be deleted.
    Disabled,
    /// Waiting for the user to choose Restore, Continue without caching, or
    /// Delete in the recovery dialog.
    PendingRecovery,
    /// Caching is active. `observed_revision` skips full-rope dirtiness checks
    /// on frames where the document revision has not changed; `due` holds the
    /// next debounced write deadline when edits are waiting; `has_entry` tracks
    /// whether this tab has submitted a write or restored a cache entry.
    Active {
        observed_revision: u64,
        due: Option<Instant>,
        has_entry: bool,
    },
}

/// Per-tab state machine governing debounced in-progress change caching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabCache {
    state: TabCacheState,
}

impl TabCache {
    /// Creates an active, clean cache state anchored at `initial_revision`.
    pub fn new(initial_revision: u64) -> Self {
        Self {
            state: TabCacheState::Active {
                observed_revision: initial_revision,
                due: None,
                has_entry: false,
            },
        }
    }

    /// Marks this tab as awaiting the recovery dialog decision.
    pub fn mark_pending_recovery(&mut self) {
        self.state = TabCacheState::PendingRecovery;
    }

    /// Marks this tab as active with the restored cache entry at `revision`.
    pub fn mark_restored(
        &mut self,
        revision: u64,
    ) {
        self.state = TabCacheState::Active {
            observed_revision: revision,
            due: None,
            has_entry: true,
        };
    }

    /// Disables caching for this tab so it never writes or deletes the cache
    /// entry for its current document path.
    pub fn disable(&mut self) {
        self.state = TabCacheState::Disabled;
    }

    /// Transitions this tab to active clean state anchored at `revision`.
    pub fn mark_clean(
        &mut self,
        revision: u64,
    ) {
        self.state = TabCacheState::Active {
            observed_revision: revision,
            due: None,
            has_entry: false,
        };
    }

    /// Returns whether caching is disabled for this tab.
    #[cfg(test)]
    pub fn is_disabled(&self) -> bool {
        matches!(self.state, TabCacheState::Disabled)
    }

    /// Returns whether this tab has written or restored a cache entry.
    /// Untouched tabs and tabs with caching disabled return `false` so they
    /// never delete an existing cache entry on save, reload, or close.
    pub fn has_entry(&self) -> bool {
        matches!(
            self.state,
            TabCacheState::Active {
                has_entry: true,
                ..
            }
        )
    }

    /// Returns when the next debounced cache write becomes due, if any.
    pub fn debounce_deadline(&self) -> Option<Instant> {
        match self.state {
            TabCacheState::Active { due, .. } => due,
            TabCacheState::Disabled | TabCacheState::PendingRecovery => None,
        }
    }

    /// Updates state for any document revision change without submitting a due
    /// write, so queued input can drain before writes run. May still return
    /// [`CacheSyncAction::Remove`] if the document was undone back to clean.
    pub fn observe(
        &mut self,
        revision: u64,
        is_dirty: impl FnOnce() -> bool,
        now: Instant,
    ) -> CacheSyncAction {
        self.step_inner(revision, is_dirty, now, false)
    }

    /// Evaluates the tab's current revision at `now` and returns any disk
    /// action to perform, including due [`CacheSyncAction::Write`] flushes.
    ///
    /// `is_dirty` is invoked lazily only when `revision` has changed since the
    /// last observation so unchanged tabs never run full-rope comparisons.
    pub fn step(
        &mut self,
        revision: u64,
        is_dirty: impl FnOnce() -> bool,
        now: Instant,
    ) -> CacheSyncAction {
        self.step_inner(revision, is_dirty, now, true)
    }

    fn step_inner(
        &mut self,
        revision: u64,
        is_dirty: impl FnOnce() -> bool,
        now: Instant,
        allow_write: bool,
    ) -> CacheSyncAction {
        let TabCacheState::Active {
            observed_revision,
            due,
            has_entry,
        } = &mut self.state
        else {
            return CacheSyncAction::None;
        };
        if revision != *observed_revision {
            *observed_revision = revision;
            if is_dirty() {
                *due = Some(now + CACHE_DEBOUNCE);
                return CacheSyncAction::None;
            }
            *due = None;
            let had_entry = *has_entry;
            *has_entry = false;
            return if had_entry {
                CacheSyncAction::Remove
            } else {
                CacheSyncAction::None
            };
        }
        if allow_write && due.is_some_and(|deadline| now >= deadline) {
            *due = None;
            *has_entry = true;
            return CacheSyncAction::Write;
        }
        CacheSyncAction::None
    }

    /// Updates cache state after saving the tab to disk.
    ///
    /// Same-path saves preserve `Disabled` and `PendingRecovery`; Save As to a
    /// different path (`is_new_target == true`) resets the tab to active clean
    /// state anchored at `revision`.
    pub fn on_saved(
        &mut self,
        revision: u64,
        is_new_target: bool,
    ) {
        match self.state {
            TabCacheState::Disabled | TabCacheState::PendingRecovery if !is_new_target => {}
            _ => self.mark_clean(revision),
        }
    }

    /// Updates cache state after reloading the tab from disk.
    pub fn on_reloaded(
        &mut self,
        revision: u64,
    ) {
        match self.state {
            TabCacheState::Disabled | TabCacheState::PendingRecovery => {}
            _ => self.mark_clean(revision),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::Instant;

    use super::CACHE_DEBOUNCE;
    use super::CacheSyncAction;
    use super::TabCache;

    #[test]
    fn debounces_writes_skips_unchanged_dirty_checks_and_clears_on_undo() {
        let t0 = Instant::now();
        let mut cache = TabCache::new(0);
        assert_eq!(cache.debounce_deadline(), None);
        assert!(!cache.has_entry());

        // Unchanged clean revision never evaluates is_dirty().
        assert_eq!(
            cache.step(0, || panic!("unchanged clean revision"), t0),
            CacheSyncAction::None
        );

        // First edit arms the debounce timer.
        assert_eq!(cache.step(1, || true, t0), CacheSyncAction::None);
        assert_eq!(cache.debounce_deadline(), Some(t0 + CACHE_DEBOUNCE));
        assert!(!cache.has_entry());

        // Another edit before expiry pushes the deadline back.
        let t1 = t0 + Duration::from_millis(500);
        assert_eq!(cache.step(2, || true, t1), CacheSyncAction::None);
        assert_eq!(cache.debounce_deadline(), Some(t1 + CACHE_DEBOUNCE));

        // `observe` never triggers a write even past the deadline.
        let t2 = t1 + CACHE_DEBOUNCE;
        assert_eq!(
            cache.observe(2, || panic!("unchanged revision"), t2),
            CacheSyncAction::None
        );
        assert_eq!(cache.debounce_deadline(), Some(t2));

        // `step` at the deadline emits Write and marks ownership.
        assert_eq!(
            cache.step(2, || panic!("unchanged due revision"), t2),
            CacheSyncAction::Write
        );
        assert!(cache.has_entry());
        assert_eq!(cache.debounce_deadline(), None);

        // Undoing back to clean removes the cached entry.
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(cache.step(3, || false, t3), CacheSyncAction::Remove);
        assert!(!cache.has_entry());
    }

    #[test]
    fn undo_before_first_flush_cancels_timer_without_disk_removal() {
        let t0 = Instant::now();
        let mut cache = TabCache::new(0);

        assert_eq!(cache.step(1, || true, t0), CacheSyncAction::None);
        assert!(!cache.has_entry());

        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(cache.step(2, || false, t1), CacheSyncAction::None);
        assert_eq!(cache.debounce_deadline(), None);
    }

    #[test]
    fn disabled_and_pending_recovery_transitions_preserve_invariants() {
        let t0 = Instant::now();
        let mut cache = TabCache::new(0);
        cache.disable();
        assert!(cache.is_disabled());
        assert_eq!(
            cache.step(1, || panic!("disabled tab"), t0),
            CacheSyncAction::None
        );
        cache.on_reloaded(2);
        assert!(cache.is_disabled());
        cache.on_saved(3, false);
        assert!(cache.is_disabled());
        cache.on_saved(4, true);
        assert!(!cache.is_disabled());

        cache.mark_pending_recovery();
        assert_eq!(
            cache.step(5, || panic!("pending recovery tab"), t0),
            CacheSyncAction::None
        );
        cache.mark_restored(5);
        assert!(cache.has_entry());
        assert_eq!(cache.step(6, || true, t0), CacheSyncAction::None);
        assert!(cache.has_entry());
    }
}
