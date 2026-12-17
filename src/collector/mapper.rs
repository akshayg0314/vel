// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `ConfigDrivenStateMapper` (source-collector-interface-design.md Sections 3.5 and 3.7).
//!
//! Built once and shared by every collector. Driven only by the source's `RawEvidenceSchema`:
//! it walks the schema fields, reads each raw native value from the provider and applies the
//! field's `conversion` block. It contains no source-specific logic.

use std::collections::{hash_map::DefaultHasher, BTreeMap};
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::provider::StateFieldBindingProvider;
use crate::schema::RawEvidenceSchema;
use crate::types::RawStateRecord;
use regex::Regex;

/// Result of mapping one latched snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct MapOutcome {
    pub record: RawStateRecord,
    /// Schema fields the provider did not supply in this cycle.
    pub absent_fields: Vec<String>,
    /// Subset of `absent_fields` declared `required: true` (each is also a schema violation).
    pub absent_required_fields: Vec<String>,
    /// `field=native` pairs whose native value was not in `conversion.values`.
    pub unmapped_values: Vec<String>,
    /// Details of schema violations (e.g. required fields missing).
    pub schema_violations: Vec<SchemaViolation>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SchemaViolation {
    pub failure_category: String,
    pub field: Option<String>,
    pub message: String,
}

pub struct ConfigDrivenStateMapper {
    schema: RawEvidenceSchema,
}

impl ConfigDrivenStateMapper {
    pub fn new(schema: RawEvidenceSchema) -> Self {
        Self { schema }
    }

    pub fn schema(&self) -> &RawEvidenceSchema {
        &self.schema
    }

    /// `map_to_raw_record`: a field the provider cannot supply is left out of the record
    /// (never replaced by a placeholder) and reported as a violation when it is required.
    /// Map and validate one latched provider snapshot. Records with violations are returned
    /// with `schema_violations` and the caller must drop them rather than emitting them.
    pub fn map_to_raw_record(
        &self,
        provider: &dyn StateFieldBindingProvider,
        timestamp: SystemTime,
    ) -> MapOutcome {
        let mut fields = BTreeMap::new();
        let mut absent_fields = Vec::new();
        let mut absent_required_fields = Vec::new();
        let mut unmapped_values = Vec::new();
        let mut schema_violations = Vec::new();

        for field in &self.schema.fields {
            let Some(native) = provider.read_field(&field.name) else {
                absent_fields.push(field.name.clone());
                if field.required {
                    absent_required_fields.push(field.name.clone());
                    schema_violations.push(SchemaViolation {
                        failure_category: "missingRequiredField".to_string(),
                        field: Some(field.name.clone()),
                        message: format!("required field '{}' is missing", field.name),
                    });
                }
                continue;
            };

            let value = match &field.conversion {
                Some(conversion) => match conversion.values.get(&native) {
                    Some(mapped) => mapped.clone(),
                    None => {
                        unmapped_values.push(format!("{}={native}", field.name));
                        conversion.unmapped_value.clone()
                    }
                },
                None => native.clone(),
            };

            if let Some(violation) =
                validate_field(&field.name, &field.field_type, &native, &value, field)
            {
                schema_violations.push(violation);
            }
            fields.insert(field.name.clone(), value);
        }

        if self.schema.reject_additional_fields {
            let allowed: std::collections::BTreeSet<_> =
                self.schema.fields.iter().map(|f| f.name.as_str()).collect();
            for name in provider.field_names() {
                if !allowed.contains(name.as_str()) {
                    schema_violations.push(SchemaViolation {
                        failure_category: "additionalFieldPresent".to_string(),
                        field: Some(name),
                        message: "additional field is not allowed by the RawEvidenceSchema"
                            .to_string(),
                    });
                }
            }
        }

        if !fields.contains_key("message_id") {
            let mut hasher = DefaultHasher::new();
            fields.hash(&mut hasher);
            fields.insert(
                "message_id".to_string(),
                format!("vel.synthetic.{:016x}", hasher.finish()),
            );
        }

        let record_timestamp = fields
            .get("timestamp_ns")
            .and_then(|text| text.parse::<u64>().ok())
            .map(|nanos| {
                UNIX_EPOCH
                    .checked_add(Duration::from_nanos(nanos))
                    .unwrap_or(timestamp)
            })
            .unwrap_or(timestamp);

        MapOutcome {
            record: RawStateRecord {
                schema_name: self.schema.name.clone(),
                schema_version: self.schema.version.clone(),
                fields,
                timestamp: record_timestamp,
            },
            absent_fields,
            absent_required_fields,
            unmapped_values,
            schema_violations,
        }
    }
}

