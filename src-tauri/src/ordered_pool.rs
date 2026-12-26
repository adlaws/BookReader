//! Ordered parallel work pool.
//!
//! Worker threads claim item indices in ascending order, but never more than `window` items
//! ahead of what the consumer has taken, so buffered results stay bounded. The consumer
//! receives results strictly in index order, whatever order the workers finish in.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

struct ClaimState {
    next_claim: usize,
    consumed: usize,
    stopped: bool,
}

struct Shared {
    state: Mutex<ClaimState>,
    cv: Condvar,
    total: usize,
    window: usize,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, ClaimState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.cv.notify_all();
    }
}

/// Consumer side of the pool. Dropping it stops all workers at their next claim.
pub(crate) struct OrderedPool<R> {
    shared: Arc<Shared>,
    rx: Receiver<(usize, Result<R, String>)>,
    pending: BTreeMap<usize, Result<R, String>>,
    next: usize,
}

/// Worker side of the pool; clone one per worker thread.
pub(crate) struct PoolWorker<R> {
    shared: Arc<Shared>,
    tx: Sender<(usize, Result<R, String>)>,
}

impl<R> Clone for PoolWorker<R> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            tx: self.tx.clone(),
        }
    }
}

impl<R: Send> OrderedPool<R> {
    /// Creates a pool over `total` items with a lookahead `window` (at least 1).
    ///
    /// The returned [`PoolWorker`] must be moved or cloned into worker threads and the original
    /// dropped, so that [`OrderedPool::next`] can detect when every worker has gone.
    pub(crate) fn new(total: usize, window: usize) -> (Self, PoolWorker<R>) {
        let shared = Arc::new(Shared {
            state: Mutex::new(ClaimState {
                next_claim: 0,
                consumed: 0,
                stopped: false,
            }),
            cv: Condvar::new(),
            total,
            window: window.max(1),
        });
        let (tx, rx) = channel();
        (
            Self {
                shared: Arc::clone(&shared),
                rx,
                pending: BTreeMap::new(),
                next: 0,
            },
            PoolWorker { shared, tx },
        )
    }

    /// Blocks for the next result in index order. Returns `None` once all items were taken,
    /// or if every worker exited before producing the next item.
    pub(crate) fn next(&mut self) -> Option<Result<R, String>> {
        if self.next >= self.shared.total {
            return None;
        }
        loop {
            if let Some(result) = self.pending.remove(&self.next) {
                self.next += 1;
                self.shared.lock().consumed = self.next;
                self.shared.cv.notify_all();
                return Some(result);
            }
            let (idx, result) = self.rx.recv().ok()?;
            self.pending.insert(idx, result);
        }
    }
}

impl<R> Drop for OrderedPool<R> {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

impl<R> PoolWorker<R> {
    /// Claims the next item index, blocking while the lookahead window is full.
    /// Returns `None` when all items are claimed or the pool was stopped.
    pub(crate) fn claim(&self) -> Option<usize> {
        let mut st = self.shared.lock();
        loop {
            if st.stopped || st.next_claim >= self.shared.total {
                return None;
            }
            if st.next_claim < st.consumed + self.shared.window {
                let idx = st.next_claim;
                st.next_claim += 1;
                return Some(idx);
            }
            st = self.shared.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Runs `work` for a claimed item and submits its result. A panic is reported as an error
    /// for that item, so the consumer never waits on a lost index.
    /// Returns `false` once the consumer has gone.
    pub(crate) fn complete<F>(&self, idx: usize, work: F) -> bool
    where
        F: FnOnce() -> Result<R, String>,
    {
        let result = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| {
            let msg = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Err(format!("Synthesis worker panicked: {msg}"))
        });
        self.tx.send((idx, result)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn delivers_in_order_within_window_across_workers() {
        let total = 60;
        let window = 5;
        let (mut pool, worker) = OrderedPool::<usize>::new(total, window);
        let consumed = Arc::new(AtomicUsize::new(0));
        let max_ahead = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for w in 0..3 {
            let worker = worker.clone();
            let consumed = Arc::clone(&consumed);
            let max_ahead = Arc::clone(&max_ahead);
            handles.push(thread::spawn(move || {
                while let Some(idx) = worker.claim() {
                    let ahead = idx - consumed.load(Ordering::SeqCst);
                    max_ahead.fetch_max(ahead, Ordering::SeqCst);
                    // Uneven, worker-dependent latency forces out-of-order completion.
                    thread::sleep(Duration::from_micros(((idx * 7 + w * 13) % 5) as u64 * 300));
                    if !worker.complete(idx, || Ok(idx * 10)) {
                        break;
                    }
                }
            }));
        }
        drop(worker);

        for expected in 0..total {
            assert_eq!(pool.next(), Some(Ok(expected * 10)));
            consumed.store(expected + 1, Ordering::SeqCst);
        }
        assert_eq!(pool.next(), None);
        for h in handles {
            h.join().unwrap();
        }
        assert!(max_ahead.load(Ordering::SeqCst) <= window);
    }

    #[test]
    fn panics_become_in_order_errors_and_dropping_pool_stops_workers() {
        let (mut pool, worker) = OrderedPool::<usize>::new(1000, 4);
        let handle = {
            let worker = worker.clone();
            thread::spawn(move || {
                let mut claimed = 0;
                while let Some(idx) = worker.claim() {
                    claimed += 1;
                    worker.complete(idx, || {
                        if idx == 2 {
                            panic!("boom");
                        }
                        Ok(idx)
                    });
                }
                claimed
            })
        };
        drop(worker);

        assert_eq!(pool.next(), Some(Ok(0)));
        assert_eq!(pool.next(), Some(Ok(1)));
        let err = pool.next().unwrap().unwrap_err();
        assert!(err.contains("boom"), "{err}");
        drop(pool);
        let claimed = handle.join().unwrap();
        assert!(claimed < 10, "worker kept claiming after the pool was dropped: {claimed}");
    }

    #[test]
    fn next_returns_none_when_all_workers_exit_early() {
        let (mut pool, worker) = OrderedPool::<usize>::new(3, 3);
        let idx = worker.claim().unwrap();
        worker.complete(idx, || Ok(7));
        drop(worker);
        assert_eq!(pool.next(), Some(Ok(7)));
        assert_eq!(pool.next(), None);
    }
}
