//! Lock-free asynchronous disk storage for cached in-progress document changes.
//!
//! # Design Policy
//!
//! - **Fire-and-forget blind writes on a single FIFO background worker:** Each
//!   document path maps on demand through [`crate::cli::startup_path_key`] to a
//!   deterministic SHA-256 filename inside `<cache_dir>/md-edit/changes/`.
//!   Debounced writes clone an `O(1)` [`crop::Rope`] snapshot onto a lazily
//!   spawned single FIFO worker thread (`md-edit-cache`) so typing never blocks
//!   on disk I/O. The worker writes the full plain Markdown document to a
//!   unique temporary file in the cache directory and atomically replaces the
//!   cache entry via `persist`. Writes are intentionally blind without file
//!   locking or conflict checks: multiple processes trampling each other's
//!   cache is accepted because users expect their most recently edited document
//!   in the cache, and atomic rename prevents torn reads.
//! - **FIFO write/remove ordering and best-effort background errors:** Both
//!   debounced writes and save/reload/discard removals flow through the same
//!   FIFO `mpsc` channel, so an in-flight write can never land after a later
//!   cleanup. Synchronous [`CacheStore::load`] (on tab open),
//!   [`CacheStore::remove`] (modal recovery deletion), and
//!   [`CacheStore::flush`] (editor exit) send a flush barrier so the worker
//!   drains first. Background write and cleanup errors are intentionally
//!   best-effort and silent (no bidirectional event channel, warning queues, or
//!   exit stderr plumbing). Untouched tabs and tabs that chose `(C)ontinue
//!   without caching` never request removal.

#[cfg(test)]
use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;

use crop::Rope;

use super::sha256::sha256_hex;
use crate::cli::startup_path_key;

/// Subdirectory inside the platform cache directory that holds cached drafts.
const CHANGES_SUBDIR: &str = "changes";

enum CacheOp {
    Write { path: PathBuf, text: Rope },
    Remove { path: PathBuf },
    Flush(mpsc::SyncSender<()>),
}

struct WorkerThread {
    tx: Option<mpsc::Sender<CacheOp>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for WorkerThread {
    fn drop(&mut self) {
        // Close the channel before joining so the worker drains queued ops and
        // exits cleanly.
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct DiskWorker {
    dir: PathBuf,
    worker: Mutex<Option<WorkerThread>>,
}

impl std::fmt::Debug for DiskWorker {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("DiskWorker")
            .field("dir", &self.dir)
            .finish()
    }
}

impl DiskWorker {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            worker: Mutex::new(None),
        }
    }

    fn send(
        &self,
        op: CacheOp,
    ) {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let dir = self.dir.clone();
            let (tx, rx) = mpsc::channel();
            match thread::Builder::new()
                .name("md-edit-cache".into())
                .spawn(move || worker_loop(dir, rx))
            {
                Ok(handle) => {
                    *guard = Some(WorkerThread {
                        tx: Some(tx),
                        handle: Some(handle),
                    });
                }
                Err(_) => {
                    // Fall back to inline best-effort execution if thread
                    // creation fails.
                    drop(guard);
                    execute_disk_op(&self.dir, op);
                    return;
                }
            }
        }
        if let Some(tx) = guard.as_ref().and_then(|w| w.tx.as_ref()) {
            let _ = tx.send(op);
        }
    }

    fn flush(&self) {
        let ack_rx = {
            let guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = guard.as_ref().and_then(|w| w.tx.as_ref()) else {
                return;
            };
            let (ack_tx, ack_rx) = mpsc::sync_channel(0);
            if tx.send(CacheOp::Flush(ack_tx)).is_err() {
                return;
            }
            ack_rx
        };
        let _ = ack_rx.recv();
    }
}

fn worker_loop(
    dir: PathBuf,
    rx: mpsc::Receiver<CacheOp>,
) {
    for op in rx {
        execute_disk_op(&dir, op);
    }
}

