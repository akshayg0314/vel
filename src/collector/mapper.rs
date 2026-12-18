// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `ConfigDrivenStateMapper` (source-collector-interface-design.md Sections 3.5 and 3.7).
//!
//! Built once and shared by every collector. Driven only by the source's `RawEvidenceSchema`:
//! it walks the schema fields, reads each raw native value from the provider and applies the
//! field's `conversion` block. It contains no source-specific logic.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::CollectorError;
use crate::provider::StateFieldBindingProvider;
use crate::schema::RawEvidenceSchema;
use crate::types::RawStateRecord;
use regex::Regex;

/// Field types a `RawEvidenceSchema` may declare. Integer types are range checked against their
/// width; `number` is a floating-point value; `enum` and `string` accept any text (their values
/// are constrained by `allowedValues` and `pattern`).
pub const SUPPORTED_FIELD_TYPES: &[&str] = &[
    "string", "enum", "bool", "number", "int8", "int16", "int32", "int64", "uint8", "uint16",
    "uint32", "uint64",
];

/// Name of the field that identifies one raw message (`traceability.sourceMessageId`).
const MESSAGE_ID_FIELD: &str = "message_id";

/// Result of mapping one latched snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct MapOutcome {
    pub record: RawStateRecord,
    /// Schema fields the provider did not supply in this cycle. A missing `message_id` is listed
    /// here, but it is not a violation because the mapper supplies one.
    pub absent_fields: Vec<String>,
    /// Subset of `absent_fields` declared `required: true` (each is also a schema violation).
    /// Never contains `message_id`.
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
    /// Build the mapper for `schema`. A field whose `type` is not in [`SUPPORTED_FIELD_TYPES`]
    /// is a `CONFIGURATION_ERROR`: it is rejected here, once, instead of silently passing
    /// validation on every cycle.
    pub fn new(schema: RawEvidenceSchema) -> Result<Self, CollectorError> {
        for field in &schema.fields {
            if !SUPPORTED_FIELD_TYPES.contains(&field.field_type.as_str()) {
                return Err(CollectorError::configuration(format!(
                    "schema '{}' field '{}' has unsupported type '{}' (supported: {})",
                    schema.name,
                    field.name,
                    field.field_type,
                    SUPPORTED_FIELD_TYPES.join(", ")
                )));
            }
        }
        Ok(Self { schema })
    }

    pub fn schema(&self) -> &RawEvidenceSchema {
        &self.schema
    }

    /// `map_to_raw_record`: a field the provider cannot supply is left out of the record
    /// (never replaced by a placeholder) and reported as a violation when it is required.
    /// Map and validate one latched provider snapshot. Records with violations are returned
    /// with `schema_violations` and the caller must drop them rather than emitting them.
    ///
    /// Message identity: `message_id` must be unique per raw message. When the provider supplies
    /// it, that value is used unchanged. When it does not, `event_message_id` is used instead,
    /// and this is decided before the required-field check, so a missing `message_id` is never a
    /// violation. The caller owns the policy and passes an identifier that is unique per event
    /// (never derived from the record contents, because two events can carry equal fields and
    /// timestamps) and stable for the same event across retries.
    pub fn map_to_raw_record(
        &self,
        provider: &dyn StateFieldBindingProvider,
        timestamp: SystemTime,
        event_message_id: &str,
    ) -> MapOutcome {
        let mut fields = BTreeMap::new();
        let mut absent_fields = Vec::new();
        let mut absent_required_fields = Vec::new();
        let mut unmapped_values = Vec::new();
        let mut schema_violations = Vec::new();

        for field in &self.schema.fields {
            // An empty `message_id` identifies nothing, so it counts as missing.
            let supplied = provider
                .read_field(&field.name)
                .filter(|value| !(field.name == MESSAGE_ID_FIELD && value.trim().is_empty()));
            let Some(native) = supplied else {
                absent_fields.push(field.name.clone());
                if field.name == MESSAGE_ID_FIELD {
                    // Supplied below from the event identity; not a violation.
                    continue;
                }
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

            if let Some(violation) = validate_field(&field.name, &field.field_type, &value, field) {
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

        // The final `message_id` must be non-empty: a missing or empty one is replaced by the
        // event identifier, and if that is empty too the record must not be emitted.
        let message_id_usable = match fields.get(MESSAGE_ID_FIELD) {
            Some(value) => !value.trim().is_empty(),
            None => false,
        };
        if !message_id_usable {
            if event_message_id.trim().is_empty() {
                schema_violations.push(SchemaViolation {
                    failure_category: "missingRequiredField".to_string(),
                    field: Some(MESSAGE_ID_FIELD.to_string()),
                    message: "message_id is empty and no event identifier was supplied".to_string(),
                });
            } else {
                fields.insert(MESSAGE_ID_FIELD.to_string(), event_message_id.to_string());
            }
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

/// Whether `text` is a valid value of the schema type `field_type`, including the range of the
/// integer widths.
fn value_fits_type(field_type: &str, text: &str) -> bool {
    match field_type {
        "string" | "enum" => true,
        "bool" => matches!(text, "true" | "false"),
        "number" => text.parse::<f64>().is_ok_and(f64::is_finite),
        "int8" => text.parse::<i8>().is_ok(),
        "int16" => text.parse::<i16>().is_ok(),
        "int32" => text.parse::<i32>().is_ok(),
        "int64" => text.parse::<i64>().is_ok(),
        "uint8" => text.parse::<u8>().is_ok(),
        "uint16" => text.parse::<u16>().is_ok(),
        "uint32" => text.parse::<u32>().is_ok(),
        "uint64" => text.parse::<u64>().is_ok(),
        // Unsupported types are rejected by `ConfigDrivenStateMapper::new`; never pass here.
        _ => false,
    }
}

fn validate_field(
    name: &str,
    field_type: &str,
    value: &str,
    field: &crate::schema::RawField,
) -> Option<SchemaViolation> {
    // `value` is what is written to the record, so it is the value that must match the schema.
    if !value_fits_type(field_type, value) {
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
        if !allowed.contains(&value.to_string()) {
            return Some(SchemaViolation {
                failure_category: "notAllowedValue".to_string(),
                field: Some(name.to_string()),
                message: format!("field '{}' value is not in allowedValues", name),
            });
        }
    }

    let numeric = value.parse::<f64>().ok();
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
            Ok(regex) if !regex.is_match(value) => {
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
        ConfigDrivenStateMapper::new(RawEvidenceSchema::parse(SCHEMA, "test").unwrap()).unwrap()
    }

    fn message_id_mapper() -> ConfigDrivenStateMapper {
        let text = r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {name: id-schema, version: 1.0.0}
spec:
  additionalFields: reject
  fields:
    - {name: message_id, path: $.message_id, type: string, required: true}
    - {name: source_id, path: $.source_id, type: string, required: true}
    - {name: timestamp_ns, path: $.timestamp_ns, type: uint64, required: false}
"#;
        ConfigDrivenStateMapper::new(RawEvidenceSchema::parse(text, "test").unwrap()).unwrap()
    }

    fn typed_mapper(field_type: &str) -> Result<ConfigDrivenStateMapper, CollectorError> {
        let text = format!(
            r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {{name: typed-schema, version: 1.0.0}}
spec:
  additionalFields: reject
  fields:
    - {{name: value, path: $.value, type: {field_type}, required: true}}
"#
        );
        ConfigDrivenStateMapper::new(RawEvidenceSchema::parse(&text, "test").unwrap())
    }

    fn violations_for(field_type: &str, value: &str) -> usize {
        let provider = MapProvider::new(&[("value", value)]);
        typed_mapper(field_type)
            .unwrap()
            .map_to_raw_record(&provider, SystemTime::now(), "evt-1")
            .schema_violations
            .len()
    }

    #[test]
    fn every_type_used_by_the_schemas_is_supported() {
        for field_type in [
            "string", "enum", "bool", "number", "int32", "uint8", "uint32", "uint64",
        ] {
            assert!(typed_mapper(field_type).is_ok(), "{field_type}");
        }
    }

    #[test]
    fn unsupported_type_is_a_configuration_error() {
        for field_type in ["boolean", "integer", "float128", "uint128"] {
            let error = typed_mapper(field_type).err().expect(field_type);
            assert_eq!(
                error.category,
                crate::types::ErrorCategory::ConfigurationError
            );
            assert!(error.message.contains(field_type));
        }
    }

    #[test]
    fn bool_accepts_only_true_and_false() {
        assert_eq!(violations_for("bool", "true"), 0);
        assert_eq!(violations_for("bool", "false"), 0);
        assert_eq!(violations_for("bool", "1"), 1);
        assert_eq!(violations_for("bool", "yes"), 1);
    }

    #[test]
    fn signed_integers_are_checked_against_their_width() {
        assert_eq!(violations_for("int32", "-2147483648"), 0);
        assert_eq!(violations_for("int32", "2147483647"), 0);
        assert_eq!(violations_for("int32", "2147483648"), 1);
        assert_eq!(violations_for("int32", "1.5"), 1);
        assert_eq!(violations_for("int8", "-129"), 1);
    }

    #[test]
    fn unsigned_integers_are_checked_against_their_width() {
        assert_eq!(violations_for("uint8", "255"), 0);
        assert_eq!(violations_for("uint8", "256"), 1);
        assert_eq!(violations_for("uint8", "-1"), 1);
        assert_eq!(violations_for("uint32", "4294967295"), 0);
        assert_eq!(violations_for("uint32", "4294967296"), 1);
        assert_eq!(violations_for("uint64", "18446744073709551615"), 0);
        assert_eq!(violations_for("uint64", "18446744073709551616"), 1);
    }

    #[test]
    fn number_rejects_text_and_non_finite_values() {
        assert_eq!(violations_for("number", "38.4"), 0);
        assert_eq!(violations_for("number", "abc"), 1);
        assert_eq!(violations_for("number", "NaN"), 1);
        assert_eq!(violations_for("number", "inf"), 1);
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
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert!(outcome.schema_violations.is_empty());
        assert_eq!(outcome.record.fields["level"], "3");
    }

    #[test]
    fn missing_required_field_is_a_violation() {
        let provider = MapProvider::new(&[("level", "3")]);
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert_eq!(categories(&outcome), ["missingRequiredField"]);
        assert_eq!(outcome.absent_required_fields, ["source_id"]);
    }

    #[test]
    fn out_of_range_value_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("level", "9")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1")),
            ["outOfRange"]
        );
    }

    #[test]
    fn wrong_type_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("level", "high")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1")),
            ["invalidType"]
        );
    }

    #[test]
    fn value_outside_allowed_values_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("mode", "off")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1")),
            ["notAllowedValue"]
        );
    }

    #[test]
    fn pattern_mismatch_is_a_violation() {
        let provider = MapProvider::new(&[("source_id", "other")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1")),
            ["patternMismatch"]
        );
    }

    #[test]
    fn additional_field_is_a_violation_when_rejected() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("extra", "x")]);
        assert_eq!(
            categories(&mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1")),
            ["additionalFieldPresent"]
        );
    }

    #[test]
    fn missing_message_id_uses_the_event_id_and_is_not_a_violation() {
        let mapper = message_id_mapper();
        let provider = MapProvider::new(&[("source_id", "src-1")]);
        let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-7");
        assert!(outcome.schema_violations.is_empty());
        assert_eq!(outcome.record.fields["message_id"], "evt-7");
        assert!(outcome.absent_fields.contains(&"message_id".to_string()));
        assert!(outcome.absent_required_fields.is_empty());
    }

    #[test]
    fn equal_events_get_distinct_ids_and_a_retry_keeps_its_id() {
        let mapper = message_id_mapper();
        let provider = MapProvider::new(&[("source_id", "src-1"), ("timestamp_ns", "100")]);
        let now = SystemTime::now();
        let first = mapper.map_to_raw_record(&provider, now, "evt-1");
        let second = mapper.map_to_raw_record(&provider, now, "evt-2");
        let retry = mapper.map_to_raw_record(&provider, now, "evt-1");
        assert_eq!(
            first.record.fields["source_id"],
            second.record.fields["source_id"]
        );
        assert_ne!(
            first.record.fields["message_id"],
            second.record.fields["message_id"]
        );
        assert_eq!(
            first.record.fields["message_id"],
            retry.record.fields["message_id"]
        );
    }

    #[test]
    fn source_supplied_message_id_wins() {
        let mapper = message_id_mapper();
        let provider = MapProvider::new(&[("source_id", "src-1"), ("message_id", "from-source")]);
        let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-7");
        assert!(outcome.schema_violations.is_empty());
        assert_eq!(outcome.record.fields["message_id"], "from-source");
        assert!(!outcome.absent_fields.contains(&"message_id".to_string()));
    }

    #[test]
    fn empty_message_id_is_treated_as_missing() {
        let mapper = message_id_mapper();
        for empty in ["", "  "] {
            let provider = MapProvider::new(&[("source_id", "src-1"), ("message_id", empty)]);
            let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-7");
            assert!(outcome.schema_violations.is_empty());
            assert_eq!(outcome.record.fields["message_id"], "evt-7");
            assert!(outcome.absent_fields.contains(&"message_id".to_string()));
        }
    }

    #[test]
    fn empty_message_id_and_empty_event_id_is_a_violation() {
        let mapper = message_id_mapper();
        let provider = MapProvider::new(&[("source_id", "src-1"), ("message_id", "")]);
        let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "");
        assert_eq!(categories(&outcome), vec!["missingRequiredField"]);
        assert_eq!(
            outcome.schema_violations[0].field.as_deref(),
            Some("message_id")
        );
        assert!(!outcome.record.fields.contains_key("message_id"));
    }

    fn converted_mapper(values: &str) -> ConfigDrivenStateMapper {
        let text = format!(
            r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {{name: converted-schema, version: 1.0.0}}
spec:
  additionalFields: reject
  fields:
    - name: level
      path: $.level
      type: uint8
      required: true
      conversion:
        operation: enumMap
        sourceValueKind: enum
        values: {values}
        unmappedValue: unknown
"#
        );
        ConfigDrivenStateMapper::new(RawEvidenceSchema::parse(&text, "test").unwrap()).unwrap()
    }

    #[test]
    fn the_converted_value_must_match_the_schema_type() {
        // The native value "7" is a valid uint8 but the record carries "high", which is not.
        let mapper = converted_mapper("{\"7\": high}");
        let provider = MapProvider::new(&[("level", "7")]);
        let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert_eq!(categories(&outcome), vec!["invalidType"]);

        // Unmapped values become "unknown", which is not a uint8 either.
        let provider = MapProvider::new(&[("level", "9")]);
        let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert_eq!(categories(&outcome), vec!["invalidType"]);
    }

    #[test]
    fn a_native_value_that_does_not_fit_is_accepted_when_its_conversion_does() {
        let mapper = converted_mapper("{kHigh: \"3\"}");
        let provider = MapProvider::new(&[("level", "kHigh")]);
        let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert!(outcome.schema_violations.is_empty());
        assert_eq!(outcome.record.fields["level"], "3");
    }

    #[test]
    fn record_timestamp_comes_from_timestamp_ns() {
        let provider = MapProvider::new(&[("source_id", "src-1"), ("timestamp_ns", "1500")]);
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert_eq!(
            outcome.record.timestamp,
            UNIX_EPOCH + Duration::from_nanos(1500)
        );
    }
}
