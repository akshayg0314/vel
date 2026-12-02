// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! VEL common code shared by every VEL component (collectors, processing, publication,
//! persistence, health). Nothing in here depends on a specific source or on another VEL crate.
//!
//! Add shared code here, not to a component crate, when more than one component needs it.

pub mod error;
pub mod logging;
pub mod schema;
pub mod types;

pub use error::{CollectorError, Result};