fn execute_disk_op(
    dir: &Path,
    op: CacheOp,
) {
    match op {
        CacheOp::Write { path, text } => {
            let _ = write_rope_to_dir(dir, &path, &text);
        }
        CacheOp::Remove { path } => {
            let _ = remove_from_dir(dir, &path);
        }
        CacheOp::Flush(ack) => {
            let _ = ack.send(());
        }
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct MemoryCache {
    entries: HashMap<String, String>,
    read_errors: HashMap<String, io::ErrorKind>,
    remove_errors: HashMap<String, io::ErrorKind>,
}

#[derive(Clone, Debug)]
enum Backend {
    Disk(Arc<DiskWorker>),
    Disabled,
    #[cfg(test)]
    Memory(Arc<Mutex<MemoryCache>>),
}

/// Storage handle for cached in-progress document files.
#[derive(Clone, Debug)]
pub struct CacheStore {
    backend: Backend,
}

impl CacheStore {
    /// Uses the default platform cache directory
    /// (`<cache_dir>/md-edit/changes`). Falls back to disabled if the platform
    /// has no cache directory.
    pub fn default_platform() -> Self {
        let backend = match crate::config::app_cache_dir() {
            Some(dir) => Backend::Disk(Arc::new(DiskWorker::new(dir.join(CHANGES_SUBDIR)))),
            None => Backend::Disabled,
        };
        Self { backend }
    }

    /// Stores cache entries in an explicit directory on disk (used in disk
    /// storage tests).
    #[cfg(test)]
    pub fn in_dir(dir: PathBuf) -> Self {
        Self {
            backend: Backend::Disk(Arc::new(DiskWorker::new(dir))),
        }
    }

    /// Stores cache entries in memory with optional fault injection (used in
    /// editor unit tests to avoid disk I/O).
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            backend: Backend::Memory(Arc::new(Mutex::new(MemoryCache::default()))),
        }
    }

    /// Disables disk caching completely (used in unrelated unit tests).
    #[cfg(test)]
    pub fn disabled() -> Self {
        Self {
            backend: Backend::Disabled,
        }
    }

    /// Returns whether caching is backed by an active storage backend.
    pub fn is_enabled(&self) -> bool {
        !matches!(self.backend, Backend::Disabled)
    }

    /// Injects a read error for `doc_path` on an in-memory test store.
    #[cfg(test)]
    pub fn fail_reads(
        &self,
        doc_path: &Path,
        kind: io::ErrorKind,
    ) {
        if let Backend::Memory(mem) = &self.backend {
            mem.lock()
                .unwrap()
                .read_errors
                .insert(cache_filename(doc_path), kind);
        }
    }

    /// Injects a remove error for `doc_path` on an in-memory test store.
    #[cfg(test)]
    pub fn fail_removes(
        &self,
        doc_path: &Path,
        kind: io::ErrorKind,
    ) {
        if let Backend::Memory(mem) = &self.backend {
            mem.lock()
                .unwrap()
                .remove_errors
                .insert(cache_filename(doc_path), kind);
        }
    }

    /// Reads the cached document for `doc_path`, flushing any queued
    /// background operations first so newly opened tabs observe up-to-date
    /// state.
    pub fn load(
        &self,
        doc_path: &Path,
    ) -> io::Result<Option<String>> {
        match &self.backend {
            Backend::Disabled => Ok(None),
            Backend::Disk(worker) => {
                worker.flush();
                let entry = worker.dir.join(cache_filename(doc_path));
                match fs::read_to_string(&entry) {
                    Ok(text) => Ok(Some(text)),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(err),
                }
            }
            #[cfg(test)]
            Backend::Memory(mem) => {
                let key = cache_filename(doc_path);
                let guard = mem.lock().unwrap();
                if let Some(&kind) = guard.read_errors.get(&key) {
                    return Err(io::Error::new(kind, "injected cache read error"));
                }
                Ok(guard.entries.get(&key).cloned())
            }
        }
    }

    /// Synchronously writes the full document text for `doc_path` (used in
    /// tests to seed or exercise direct disk writes).
    #[cfg(test)]
    pub fn write_rope(
        &self,
        doc_path: &Path,
        text: &Rope,
    ) -> io::Result<()> {
        match &self.backend {
            Backend::Disabled => Ok(()),
            Backend::Disk(worker) => {
                worker.flush();
                write_rope_to_dir(&worker.dir, doc_path, text)
            }
            Backend::Memory(mem) => {
                let key = cache_filename(doc_path);
                mem.lock().unwrap().entries.insert(key, text.to_string());
                Ok(())
            }
        }
    }

    /// Synchronously removes the cache entry for `doc_path`, flushing any
    /// queued background operations first (used for modal recovery choices).
    pub fn remove(
        &self,
        doc_path: &Path,
    ) -> io::Result<()> {
        match &self.backend {
            Backend::Disabled => Ok(()),
            Backend::Disk(worker) => {
                worker.flush();
                remove_from_dir(&worker.dir, doc_path)
            }
            #[cfg(test)]
            Backend::Memory(mem) => {
                let key = cache_filename(doc_path);
                let mut guard = mem.lock().unwrap();
                if let Some(&kind) = guard.remove_errors.get(&key) {
                    return Err(io::Error::new(kind, "injected cache remove error"));
                }
                guard.entries.remove(&key);
                Ok(())
            }
        }
    }

    /// Queues a fire-and-forget blind write of `text` for `doc_path` on the
    /// background worker thread.
    pub fn submit_write(
        &self,
        doc_path: PathBuf,
        text: Rope,
    ) {
        match &self.backend {
            Backend::Disabled => {}
            Backend::Disk(worker) => worker.send(CacheOp::Write {
                path: doc_path,
                text,
            }),
            #[cfg(test)]
            Backend::Memory(mem) => {
                let key = cache_filename(&doc_path);
                mem.lock().unwrap().entries.insert(key, text.to_string());
            }
        }
    }

    /// Queues a fire-and-forget removal of the cache entry for `doc_path` on
    /// the background worker thread.
    pub fn submit_remove(
        &self,
        doc_path: PathBuf,
    ) {
        match &self.backend {
            Backend::Disabled => {}
            Backend::Disk(worker) => worker.send(CacheOp::Remove { path: doc_path }),
            #[cfg(test)]
            Backend::Memory(mem) => {
                let key = cache_filename(&doc_path);
                let mut guard = mem.lock().unwrap();
                if !guard.remove_errors.contains_key(&key) {
                    guard.entries.remove(&key);
                }
            }
        }
    }

    /// Waits until all queued background cache operations have completed.
    pub fn flush(&self) {
        if let Backend::Disk(worker) = &self.backend {
            worker.flush();
        }
    }
}

