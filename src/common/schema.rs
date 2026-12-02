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
pub struct RawField {
    pub name: String,
    pub path: String,
    pub field_type: String,
    pub required: bool,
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
    conversion: Option<ConversionFile>,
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
}
