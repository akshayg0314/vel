// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `SourceCollector`: the common collector interface, identical for every source category
//! (runtime, hardware, S-CORE module). Collector_common_class_diagram.puml, Sections 3 and 4.
//!
//! An implementor provides its [`CollectorCore`] and [`SourceCollector::read_records`]; the
//! trait supplies the I/O API and the lifecycle API as template methods, so every collector
//! follows the same state machine, retry policy and diagnostic behaviour.
//!
//! Collection is synchronous through [`SourceCollector::collect`] (Section 3.4) or asynchronous
//! through [`collect_async`], which returns a [`CollectionHandle`] the Evidence Runtime polls.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::core::CollectorCore;
use crate::error::{CollectorError, Result};
use crate::executor::{self, InFlight, PoolError};
use crate::types::{
    AdapterDiagnostic, CollectionMetadata, CollectionTrigger, CollectionWindow,
    CollectorLifecycleState, ErrorCategory, HealthStatus, RawStateRecord,
};

pub trait SourceCollector {
    // ------------------------------------------------------------------
    // To be provided by the concrete collector
    // ------------------------------------------------------------------

    fn core(&self) -> &CollectorCore;
    fn core_mut(&mut self) -> &mut CollectorCore;

    /// Read the source once and return schema-conformant raw state records (NOT normalized
    /// evidence). Return `Ok(vec![])` when the source has nothing new.
    fn read_records(&mut self) -> Result<Vec<RawStateRecord>>;

    /// Connect to the source when moving PROVISIONED -> ACTIVE.
    fn on_activate(&mut self) -> Result<()> {
        Ok(())
    }

    /// Release the source when the collector is terminated.
    fn on_terminate(&mut self) {}

    // ------------------------------------------------------------------
    // Common fields (Section 3.2)
    // ------------------------------------------------------------------

    fn collector_id(&self) -> &str {
        self.core().collector_id()
    }
    fn source_ref(&self) -> &str {
        self.core().source_ref()
    }
    fn collection_trigger(&self) -> CollectionTrigger {
        self.core().collection_trigger()
    }
    fn collection_window(&self) -> Option<&CollectionWindow> {
        self.core().collection_window()
    }
    fn parameters(&self) -> &BTreeMap<String, String> {
        self.core().parameters()
    }
    fn state(&self) -> CollectorLifecycleState {
        self.core().state()
    }

    // ------------------------------------------------------------------
    // Collector I/O API (Section 3)
    // ------------------------------------------------------------------

    /// One collection cycle: ACTIVE -> RUNNING -> ACTIVE. Transient source errors are retried
    /// with exponential backoff; permanent errors move the collector to ERROR. When a
    /// `collection_window` is set, records whose collection time is outside it are discarded. A panic in
    /// `read_records` is contained and treated as an `INTERNAL_ERROR`, so it can neither leave
    /// the collector in RUNNING nor poison the mutex that callers wrap it in.
    fn collect(&mut self) -> Result<Vec<RawStateRecord>> {
        self.core_mut().begin_collection()?;
        let started = Instant::now();
        let timestamp = SystemTime::now();
        let mut retries = 0u32;
        let outcome = loop {
            let read =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.read_records()))
                    .unwrap_or_else(|_| Err(CollectorError::internal("read_records panicked")));
            match read {
                Ok(records) => break Ok(records),
                Err(error) => {
                    if error.category.is_transient()
                        && retries < self.core().retry_policy().max_retries
                    {
                        retries += 1;
                        self.core_mut().note_retry(&error, retries, "COLLECT");
                    } else {
                        break Err(error);
                    }
                }
            }
        };
        let window = self.core().collection_window().copied();
        let outcome = outcome.map(|records| match window {
            Some(w) => records
                .into_iter()
                .filter(|r| w.start <= r.timestamp && r.timestamp <= w.end)
                .collect(),
            None => records,
        });
        self.core_mut()
            .end_collection(outcome, started.elapsed(), timestamp, retries)
    }

    fn get_metadata(&self) -> CollectionMetadata {
        self.core().metadata().clone()
    }

    fn get_diagnostics(&self) -> Vec<AdapterDiagnostic> {
        self.core().diagnostics()
    }

    fn health_probe(&self) -> HealthStatus {
        self.core().health()
    }

    // ------------------------------------------------------------------
    // Collector lifecycle API (Section 4)
    // ------------------------------------------------------------------

    /// PROVISIONED -> ACTIVE. A failed activation leaves the collector PROVISIONED and does
    /// not affect other collectors.
    fn activate(&mut self) -> Result<()> {
        self.core()
            .check_transition(CollectorLifecycleState::Active)?;
        let mut retries = 0u32;
        loop {
            match self.on_activate() {
                Ok(()) => break,
                Err(error) => {
                    if error.category.is_transient()
                        && retries < self.core().retry_policy().max_retries
                    {
                        retries += 1;
                        self.core_mut().note_retry(&error, retries, "ACTIVATE");
                    } else {
                        self.core_mut().report_error(&error, retries, "ACTIVATE");
                        return Err(error);
                    }
                }
            }
        }
        self.core_mut().transition(CollectorLifecycleState::Active)
    }

    /// ACTIVE -> SUSPENDED.
    fn suspend(&mut self) -> Result<()> {
        self.core_mut()
            .transition(CollectorLifecycleState::Suspended)
    }

    /// SUSPENDED -> ACTIVE.
    fn resume(&mut self) -> Result<()> {
        self.core_mut().transition(CollectorLifecycleState::Active)
    }

    /// ACTIVE | SUSPENDED | ERROR -> TERMINATED.
    fn terminate(&mut self) -> Result<()> {
        self.core()
            .check_transition(CollectorLifecycleState::Terminated)?;
        self.on_terminate();
        self.core_mut()
            .transition(CollectorLifecycleState::Terminated)
    }
}

