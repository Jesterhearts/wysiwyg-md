use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;

use super::DecodeKey;
use super::OpenTarget;
use super::WORKER_RESPONSE_BOUND;
use super::decode::DecodeError;
use super::decode::decode_canvas;

#[derive(Default)]
pub(super) struct DecodeQueue {
    pub(super) pending: VecDeque<DecodeKey>,
    pub(super) active: HashSet<DecodeKey>,
    pub(super) shutdown: bool,
}

pub(super) struct WorkerHandle {
    pub(super) queue: Arc<(Mutex<DecodeQueue>, Condvar)>,
    pub(super) rx: mpsc::Receiver<DecodeResponse>,
}

impl WorkerHandle {
    pub(super) fn spawn() -> Result<Self, String> {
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
        Ok(Self { queue, rx: res_rx })
    }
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
pub(super) struct OpenQueue {
    pub(super) pending: VecDeque<OpenTarget>,
    pub(super) shutdown: bool,
}

pub(super) struct OpenWorkerHandle {
    pub(super) queue: Arc<(Mutex<OpenQueue>, Condvar)>,
    pub(super) rx: mpsc::Receiver<Result<(), String>>,
}

impl OpenWorkerHandle {
    pub(super) fn spawn() -> Result<Self, String> {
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
        Ok(Self { queue, rx: res_rx })
    }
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

pub(super) struct DecodeResponse {
    pub(super) key: DecodeKey,
    pub(super) result: Result<Vec<u8>, DecodeError>,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use crate::images::ImageStore;
    use crate::images::OpenTarget;
    use crate::images::probe::probe_header;

    #[test]
    fn request_open_runs_async_validation_and_surfaces_error() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt_jpg = dir.path().join("corrupt.jpg");
        let mut bad_jpeg = Vec::new();
        bad_jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI
        bad_jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]); // SOF0, len=11, 8-bit
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes()); // height=16
        bad_jpeg.extend_from_slice(&16u16.to_be_bytes()); // width=16
        bad_jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]); // 1 component
        bad_jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]); // invalid SOS
        fs::write(&corrupt_jpg, &bad_jpeg).unwrap();
        assert!(probe_header(&corrupt_jpg).is_ok());

        let mut open_store = ImageStore::default();
        assert!(
            open_store
                .request_open(OpenTarget::Local(corrupt_jpg))
                .is_ok()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !open_store.poll_finished() {
            assert!(Instant::now() < deadline, "async open validation timed out");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(open_store.take_open_error().is_some());
        assert!(!open_store.has_pending());
    }
}
