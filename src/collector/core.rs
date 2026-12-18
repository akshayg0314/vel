// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `CollectorCore`: the state shared by every `SourceCollector`
//! (lifecycle state machine, `CollectorDiagnostics`, health, metadata).
//!
//! Diagnostics are rate limited per collector (Section 5.4): at most `max_per_window`
//! diagnostics per window, the excess is aggregated into one summary diagnostic.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{CollectorError, Result};
use crate::types::{
    AdapterDiagnostic, CollectionMetadata, CollectionTrigger, CollectionWindow,
    CollectorLifecycleState, ErrorCategory, HealthStatus, Severity,
};

/// Number of diagnostics kept for `get_diagnostics()`.
pub const MAX_RETAINED_DIAGNOSTICS: usize = 256;

/// Exponential backoff for transient errors (Section 5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(200),
        }
    }
}

impl RetryPolicy {
    /// Delay before retry number `attempt` (1-based): base, 2 x base, 4 x base, ...
    pub fn delay(&self, attempt: u32) -> Duration {
        self.base_delay
            .saturating_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
    }
}

/// Diagnostic rate limit (Section 5.4): default 10 diagnostics per 60 s window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticRateLimit {
    pub max_per_window: u32,
    pub window: Duration,
}

impl Default for DiagnosticRateLimit {
    fn default() -> Self {
        Self {
            max_per_window: 10,
            window: Duration::from_secs(60),
        }
    }
}

/// Construction parameters of a [`CollectorCore`].
#[derive(Debug, Clone)]
pub struct CollectorCoreConfig {
    pub collector_id: String,
    pub source_ref: String,
    pub trigger: CollectionTrigger,
    pub window: Option<CollectionWindow>,
    pub parameters: BTreeMap<String, String>,
    pub retry: RetryPolicy,
    pub rate_limit: DiagnosticRateLimit,
    /// `resourceLimits.maximumMessageRate`: most raw records per second this collector may
    /// emit. `None` = unlimited.
    pub max_message_rate: Option<u32>,
}

impl CollectorCoreConfig {
    pub fn new(
        collector_id: impl Into<String>,
        source_ref: impl Into<String>,
        trigger: CollectionTrigger,
    ) -> Self {
        Self {
            collector_id: collector_id.into(),
            source_ref: source_ref.into(),
            trigger,
            window: None,
            parameters: BTreeMap::new(),
            retry: RetryPolicy::default(),
            rate_limit: DiagnosticRateLimit::default(),
            max_message_rate: None,
        }
    }
}

macro_rules! log_diag {
    ($level:ident, $d:expr) => {
        tracing::$level!(
            stage = "DIAG",
            event = "adapter_diagnostic",
            collector_id = %$d.collector_id,
            source_ref = %$d.source_ref,
            severity = %$d.severity,
            error_code = %$d.error_code,
            error_category = %$d.error_category,
            retry_count = $d.retry_count,
            recovery_hint = %$d.recovery_hint,
            failure_category = $d.failure_category.as_deref().unwrap_or(""),
            field = $d.field.as_deref().unwrap_or(""),
            source_message_id = $d.source_message_id.as_deref().unwrap_or(""),
            "{}",
            $d.message
        )
    };
}

#[derive(Debug)]
pub struct CollectorCore {
    cfg: CollectorCoreConfig,
    state: CollectorLifecycleState,
    metadata: CollectionMetadata,
    diagnostics: VecDeque<AdapterDiagnostic>,
    collection_count: u64,
    error_count: u64,
    last_collection: Option<SystemTime>,
    last_error: Option<String>,
    started: Instant,
    window_start: Instant,
    window_count: u32,
    window_suppressed: u32,
    window_last_suppressed: Option<ErrorCategory>,
    rate_window_start: Instant,
    rate_window_count: u32,
}

impl CollectorCore {
    pub fn new(cfg: CollectorCoreConfig) -> Self {
        let now = Instant::now();
        tracing::info!(
            stage = "LIFECYCLE",
            event = "collector_provisioned",
            collector_id = %cfg.collector_id,
            source_ref = %cfg.source_ref,
            trigger = %cfg.trigger,
            state = %CollectorLifecycleState::Provisioned,
            "collector provisioned"
        );
        Self {
            cfg,
            state: CollectorLifecycleState::Provisioned,
            metadata: CollectionMetadata::default(),
            diagnostics: VecDeque::new(),
            collection_count: 0,
            error_count: 0,
            last_collection: None,
            last_error: None,
            started: now,
            window_start: now,
            window_count: 0,
            window_suppressed: 0,
            window_last_suppressed: None,
            rate_window_start: now,
            rate_window_count: 0,
        }
    }

