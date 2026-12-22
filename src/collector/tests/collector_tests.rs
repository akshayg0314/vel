// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Tests of the common collector: lifecycle state machine, retry/backoff, diagnostics rate
//! limiting, config-driven state mapping and the SCoreCollector built on a mock provider.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use vel_collector::core::{CollectorCore, CollectorCoreConfig, DiagnosticRateLimit, RetryPolicy};
use vel_collector::error::CollectorError;
use vel_collector::provider::{ProviderError, StateFieldBindingProvider, UpdateHandler};
use vel_collector::schema::RawEvidenceSchema;
use vel_collector::types::{
    CollectionTrigger, CollectorLifecycleState as S, ErrorCategory, RawStateRecord, Severity,
};
use vel_collector::{Result, SCoreCollector, SourceCollector};

const SCHEMA: &str = r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {name: test-state, version: 1.0.0}
spec:
  additionalFields: reject
  fields:
    - {name: message_id, path: $.message_id, type: string, required: true}
    - name: state
      path: $.state
      type: string
      required: true
      conversion:
        operation: enumMap
        values: {kRunning: running, kFailed: failed}
        unmappedValue: unknown
    - {name: pid, path: $.details.pid, type: uint32, required: false}
"#;

// ----------------------------------------------------------------------
// Mock provider
// ----------------------------------------------------------------------

#[derive(Default)]
struct Mock {
    queue: VecDeque<BTreeMap<String, String>>,
    current: BTreeMap<String, String>,
    start_failures: VecDeque<ProviderError>,
    started: bool,
    stopped: bool,
}

impl Mock {
    fn with_event(fields: &[(&str, &str)]) -> Self {
        let mut mock = Mock::default();
        mock.queue.push_back(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
        mock
    }
}

impl StateFieldBindingProvider for Mock {
    fn field_names(&self) -> Vec<String> {
        vec!["message_id".into(), "state".into(), "pid".into()]
    }
    fn read_field(&self, name: &str) -> Option<String> {
        self.current.get(name).cloned()
    }
    fn subscribe(&mut self, _on_update: UpdateHandler) -> bool {
        true
    }
    fn start(&mut self) -> std::result::Result<(), ProviderError> {
        if let Some(error) = self.start_failures.pop_front() {
            return Err(error);
        }
        self.started = true;
        Ok(())
    }
    fn stop(&mut self) {
        self.stopped = true;
    }
    fn begin_cycle(&mut self) -> std::result::Result<bool, ProviderError> {
        match self.queue.pop_front() {
            Some(snapshot) => {
                self.current = snapshot;
                Ok(true)
            }
            None => Ok(false),
        }
    }
    fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }
    fn take_dropped_events(&mut self) -> u64 {
        0
    }
    fn received_events(&self) -> u64 {
        0
    }
}

fn schema() -> RawEvidenceSchema {
    RawEvidenceSchema::parse(SCHEMA, "test").expect("schema parses")
}

// ----------------------------------------------------------------------
// Lifecycle state machine (Section 4.2)
// ----------------------------------------------------------------------

#[test]
fn transition_table_matches_the_design() {
    let allowed = [
        (S::Provisioned, S::Active),
        (S::Active, S::Running),
        (S::Running, S::Active),
        (S::Active, S::Suspended),
        (S::Suspended, S::Active),
        (S::Active, S::Error),
        (S::Running, S::Error),
        (S::Error, S::Terminated),
        (S::Suspended, S::Terminated),
        (S::Active, S::Terminated),
    ];
    let all = [
        S::Provisioned,
        S::Active,
        S::Running,
        S::Suspended,
        S::Error,
        S::Terminated,
    ];
    for from in all {
        for to in all {
            assert_eq!(
                from.can_transition_to(to),
                allowed.contains(&(from, to)),
                "{from} -> {to}"
            );
        }
    }
}

