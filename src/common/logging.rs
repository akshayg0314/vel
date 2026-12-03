// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Structured logging setup for VEL binaries.
//!
//! Every log line is `key=value` text with a stable `stage` and `event` field, for example
//!
//! ```text
//! 2026-11-16T08:00:00.123Z  INFO stage=COLLECT event=raw_record_built collector_id=<module>-collector msg_id=...
//! ```
//!
//! Stages in data-flow order: CONFIG, PLUGIN, LIFECYCLE, SOURCE, COLLECT, DIAG, HEALTH.
//! The level filter comes from `VEL_LOG` (default `info`), e.g. `VEL_LOG=debug` or
//! `VEL_LOG=vel_collector=debug,warn`.

use tracing_subscriber::EnvFilter;

/// Install the global subscriber. Safe to call more than once; later calls are ignored.
pub fn init_logging() {
    let filter = EnvFilter::try_from_env("VEL_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .try_init();
}
