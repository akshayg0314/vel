// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `SCoreCollector`: ONE generic, concrete S-CORE module collector.
//!
//! It is instantiated per module purely from that module's `VehicleEvidenceCollector` config.
//! There is no per-module subclass (no `LifecycleCollector`). Which
//! `StateFieldBindingProvider` it uses (generic or plugin) is selected by the config's
//! `fieldBindingProvider` block and resolved by the `PluginLoader`.
//! Naming: `source_ref = score.<module>`, `collector_id = <module>-collector`,
//! `transport = s-core-api`.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::config::CollectorConfig;
use crate::core::{CollectorCore, CollectorCoreConfig, DiagnosticRateLimit};
use crate::error::{CollectorError, Result};
use crate::mapper::ConfigDrivenStateMapper;
use crate::plugin_loader::{HostSettings, PluginLoader};
use crate::provider::{StateFieldBindingProvider, UpdateHandler};
use crate::schema::RawEvidenceSchema;
use crate::source_collector::SourceCollector;
use crate::types::{CollectionTrigger, RawStateRecord, Transport};

pub const SOURCE_REF_PREFIX: &str = "score.";
pub const COLLECTOR_ID_SUFFIX: &str = "-collector";

/// Start time of this instance in ns since the Unix epoch. A clock set before the epoch still
/// yields a non-zero, run-specific value (the distance to the epoch) instead of a fixed 0.
fn instance_id() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_else(|before_epoch| before_epoch.duration())
        .as_nanos() as u64
}

pub struct SCoreCollector {
    core: CollectorCore,
    transport: Transport,
    mapper: ConfigDrivenStateMapper,
    provider: Box<dyn StateFieldBindingProvider>,
    activated: bool,
    /// Start time of this collector instance (ns since the Unix epoch). Part of the synthetic
    /// message id so that ids do not repeat after a restart.
    instance: u64,
    /// Number of snapshots latched so far; one per event, never reused within an instance.
    sequence: u64,
}

impl SCoreCollector {
    /// Build a collector from a parsed configuration. `config_path` is the file the config came
    /// from (schema paths are relative to it); `plugin_dir` confines plugin libraries.
    pub fn from_config(
        config: &CollectorConfig,
        config_path: &Path,
        plugin_dir: &Path,
    ) -> Result<Self> {
        let collector_id = config.metadata.name.clone();
        let module = collector_id
            .strip_suffix(COLLECTOR_ID_SUFFIX)
            .ok_or_else(|| {
                CollectorError::configuration(format!(
                "S-CORE collector name '{collector_id}' must follow '<module>{COLLECTOR_ID_SUFFIX}'"
            ))
            })?;
        if module.is_empty() {
            return Err(CollectorError::configuration(
                "S-CORE collector name has an empty module part",
            ));
        }
        let source_ref = format!("{SOURCE_REF_PREFIX}{module}");

        let transport: Transport = config
            .spec
            .source
            .transport
            .parse()
            .map_err(CollectorError::configuration)?;
        if transport != Transport::SCoreApi {
            return Err(CollectorError::configuration(format!(
                "S-CORE collector '{collector_id}' needs transport 's-core-api', got '{transport}'"
            )));
        }

        let schema_path =
            CollectorConfig::resolve_path(config_path, &config.spec.input_schema_ref.path);
        let schema = RawEvidenceSchema::load(&schema_path)?;
        if schema.name != config.spec.input_schema_ref.name
            || schema.version != config.spec.input_schema_ref.version
        {
            return Err(CollectorError::configuration(format!(
                "input schema '{}' is {} {}, config references {} {}",
                schema_path.display(),
                schema.name,
                schema.version,
                config.spec.input_schema_ref.name,
                config.spec.input_schema_ref.version
            )));
        }

        let mapper = ConfigDrivenStateMapper::new(schema.clone())?;

        let host = HostSettings {
            collector_id: collector_id.clone(),
            source_ref: source_ref.clone(),
            resource_id: config.spec.resource_id.clone().unwrap_or_default(),
            input_queue_depth: config
                .spec
                .resource_limits
                .as_ref()
                .and_then(|r| r.input_queue_depth)
                .unwrap_or(256),
            read_timeout_ms: config.spec.read_timeout_ms.unwrap_or(5000),
        };
        let provider =
            PluginLoader::new(plugin_dir).load(&config.spec.field_binding_provider, &host)?;

        let mut core_config =
            CollectorCoreConfig::new(collector_id, source_ref, CollectionTrigger::Event);
        core_config.parameters = config.spec.parameters.clone().unwrap_or_default();
        core_config.max_message_rate = config
            .spec
            .resource_limits
            .as_ref()
            .and_then(|r| r.maximum_message_rate);
        if let Some(limit) = &config.spec.diagnostic_rate_limit {
            core_config.rate_limit = DiagnosticRateLimit {
                max_per_window: limit.max_per_window.unwrap_or(10),
                window: Duration::from_secs(limit.window_seconds.unwrap_or(60)),
            };
        }
        let core = CollectorCore::new(core_config);
        tracing::info!(
            stage = "CONFIG", event = "collector_configured",
            collector_id = core.collector_id(), source_ref = core.source_ref(),
            input_schema = %schema.name, input_schema_version = %schema.version,
            schema_fields = schema.fields.len(), provider_kind = ?config.spec.field_binding_provider.kind,
            "S-CORE collector configured"
        );
        Ok(Self {
            core,
            transport,
            mapper,
            provider,
            activated: false,
            instance: instance_id(),
            sequence: 0,
        })
    }

