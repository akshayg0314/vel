// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Bounded execution of blocking work: a fixed-size [`WorkerPool`] with a bounded queue, and
//! an [`InFlight`] registry that admits one job per key.
//!
//! The collector never creates a thread per request. File reads, command-output reads and
//! asynchronous collection cycles each have their own process-wide pool, so the number of
//! threads and queued jobs is bounded regardless of how many collectors or cycles exist, and a
//! source that blocks in one kind of work cannot use up the capacity of another.
//!
//! Policies:
//!
//! * Queue saturation: [`WorkerPool::submit`] never blocks. A full queue is reported as
//!   [`PoolError::Saturated`], which callers map to `RESOURCE_EXHAUSTION`.
//! * Blocked workers: a caller's timeout does not cancel a blocking read. The job keeps its
//!   worker (and its [`InFlightGuard`]) until the read returns, so while a source stays blocked
//!   further requests for the same source are rejected instead of occupying more workers.
//! * One job per key: [`InFlight::try_acquire`] gives a key (a file path, a collector) to one
//!   job at a time; the key is released when the guard is dropped.

use std::collections::HashSet;
use std::hash::Hash;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

/// Workers that run blocking file reads.
pub const FILE_POOL_WORKERS: usize = 4;
/// Jobs that may wait for a file-read worker before submissions are rejected.
pub const FILE_POOL_QUEUE: usize = 16;
/// Workers that read the output of command sources. Separate from the file-read workers, so
/// blocked commands cannot exhaust file-read capacity.
pub const COMMAND_POOL_WORKERS: usize = 4;
/// Jobs that may wait for a command-output worker before submissions are rejected.
pub const COMMAND_POOL_QUEUE: usize = 16;
/// Workers that run asynchronous collection cycles, shared by all collectors.
pub const COLLECT_POOL_WORKERS: usize = 4;
/// Collection cycles that may wait for a worker before submissions are rejected.
pub const COLLECT_POOL_QUEUE: usize = 16;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Why a job could not be submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    /// The bounded queue is full.
    Saturated,
    /// No worker is running (the pool could not start its threads).
    Unavailable,
}

/// Fixed number of reusable worker threads fed through a bounded queue.
pub struct WorkerPool {
    sender: SyncSender<Job>,
}

impl WorkerPool {
    /// Start `workers` threads named `<name>-<index>` that share a queue of `queue_capacity`
    /// jobs. A worker that cannot be spawned is skipped; with none running every submission
    /// fails with [`PoolError::Unavailable`].
    pub fn new(name: &str, workers: usize, queue_capacity: usize) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Job>(queue_capacity);
        let receiver: Arc<Mutex<Receiver<Job>>> = Arc::new(Mutex::new(receiver));
        for index in 0..workers {
            let receiver = Arc::clone(&receiver);
            let pool_name = name.to_string();
            let spawned = thread::Builder::new()
                .name(format!("{name}-{index}"))
                .spawn(move || loop {
                    let job = match receiver.lock() {
                        Ok(queue) => queue.recv(),
                        Err(_) => return,
                    };
                    match job {
                        // A panicking job must not take the worker down with it, but it must not
                        // vanish silently either.
                        Ok(job) => {
                            if catch_unwind(AssertUnwindSafe(job)).is_err() {
                                tracing::error!(
                                    stage = "EXECUTOR",
                                    event = "job_panicked",
                                    pool = pool_name,
                                    "a job panicked; the worker keeps running"
                                );
                            }
                        }
                        Err(_) => return,
                    }
                });
            if let Err(error) = spawned {
                tracing::error!(
                    stage = "EXECUTOR",
                    event = "worker_spawn_failed",
                    pool = name,
                    "cannot start worker {index}: {error}"
                );
            }
        }
        Self { sender }
    }

    /// Queue `job`. Never blocks; a rejected job is dropped, which releases anything it owns.
    pub fn submit(&self, job: impl FnOnce() + Send + 'static) -> Result<(), PoolError> {
        match self.sender.try_send(Box::new(job)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(PoolError::Saturated),
            Err(TrySendError::Disconnected(_)) => Err(PoolError::Unavailable),
        }
    }
}

