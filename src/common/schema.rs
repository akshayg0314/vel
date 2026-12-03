// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `RawEvidenceSchema` configuration (input interface definition): which raw fields exist and
//! how their native values are converted (Section 3.7).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;

use crate::error::{CollectorError, Result};

pub const KIND: &str = "RawEvidenceSchema";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AdditionalFieldsPolicy {
    #[default]
    Reject,
    Allow,
}

/// `conversion` block of a field: native value -> evidence string.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldConversion {
    pub operation: String,
    pub values: BTreeMap<String, String>,
    pub unmapped_value: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldRange {
    pub minimum: Option<serde_yaml::Value>,
    pub maximum: Option<serde_yaml::Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawField {
    pub name: String,
    pub path: String,
    pub field_type: String,
    pub required: bool,
    pub range: Option<FieldRange>,
    pub allowed_values: Vec<serde_yaml::Value>,
    pub pattern: Option<String>,
    pub minimum: Option<serde_yaml::Value>,
    pub maximum: Option<serde_yaml::Value>,
    pub conversion: Option<FieldConversion>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawEvidenceSchema {
    pub name: String,
    pub version: String,
    pub message_type: Option<String>,
    pub reject_additional_fields: bool,
    pub fields: Vec<RawField>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaFile {
    #[serde(rename = "apiVersion")]
    #[allow(dead_code)]
    api_version: String,
    kind: String,
    metadata: MetaFile,
    spec: SpecFile,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaFile {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SpecFile {
    #[allow(dead_code)]
    owner: Option<String>,
    #[allow(dead_code)]
    encoding: Option<String>,
    message_type: Option<String>,
    #[serde(default)]
    additional_fields: AdditionalFieldsPolicy,
    fields: Vec<FieldFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldFile {
    name: String,
    path: String,
    #[serde(rename = "type")]
    field_type: String,
    #[serde(default)]
    required: bool,
    range: Option<RangeFile>,
    #[serde(rename = "allowedValues", default)]
    allowed_values: Vec<serde_yaml::Value>,
    pattern: Option<String>,
    minimum: Option<serde_yaml::Value>,
    maximum: Option<serde_yaml::Value>,
    conversion: Option<ConversionFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RangeFile {
    minimum: Option<serde_yaml::Value>,
    maximum: Option<serde_yaml::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConversionFile {
    operation: String,
    #[allow(dead_code)]
    source_value_kind: Option<String>,
    #[serde(default)]
    values: BTreeMap<String, String>,
    unmapped_value: Option<String>,
}

impl RawEvidenceSchema {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            CollectorError::configuration(format!(
                "cannot read raw schema '{}': {e}",
                path.display()
            ))
        })?;
        Self::parse(&text, &path.display().to_string())
    }

    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let file: SchemaFile = serde_yaml::from_str(text).map_err(|e| {
            CollectorError::configuration(format!("invalid raw schema '{origin}': {e}"))
        })?;
        if file.kind != KIND {
            return Err(CollectorError::configuration(format!(
                "'{origin}': kind is '{}', expected '{KIND}'",
                file.kind
            )));
        }
        let mut seen = BTreeSet::new();
        let mut fields = Vec::with_capacity(file.spec.fields.len());
        for field in file.spec.fields {
            if !seen.insert(field.name.clone()) {
                return Err(CollectorError::configuration(format!(
                    "'{origin}': duplicate field name '{}'",
                    field.name
                )));
            }
            let conversion = match field.conversion {
                None => None,
                Some(c) if c.operation == "enumMap" => Some(FieldConversion {
                    operation: c.operation,
                    values: c.values,
                    unmapped_value: c.unmapped_value.unwrap_or_else(|| "unknown".to_string()),
                }),
                Some(c) => {
                    return Err(CollectorError::configuration(format!(
                        "'{origin}': field '{}' uses unsupported conversion operation '{}'",
                        field.name, c.operation
                    )));
                }
            };
            fields.push(RawField {
                name: field.name,
                path: field.path,
                field_type: field.field_type,
                required: field.required,
                range: field.range.map(|range| FieldRange {
                    minimum: range.minimum,
                    maximum: range.maximum,
                }),
                allowed_values: field.allowed_values,
                pattern: field.pattern,
                minimum: field.minimum,
                maximum: field.maximum,
                conversion,
            });
        }
        Ok(Self {
            name: file.metadata.name,
            version: file.metadata.version,
            message_type: file.spec.message_type,
            reject_additional_fields: file.spec.additional_fields == AdditionalFieldsPolicy::Reject,
            fields,
        })
    }

    pub fn find(&self, name: &str) -> Option<&RawField> {
        self.fields.iter().find(|f| f.name == name)
    }

    pub fn field_names(&self) -> Vec<String> {
        self.fields.iter().map(|f| f.name.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_schema() -> &'static str {
        r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata:
  name: test-schema
  version: 1.0.0
spec:
  additionalFields: reject
  fields:
    - name: message_id
      path: $.message_id
      type: string
      required: true
"#
    }

    #[test]
    fn rejects_additional_fields_by_default() {
        let text = valid_schema().replace("  additionalFields: reject\n", "");
        let schema = RawEvidenceSchema::parse(&text, "test.yaml").unwrap();
        assert!(schema.reject_additional_fields);
    }

    #[test]
    fn allows_additional_fields_when_explicitly_configured() {
        let text = valid_schema().replace("reject", "allow");
        let schema = RawEvidenceSchema::parse(&text, "test.yaml").unwrap();
        assert!(!schema.reject_additional_fields);
    }

    #[test]
    fn rejects_invalid_additional_fields_policy() {
        let text = valid_schema().replace("reject", "rejcet");
        let error = RawEvidenceSchema::parse(&text, "test.yaml").unwrap_err();
        assert_eq!(
            error.category,
            crate::types::ErrorCategory::ConfigurationError
        );
        assert!(error.message.contains("unknown variant"));
    }

    #[test]
    fn rejects_unknown_yaml_keys() {
        let text = valid_schema().replace(
            "  additionalFields: reject\n",
            "  additionalFiled: reject\n",
        );
        let error = RawEvidenceSchema::parse(&text, "test.yaml").unwrap_err();
        assert_eq!(
            error.category,
            crate::types::ErrorCategory::ConfigurationError
        );
        assert!(
            error.message.contains("unknown field") || error.message.contains("unknown variant")
        );
    }

    #[test]
    fn rejects_duplicate_field_names() {
        let text = valid_schema().replace(
            "      required: true\n",
            "      required: true\n    - name: message_id\n      path: $.duplicate\n      type: string\n",
        );
        let error = RawEvidenceSchema::parse(&text, "test.yaml").unwrap_err();
        assert!(error.message.contains("duplicate field name"));
    }

    #[test]
    fn retains_field_constraints_and_loads_npu_example() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml");
        let schema = if path.exists() {
            RawEvidenceSchema::load(&path).unwrap()
        } else {
            RawEvidenceSchema::parse(
                r#"
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata:
  name: vendor-a-npu-status
  version: 1.2.0
spec:
  owner: runtime-vendor
  encoding: json
  messageType: VendorANpuStatus
  additionalFields: reject
  fields:
    - name: inference_latency_us
      path: $.inference_latency_us
      type: uint32
      required: false
      range: {minimum: 0, maximum: 10000000}
    - name: device_state
      path: $.device_state
      type: uint8
      required: true
      allowedValues: [0, 1, 2, 3]
"#,
                "vendor-a-npu-status-v1.2.0.yaml",
            )
            .unwrap()
        };

        let latency = schema.find("inference_latency_us").unwrap();
        let range = latency.range.as_ref().unwrap();
        assert_eq!(range.minimum.as_ref().unwrap().as_u64(), Some(0));
        assert_eq!(range.maximum.as_ref().unwrap().as_u64(), Some(10_000_000));

        let device_state = schema.find("device_state").unwrap();
        let allowed: Vec<u64> = device_state
            .allowed_values
            .iter()
            .filter_map(serde_yaml::Value::as_u64)
            .collect();
        assert_eq!(allowed, vec![0, 1, 2, 3]);
    }
}
