// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `ConfigDrivenStateMapper` (source-collector-interface-design.md Sections 3.5 and 3.7).
//!
//! Built once and shared by every collector. Driven only by the source's `RawEvidenceSchema`:
//! it walks the schema fields, reads each raw native value from the provider and applies the
//! field's `conversion` block. It contains no source-specific logic.

use std::collections::BTreeMap;
use std::time::SystemTime;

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

/// One numeric limit of a field (`range.minimum`, `range.maximum`, `minimum` or `maximum`).
struct Bound {
    limit: f64,
    is_upper: bool,
    /// Text used in the violation message, e.g. `range minimum`.
    label: &'static str,
}

/// Validation rules of one schema field, prepared once by [`ConfigDrivenStateMapper::new`] so
/// that no regular expression is compiled and no bound is parsed per cycle.
struct FieldRules {
    pattern: Option<Regex>,
    bounds: Vec<Bound>,
}

pub struct ConfigDrivenStateMapper {
    schema: RawEvidenceSchema,
    /// One entry per `schema.fields` element, in the same order.
    rules: Vec<FieldRules>,
}

impl ConfigDrivenStateMapper {
    /// Build the mapper for `schema`. Everything that can be wrong in the schema itself is a
    /// `CONFIGURATION_ERROR` and is rejected here, once, instead of being reported against
    /// every record: a `type` that is not in [`SUPPORTED_FIELD_TYPES`], a `pattern` that is not
    /// a valid regular expression, and a range or limit that is not a number.
    pub fn new(schema: RawEvidenceSchema) -> Result<Self, CollectorError> {
        let mut rules = Vec::with_capacity(schema.fields.len());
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
            rules.push(compile_rules(&schema.name, field)?);
        }
        Ok(Self { schema, rules })
    }

    pub fn schema(&self) -> &RawEvidenceSchema {
        &self.schema
    }

    /// `map_to_raw_record`: map and validate one latched provider snapshot. A field the
    /// provider cannot supply is left out of the record (never replaced by a placeholder) and
    /// reported as a violation when it is required. Records with violations are returned with
    /// `schema_violations` and the caller must drop them rather than emitting them.
    ///
    /// Message identity: `message_id` must be unique per raw message. When the provider supplies
    /// it, that value is used unchanged. When it does not, `event_message_id` is used instead,
    /// and this is decided before the required-field check, so a missing `message_id` is never a
    /// violation. The caller owns the policy and passes an identifier that is unique per event
    /// (never derived from the record contents, because two events can carry equal fields and
    /// timestamps) and stable for the same event across retries.
    ///
    /// Time: the observation time is the source's `timestamp_ns` field. It is kept in
    /// `fields` exactly as supplied, in the source's own clock domain (wall-clock or
    /// monotonic), and is never converted, rewritten or invented here. `timestamp` is the time
    /// the collector took the record (wall clock). It becomes `RawStateRecord::timestamp`, which
    /// the `collection_window` filter compares, so it is valid for every source regardless of its
    /// clock domain.
    pub fn map_to_raw_record(
        &self,
        provider: &dyn StateFieldBindingProvider,
        timestamp: SystemTime,
        event_message_id: &str,
    ) -> MapOutcome {
        let mut fields = BTreeMap::new();
        let mut field_paths = BTreeMap::new();
        let mut absent_fields = Vec::new();
        let mut absent_required_fields = Vec::new();
        let mut unmapped_values = Vec::new();
        let mut schema_violations = Vec::new();

        for (field, rules) in self.schema.fields.iter().zip(&self.rules) {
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

            if let Some(violation) = validate_field(field, rules, &value) {
                schema_violations.push(violation);
            }
            field_paths.insert(field.name.clone(), field.path.clone());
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
                if let Some(field) = self.schema.find(MESSAGE_ID_FIELD) {
                    field_paths.insert(field.name.clone(), field.path.clone());
                }
            }
        }

        let unmapped_fields = unmapped_values
            .iter()
            .filter_map(|pair: &String| pair.split_once('=').map(|(name, _)| name.to_string()))
            .collect();

        MapOutcome {
            record: RawStateRecord {
                schema_name: self.schema.name.clone(),
                schema_version: self.schema.version.clone(),
                fields,
                timestamp,
                field_paths,
                unmapped_fields,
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

/// Parse one optional limit of `field`. A limit that is present but not a number is a
/// `CONFIGURATION_ERROR`: ignoring it would silently disable the check.
fn parse_bound(
    schema_name: &str,
    field_name: &str,
    value: Option<&serde_yaml::Value>,
    is_upper: bool,
    label: &'static str,
) -> Result<Option<Bound>, CollectorError> {
    let Some(value) = value else {
        return Ok(None);
    };
    match yaml_text(value).and_then(|text| text.parse::<f64>().ok()) {
        Some(limit) if limit.is_finite() => Ok(Some(Bound {
            limit,
            is_upper,
            label,
        })),
        _ => Err(CollectorError::configuration(format!(
            "schema '{schema_name}' field '{field_name}' has a {label} that is not a number"
        ))),
    }
}

/// Compile the pattern and parse the limits of `field` (see [`ConfigDrivenStateMapper::new`]).
fn compile_rules(
    schema_name: &str,
    field: &crate::schema::RawField,
) -> Result<FieldRules, CollectorError> {
    let pattern = match &field.pattern {
        Some(pattern) => Some(Regex::new(pattern).map_err(|e| {
            CollectorError::configuration(format!(
                "schema '{schema_name}' field '{}' has an invalid pattern: {e}",
                field.name
            ))
        })?),
        None => None,
    };
    let range_min = field.range.as_ref().and_then(|r| r.minimum.as_ref());
    let range_max = field.range.as_ref().and_then(|r| r.maximum.as_ref());
    let bounds = [
        parse_bound(schema_name, &field.name, range_min, false, "range minimum")?,
        parse_bound(schema_name, &field.name, range_max, true, "range maximum")?,
        parse_bound(
            schema_name,
            &field.name,
            field.minimum.as_ref(),
            false,
            "minimum",
        )?,
        parse_bound(
            schema_name,
            &field.name,
            field.maximum.as_ref(),
            true,
            "maximum",
        )?,
    ]
    .into_iter()
    .flatten()
    .collect();
    Ok(FieldRules { pattern, bounds })
}

fn violation(category: &str, field: &str, message: String) -> Option<SchemaViolation> {
    Some(SchemaViolation {
        failure_category: category.to_string(),
        field: Some(field.to_string()),
        message,
    })
}

/// Validate `value`, which is what is written to the record, against the schema `field`.
fn validate_field(
    field: &crate::schema::RawField,
    rules: &FieldRules,
    value: &str,
) -> Option<SchemaViolation> {
    let name = field.name.as_str();
    if !value_fits_type(&field.field_type, value) {
        return violation(
            "invalidType",
            name,
            format!("field '{}' does not have type '{}'", name, field.field_type),
        );
    }

    if !field.allowed_values.is_empty()
        && !field
            .allowed_values
            .iter()
            .filter_map(yaml_text)
            .any(|allowed| allowed == value)
    {
        return violation(
            "notAllowedValue",
            name,
            format!("field '{}' value is not in allowedValues", name),
        );
    }

    if let Ok(number) = value.parse::<f64>() {
        for bound in &rules.bounds {
            let out_of_range = if bound.is_upper {
                number > bound.limit
            } else {
                number < bound.limit
            };
            if out_of_range {
                let side = if bound.is_upper { "above" } else { "below" };
                return violation(
                    "outOfRange",
                    name,
                    format!("field '{}' is {side} {}", name, bound.label),
                );
            }
        }
    }

    if let Some(regex) = &rules.pattern {
        if !regex.is_match(value) {
            return violation(
                "patternMismatch",
                name,
                format!("field '{}' does not match pattern", name),
            );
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

    fn mapper_with(attributes: &str) -> Result<ConfigDrivenStateMapper, CollectorError> {
        let text = format!(
            r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata: {{name: rules-schema, version: 1.0.0}}
spec:
  additionalFields: reject
  fields:
    - {{name: value, path: $.value, type: string, required: true, {attributes}}}
"#
        );
        ConfigDrivenStateMapper::new(RawEvidenceSchema::parse(&text, "test").unwrap())
    }

    #[test]
    fn an_invalid_pattern_is_a_configuration_error_when_the_mapper_is_built() {
        let error = mapper_with("pattern: \"([\"")
            .err()
            .expect("must be rejected");
        assert_eq!(
            error.category,
            crate::types::ErrorCategory::ConfigurationError
        );
        assert!(error.message.contains("invalid pattern"), "{error}");
    }

    #[test]
    fn a_limit_that_is_not_a_number_is_a_configuration_error() {
        for attributes in [
            "minimum: abc",
            "maximum: \"\"",
            "range: {minimum: low}",
            "range: {maximum: [1]}",
        ] {
            let error = mapper_with(attributes).err().expect(attributes);
            assert_eq!(
                error.category,
                crate::types::ErrorCategory::ConfigurationError,
                "{attributes}"
            );
        }
    }

    #[test]
    fn every_limit_is_enforced() {
        let mapper =
            mapper_with("minimum: 2, maximum: 8, range: {minimum: 3, maximum: 7}").unwrap();
        let check = |value: &str| {
            let provider = MapProvider::new(&[("value", value)]);
            let outcome = mapper.map_to_raw_record(&provider, SystemTime::now(), "evt-1");
            categories(&outcome)
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        assert!(check("5").is_empty());
        assert_eq!(check("2"), vec!["outOfRange"]);
        assert_eq!(check("8"), vec!["outOfRange"]);
        assert_eq!(check("1"), vec!["outOfRange"]);
        assert_eq!(check("9"), vec!["outOfRange"]);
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
    fn record_timestamp_is_the_collection_time_and_the_observation_time_is_kept() {
        // A small value is what a monotonic (since boot) source reports. It must neither be
        // read as an epoch time nor changed: the record time is the collection time.
        let collected = SystemTime::now();
        let provider = MapProvider::new(&[("source_id", "src-1"), ("timestamp_ns", "1500")]);
        let outcome = mapper().map_to_raw_record(&provider, collected, "evt-1");
        assert_eq!(outcome.record.timestamp, collected);
        assert_eq!(outcome.record.fields["timestamp_ns"], "1500");
    }

    #[test]
    fn an_absent_observation_time_is_not_invented() {
        let provider = MapProvider::new(&[("source_id", "src-1")]);
        let outcome = mapper().map_to_raw_record(&provider, SystemTime::now(), "evt-1");
        assert!(!outcome.record.fields.contains_key("timestamp_ns"));
    }
}
