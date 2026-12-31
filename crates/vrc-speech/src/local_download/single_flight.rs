//! Generic per-key async single-flight coordinator with per-key serialization, progress
//! broadcasting, independent waiter cancellation, and panic safety.
//!
//! Used by [`super`] to ensure concurrent downloads requiring the same local inference runtime
//! (`llama-server` or `sherpa-onnx`) share a single download/extraction flight instead of racing
//! on the same `.part`, archive, staging directory, and runtime executables.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use tokio::sync::{watch, Mutex as AsyncMutex};

use crate::transport::wait_cancelled;

const CANCELLED_ERR: &str = "已取消下载";
const PANICKED_ERR: &str = "内部下载任务异常中断";

static NEXT_FLIGHT_ID: AtomicU64 = AtomicU64::new(1);

/// Coordinates concurrent async operations keyed by `K` so identical work runs once while
/// broadcasting progress snapshots `P` and sharing the final `Result<T, String>`.
///
/// Guarantees:
/// - **Deduplication**: Concurrent callers for the same `K` join the in-flight worker instead of
///   starting duplicate work.
/// - **Independent cancellation**: Cancelling or dropping one caller decrements the waiter count;
///   the underlying worker is cancelled only when the last waiter leaves.
/// - **Restart serialization**: Each key holds a weak-referenced async mutex acquired by the
///   worker, so a newly started flight after full cancellation strictly waits for the previous
///   worker to exit and release filesystem resources before touching disk.
/// - **Panic safety**: An internal RAII guard publishes an error outcome and removes the active
///   flight even if the worker task panics, preventing waiters from hanging indefinitely.
pub(crate) struct SingleFlightCoordinator<K, P, T> {
    state: Arc<StdMutex<CoordinatorState<K, P, T>>>,
}

struct CoordinatorState<K, P, T> {
    active: HashMap<K, ActiveEntry<P, T>>,
    locks: HashMap<K, Weak<AsyncMutex<()>>>,
}

struct ActiveEntry<P, T> {
    flight: Arc<Flight<P, T>>,
    waiters: usize,
}

struct Flight<P, T> {
    id: u64,
    progress_rx: watch::Receiver<P>,
    outcome_rx: watch::Receiver<Option<Result<T, String>>>,
    inner_cancel_tx: watch::Sender<bool>,
}

impl<K, P, T> Default for SingleFlightCoordinator<K, P, T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, P, T> SingleFlightCoordinator<K, P, T> {
    /// Create an empty coordinator.
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(StdMutex::new(CoordinatorState {
                active: HashMap::new(),
                locks: HashMap::new(),
            })),
        }
    }
}

