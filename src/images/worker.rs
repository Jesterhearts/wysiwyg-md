use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;

use super::DecodeKey;
use super::WORKER_RESPONSE_BOUND;
use super::decode::DecodeError;
use super::decode::decode_canvas;

#[derive(Default)]
pub(super) struct DecodeQueue {
    pub(super) pending: VecDeque<DecodeKey>,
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
                                break key;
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

pub(super) struct DecodeResponse {
    pub(super) key: DecodeKey,
    pub(super) result: Result<Vec<u8>, DecodeError>,
}