#[test]
fn collect_before_activate_is_rejected_and_state_is_kept() {
    let mut collector =
        SCoreCollector::with_provider("test", schema(), Box::new(Mock::default())).unwrap();
    let error = collector
        .collect()
        .expect_err("PROVISIONED must not collect");
    assert_eq!(error.category, ErrorCategory::ConfigurationError);
    assert_eq!(collector.state(), S::Provisioned);
}

#[test]
fn full_lifecycle_activate_collect_suspend_resume_terminate() {
    let mock = Mock::with_event(&[("message_id", "m1"), ("state", "kRunning")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();

    collector.activate().unwrap();
    assert_eq!(collector.state(), S::Active);

    let records = collector.collect().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(collector.state(), S::Active);
    assert_eq!(collector.health_probe().collection_count, 1);
    assert_eq!(collector.get_metadata().record_count, 1);

    collector.suspend().unwrap();
    assert!(collector.collect().is_err(), "SUSPENDED must not collect");
    collector.resume().unwrap();
    collector.terminate().unwrap();
    assert_eq!(collector.state(), S::Terminated);
    assert!(collector.activate().is_err(), "TERMINATED is final");
}

#[test]
fn nothing_pending_returns_no_records_and_stays_active() {
    let mut collector =
        SCoreCollector::with_provider("test", schema(), Box::new(Mock::default())).unwrap();
    collector.activate().unwrap();
    assert!(collector.collect().unwrap().is_empty());
    assert_eq!(collector.state(), S::Active);
    assert_eq!(collector.health_probe().collection_count, 0);
}

// ----------------------------------------------------------------------
// Naming conventions (s-core-collector-common-design.md)
// ----------------------------------------------------------------------

#[test]
fn scollector_follows_the_naming_convention() {
    let collector =
        SCoreCollector::with_provider("lifecycle", schema(), Box::new(Mock::default())).unwrap();
    assert_eq!(collector.collector_id(), "lifecycle-collector");
    assert_eq!(collector.source_ref(), "score.lifecycle");
    assert_eq!(collector.collection_trigger(), CollectionTrigger::Event);
}

// ----------------------------------------------------------------------
// Activation failure and retry (Section 5.3)
// ----------------------------------------------------------------------

fn fast_retry_collector(mock: Mock) -> SCoreCollector {
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    let mut cfg =
        CollectorCoreConfig::new("test-collector", "score.test", CollectionTrigger::Event);
    cfg.retry = RetryPolicy {
        max_retries: 3,
        base_delay: Duration::ZERO,
    };
    *collector.core_mut() = CollectorCore::new(cfg);
    collector
}

#[test]
fn transient_activation_error_is_retried_then_succeeds() {
    let mut mock = Mock::default();
    mock.start_failures
        .push_back(ProviderError::new(1002, "service not offered yet"));
    mock.start_failures
        .push_back(ProviderError::new(1002, "service not offered yet"));
    let mut collector = fast_retry_collector(mock);

    collector.activate().unwrap();
    assert_eq!(collector.state(), S::Active);
    let diagnostics = collector.get_diagnostics();
    assert_eq!(diagnostics.len(), 2, "one warning per retry");
    assert!(diagnostics
        .iter()
        .all(|d| d.severity == Severity::Warning && d.error_code == "1002"));
    assert_eq!(diagnostics[1].retry_count, 2);
}

#[test]
fn transient_activation_error_gives_up_after_max_retries() {
    let mut mock = Mock::default();
    for _ in 0..10 {
        mock.start_failures
            .push_back(ProviderError::new(1002, "service not offered"));
    }
    let mut collector = fast_retry_collector(mock);

    let error = collector.activate().expect_err("must give up");
    assert_eq!(error.category, ErrorCategory::SourceUnavailable);
    assert_eq!(
        collector.state(),
        S::Provisioned,
        "a failed activation leaves the collector PROVISIONED"
    );
    let last = collector.get_diagnostics().pop().unwrap();
    assert_eq!(last.severity, Severity::Error);
    assert_eq!(last.retry_count, 3);
    assert_eq!(collector.health_probe().error_count, 4);
}

#[test]
fn permanent_activation_error_is_not_retried() {
    let mut mock = Mock::default();
    mock.start_failures
        .push_back(ProviderError::new(1003, "not allowed"));
    let mut collector = fast_retry_collector(mock);
    let error = collector.activate().expect_err("permanent");
    assert_eq!(error.category, ErrorCategory::AuthenticationError);
    let diagnostics = collector.get_diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].severity, Severity::Fatal);
}