fn yaml_text(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn validate_field(
    name: &str,
    field_type: &str,
    native: &str,
    converted: &str,
    field: &crate::schema::RawField,
) -> Option<SchemaViolation> {
    let type_valid = match field_type {
        "string" | "enum" => true,
        "boolean" => matches!(native, "true" | "false") || matches!(converted, "true" | "false"),
        "integer" => native.parse::<i64>().is_ok() || converted.parse::<i64>().is_ok(),
        "uint64" | "uint32" | "uint16" | "uint8" => {
            native.parse::<u64>().is_ok() || converted.parse::<u64>().is_ok()
        }
        "number" => native.parse::<f64>().is_ok() || converted.parse::<f64>().is_ok(),
        _ => true,
    };
    if !type_valid {
        return Some(SchemaViolation {
            failure_category: "invalidType".to_string(),
            field: Some(name.to_string()),
            message: format!("field '{}' does not have type '{}'", name, field_type),
        });
    }

    if !field.allowed_values.is_empty() {
        let allowed = field
            .allowed_values
            .iter()
            .filter_map(yaml_text)
            .collect::<Vec<_>>();
        if !allowed.contains(&native.to_string()) && !allowed.contains(&converted.to_string()) {
            return Some(SchemaViolation {
                failure_category: "notAllowedValue".to_string(),
                field: Some(name.to_string()),
                message: format!("field '{}' value is not in allowedValues", name),
            });
        }
    }

    let numeric = native
        .parse::<f64>()
        .ok()
        .or_else(|| converted.parse::<f64>().ok());
    if let Some(range) = &field.range {
        if let (Some(n), Some(min)) = (
            numeric,
            range
                .minimum
                .as_ref()
                .and_then(yaml_text)
                .and_then(|s| s.parse::<f64>().ok()),
        ) {
            if n < min {
                return Some(SchemaViolation {
                    failure_category: "outOfRange".to_string(),
                    field: Some(name.to_string()),
                    message: format!("field '{}' is below range minimum", name),
                });
            }
        }
        if let (Some(n), Some(max)) = (
            numeric,
            range
                .maximum
                .as_ref()
                .and_then(yaml_text)
                .and_then(|s| s.parse::<f64>().ok()),
        ) {
            if n > max {
                return Some(SchemaViolation {
                    failure_category: "outOfRange".to_string(),
                    field: Some(name.to_string()),
                    message: format!("field '{}' is above range maximum", name),
                });
            }
        }
    }
    if let (Some(n), Some(min)) = (
        numeric,
        field
            .minimum
            .as_ref()
            .and_then(yaml_text)
            .and_then(|s| s.parse::<f64>().ok()),
    ) {
        if n < min {
            return Some(SchemaViolation {
                failure_category: "outOfRange".to_string(),
                field: Some(name.to_string()),
                message: format!("field '{}' is below minimum", name),
            });
        }
    }
    if let (Some(n), Some(max)) = (
        numeric,
        field
            .maximum
            .as_ref()
            .and_then(yaml_text)
            .and_then(|s| s.parse::<f64>().ok()),
    ) {
        if n > max {
            return Some(SchemaViolation {
                failure_category: "outOfRange".to_string(),
                field: Some(name.to_string()),
                message: format!("field '{}' is above maximum", name),
            });
        }
    }

    if let Some(pattern) = &field.pattern {
        match Regex::new(pattern) {
            Ok(regex) if !regex.is_match(converted) => {
                return Some(SchemaViolation {
                    failure_category: "patternMismatch".to_string(),
                    field: Some(name.to_string()),
                    message: format!("field '{}' does not match pattern", name),
                })
            }
            Err(_) => {
                return Some(SchemaViolation {
                    failure_category: "invalidType".to_string(),
                    field: Some(name.to_string()),
                    message: format!("field '{}' has an invalid pattern", name),
                })
            }
            Ok(_) => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ProviderError, UpdateHandler};

    struct MapProvider(BTreeMap<String, String>);

    impl MapProvider {
        fn new(pairs: &[(&str, &str)]) -> Self {
            Self(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        }
    }

    impl StateFieldBindingProvider for MapProvider {
        fn field_names(&self) -> Vec<String> {
            self.0.keys().cloned().collect()
        }
        fn read_field(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
        fn subscribe(&mut self, _on_update: UpdateHandler) -> bool {
            false
        }
        fn start(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn begin_cycle(&mut self) -> Result<bool, ProviderError> {
            Ok(true)
        }
        fn has_pending(&self) -> bool {
            false
        }
        fn take_dropped_events(&mut self) -> u64 {
            0
        }
        fn received_events(&self) -> u64 {
            0
        }
    }

    const SCHEMA: &str = r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {name: test-schema, version: 1.0.0}
spec:
  additionalFields: reject
  fields:
    - {name: source_id, path: $.source_id, type: string, required: true, pattern: "^src-[0-9]+$"}
    - {name: level, path: $.level, type: uint32, required: false, range: {minimum: 1, maximum: 5}}
    - {name: mode, path: $.mode, type: string, required: false, allowedValues: [auto, manual]}
    - {name: timestamp_ns, path: $.timestamp_ns, type: uint64, required: false}
"#;

    fn mapper() -> ConfigDrivenStateMapper {
        ConfigDrivenStateMapper::new(RawEvidenceSchema::parse(SCHEMA, "test").unwrap())
    }

    fn categories(outcome: &MapOutcome) -> Vec<&str> {
        outcome
            .schema_violations
            .iter()
            .map(|v| v.failure_category.as_str())
            .collect()
    }

    #[test]
    fn valid_snapshot_has_no_violations() {
        let provider =
            MapProvider::new(&[("source_id", "src-1"), ("level", "3"), ("mode", "auto")]);
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now());
        assert!(outcome.schema_violations.is_empty());
        assert_eq!(outcome.record.fields["level"], "3");
    }

    #[test]
    fn missing_required_field_is_a_violation() {
        let provider = MapProvider::new(&[("level", "3")]);
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now());
        assert_eq!(categories(&outcome), ["missingRequiredField"]);
        assert_eq!(outcome.absent_required_fields, ["source_id"]);
    }

    #[test]
    fn out_of_range_value_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("level", "9")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now())),
            ["outOfRange"]
        );
    }

    #[test]
    fn wrong_type_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("level", "high")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now())),
            ["invalidType"]
        );
    }

    #[test]
    fn value_outside_allowed_values_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("mode", "off")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now())),
            ["notAllowedValue"]
        );
    }

    #[test]
    fn pattern_mismatch_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "other")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now())),
            ["patternMismatch"]
        );
    }

    #[test]
    fn additional_field_is_a_violation_when_rejected() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("extra", "x")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now())),
            ["additionalFieldPresent"]
        );
    }

    #[test]
    fn synthetic_message_id_is_deterministic_for_equal_content() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("level", "2")]);
        let first = mapper().map_to_raw_record(&provider, SystemTime::now());
        let second = mapper().map_to_raw_record(&provider, SystemTime::now());
        assert_eq!(
            first.record.fields["message_id"],
            second.record.fields["message_id"]
        );
        let other = MapProvider::new(&[("source_id", "src-1"), ("level", "3")]);
        let third = mapper().map_to_raw_record(&other, SystemTime::now());
        assert_ne!(
            first.record.fields["message_id"],
            third.record.fields["message_id"]
        );
    }

    #[test]
    fn record_timestamp_comes_from_timestamp_ns() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("timestamp_ns", "1500")]);
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now());
        assert_eq!(
            outcome.record.timestamp,
            UNIX_EPOCH + Duration::from_nanos(1500)
        );
    }
}