impl<K, P, T> SingleFlightCoordinator<K, P, T>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    P: Clone + Send + Sync + 'static,
    T: Clone + Send + Sync + 'static,
{
    /// Join an existing flight for `key` or spawn a new worker created by `make_worker`.
    ///
    /// - `initial_progress`: initial snapshot stored in the progress channel when starting a new
    ///   flight.
    /// - `caller_cancel`: per-caller cancellation receiver; cancelling only removes this waiter
    ///   unless it was the last active waiter.
    /// - `on_progress`: invoked immediately with the current snapshot upon attaching and on every
    ///   subsequent update from the shared worker.
    /// - `make_worker`: invoked only when starting a fresh flight; receives a progress sender and
    ///   the shared worker cancel receiver.
    pub(crate) async fn run<F, Fut>(
        &self,
        key: K,
        initial_progress: P,
        caller_cancel: &mut watch::Receiver<bool>,
        mut on_progress: impl FnMut(P),
        make_worker: F,
    ) -> Result<T, String>
    where
        F: FnOnce(watch::Sender<P>, watch::Receiver<bool>) -> Fut,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        if *caller_cancel.borrow() {
            return Err(CANCELLED_ERR.to_string());
        }

        let AttachedFlight { flight, spawn_ctx } = self.attach_or_create(&key, initial_progress);

        // Armed before any `.await` so dropping or cancelling this future always decrements
        // waiter count and cancels the shared worker if this was the last waiter.
        let _waiter_guard = WaiterGuard {
            state: Arc::clone(&self.state),
            key: key.clone(),
            flight_id: flight.id,
        };

        if let Some(ctx) = spawn_ctx {
            let worker_fut = make_worker(ctx.progress_tx, ctx.inner_cancel_rx.clone());
            let state_bg = Arc::clone(&self.state);
            let key_bg = key;
            let flight_id = flight.id;
            let dir_lock = ctx.dir_lock;
            let mut lock_cancel_rx = ctx.inner_cancel_rx;
            let outcome_tx = ctx.outcome_tx;

            tokio::spawn(async move {
                let mut cleanup = FlightCleanupGuard {
                    state: state_bg,
                    key: key_bg,
                    flight_id,
                    outcome_tx,
                    completed: false,
                };

                // Serialize against any previous cancelling worker on the same key before
                // executing filesystem or network I/O.
                let Some(dir_guard) = (tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut lock_cancel_rx) => None,
                    guard = dir_lock.lock() => Some(guard),
                }) else {
                    drop(dir_lock);
                    cleanup.finish(Err(CANCELLED_ERR.to_string()));
                    return;
                };

                if *lock_cancel_rx.borrow() {
                    drop(dir_guard);
                    drop(dir_lock);
                    cleanup.finish(Err(CANCELLED_ERR.to_string()));
                    return;
                }

                let res = worker_fut.await;
                // Release both the lock guard and the `Arc` before publishing the outcome so woken
                // callers observe a quiesced filesystem and `remove_from_active` can prune the
                // now-idle `Weak` lock entry immediately.
                drop(dir_guard);
                drop(dir_lock);
                cleanup.finish(res);
            });
        }

        let mut progress_rx = flight.progress_rx.clone();
        let mut outcome_rx = flight.outcome_rx.clone();
        let mut progress_open = true;

        on_progress(progress_rx.borrow_and_update().clone());

        loop {
            if let Some(res) = outcome_rx.borrow_and_update().clone() {
                return res;
            }
            if *caller_cancel.borrow() {
                return Err(CANCELLED_ERR.to_string());
            }

            tokio::select! {
                biased;
                _ = wait_cancelled(caller_cancel) => {
                    return Err(CANCELLED_ERR.to_string());
                }
                changed = outcome_rx.changed() => {
                    if let Some(res) = outcome_rx.borrow_and_update().clone() {
                        return res;
                    }
                    if changed.is_err() {
                        return Err(PANICKED_ERR.to_string());
                    }
                }
                changed = progress_rx.changed(), if progress_open => {
                    match changed {
                        Ok(()) => on_progress(progress_rx.borrow_and_update().clone()),
                        Err(_) => progress_open = false,
                    }
                }
            }
        }
    }

    fn attach_or_create(&self, key: &K, initial_progress: P) -> AttachedFlight<P, T> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(entry) = guard.active.get_mut(key) {
            if entry.flight.outcome_rx.borrow().is_none()
                && !*entry.flight.inner_cancel_tx.borrow()
            {
                entry.waiters = entry.waiters.saturating_add(1);
                return AttachedFlight {
                    flight: Arc::clone(&entry.flight),
                    spawn_ctx: None,
                };
            }
        }

        let flight_id = NEXT_FLIGHT_ID.fetch_add(1, Ordering::Relaxed);
        let (progress_tx, progress_rx) = watch::channel(initial_progress);
        let (outcome_tx, outcome_rx) = watch::channel(None);
        let (inner_cancel_tx, inner_cancel_rx) = watch::channel(false);

        let dir_lock = guard
            .locks
            .get(key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let fresh = Arc::new(AsyncMutex::new(()));
                guard.locks.insert(key.clone(), Arc::downgrade(&fresh));
                fresh
            });

        let flight = Arc::new(Flight {
            id: flight_id,
            progress_rx,
            outcome_rx,
            inner_cancel_tx,
        });
        guard.active.insert(
            key.clone(),
            ActiveEntry {
                flight: Arc::clone(&flight),
                waiters: 1,
            },
        );

        AttachedFlight {
            flight,
            spawn_ctx: Some(SpawnContext {
                progress_tx,
                outcome_tx,
                inner_cancel_rx,
                dir_lock,
            }),
        }
    }
}

