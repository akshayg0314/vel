// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Shared value types and enums of the VEL collector
//! (Collector_common_class_diagram.puml, source-collector-interface-design.md Sections 3 to 5).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::time::SystemTime;

macro_rules! str_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        impl $name {
            /// Canonical text form used in configuration, logs and diagnostics.
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

/// When a collection cycle is started (`collection_trigger`, Section 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionTrigger {
    Periodic,
    Event,
    OnDemand,
}
str_enum!(CollectionTrigger { Periodic => "periodic", Event => "event", OnDemand => "on_demand" });

/// Transport used by a collector's source binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    SCoreApi,
    Dds,
    File,
    Command,
    OsInterface,
}
str_enum!(Transport {
    SCoreApi => "s-core-api",
    Dds => "dds",
    File => "file",
    Command => "command",
    OsInterface => "os-interface",
});

impl FromStr for Transport {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "s-core-api" => Ok(Self::SCoreApi),
            "dds" => Ok(Self::Dds),
            "file" => Ok(Self::File),
            "command" => Ok(Self::Command),
            "os-interface" => Ok(Self::OsInterface),
            other => Err(format!("unknown transport '{other}'")),
        }
    }
}

/// Collector error taxonomy (Section 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    ConfigurationError,
    SourceUnavailable,
    AuthenticationError,
    Timeout,
    SchemaViolation,
    NormalizationError,
    ResourceExhaustion,
    InternalError,
}
str_enum!(ErrorCategory {
    ConfigurationError => "CONFIGURATION_ERROR",
    SourceUnavailable => "SOURCE_UNAVAILABLE",
    AuthenticationError => "AUTHENTICATION_ERROR",
    Timeout => "TIMEOUT",
    SchemaViolation => "SCHEMA_VIOLATION",
    NormalizationError => "NORMALIZATION_ERROR",
    ResourceExhaustion => "RESOURCE_EXHAUSTION",
    InternalError => "INTERNAL_ERROR",
});

impl ErrorCategory {
    /// Numeric code of the category (`1001` ... `1999`).
    pub fn code(self) -> &'static str {
        match self {
            Self::ConfigurationError => "1001",
            Self::SourceUnavailable => "1002",
            Self::AuthenticationError => "1003",
            Self::Timeout => "1004",
            Self::SchemaViolation => "1005",
            Self::NormalizationError => "1006",
            Self::ResourceExhaustion => "1007",
            Self::InternalError => "1999",
        }
    }

    /// Inverse of [`ErrorCategory::code`] for the numeric codes plugins report.
    pub fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            1001 => Self::ConfigurationError,
            1002 => Self::SourceUnavailable,
            1003 => Self::AuthenticationError,
            1004 => Self::Timeout,
            1005 => Self::SchemaViolation,
            1006 => Self::NormalizationError,
            1007 => Self::ResourceExhaustion,
            1999 => Self::InternalError,
            _ => return None,
        })
    }

    /// Recoverable column of the Section 5.1 table.
    pub fn is_recoverable(self) -> bool {
        !matches!(self, Self::AuthenticationError | Self::InternalError)
    }

    /// Transient errors are retried with exponential backoff (Section 5.3).
    pub fn is_transient(self) -> bool {
        matches!(self, Self::SourceUnavailable | Self::Timeout)
    }

    /// Default operator hint attached to diagnostics of this category.
    pub fn recovery_hint(self) -> &'static str {
        match self {
            Self::ConfigurationError => {
                "check the VehicleEvidenceCollector configuration and referenced files"
            }
            Self::SourceUnavailable => "check that the source service is running and reachable",
            Self::AuthenticationError => {
                "check the credentials and permissions used to access the source"
            }
            Self::Timeout => "check the source responsiveness or raise the configured timeout",
            Self::SchemaViolation => "compare the source data with the RawEvidenceSchema",
            Self::NormalizationError => "check the normalization mapping for the affected field",
            Self::ResourceExhaustion => "raise resourceLimits or reduce the source event rate",
            Self::InternalError => "collect the logs and report the defect",
        }
    }
}

/// Diagnostic severity (Section 5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
    Fatal,
}
str_enum!(Severity { Info => "INFO", Warning => "WARNING", Error => "ERROR", Fatal => "FATAL" });