fn cache_filename(doc_path: &Path) -> String {
    let key = startup_path_key(doc_path);
    let digest = sha256_hex(key.as_os_str().as_encoded_bytes());
    format!("{digest}.md")
}

fn write_rope_to_dir(
    dir: &Path,
    doc_path: &Path,
    text: &Rope,
) -> io::Result<()> {
    let entry = dir.join(cache_filename(doc_path));
    ensure_cache_dir(dir)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".tmp-")
        .suffix(".md")
        .tempfile_in(dir)?;
    for chunk in text.chunks() {
        temp.write_all(chunk.as_bytes())?;
    }
    temp.flush()?;
    temp.persist(&entry).map_err(|err| err.error)?;
    Ok(())
}

fn remove_from_dir(
    dir: &Path,
    doc_path: &Path,
) -> io::Result<()> {
    let entry = dir.join(cache_filename(doc_path));
    match fs::remove_file(&entry) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn ensure_cache_dir(dir: &Path) -> io::Result<()> {
    if dir.try_exists()? {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crop::Rope;

    use super::CacheStore;
    use crate::cli::startup_path_key;

    #[test]
    fn write_load_overwrite_and_remove_round_trip() {
        let cache_dir = tempfile::tempdir().unwrap();
        let doc_dir = tempfile::tempdir().unwrap();
        let store = CacheStore::in_dir(cache_dir.path().to_path_buf());
        let doc_path = doc_dir.path().join("notes.md");

        assert_eq!(store.load(&doc_path).unwrap(), None);

        store
            .write_rope(&doc_path, &Rope::from("first draft"))
            .unwrap();
        assert_eq!(
            store.load(&doc_path).unwrap().as_deref(),
            Some("first draft")
        );

        // Blind overwrite replaces an existing cache entry atomically without
        // leaving temporary files behind.
        store
            .write_rope(&doc_path, &Rope::from("second draft"))
            .unwrap();
        assert_eq!(
            store.load(&doc_path).unwrap().as_deref(),
            Some("second draft")
        );
        let entries: Vec<_> = fs::read_dir(cache_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);

        store.remove(&doc_path).unwrap();
        assert_eq!(store.load(&doc_path).unwrap(), None);
        // Removing a missing entry is a clean no-op.
        store.remove(&doc_path).unwrap();
    }

    #[test]
    fn background_worker_preserves_fifo_write_remove_ordering() {
        let cache_dir = tempfile::tempdir().unwrap();
        let doc_dir = tempfile::tempdir().unwrap();
        let store = CacheStore::in_dir(cache_dir.path().to_path_buf());
        let doc_path = doc_dir.path().join("async.md");

        store.submit_write(doc_path.clone(), Rope::from("v1"));
        store.submit_write(doc_path.clone(), Rope::from("v2"));
        assert_eq!(store.load(&doc_path).unwrap().as_deref(), Some("v2"));

        // Queuing a remove immediately after a write never leaves a stale file
        // behind on disk.
        store.submit_write(doc_path.clone(), Rope::from("v3"));
        store.submit_remove(doc_path.clone());
        assert_eq!(store.load(&doc_path).unwrap(), None);
    }

    #[test]
    fn empty_cached_document_is_distinct_from_missing_entry() {
        let cache_dir = tempfile::tempdir().unwrap();
        let doc_dir = tempfile::tempdir().unwrap();
        let store = CacheStore::in_dir(cache_dir.path().to_path_buf());
        let doc_path = doc_dir.path().join("notes.md");

        store.write_rope(&doc_path, &Rope::from("")).unwrap();
        assert_eq!(store.load(&doc_path).unwrap().as_deref(), Some(""));
    }

    #[test]
    fn equivalent_paths_map_to_the_same_cache_key_before_and_after_creation() {
        let doc_dir = tempfile::tempdir().unwrap();
        let sub = doc_dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let direct = doc_dir.path().join("draft.md");
        let via_parent = sub.join("../draft.md");

        let before_direct = startup_path_key(&direct);
        let before_parent = startup_path_key(&via_parent);
        assert_eq!(before_direct, before_parent);

        fs::write(&direct, "hello").unwrap();
        let after_direct = startup_path_key(&direct);
        assert_eq!(before_direct, after_direct);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_ancestors_resolve_before_parent_traversal_for_missing_files() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let data_sub = root.path().join("data/sub");
        let work = root.path().join("work");
        fs::create_dir_all(&data_sub).unwrap();
        fs::create_dir_all(&work).unwrap();

        let link = work.join("link");
        symlink(&data_sub, &link).unwrap();

        let via_symlink = link.join("../draft.md");
        let direct = root.path().join("data/draft.md");
        assert_eq!(startup_path_key(&via_symlink), startup_path_key(&direct));

        fs::write(&direct, "created").unwrap();
        assert_eq!(startup_path_key(&via_symlink), startup_path_key(&direct));
    }

    #[test]
    fn disabled_store_performs_no_disk_io() {
        let doc_path = std::path::PathBuf::from("notes.md");
        let store = CacheStore::disabled();

        assert!(!store.is_enabled());
        store.write_rope(&doc_path, &Rope::from("draft")).unwrap();
        assert_eq!(store.load(&doc_path).unwrap(), None);
        store.remove(&doc_path).unwrap();
    }

    #[test]
    fn concurrent_blind_writes_replace_atomically_without_partial_reads_or_temp_leaks() {
        use std::sync::Arc;
        use std::thread;

        let cache_dir = tempfile::tempdir().unwrap();
        let doc_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(CacheStore::in_dir(cache_dir.path().to_path_buf()));
        let doc_path = Arc::new(doc_dir.path().join("shared.md"));

        let payloads: Vec<String> = (0..4)
            .map(|id| format!("writer-{id}:{}", "x".repeat(4096)))
            .collect();

        let mut handles = Vec::new();
        for payload in payloads.clone() {
            let store = Arc::clone(&store);
            let doc_path = Arc::clone(&doc_path);
            let expected = payloads.clone();
            handles.push(thread::spawn(move || {
                let rope = Rope::from(payload.as_str());
                for _ in 0..25 {
                    store.write_rope(&doc_path, &rope).unwrap();
                    if let Some(observed) = store.load(&doc_path).unwrap() {
                        assert!(expected.contains(&observed), "observed torn cache contents");
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let final_content = store.load(&doc_path).unwrap().expect("cache entry exists");
        assert!(payloads.contains(&final_content));
        let entries: Vec<_> = fs::read_dir(cache_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }
}