struct AttachedFlight<P, T> {
    flight: Arc<Flight<P, T>>,
    spawn_ctx: Option<SpawnContext<P, T>>,
}

struct SpawnContext<P, T> {
    progress_tx: watch::Sender<P>,
    outcome_tx: watch::Sender<Option<Result<T, String>>>,
    inner_cancel_rx: watch::Receiver<bool>,
    dir_lock: Arc<AsyncMutex<()>>,
}

struct WaiterGuard<K: Eq + Hash, P, T> {
    state: Arc<StdMutex<CoordinatorState<K, P, T>>>,
    key: K,
    flight_id: u64,
}

impl<K: Eq + Hash, P, T> Drop for WaiterGuard<K, P, T> {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let should_cancel = match guard.active.get_mut(&self.key) {
            Some(entry) if entry.flight.id == self.flight_id => {
                entry.waiters = entry.waiters.saturating_sub(1);
                entry.waiters == 0
            }
            _ => false,
        };
        if should_cancel {
            if let Some(removed) = guard.active.remove(&self.key) {
                let _ = removed.flight.inner_cancel_tx.send(true);
            }
        }
    }
}

struct FlightCleanupGuard<K: Eq + Hash, P, T> {
    state: Arc<StdMutex<CoordinatorState<K, P, T>>>,
    key: K,
    flight_id: u64,
    outcome_tx: watch::Sender<Option<Result<T, String>>>,
    completed: bool,
}

impl<K: Eq + Hash, P, T> FlightCleanupGuard<K, P, T> {
    fn finish(&mut self, res: Result<T, String>) {
        self.completed = true;
        let _ = self.outcome_tx.send(Some(res));
        self.remove_from_active();
    }

    fn remove_from_active(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .active
            .get(&self.key)
            .is_some_and(|entry| entry.flight.id == self.flight_id)
        {
            guard.active.remove(&self.key);
        }
        guard.locks.retain(|_, weak| weak.strong_count() > 0);
    }
}

