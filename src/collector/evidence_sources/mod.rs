// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Concrete source collectors, one file per evidence source. Each implements
//! [`crate::source_collector::SourceCollector`] on top of the shared [`crate::core::CollectorCore`].
//!
//! A `RuntimeCollector` or `HardwareCollector` is added here as a sibling file
//! (`runtime_collector.rs`, `hardware_collector.rs`) and declared below; the common code
//! (`core`, `source_collector`, `executor`) does not change.

pub mod score_collector;