#[test]
fn retry_delay_is_exponential() {
    let policy = RetryPolicy {
        max_retries: 3,
        base_delay: Duration::from_millis(100),
    };
    assert_eq!(policy.delay(1), Duration::from_millis(100));
    assert_eq!(policy.delay(2), Duration::from_millis(200));
    assert_eq!(policy.delay(3), Duration::from_millis(400));
}

struct FailingCollector {
    core: CollectorCore,
    calls: u32,
    error: CollectorError,
}

impl SourceCollector for FailingCollector {
    fn core(&self) -> &CollectorCore {
        &self.core
    }
    fn core_mut(&mut self) -> &mut CollectorCore {
        &mut self.core
    }
    fn read_records(&mut self) -> Result<Vec<RawStateRecord>> {
        self.calls += 1;
        Err(self.error.clone())
    }
}

fn failing(error: CollectorError) -> FailingCollector {
    let mut cfg = CollectorCoreConfig::new("x-collector", "runtime.x", CollectionTrigger::Periodic);
    cfg.retry = RetryPolicy {
        max_retries: 2,
        base_delay: Duration::ZERO,
    };
    let mut collector = FailingCollector {
        core: CollectorCore::new(cfg),
        calls: 0,
        error,
    };
    collector.activate().unwrap();
    collector
}

#[test]
fn any_source_category_can_implement_the_common_trait() {
    // RuntimeCollector/HardwareCollector would implement the same trait; the template methods
    // (retry, lifecycle, diagnostics) come for free.
    let mut collector = failing(CollectorError::new(
        ErrorCategory::Timeout,
        "read timed out",
    ));
    let error = collector.collect().expect_err("fails after retries");
    assert_eq!(error.category, ErrorCategory::Timeout);
    assert_eq!(collector.calls, 3, "1 attempt + 2 retries");
    assert_eq!(
        collector.state(),
        S::Active,
        "recoverable errors return to ACTIVE"
    );
}

#[test]
fn permanent_collection_error_moves_the_collector_to_error() {
    let mut collector = failing(CollectorError::internal("boom"));
    assert!(collector.collect().is_err());
    assert_eq!(collector.calls, 1, "permanent errors are not retried");
    assert_eq!(collector.state(), S::Error);
    collector.terminate().unwrap();
}

// ----------------------------------------------------------------------
// Diagnostics rate limiting (Section 5.4)
// ----------------------------------------------------------------------

#[test]
fn diagnostics_are_rate_limited_and_summarized() {
    let mut cfg = CollectorCoreConfig::new("x-collector", "runtime.x", CollectionTrigger::Periodic);
    cfg.rate_limit = DiagnosticRateLimit {
        max_per_window: 3,
        window: Duration::from_secs(60),
    };
    let mut core = CollectorCore::new(cfg);
    let error = CollectorError::new(ErrorCategory::SchemaViolation, "bad record");
    let t0 = Instant::now();

    let accepted: Vec<bool> = (0..5)
        .map(|_| {
            let d = core.diagnostic_from_error(&error, Severity::Error, 0);
            core.report_at(d, t0)
        })
        .collect();
    assert_eq!(accepted, [true, true, true, false, false]);
    assert_eq!(core.diagnostics().len(), 3);
    assert_eq!(
        core.health().error_count,
        5,
        "suppressed diagnostics still count as errors"
    );

    let d = core.diagnostic_from_error(&error, Severity::Error, 0);
    assert!(
        core.report_at(d, t0 + Duration::from_secs(61)),
        "new window accepts again"
    );
    let diagnostics = core.diagnostics();
    let summary = &diagnostics[3];
    assert!(
        summary
            .message
            .starts_with("2 further diagnostic(s) suppressed"),
        "{}",
        summary.message
    );
    assert_eq!(summary.severity, Severity::Warning);
}