/// Pool for blocking file reads.
pub fn file_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("vel-file", FILE_POOL_WORKERS, FILE_POOL_QUEUE))
}

/// Pool for reading the output of command sources.
pub fn command_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("vel-command", COMMAND_POOL_WORKERS, COMMAND_POOL_QUEUE))
}

/// Pool for asynchronous collection cycles.
pub fn collection_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("vel-collect", COLLECT_POOL_WORKERS, COLLECT_POOL_QUEUE))
}

/// Set of keys that currently have a job in flight.
pub struct InFlight<K> {
    keys: Arc<Mutex<HashSet<K>>>,
}

impl<K: Hash + Eq + Clone> InFlight<K> {
    pub fn new() -> Self {
        Self {
            keys: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Claim `key`; `None` if a job for it is already in flight.
    pub fn try_acquire(&self, key: K) -> Option<InFlightGuard<K>> {
        let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        if !keys.insert(key.clone()) {
            return None;
        }
        Some(InFlightGuard {
            keys: Arc::clone(&self.keys),
            key,
        })
    }
}

impl<K: Hash + Eq + Clone> Default for InFlight<K> {
    fn default() -> Self {
        Self::new()
    }
}

/// Releases its key when dropped.
pub struct InFlightGuard<K: Hash + Eq> {
    keys: Arc<Mutex<HashSet<K>>>,
    key: K,
}

impl<K: Hash + Eq> Drop for InFlightGuard<K> {
    fn drop(&mut self) {
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn jobs_run_on_reused_workers() {
        let pool = WorkerPool::new("test-reuse", 1, 8);
        let (sender, receiver) = channel();
        for _ in 0..4 {
            let sender = sender.clone();
            pool.submit(move || {
                let _ = sender.send(thread::current().id());
            })
            .unwrap();
        }
        let ids: HashSet<_> = (0..4)
            .map(|_| receiver.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(ids.len(), 1, "one worker must serve every job");
    }

    #[test]
    fn full_queue_is_rejected_without_blocking() {
        let pool = WorkerPool::new("test-full", 1, 1);
        let (release, gate) = channel::<()>();
        let (started_tx, started_rx) = channel();
        pool.submit(move || {
            let _ = started_tx.send(());
            let _ = gate.recv();
        })
        .unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The worker is busy; one job fits in the queue, the next is rejected.
        pool.submit(|| {}).unwrap();
        assert_eq!(pool.submit(|| {}), Err(PoolError::Saturated));
        drop(release);
    }

    #[test]
    fn panicking_job_keeps_the_worker_alive() {
        let pool = WorkerPool::new("test-panic", 1, 4);
        pool.submit(|| panic!("job failure")).unwrap();
        let (sender, receiver) = channel();
        pool.submit(move || {
            let _ = sender.send(());
        })
        .unwrap();
        receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn file_command_and_collection_work_use_separate_pools() {
        assert!(!std::ptr::eq(file_pool(), command_pool()));
        assert!(!std::ptr::eq(file_pool(), collection_pool()));
        assert!(!std::ptr::eq(command_pool(), collection_pool()));
    }

    #[test]
    fn pool_without_workers_is_unavailable() {
        let pool = WorkerPool::new("test-none", 0, 4);
        assert_eq!(pool.submit(|| {}), Err(PoolError::Unavailable));
    }

    #[test]
    fn in_flight_admits_one_job_per_key() {
        let set = InFlight::new();
        let first = set.try_acquire("a").unwrap();
        assert!(set.try_acquire("a").is_none());
        assert!(set.try_acquire("b").is_some());
        drop(first);
        assert!(set.try_acquire("a").is_some());
    }
}
