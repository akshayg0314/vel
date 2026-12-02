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
struct SchemaFile {
    kind: String,
    metadata: MetaFile,
    spec: SpecFile,
}

#[derive(Deserialize)]
struct MetaFile {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpecFile {
    message_type: Option<String>,
    additional_fields: Option<String>,
    fields: Vec<FieldFile>,
}

#[derive(Deserialize)]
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
#[serde(rename_all = "camelCase")]
struct ConversionFile {
    operation: String,
    #[serde(default)]
    values: BTreeMap<String, String>,
    unmapped_value: Option<String>,
}

impl RawEvidenceSchema {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            CollectorError::configuration(format!("cannot read raw schema '{}': {e}", path.display()))
        })?;
        Self::parse(&text, &path.display().to_string())
    }

    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let file: SchemaFile = serde_yaml::from_str(text)
            .map_err(|e| CollectorError::configuration(format!("invalid raw schema '{origin}': {e}")))?;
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
                    )))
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
            reject_additional_fields: file.spec.additional_fields.as_deref() == Some("reject"),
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