/// Outcome of one collection cycle, as returned by [`SourceCollector::collect`].
pub type CollectionResult = Result<Vec<RawStateRecord>>;

/// Handle of an asynchronous collection (Section 3.4): the Evidence Runtime polls it until the
/// raw state records are ready. The result can be taken once.
pub struct CollectionHandle {
    id: u64,
    receiver: Receiver<CollectionResult>,
    delivered: bool,
}

impl CollectionHandle {
    /// Identifier of this collection, unique within the process.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Non-blocking poll. `None` while the collection is still running (or after the result
    /// was already taken); `Some(result)` exactly once when it has finished.
    pub fn poll(&mut self) -> Option<CollectionResult> {
        if self.delivered {
            return None;
        }
        match self.receiver.try_recv() {
            Ok(result) => self.finish(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => self.finish(Err(Self::lost())),
        }
    }

    /// Like [`CollectionHandle::poll`], but waits up to `timeout` for the result.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<CollectionResult> {
        if self.delivered {
            return None;
        }
        match self.receiver.recv_timeout(timeout) {
            Ok(result) => self.finish(result),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => self.finish(Err(Self::lost())),
        }
    }

    fn finish(&mut self, result: CollectionResult) -> Option<CollectionResult> {
        self.delivered = true;
        Some(result)
    }

    fn lost() -> CollectorError {
        CollectorError::new(
            ErrorCategory::InternalError,
            "the collection worker ended without a result",
        )
    }
}