    /// Build a collector around an already constructed provider (tests, embedded sources).
    pub fn with_provider(
        module: &str,
        schema: RawEvidenceSchema,
        provider: Box<dyn StateFieldBindingProvider>,
    ) -> Result<Self> {
        let core = CollectorCore::new(CollectorCoreConfig::new(
            format!("{module}{COLLECTOR_ID_SUFFIX}"),
            format!("{SOURCE_REF_PREFIX}{module}"),
            CollectionTrigger::Event,
        ));
        Ok(Self {
            core,
            transport: Transport::SCoreApi,
            mapper: ConfigDrivenStateMapper::new(schema)?,
            provider,
            activated: false,
            instance: instance_id(),
            sequence: 0,
        })
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }

    pub fn mapper(&self) -> &ConfigDrivenStateMapper {
        &self.mapper
    }

    /// Register the callback invoked when the source has a new event pending.
    pub fn subscribe(&mut self, on_update: UpdateHandler) -> bool {
        let push = self.provider.subscribe(on_update);
        tracing::info!(
            stage = "SOURCE",
            event = "subscribed",
            collector_id = self.core.collector_id(),
            push_path = push,
            "provider subscription registered"
        );
        push
    }

    pub fn has_pending(&self) -> bool {
        self.provider.has_pending()
    }

    pub fn received_events(&self) -> u64 {
        self.provider.received_events()
    }

    /// Report events the provider had to drop because its input queue was full.
    pub fn report_dropped_events(&mut self) {
        let dropped = self.provider.take_dropped_events();
        if dropped > 0 {
            let error = CollectorError::new(
                crate::types::ErrorCategory::ResourceExhaustion,
                format!("{dropped} event(s) dropped: input queue full"),
            );
            let diagnostic =
                self.core
                    .diagnostic_from_error(&error, crate::types::Severity::Warning, 0);
            self.core.report(diagnostic);
        }
    }
}

impl SourceCollector for SCoreCollector {
    fn core(&self) -> &CollectorCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut CollectorCore {
        &mut self.core
    }

    fn on_activate(&mut self) -> Result<()> {
        self.provider.start().map_err(|e| {
            let error = CollectorError::new(e.category(), e.message);
            tracing::error!(
                stage = "SOURCE", event = "source_start_failed", collector_id = self.core.collector_id(),
                error_code = error.category.code(), reason = %error.message, "provider could not connect to the source"
            );
            error
        })?;
        self.activated = true;
        Ok(())
    }

    fn on_terminate(&mut self) {
        if self.activated {
            self.provider.stop();
            self.activated = false;
        }
    }

