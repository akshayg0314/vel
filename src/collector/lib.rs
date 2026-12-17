// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! VEL common source collector.
//!
//! Class mapping to `Collector_common_class_diagram.puml`:
//!
//! | Diagram                      | Rust                                         |
//! |------------------------------|----------------------------------------------|
//! | `SourceCollector`            | [`source_collector::SourceCollector`] (trait) + [`core::CollectorCore`] |
//! | `IStateFieldBindingProvider` | [`provider::StateFieldBindingProvider`]      |
//! | `GenericFieldBindings`       | [`provider::GenericFieldBindings`]           |
//! | `ConfigDrivenStateMapper`    | [`mapper::ConfigDrivenStateMapper`]          |
//! | `CollectorDiagnostics`       | [`core::CollectorCore::report`] and friends  |
//! | `RawEvidenceSchema`          | [`schema::RawEvidenceSchema`]                |
//!
//! `RuntimeCollector` and `HardwareCollector` are not drafted yet; they would implement
//! [`source_collector::SourceCollector`] as siblings of `SCoreCollector`.

pub mod config;
pub mod core;
pub mod executor;
pub mod mapper;
pub mod provider;
pub mod source_collector;

// Shared building blocks live in `vel-common`; re-exported so `vel_collector::{error, logging, schema, types}`
// keep working for the binary and the tests.
pub use vel_common::{error, logging, schema, types};

pub use error::{CollectorError, Result};
pub use source_collector::SourceCollector;