impl<K: Eq + Hash, P, T> Drop for FlightCleanupGuard<K, P, T> {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.outcome_tx.send(Some(Err(PANICKED_ERR.to_string())));
            self.remove_from_active();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn concurrent_callers_share_single_worker_and_receive_progress() {
        let coord = Arc::new(SingleFlightCoordinator::<String, u64, String>::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());

        let mut handles = Vec::new();
        for idx in 0..3 {
            let coord = Arc::clone(&coord);
            let runs = Arc::clone(&runs);
            let gate = Arc::clone(&gate);
            handles.push(tokio::spawn(async move {
                let (_tx, mut cancel_rx) = watch::channel(false);
                let mut seen = Vec::new();
                let res = coord
                    .run(
                        "sherpa".to_string(),
                        0u64,
                        &mut cancel_rx,
                        |p| seen.push(p),
                        move |progress_tx, _inner_cancel| async move {
                            runs.fetch_add(1, Ordering::SeqCst);
                            gate.notified().await;
                            let _ = progress_tx.send(50);
                            tokio::task::yield_now().await;
                            let _ = progress_tx.send(100);
                            Ok("installed-by-worker".to_string())
                        },
                    )
                    .await;
                (idx, res, seen)
            }));
        }

        // Wait briefly so all 3 tasks attach to the single flight before releasing the gate.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        gate.notify_waiters();

        for h in handles {
            let (_idx, res, seen) = h.await.unwrap();
            assert_eq!(res.as_deref(), Ok("installed-by-worker"));
            assert!(!seen.is_empty());
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelling_one_waiter_keeps_shared_worker_alive_for_remaining_waiter() {
        let coord = Arc::new(SingleFlightCoordinator::<String, u64, String>::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());

        let (cancel_a_tx, mut cancel_a_rx) = watch::channel(false);
        let (_cancel_b_tx, mut cancel_b_rx) = watch::channel(false);

        let coord_a = Arc::clone(&coord);
        let runs_a = Arc::clone(&runs);
        let gate_a = Arc::clone(&gate);
        let task_a = tokio::spawn(async move {
            coord_a
                .run(
                    "sherpa".to_string(),
                    0u64,
                    &mut cancel_a_rx,
                    |_| {},
                    move |progress_tx, inner_cancel| async move {
                        runs_a.fetch_add(1, Ordering::SeqCst);
                        gate_a.notified().await;
                        assert!(
                            !*inner_cancel.borrow(),
                            "worker must not cancel while waiter B is still active"
                        );
                        let _ = progress_tx.send(100);
                        Ok("ok".to_string())
                    },
                )
                .await
        });

        let coord_b = Arc::clone(&coord);
        let runs_b = Arc::clone(&runs);
        let gate_b = Arc::clone(&gate);
        let task_b = tokio::spawn(async move {
            coord_b
                .run(
                    "sherpa".to_string(),
                    0u64,
                    &mut cancel_b_rx,
                    |_| {},
                    move |_progress_tx, _inner_cancel| async move {
                        runs_b.fetch_add(1, Ordering::SeqCst);
                        gate_b.notified().await;
                        Ok("should-not-run".to_string())
                    },
                )
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = cancel_a_tx.send(true);
        let res_a = task_a.await.unwrap();
        assert!(res_a.is_err());

        gate.notify_waiters();
        let res_b = task_b.await.unwrap();
        assert_eq!(res_b.as_deref(), Ok("ok"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn full_cancel_and_immediate_restart_serializes_workers() {
        let coord = Arc::new(SingleFlightCoordinator::<String, u64, String>::new());
        let active_workers = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let worker1_started = Arc::new(Notify::new());
        let worker1_cleanup_gate = Arc::new(Notify::new());

        let (cancel1_tx, mut cancel1_rx) = watch::channel(false);
        let coord1 = Arc::clone(&coord);
        let active1 = Arc::clone(&active_workers);
        let max1 = Arc::clone(&max_concurrent);
        let started1 = Arc::clone(&worker1_started);
        let cleanup1 = Arc::clone(&worker1_cleanup_gate);

        let task1 = tokio::spawn(async move {
            coord1
                .run(
                    "llama".to_string(),
                    0u64,
                    &mut cancel1_rx,
                    |_| {},
                    move |_tx, mut inner_cancel| async move {
                        let cur = active1.fetch_add(1, Ordering::SeqCst) + 1;
                        max1.fetch_max(cur, Ordering::SeqCst);
                        started1.notify_one();
                        let _ = wait_cancelled(&mut inner_cancel).await;
                        // Simulate slow cleanup after cancel before exiting.
                        cleanup1.notified().await;
                        active1.fetch_sub(1, Ordering::SeqCst);
                        Err("cancelled".to_string())
                    },
                )
                .await
        });

        worker1_started.notified().await;
        let _ = cancel1_tx.send(true);
        assert!(task1.await.unwrap().is_err());

        // Start a fresh flight immediately while worker 1 is still cleaning up.
        let (_cancel2_tx, mut cancel2_rx) = watch::channel(false);
        let coord2 = Arc::clone(&coord);
        let active2 = Arc::clone(&active_workers);
        let max2 = Arc::clone(&max_concurrent);
        let task2 = tokio::spawn(async move {
            coord2
                .run(
                    "llama".to_string(),
                    0u64,
                    &mut cancel2_rx,
                    |_| {},
                    move |_tx, _inner_cancel| async move {
                        let cur = active2.fetch_add(1, Ordering::SeqCst) + 1;
                        max2.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        active2.fetch_sub(1, Ordering::SeqCst);
                        Ok("second-ok".to_string())
                    },
                )
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        // Worker 2 must still be blocked on the per-key lock until worker 1 finishes cleanup.
        assert_eq!(active_workers.load(Ordering::SeqCst), 1);
        worker1_cleanup_gate.notify_one();

        let res2 = task2.await.unwrap();
        assert_eq!(res2.as_deref(), Ok("second-ok"));
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn panicked_worker_unblocks_waiters_with_error() {
        let coord = Arc::new(SingleFlightCoordinator::<String, u64, String>::new());
        let (_tx, mut cancel_rx) = watch::channel(false);
        let res = coord
            .run(
                "panic-key".to_string(),
                0u64,
                &mut cancel_rx,
                |_| {},
                move |_tx, _cancel| async move {
                    panic!("simulated worker panic");
                },
            )
            .await;
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("异常中断"));
    }
}
