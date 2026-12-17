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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::core::CollectorCore;
use crate::error::{CollectorError, Result};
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
    /// `collection_window` is set, records stamped outside it are discarded.
    fn collect(&mut self) -> Result<Vec<RawStateRecord>> {
        self.core_mut().begin_collection()?;
        let started = Instant::now();
        let timestamp = SystemTime::now();
        let mut retries = 0u32;
        let outcome = loop {
            match self.read_records() {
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
            "the collection thread ended without a result",
        )
    }
}

/// Start one collection cycle on its own thread and return its handle. Cycles of the same
/// collector are serialized by the mutex, so the collector's state machine is never entered
/// twice at once.
pub fn collect_async<C>(collector: &Arc<Mutex<C>>) -> CollectionHandle
where
    C: SourceCollector + Send + 'static,
{
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (sender, receiver) = mpsc::channel();
    let worker_sender = sender.clone();
    let target = Arc::clone(collector);
    let spawned = std::thread::Builder::new()
        .name(format!("vel-collect-{id}"))
        .spawn(move || {
            let result = match target.lock() {
                Ok(mut collector) => collector.collect(),
                Err(_) => Err(CollectorError::new(
                    ErrorCategory::InternalError,
                    "collector state poisoned by an earlier panic",
                )),
            };
            let _ = worker_sender.send(result);
        });
    if let Err(error) = spawned {
        let _ = sender.send(Err(CollectorError::new(
            ErrorCategory::ResourceExhaustion,
            format!("cannot start the collection thread: {error}"),
        )));
    }
    CollectionHandle {
        id,
        receiver,
        delivered: false,
    }
}