/// Start one collection cycle on the shared collection pool and return its handle.
///
/// Resource policy:
///
/// * Cycles run on a fixed set of reusable workers shared by all collectors, fed through a
///   bounded queue. A full queue completes the handle with `RESOURCE_EXHAUSTION`.
/// * At most one cycle per collector is in flight (queued or running). A request that arrives
///   meanwhile is not queued: its handle completes at once with `RESOURCE_EXHAUSTION`
///   ("already in progress"). For a `periodic` collector this coalesces the tick into the cycle
///   already under way. For an `event` collector nothing is lost, because the provider keeps
///   every pending snapshot and the next cycle latches the oldest one; the caller starts
///   another cycle when the current one has finished and `has_pending()` is still true. An
///   `on_demand` caller gets the explicit rejection and decides whether to retry.
/// * The collector's mutex still guards its state machine, so it is never entered twice.
pub fn collect_async<C>(collector: &Arc<Mutex<C>>) -> CollectionHandle
where
    C: SourceCollector + Send + 'static,
{
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    static IN_FLIGHT: OnceLock<InFlight<usize>> = OnceLock::new();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (sender, receiver) = mpsc::channel();
    let handle = CollectionHandle {
        id,
        receiver,
        delivered: false,
    };

    // The job owns an `Arc` of the collector, so its address is a stable key until the claim
    // is released.
    let key = Arc::as_ptr(collector) as *const () as usize;
    let Some(claim) = IN_FLIGHT.get_or_init(InFlight::new).try_acquire(key) else {
        let _ = sender.send(Err(CollectorError::new(
            ErrorCategory::ResourceExhaustion,
            "a collection of this collector is already in progress",
        )));
        return handle;
    };

    let worker_sender = sender.clone();
    let target = Arc::clone(collector);
    let submitted = executor::collection_pool().submit(move || {
        let result = match target.lock() {
            Ok(mut collector) => collector.collect(),
            Err(_) => Err(CollectorError::new(
                ErrorCategory::InternalError,
                "collector state poisoned by an earlier panic",
            )),
        };
        // Release the claim before the result is sent, so a caller that receives the result can
        // start the next cycle at once instead of being rejected as "in progress".
        drop(claim);
        let _ = worker_sender.send(result);
    });
    if let Err(error) = submitted {
        let message = match error {
            PoolError::Saturated => "the collection queue is full",
            PoolError::Unavailable => "no collection worker is running",
        };
        let _ = sender.send(Err(CollectorError::new(
            ErrorCategory::ResourceExhaustion,
            message,
        )));
    }
    handle
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CollectorCoreConfig;
    use std::sync::mpsc::Sender;

    /// Collector whose `read_records` blocks until the test releases it.
    struct GatedCollector {
        core: CollectorCore,
        entered: Sender<()>,
        gate: Receiver<()>,
    }

    impl SourceCollector for GatedCollector {
        fn core(&self) -> &CollectorCore {
            &self.core
        }
        fn core_mut(&mut self) -> &mut CollectorCore {
            &mut self.core
        }
        fn read_records(&mut self) -> Result<Vec<RawStateRecord>> {
            let _ = self.entered.send(());
            let _ = self.gate.recv_timeout(Duration::from_secs(10));
            Ok(Vec::new())
        }
    }

    fn gated() -> (Arc<Mutex<GatedCollector>>, Receiver<()>, Sender<()>) {
        let (entered, entered_rx) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let mut collector = GatedCollector {
            core: CollectorCore::new(CollectorCoreConfig::new(
                "test-collector",
                "test-source",
                CollectionTrigger::OnDemand,
            )),
            entered,
            gate,
        };
        collector.activate().unwrap();
        (Arc::new(Mutex::new(collector)), entered_rx, release)
    }

    #[test]
    fn second_request_for_a_running_collector_is_rejected() {
        let (collector, entered, release) = gated();
        let mut first = collect_async(&collector);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();

        let mut second = collect_async(&collector);
        let rejected = second
            .wait_timeout(Duration::from_secs(5))
            .expect("rejection is immediate")
            .unwrap_err();
        assert_eq!(rejected.category, ErrorCategory::ResourceExhaustion);

        release.send(()).unwrap();
        let finished = first.wait_timeout(Duration::from_secs(10)).unwrap();
        assert!(finished.unwrap().is_empty());
    }

    #[test]
    fn a_panic_in_read_records_moves_the_collector_to_error_without_poisoning_it() {
        struct Panicking(CollectorCore);
        impl SourceCollector for Panicking {
            fn core(&self) -> &CollectorCore {
                &self.0
            }
            fn core_mut(&mut self) -> &mut CollectorCore {
                &mut self.0
            }
            fn read_records(&mut self) -> Result<Vec<RawStateRecord>> {
                panic!("source plugin bug");
            }
        }

        let mut collector = Panicking(CollectorCore::new(CollectorCoreConfig::new(
            "panicking-collector",
            "test-source",
            CollectionTrigger::OnDemand,
        )));
        collector.activate().unwrap();
        let collector = Arc::new(Mutex::new(collector));

        let mut handle = collect_async(&collector);
        let error = handle
            .wait_timeout(Duration::from_secs(10))
            .expect("the cycle ends")
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InternalError);

        let guard = collector.lock().expect("the mutex is not poisoned");
        assert_eq!(guard.state(), CollectorLifecycleState::Error);
    }

    #[test]
    fn collector_can_be_collected_again_after_the_cycle_ends() {
        let (collector, entered, release) = gated();
        release.send(()).unwrap();
        let mut first = collect_async(&collector);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first.wait_timeout(Duration::from_secs(10)).unwrap().is_ok());

        release.send(()).unwrap();
        let mut again = collect_async(&collector);
        assert!(again.wait_timeout(Duration::from_secs(10)).unwrap().is_ok());
    }
}