/// Collector lifecycle states (Section 4.1, Collector_lifecycle_state_machine.puml).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorLifecycleState {
    Provisioned,
    Active,
    Running,
    Suspended,
    Error,
    Terminated,
}
str_enum!(CollectorLifecycleState {
    Provisioned => "PROVISIONED",
    Active => "ACTIVE",
    Running => "RUNNING",
    Suspended => "SUSPENDED",
    Error => "ERROR",
    Terminated => "TERMINATED",
});

impl CollectorLifecycleState {
    /// The transition table of Section 4.2.
    pub fn can_transition_to(self, to: Self) -> bool {
        use CollectorLifecycleState::*;
        matches!(
            (self, to),
            (Provisioned, Active)
                | (Active, Running)
                | (Running, Active)
                | (Active, Suspended)
                | (Suspended, Active)
                | (Active, Error)
                | (Running, Error)
                | (Error, Terminated)
                | (Suspended, Terminated)
                | (Active, Terminated)
        )
    }
}

/// Optional bounded collection window (Section 3.2). It bounds the collection time of a record
/// (`RawStateRecord::timestamp`), not the observation time in the record's `timestamp_ns`
/// field, because the observation time may be in a monotonic clock domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionWindow {
    pub start: SystemTime,
    pub end: SystemTime,
}

/// A raw state record conforming to the source's `RawEvidenceSchema`. It is not normalized
/// evidence: normalization belongs to Evidence Processing (Section 3.3).
#[derive(Debug, Clone, PartialEq)]
pub struct RawStateRecord {
    pub schema_name: String,
    pub schema_version: String,
    /// Field name to converted value (string form).
    pub fields: BTreeMap<String, String>,
    /// Wall-clock time at which the collector took this record. The observation time of the
    /// source is the `timestamp_ns` entry of `fields`, in the source's own clock domain.
    pub timestamp: SystemTime,
    /// Field name to the path the `RawEvidenceSchema` declares for it (for example `pid` to
    /// `$.details.pid`). Normalization rules address values by these paths, so they are
    /// resolved with [`RawStateRecord::value_at`] and need no reconstruction of a nested object.
    pub field_paths: BTreeMap<String, String>,
    /// Names of the fields whose native value was not in the field's `conversion.values` and
    /// was replaced by its `unmappedValue` (for example `unknown`). Evidence built from such a
    /// field is not an exact mapping: normalization must report `mappingQuality: unmapped`
    /// for it instead of the rule's default.
    pub unmapped_fields: Vec<String>,
}

impl RawStateRecord {
    /// Value of the field the schema places at `path` (for example `$.details.pid`), or `None`
    /// if no field has that path or the source did not supply it in this record.
    pub fn value_at(&self, path: &str) -> Option<&str> {
        self.field_paths
            .iter()
            .find(|(_, field_path)| field_path.as_str() == path)
            .and_then(|(name, _)| self.fields.get(name))
            .map(String::as_str)
    }

    /// Whether the value of field `name` is an `unmappedValue` rather than a converted one.
    pub fn is_unmapped(&self, name: &str) -> bool {
        self.unmapped_fields.iter().any(|field| field == name)
    }
}

/// Metadata of the latest collection run (Section 3.3).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CollectionMetadata {
    pub timestamp: Option<SystemTime>,
    pub duration: std::time::Duration,
    pub record_count: usize,
}

/// `AdapterDiagnostic` (Section 5.2). The schema-validation facets are filled when
/// `error_category` is `SchemaViolation` (validation-failure-handling.md).
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterDiagnostic {
    pub collector_id: String,
    pub source_ref: String,
    pub timestamp: SystemTime,
    pub severity: Severity,
    pub error_code: String,
    pub error_category: ErrorCategory,
    pub message: String,
    pub retry_count: u32,
    pub recovery_hint: String,
    pub evidence_record_id: Option<String>,
    pub failure_category: Option<String>,
    pub field: Option<String>,
    pub source_message_id: Option<String>,
}

/// Health probe polled by the Evidence Runtime (Section 4.3).
#[derive(Debug, Clone, PartialEq)]
pub struct HealthStatus {
    pub state: CollectorLifecycleState,
    pub last_collection: Option<SystemTime>,
    pub collection_count: u64,
    pub error_count: u64,
    pub last_error: Option<String>,
    pub uptime_seconds: u64,
}