    pub fn collector_id(&self) -> &str {
        &self.cfg.collector_id
    }
    pub fn source_ref(&self) -> &str {
        &self.cfg.source_ref
    }
    pub fn collection_trigger(&self) -> CollectionTrigger {
        self.cfg.trigger
    }
    /// The trigger is an input supplied by the Evidence Runtime (Section 3.2).
    pub fn set_trigger(&mut self, trigger: CollectionTrigger) {
        self.cfg.trigger = trigger;
    }
    pub fn collection_window(&self) -> Option<&CollectionWindow> {
        self.cfg.window.as_ref()
    }
    /// Bound collection to a time window (Section 3.2); `None` removes the bound.
    pub fn set_window(&mut self, window: Option<CollectionWindow>) {
        self.cfg.window = window;
    }
    pub fn parameters(&self) -> &BTreeMap<String, String> {
        &self.cfg.parameters
    }
    pub fn parameters_mut(&mut self) -> &mut BTreeMap<String, String> {
        &mut self.cfg.parameters
    }
    pub fn retry_policy(&self) -> RetryPolicy {
        self.cfg.retry
    }
    pub fn state(&self) -> CollectorLifecycleState {
        self.state
    }
    pub fn metadata(&self) -> &CollectionMetadata {
        &self.metadata
    }
    pub fn diagnostics(&self) -> Vec<AdapterDiagnostic> {
        self.diagnostics.iter().cloned().collect()
    }

    pub fn health(&self) -> HealthStatus {
        HealthStatus {
            state: self.state,
            last_collection: self.last_collection,
            collection_count: self.collection_count,
            error_count: self.error_count,
            last_error: self.last_error.clone(),
            uptime_seconds: self.started.elapsed().as_secs(),
        }
    }

    // ------------------------------------------------------------------
    // Lifecycle (Section 4)
    // ------------------------------------------------------------------

    /// Verify that `to` is reachable from the current state without changing it.
    pub fn check_transition(&self, to: CollectorLifecycleState) -> Result<()> {
        if self.state.can_transition_to(to) {
            return Ok(());
        }
        let error = CollectorError::configuration(format!(
            "illegal lifecycle transition {} -> {} for collector '{}'",
            self.state, to, self.cfg.collector_id
        ));
        tracing::error!(
            stage = "LIFECYCLE",
            event = "transition_rejected",
            collector_id = %self.cfg.collector_id,
            from = %self.state,
            to = %to,
            "{}",
            error.message
        );
        Err(error)
    }

    /// Move to `to` if the Section 4.2 table allows it.
    pub fn transition(&mut self, to: CollectorLifecycleState) -> Result<()> {
        self.check_transition(to)?;
        let from = self.state;
        self.state = to;
        tracing::info!(
            stage = "LIFECYCLE",
            event = "state_transition",
            collector_id = %self.cfg.collector_id,
            from = %from,
            to = %to,
            "collector state changed"
        );
        Ok(())
    }

    // ------------------------------------------------------------------
    // Collection bookkeeping used by the SourceCollector template methods
    // ------------------------------------------------------------------

    pub fn begin_collection(&mut self) -> Result<()> {
        self.transition(CollectorLifecycleState::Running)
    }

    /// Close a collection cycle: update metadata/health and return to ACTIVE, or report the
    /// failure and move to ACTIVE (recoverable) or ERROR (permanent).
    pub fn end_collection<T>(
        &mut self,
        outcome: Result<Vec<T>>,
        duration: Duration,
        timestamp: SystemTime,
        retries: u32,
    ) -> Result<Vec<T>> {
        match outcome {
            Ok(records) => {
                let records = self.limit_message_rate(records);
                self.metadata = CollectionMetadata {
                    timestamp: Some(timestamp),
                    duration,
                    record_count: records.len(),
                };
                if !records.is_empty() {
                    self.collection_count += 1;
                    self.last_collection = Some(timestamp);
                }
                self.transition(CollectorLifecycleState::Active)?;
                Ok(records)
            }
            Err(error) => {
                self.report_error(&error, retries, "COLLECT");
                let next = if error.category.is_recoverable() {
                    CollectorLifecycleState::Active
                } else {
                    CollectorLifecycleState::Error
                };
                self.transition(next)?;
                Err(error)
            }
        }
    }

    /// Enforce `resourceLimits.maximumMessageRate`: at most that many raw records per second
    /// (fixed one-second windows). Records over the limit are dropped, never queued, and one
    /// `RESOURCE_EXHAUSTION` diagnostic per cycle reports how many (diagnostics are themselves
    /// rate limited, Section 5.4).
    fn limit_message_rate<T>(&mut self, mut records: Vec<T>) -> Vec<T> {
        let Some(limit) = self.cfg.max_message_rate else {
            return records;
        };
        let now = Instant::now();
        if now.saturating_duration_since(self.rate_window_start) >= Duration::from_secs(1) {
            self.rate_window_start = now;
            self.rate_window_count = 0;
        }
        let room = limit.saturating_sub(self.rate_window_count) as usize;
        if records.len() <= room {
            self.rate_window_count += records.len() as u32;
            return records;
        }
        let dropped = records.len() - room;
        records.truncate(room);
        self.rate_window_count = limit;
        let error = CollectorError::new(
            ErrorCategory::ResourceExhaustion,
            format!("{dropped} raw record(s) dropped: maximum message rate of {limit} per second exceeded"),
        );
        let diagnostic = self.diagnostic_from_error(&error, Severity::Warning, 0);
        self.report(diagnostic);
        records
    }

