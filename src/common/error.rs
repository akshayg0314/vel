// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Collector error type: one category from the Section 5.1 taxonomy plus a message.

use std::fmt;

use crate::types::ErrorCategory;

#[derive(Debug, Clone, PartialEq)]
pub struct CollectorError {
    pub category: ErrorCategory,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, CollectorError>;

impl CollectorError {
    pub fn new(category: ErrorCategory, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
        }
    }

    pub fn configuration(message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::ConfigurationError, message)
    }

    pub fn source_unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::SourceUnavailable, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::InternalError, message)
    }
}

impl fmt::Display for CollectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.category,
            self.category.code(),
            self.message
        )
    }
}

impl std::error::Error for CollectorError {}