    fn read_records(&mut self) -> Result<Vec<RawStateRecord>> {
        let pending = self
            .provider
            .begin_cycle()
            .map_err(|e| CollectorError::new(e.category(), e.message))?;
        if !pending {
            tracing::debug!(
                stage = "COLLECT",
                event = "nothing_pending",
                collector_id = self.core.collector_id(),
                "no event pending"
            );
            return Ok(Vec::new());
        }

        // One latched snapshot is one event: it gets the next sequence number, which becomes
        // its message id when the source does not supply one. The id depends on the event, not
        // on the record contents, so two identical events stay distinct.
        self.sequence += 1;
        let event_message_id = format!(
            "vel.synthetic.{}.{:x}.{}",
            self.core.collector_id(),
            self.instance,
            self.sequence
        );
        let outcome = self.mapper.map_to_raw_record(
            self.provider.as_ref(),
            SystemTime::now(),
            &event_message_id,
        );
        let message_id = outcome
            .record
            .fields
            .get("message_id")
            .cloned()
            .unwrap_or_else(|| "-".to_string());

        tracing::info!(
            stage = "COLLECT", event = "raw_record_built", collector_id = self.core.collector_id(),
            msg_id = %message_id, fields_present = outcome.record.fields.len(),
            fields_absent = %if outcome.absent_fields.is_empty() { "none".to_string() } else { outcome.absent_fields.join(",") },
            "raw record built"
        );
        if !outcome.unmapped_values.is_empty() {
            tracing::warn!(
                stage = "COLLECT", event = "unmapped_value", collector_id = self.core.collector_id(),
                msg_id = %message_id, values = %outcome.unmapped_values.join(","),
                "native value not in conversion map; wrote the unmappedValue"
            );
        }
        if !outcome.schema_violations.is_empty() {
            for violation in &outcome.schema_violations {
                let error = CollectorError::new(
                    crate::types::ErrorCategory::SchemaViolation,
                    format!("{}: {}", violation.failure_category, violation.message),
                );
                let mut diagnostic =
                    self.core
                        .diagnostic_from_error(&error, crate::types::Severity::Warning, 0);
                diagnostic.failure_category = Some(violation.failure_category.clone());
                diagnostic.field = violation.field.clone();
                diagnostic.source_message_id = outcome.record.fields.get("message_id").cloned();
                self.core.report(diagnostic);
            }
            tracing::warn!(
                stage = "COLLECT",
                event = "schema_violation_record_dropped",
                collector_id = self.core.collector_id(),
                violations = outcome.schema_violations.len(),
                "malformed raw record dropped; collection continues"
            );
            return Ok(Vec::new());
        }
        Ok(vec![outcome.record])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::GenericFieldBindings;

    const SCHEMA: &str = r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {name: test-schema, version: 1.0.0}
spec:
  fields:
    - {name: source_id, path: $.source_id, type: string, required: true}
    - {name: level, path: $.level, type: uint32, required: false, range: {minimum: 1, maximum: 5}}
"#;

    fn collector(name: &str, content: &str) -> (SCoreCollector, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("vel_score_{}_{name}.yaml", std::process::id()));
        std::fs::write(&path, content).unwrap();
        let schema = RawEvidenceSchema::parse(SCHEMA, "test").unwrap();
        let provider = Box::new(GenericFieldBindings::new(&path, Vec::new()));
        (
            SCoreCollector::with_provider("test", schema, provider).unwrap(),
            path,
        )
    }

    #[test]
    fn valid_record_is_emitted() {
        let (mut collector, path) = collector("valid", "source_id: a\nlevel: 2\n");
        collector.activate().unwrap();
        assert_eq!(collector.collect().unwrap().len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn identical_events_get_distinct_message_ids() {
        let (mut collector, path) = collector("ids", "source_id: a\nlevel: 2\n");
        collector.activate().unwrap();
        let first = collector.collect().unwrap();
        let second = collector.collect().unwrap();
        assert_eq!(first[0].fields["source_id"], second[0].fields["source_id"]);
        assert_ne!(
            first[0].fields["message_id"],
            second[0].fields["message_id"]
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn schema_violating_record_is_dropped_with_diagnostic() {
        let (mut collector, path) = collector("invalid", "source_id: a\nlevel: 9\n");
        collector.activate().unwrap();
        assert!(collector.collect().unwrap().is_empty());
        let diagnostics = collector.get_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].error_category,
            crate::types::ErrorCategory::SchemaViolation
        );
        assert_eq!(
            diagnostics[0].failure_category.as_deref(),
            Some("outOfRange")
        );
        assert_eq!(diagnostics[0].field.as_deref(), Some("level"));
        let _ = std::fs::remove_file(path);
    }
}