    /// Report a transient failure that is about to be retried, then wait the backoff delay.
    /// The wait blocks the calling thread (a collection pool worker when called through
    /// `collect_async`), so it counts against the pool's bounded capacity.
    pub fn note_retry(&mut self, error: &CollectorError, attempt: u32, stage: &str) {
        let delay = self.cfg.retry.delay(attempt);
        let mut diagnostic = self.diagnostic_from_error(error, Severity::Warning, attempt);
        diagnostic.message = format!(
            "{stage}: {} (retry {attempt}/{} in {} ms)",
            error.message,
            self.cfg.retry.max_retries,
            delay.as_millis()
        );
        self.report(diagnostic);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }

    /// Report a failure that ends an operation. Permanent errors are FATAL, others ERROR.
    pub fn report_error(&mut self, error: &CollectorError, retries: u32, stage: &str) {
        let severity = if error.category.is_recoverable() {
            Severity::Error
        } else {
            Severity::Fatal
        };
        let mut diagnostic = self.diagnostic_from_error(error, severity, retries);
        diagnostic.message = format!("{stage}: {}", error.message);
        self.report(diagnostic);
    }

    pub fn diagnostic_from_error(
        &self,
        error: &CollectorError,
        severity: Severity,
        retries: u32,
    ) -> AdapterDiagnostic {
        AdapterDiagnostic {
            collector_id: self.cfg.collector_id.clone(),
            source_ref: self.cfg.source_ref.clone(),
            timestamp: SystemTime::now(),
            severity,
            error_code: error.category.code().to_string(),
            error_category: error.category,
            message: error.message.clone(),
            retry_count: retries,
            recovery_hint: error.category.recovery_hint().to_string(),
            evidence_record_id: None,
            failure_category: None,
            field: None,
            source_message_id: None,
        }
    }

    // ------------------------------------------------------------------
    // CollectorDiagnostics (Section 5)
    // ------------------------------------------------------------------

    /// Record a diagnostic. @return false if the rate limiter suppressed it.
    pub fn report(&mut self, diagnostic: AdapterDiagnostic) -> bool {
        self.report_at(diagnostic, Instant::now())
    }

    pub fn report_at(&mut self, diagnostic: AdapterDiagnostic, now: Instant) -> bool {
        if diagnostic.severity >= Severity::Warning {
            self.error_count += 1;
            self.last_error = Some(diagnostic.message.clone());
        }

        if now.saturating_duration_since(self.window_start) >= self.cfg.rate_limit.window {
            self.flush_window(now);
        }
        if self.window_count >= self.cfg.rate_limit.max_per_window {
            self.window_suppressed += 1;
            self.window_last_suppressed = Some(diagnostic.error_category);
            return false;
        }
        self.window_count += 1;
        self.store(diagnostic);
        true
    }

    /// Emit the aggregate summary of a finished window and start a new one.
    fn flush_window(&mut self, now: Instant) {
        if self.window_suppressed > 0 {
            let category = self
                .window_last_suppressed
                .unwrap_or(ErrorCategory::InternalError);
            let summary = AdapterDiagnostic {
                collector_id: self.cfg.collector_id.clone(),
                source_ref: self.cfg.source_ref.clone(),
                timestamp: SystemTime::now(),
                severity: Severity::Warning,
                error_code: category.code().to_string(),
                error_category: category,
                message: format!(
                    "{} further diagnostic(s) suppressed by rate limiting in the previous window",
                    self.window_suppressed
                ),
                retry_count: 0,
                recovery_hint: category.recovery_hint().to_string(),
                evidence_record_id: None,
                failure_category: None,
                field: None,
                source_message_id: None,
            };
            self.store(summary);
        }
        self.window_start = now;
        self.window_count = 0;
        self.window_suppressed = 0;
        self.window_last_suppressed = None;
    }

    fn store(&mut self, diagnostic: AdapterDiagnostic) {
        match diagnostic.severity {
            Severity::Info => log_diag!(info, diagnostic),
            Severity::Warning => log_diag!(warn, diagnostic),
            Severity::Error | Severity::Fatal => log_diag!(error, diagnostic),
        }
        self.diagnostics.push_back(diagnostic);
        while self.diagnostics.len() > MAX_RETAINED_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_doubles_and_never_overflows() {
        let policy = RetryPolicy {
            max_retries: u32::MAX,
            base_delay: Duration::from_millis(200),
        };
        assert_eq!(policy.delay(1), Duration::from_millis(200));
        assert_eq!(policy.delay(2), Duration::from_millis(400));
        assert_eq!(policy.delay(3), Duration::from_millis(800));

        let huge = RetryPolicy {
            max_retries: u32::MAX,
            base_delay: Duration::from_secs(u64::MAX / 2),
        };
        assert_eq!(huge.delay(40), Duration::MAX);
    }
}