// ----------------------------------------------------------------------
// ConfigDrivenStateMapper through SCoreCollector (Section 3.7)
// ----------------------------------------------------------------------

#[test]
fn known_native_value_is_converted_to_the_evidence_string() {
    let mock = Mock::with_event(&[("message_id", "m1"), ("state", "kFailed"), ("pid", "42")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert_eq!(record.fields["state"], "failed");
    assert_eq!(record.fields["pid"], "42");
    assert_eq!(record.schema_name, "test-state");
}

#[test]
fn unknown_native_value_becomes_unmapped_value_not_a_rejection() {
    let mock = Mock::with_event(&[("message_id", "m1"), ("state", "kDegraded")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert_eq!(record.fields["state"], "unknown");
}

#[test]
fn unmapped_value_is_flagged_on_the_record_for_normalization() {
    let mock = Mock::with_event(&[("message_id", "m1"), ("state", "kDegraded")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert_eq!(record.unmapped_fields, ["state"]);
    assert!(record.is_unmapped("state"));
    assert!(!record.is_unmapped("pid"));

    let mock = Mock::with_event(&[("message_id", "m2"), ("state", "kRunning")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert!(record.unmapped_fields.is_empty(), "a known value is exact");
}

#[test]
fn record_values_resolve_by_the_schema_paths_the_normalization_reads() {
    // The normalization rules read `$.details.pid`, `$.state` and `$.message_id`; the record
    // keeps field names, so the schema path of each field must resolve to its value.
    let mock = Mock::with_event(&[("message_id", "m1"), ("state", "kFailed"), ("pid", "42")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert_eq!(record.value_at("$.details.pid"), Some("42"));
    assert_eq!(record.value_at("$.state"), Some("failed"));
    assert_eq!(record.value_at("$.message_id"), Some("m1"));
    assert_eq!(record.value_at("$.details.missing"), None);

    // A field the source did not supply does not resolve (fieldExists is false).
    let mock = Mock::with_event(&[("message_id", "m2"), ("state", "kRunning")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert_eq!(record.value_at("$.details.pid"), None);
}

#[test]
fn synthetic_message_id_resolves_by_its_schema_path() {
    let mock = Mock::with_event(&[("state", "kRunning")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    let id = record.value_at("$.message_id").expect("message_id");
    assert!(id.starts_with("vel.synthetic.test-collector."), "{id}");
}

// ----------------------------------------------------------------------
// collection_window bounds the collection time, not the event time
// ----------------------------------------------------------------------

fn window_collector(event: &[(&str, &str)], start_secs: i64, end_secs: i64) -> SCoreCollector {
    use std::time::SystemTime;
    let schema_text = SCHEMA.replace(
        "    - {name: pid,",
        "    - {name: timestamp_ns, path: $.timestamp_ns, type: uint64, required: false}\n    - {name: pid,",
    );
    let schema = RawEvidenceSchema::parse(&schema_text, "test").unwrap();
    let mut collector =
        SCoreCollector::with_provider("test", schema, Box::new(Mock::with_event(event))).unwrap();
    let now = SystemTime::now();
    let shift = |secs: i64| {
        if secs >= 0 {
            now + Duration::from_secs(secs as u64)
        } else {
            now - Duration::from_secs(secs.unsigned_abs())
        }
    };
    let mut cfg =
        CollectorCoreConfig::new("test-collector", "score.test", CollectionTrigger::Event);
    cfg.window = Some(vel_collector::types::CollectionWindow {
        start: shift(start_secs),
        end: shift(end_secs),
    });
    *collector.core_mut() = CollectorCore::new(cfg);
    collector.activate().unwrap();
    collector
}

#[test]
fn delayed_event_is_kept_when_it_is_collected_inside_the_window() {
    // The event happened long before the window (timestamp_ns = 1 ns after the epoch), but it
    // is collected inside it, so it is kept: the window filters by collection time.
    let mut collector = window_collector(
        &[
            ("message_id", "m1"),
            ("state", "kRunning"),
            ("timestamp_ns", "1"),
        ],
        -60,
        60,
    );
    let records = collector.collect().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].fields["timestamp_ns"], "1",
        "observation time is passed on unchanged"
    );
}

#[test]
fn event_collected_outside_the_window_is_dropped_whatever_its_event_time() {
    // The event time is recent, but the record is collected after the window ended.
    let mut collector = window_collector(
        &[
            ("message_id", "m1"),
            ("state", "kRunning"),
            ("timestamp_ns", "1700000000000000000"),
        ],
        -120,
        -60,
    );
    assert!(collector.collect().unwrap().is_empty());
}

#[test]
fn absent_field_is_left_out_not_replaced_by_a_placeholder() {
    let mock = Mock::with_event(&[("message_id", "m1"), ("state", "kRunning")]);
    let mut collector = SCoreCollector::with_provider("test", schema(), Box::new(mock)).unwrap();
    collector.activate().unwrap();
    let record = collector.collect().unwrap().remove(0);
    assert!(!record.fields.contains_key("pid"));
}

#[test]
fn mapper_reports_absent_required_and_unmapped_fields() {
    let mock = Mock {
        current: [("state".to_string(), "kOther".to_string())].into(),
        ..Default::default()
    };
    let mapper = vel_collector::mapper::ConfigDrivenStateMapper::new(schema()).unwrap();
    let outcome = mapper.map_to_raw_record(&mock, std::time::SystemTime::now(), "evt-1");
    // A missing message_id is supplied from the event id, so it is absent but not a violation.
    assert!(outcome.absent_required_fields.is_empty());
    assert!(outcome.schema_violations.is_empty());
    assert_eq!(outcome.absent_fields, ["message_id", "pid"]);
    assert_eq!(outcome.record.fields["message_id"], "evt-1");
    assert_eq!(outcome.unmapped_values, ["state=kOther"]);
}

// ----------------------------------------------------------------------
// Schema loading
// ----------------------------------------------------------------------

#[test]
fn schema_rejects_wrong_kind_duplicates_and_unsupported_conversion() {
    let wrong_kind = SCHEMA.replace("RawEvidenceSchema", "Other");
    assert!(RawEvidenceSchema::parse(&wrong_kind, "t").is_err());

    let duplicate = SCHEMA.replace("name: pid", "name: state");
    let error = RawEvidenceSchema::parse(&duplicate, "t").unwrap_err();
    assert!(error.message.contains("duplicate field name"), "{error}");

    let bad_op = SCHEMA.replace("enumMap", "scale");
    let error = RawEvidenceSchema::parse(&bad_op, "t").unwrap_err();
    assert!(error.message.contains("unsupported conversion"), "{error}");
}

#[test]
fn real_lifecycle_schema_of_the_interface_package_parses() {
    // Under Bazel, CARGO_MANIFEST_DIR is a compile-time sandbox path; the data lives in runfiles.
    let root = match std::env::var("TEST_SRCDIR") {
        Ok(srcdir) => std::path::PathBuf::from(srcdir)
            .join(std::env::var("TEST_WORKSPACE").unwrap_or_else(|_| "_main".into())),
        Err(_) => std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    };
    let path = root
        .join("interfaces/score-evidence-layer-package/schemas/score-lifecycle-state-v1.0.0.yaml");
    let schema = RawEvidenceSchema::load(&path).unwrap();
    assert_eq!(schema.name, "score-lifecycle-state");
    assert!(schema.reject_additional_fields);
    assert_eq!(
        schema
            .find("state")
            .unwrap()
            .conversion
            .as_ref()
            .unwrap()
            .values["kRunning"],
        "running"
    );
}
