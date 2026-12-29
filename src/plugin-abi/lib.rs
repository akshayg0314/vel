// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Stable C-ABI contract between the VEL collector core and a field-binding plugin
//! (source-collector-interface-design.md, Sections 3.5 and 3.6).
//!
//! This crate is the Rust mirror of the language-neutral C header
//! `include/vel/plugin_abi.h`, which is the source of truth. Plugins may be written in any
//! language that exports C symbols. `plugin_sdk.hpp` (C++) and the `vel-plugin-sdk` crate (Rust)
//! implement this contract once so a plugin only supplies its own source access. A plugin
//! exports exactly three symbols:
//!
//! ```text
//! int32_t vel_plugin_abi_version(void);
//! VelBindingProviderV1* vel_plugin_create_binding_provider(
//!         const VelPluginSettings* settings, char* error, size_t error_len);
//! void vel_plugin_destroy_binding_provider(VelBindingProviderV1* provider);
//! ```
//!
//! The provider is a `repr(C)` table of function pointers, so the contract does not depend on
//! the Rust ABI, the compiler version or the C++ standard library of either side. This crate has
//! no dependencies on purpose: a plugin never links VEL core code.

use std::ffi::{c_char, c_void};

/// ABI version of this contract. Bumped on every incompatible change of the types below.
pub const ABI_VERSION: i32 = 1;

/// Name of the exported ABI-version function.
pub const SYMBOL_ABI_VERSION: &str = "vel_plugin_abi_version";
/// Default name of the exported factory function (overridable by `plugin.entryPoint`).
pub const SYMBOL_CREATE_DEFAULT: &str = "vel_plugin_create_binding_provider";
/// Name of the exported destructor function.
pub const SYMBOL_DESTROY: &str = "vel_plugin_destroy_binding_provider";

/// Error codes reported by a plugin (same numbering as the collector error categories,
/// source-collector-interface-design.md Section 5.1).
pub const ERR_CONFIGURATION: u16 = 1001;
pub const ERR_SOURCE_UNAVAILABLE: u16 = 1002;
pub const ERR_AUTHENTICATION: u16 = 1003;
pub const ERR_TIMEOUT: u16 = 1004;
pub const ERR_SCHEMA_VIOLATION: u16 = 1005;
pub const ERR_NORMALIZATION: u16 = 1006;
pub const ERR_RESOURCE_EXHAUSTION: u16 = 1007;
pub const ERR_INTERNAL: u16 = 1999;

/// `begin_cycle` result: the plugin failed (for example a panic or exception) and logged the
/// detail through the host logger. The host reports it as an internal error instead of treating
/// it as "nothing pending". It is a new value of the existing `int32_t` result, so the table
/// layout and `ABI_VERSION` are unchanged; a host that does not know it reads it as "not 1".
pub const BEGIN_CYCLE_FAILED: i32 = -1;

/// One `plugin.settings` entry (NUL-terminated UTF-8 strings owned by the host).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VelKeyValue {
    pub key: *const c_char,
    pub value: *const c_char,
}

/// Plugin settings: `plugin.settings` of the collector config plus the runtime values the host
/// adds under the reserved `vel.` prefix (`vel.collector_id`, `vel.source_ref`, `vel.resource_id`,
/// `vel.input_queue_depth`, `vel.read_timeout_ms`). `log`/`log_user` stay valid until the provider is destroyed.
#[repr(C)]
pub struct VelPluginSettings {
    pub count: usize,
    pub entries: *const VelKeyValue,
    pub log: Option<LogFn>,
    pub log_user: *mut c_void,
}

/// Log levels of the host log callback.
pub const LOG_DEBUG: i32 = 0;
pub const LOG_INFO: i32 = 1;
pub const LOG_WARN: i32 = 2;
pub const LOG_ERROR: i32 = 3;

/// Host log sink: plugins log through the host so every line shares one structured format.
pub type LogFn = unsafe extern "C" fn(
    user: *mut c_void,
    level: i32,
    event: *const c_char,
    message: *const c_char,
);

/// Callback a plugin invokes (from any thread) when a new snapshot is pending.
pub type UpdateCallback = unsafe extern "C" fn(user: *mut c_void);

