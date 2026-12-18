// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `VehicleEvidenceCollector` configuration (source-collector-interface-design.md Section 6).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml::Value;

use crate::error::{CollectorError, Result};

pub const KIND: &str = "VehicleEvidenceCollector";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorConfig {
    pub api_version: Option<String>,
    pub kind: String,
    pub metadata: Metadata,
    pub spec: CollectorSpec,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Metadata {
    pub name: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorSpec {
    /// Configured resource identity of the node (never derived from the OS).
    pub resource_id: Option<String>,
    pub source: SourceSpec,
    #[serde(default)]
    pub field_binding_provider: ProviderSpec,
    pub input_schema_ref: SchemaRef,
    pub normalization_rule_ref: Option<SchemaRef>,
    pub output_schema_ref: Option<SchemaRef>,
    pub publication: Option<PublicationSpec>,
    pub vel_health: Option<HealthSpec>,
    pub resource_limits: Option<ResourceLimits>,
    pub parameters: Option<BTreeMap<String, String>>,
    pub diagnostic_rate_limit: Option<DiagnosticRateLimitConfig>,
    pub read_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSpec {
    pub transport: String,
    pub api: Option<String>,
    pub message_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Generic,
    Plugin,
}

/// `fieldBindingProvider`: selects how `IStateFieldBindingProvider` is realized.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderSpec {
    pub kind: ProviderKind,
    pub plugin: Option<PluginSpec>,
    /// Settings of the built-in generic binding (`kind: generic`).
    #[serde(default)]
    pub settings: BTreeMap<String, Value>,
}

impl Default for ProviderSpec {
    fn default() -> Self {
        Self {
            kind: ProviderKind::Generic,
            plugin: None,
            settings: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSpec {
    pub library: String,
    pub abi_version: i32,
    #[serde(default = "default_entry_point")]
    pub entry_point: String,
    /// Opaque to the VEL core, meaningful to the plugin only.
    #[serde(default)]
    pub settings: BTreeMap<String, Value>,
}

fn default_entry_point() -> String {
    vel_plugin_abi::SYMBOL_CREATE_DEFAULT.to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SchemaRef {
    pub name: String,
    pub version: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicationSpec {
    pub transport: Option<String>,
    pub topic: Option<String>,
    pub delivery_class: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthSpec {
    pub topic: Option<String>,
    pub heartbeat_period: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceLimits {
    pub input_queue_depth: Option<u32>,
    pub maximum_message_rate: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticRateLimitConfig {
    pub max_per_window: Option<u32>,
    pub window_seconds: Option<u64>,
}

impl CollectorConfig {
    /// Load and validate a collector configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            CollectorError::configuration(format!(
                "cannot read collector config '{}': {e}",
                path.display()
            ))
        })?;
        Self::parse(&text, &path.display().to_string())
    }

    /// Parse a configuration from text; `origin` names it in error messages.
    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let config: CollectorConfig = serde_yaml::from_str(text).map_err(|e| {
            CollectorError::configuration(format!("invalid collector config '{origin}': {e}"))
        })?;
        if config.kind != KIND {
            return Err(CollectorError::configuration(format!(
                "'{origin}': kind is '{}', expected '{KIND}'",
                config.kind
            )));
        }
        if config.metadata.name.trim().is_empty() {
            return Err(CollectorError::configuration(format!(
                "'{origin}': metadata.name is empty"
            )));
        }
        if config.spec.field_binding_provider.kind == ProviderKind::Plugin {
            match &config.spec.field_binding_provider.plugin {
                Some(plugin) if !plugin.library.trim().is_empty() => {}
                _ => {
                    return Err(CollectorError::configuration(format!(
                        "'{origin}': fieldBindingProvider.kind is 'plugin' but plugin.library is missing"
                    )))
                }
            }
        }
        if config
            .spec
            .resource_limits
            .as_ref()
            .and_then(|limits| limits.maximum_message_rate)
            == Some(0)
        {
            return Err(CollectorError::configuration(format!(
                "'{origin}': resourceLimits.maximumMessageRate must be greater than 0 (records per second)"
            )));
        }
        if let Some(limit) = &config.spec.diagnostic_rate_limit {
            if limit.max_per_window == Some(0) {
                return Err(CollectorError::configuration(format!(
                    "'{origin}': diagnosticRateLimit.maxPerWindow must be greater than 0"
                )));
            }
            if limit.window_seconds == Some(0) {
                return Err(CollectorError::configuration(format!(
                    "'{origin}': diagnosticRateLimit.windowSeconds must be greater than 0"
                )));
            }
        }
        if config
            .spec
            .resource_limits
            .as_ref()
            .and_then(|limits| limits.input_queue_depth)
            == Some(0)
        {
            return Err(CollectorError::configuration(format!(
                "'{origin}': resourceLimits.inputQueueDepth must be greater than 0"
            )));
        }
        if config.spec.read_timeout_ms == Some(0) {
            return Err(CollectorError::configuration(format!(
                "'{origin}': readTimeoutMs must be greater than 0"
            )));
        }
        Ok(config)
    }

    /// Resolve a path from the configuration. Relative paths are relative to the interface
    /// package root (the nearest ancestor directory of the config file holding `manifest.yaml`,
    /// e.g. `schemas/x.yaml` and `../vel-output-evidence-package/...`); a config outside a
    /// package resolves relative to its own directory.
    pub fn resolve_path(config_path: &Path, reference: &str) -> PathBuf {
        let candidate = Path::new(reference);
        if candidate.is_absolute() {
            return candidate.to_path_buf();
        }
        let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        let base = config_dir
            .ancestors()
            .find(|dir| dir.join("manifest.yaml").is_file())
            .unwrap_or(config_dir);
        base.join(candidate)
    }
}

/// Render YAML scalar settings as strings (plugin settings are string key/value pairs).
pub fn settings_as_strings(settings: &BTreeMap<String, Value>) -> BTreeMap<String, String> {
    settings
        .iter()
        .map(|(key, value)| {
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                Value::Null => String::new(),
                other => serde_yaml::to_string(other)
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            };
            (key.clone(), text)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(extra: &str) -> String {
        format!(
            "kind: VehicleEvidenceCollector\nmetadata: {{name: c}}\nspec:\n  source: {{transport: file}}\n  inputSchemaRef: {{name: s, version: 1.0.0, path: s.yaml}}\n{extra}"
        )
    }

    #[test]
    fn parses_parameters_rate_limit_and_read_timeout() {
        let text = config("  parameters: {mode: fast}\n  readTimeoutMs: 250\n  diagnosticRateLimit: {maxPerWindow: 3, windowSeconds: 30}\n");
        let parsed = CollectorConfig::parse(&text, "test").unwrap();
        assert_eq!(parsed.spec.parameters.unwrap()["mode"], "fast");
        assert_eq!(parsed.spec.read_timeout_ms, Some(250));
        let limit = parsed.spec.diagnostic_rate_limit.unwrap();
        assert_eq!(
            (limit.max_per_window, limit.window_seconds),
            (Some(3), Some(30))
        );
    }

    #[test]
    fn rejects_zero_values() {
        for extra in [
            "  readTimeoutMs: 0\n",
            "  resourceLimits: {inputQueueDepth: 0}\n",
            "  resourceLimits: {maximumMessageRate: 0}\n",
            "  diagnosticRateLimit: {maxPerWindow: 0}\n",
            "  diagnosticRateLimit: {windowSeconds: 0}\n",
        ] {
            assert!(
                CollectorConfig::parse(&config(extra), "test").is_err(),
                "{extra}"
            );
        }
    }
}