/// The provider table (`IStateFieldBindingProvider` across the plugin boundary).
///
/// Strings returned by the plugin are allocated by the plugin and must be released with
/// `free_string`. All functions must be callable from any thread and must never unwind.
#[repr(C)]
pub struct VelBindingProviderV1 {
    /// Must equal [`ABI_VERSION`].
    pub abi_version: i32,
    /// Opaque plugin state passed to every function below.
    pub ctx: *mut c_void,
    pub field_count: unsafe extern "C" fn(ctx: *mut c_void) -> usize,
    pub field_name: unsafe extern "C" fn(ctx: *mut c_void, index: usize) -> *mut c_char,
    /// Raw native value of a field in the latched snapshot; NULL if the field is absent.
    pub read_field: unsafe extern "C" fn(ctx: *mut c_void, name: *const c_char) -> *mut c_char,
    /// Register the update callback. Returns 1 if the event-driven path is registered,
    /// 0 for a pull-only provider (callback unused).
    pub subscribe: unsafe extern "C" fn(
        ctx: *mut c_void,
        cb: Option<UpdateCallback>,
        user: *mut c_void,
    ) -> i32,
    /// Connect to the source. Returns 0 on success, otherwise an `ERR_*` code and a message in `error`.
    pub start: unsafe extern "C" fn(ctx: *mut c_void, error: *mut c_char, error_len: usize) -> u16,
    /// Called by the host at most once per `start` (also after a failed `start`), never on a
    /// provider that was not started. `destroy` does not call it, so it need not be idempotent.
    pub stop: unsafe extern "C" fn(ctx: *mut c_void),
    /// Latch the oldest pending snapshot. Returns 1 if one was latched, 0 if none is pending,
    /// [`BEGIN_CYCLE_FAILED`] (-1) if the plugin failed.
    pub begin_cycle: unsafe extern "C" fn(ctx: *mut c_void) -> i32,
    pub has_pending: unsafe extern "C" fn(ctx: *mut c_void) -> i32,
    /// Events dropped (input queue full) since the previous call; resets the counter.
    pub take_dropped_events: unsafe extern "C" fn(ctx: *mut c_void) -> u64,
    /// Events accepted into the input queue since start.
    pub received_events: unsafe extern "C" fn(ctx: *mut c_void) -> u64,
    pub free_string: unsafe extern "C" fn(s: *mut c_char),
}

/// Signature of `vel_plugin_abi_version`.
pub type AbiVersionFn = unsafe extern "C" fn() -> i32;
/// Signature of the factory function named by `plugin.entryPoint`.
pub type CreateFn = unsafe extern "C" fn(
    settings: *const VelPluginSettings,
    error: *mut c_char,
    error_len: usize,
) -> *mut VelBindingProviderV1;
/// Signature of `vel_plugin_destroy_binding_provider`.
pub type DestroyFn = unsafe extern "C" fn(provider: *mut VelBindingProviderV1);

/// Copy `message` into the caller-provided error buffer (truncated, always NUL-terminated).
///
/// # Safety
/// `buffer` must be NULL or valid for writes of `len` bytes.
pub unsafe fn write_c_error(buffer: *mut c_char, len: usize, message: &str) {
    if buffer.is_null() || len == 0 {
        return;
    }
    let bytes = message.as_bytes();
    let count = bytes.len().min(len - 1);
    std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), buffer, count);
    *buffer.add(count) = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_constants_and_symbols_are_stable() {
        assert_eq!(ABI_VERSION, 1);
        assert_eq!(SYMBOL_ABI_VERSION, "vel_plugin_abi_version");
        assert_eq!(SYMBOL_CREATE_DEFAULT, "vel_plugin_create_binding_provider");
        assert_eq!(SYMBOL_DESTROY, "vel_plugin_destroy_binding_provider");
    }

    #[test]
    fn error_buffer_handles_null_and_empty_inputs() {
        unsafe {
            write_c_error(std::ptr::null_mut(), 32, "ignored");
            write_c_error(std::ptr::null_mut(), 0, "ignored");
        }

        let mut buffer = [b'X'; 8];
        unsafe { write_c_error(buffer.as_mut_ptr().cast(), 0, "message") }
        assert_eq!(buffer, [b'X'; 8]);
    }

    #[test]
    fn error_buffer_is_truncated_and_always_null_terminated() {
        let mut buffer = [0 as c_char; 8];
        unsafe { write_c_error(buffer.as_mut_ptr(), buffer.len(), "too-long-message") }

        let value = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy();
        assert_eq!(value, "too-lon");
        assert_eq!(buffer[7], 0);
    }

    #[test]
    fn error_buffer_exact_message_fits() {
        let mut buffer = [0 as c_char; 6];
        unsafe { write_c_error(buffer.as_mut_ptr(), buffer.len(), "hello") }

        let value = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy();
        assert_eq!(value, "hello");
        assert_eq!(buffer[5], 0);
    }
}
