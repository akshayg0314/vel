// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Rust SDK for VEL field-binding plugins (source-collector-interface-design.md, Section 3.6).
//!
//! A plugin is a shared library that exposes the C ABI of `vel-plugin-abi`. This crate does the
//! ABI work once, so a plugin only implements its own source access:
//!
//! 1. Implement [`FieldBindingProvider`] for the module's native source. Return RAW native
//!    values only; enum conversion is done by the shared `ConfigDrivenStateMapper` from the
//!    `RawEvidenceSchema`.
//! 2. Write one factory `fn(&Settings) -> Result<Box<dyn FieldBindingProvider>, String>`.
//! 3. Call [`vel_define_plugin!`] once. It exports the three C symbols and guarantees that no
//!    panic crosses the plugin boundary.
//!
//! ```ignore
//! use vel_plugin_sdk::{vel_define_plugin, FieldBindingProvider, Settings};
//!
//! fn make(settings: &Settings) -> Result<Box<dyn FieldBindingProvider>, String> {
//!     Ok(Box::new(MyProvider::new(settings)?))
//! }
//!
//! vel_define_plugin!(make);
//! ```
//!
//! Build the plugin crate with `crate-type = ["cdylib"]`. The collector config selects the
//! library through `fieldBindingProvider.plugin`; nothing in the VEL core changes.
//!
//! The SDK takes care of:
//! - the exported symbols and the `VelBindingProviderV1` function table,
//! - plugin-side allocation of returned strings and their release through `free_string`,
//! - `catch_unwind` around every call from the host, so a panic never unwinds across the C ABI,
//! - conversion of Rust errors into `ERR_*` codes and messages in the caller-provided buffer,
//! - the host settings and the host log callback.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};

pub use vel_plugin_abi as abi;
pub use vel_plugin_abi::{
    ABI_VERSION, BEGIN_CYCLE_FAILED, ERR_AUTHENTICATION, ERR_CONFIGURATION, ERR_INTERNAL,
    ERR_NORMALIZATION, ERR_RESOURCE_EXHAUSTION, ERR_SCHEMA_VIOLATION, ERR_SOURCE_UNAVAILABLE,
    ERR_TIMEOUT,
};

use vel_plugin_abi::{
    write_c_error, LogFn, UpdateCallback, VelBindingProviderV1, VelPluginSettings, LOG_DEBUG,
    LOG_ERROR, LOG_INFO, LOG_WARN,
};

/// Callback a provider invokes (from any thread) when a new snapshot is pending.
pub type UpdateHandler = Box<dyn Fn() + Send + Sync + 'static>;

/// Factory that builds the provider from the plugin settings. An `Err` message is returned to
/// the host as the reason the plugin could not be created.
pub type Factory = fn(&Settings) -> Result<Box<dyn FieldBindingProvider>, String>;

/// Severity of a plugin log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    fn to_abi(self) -> i32 {
        match self {
            Self::Debug => LOG_DEBUG,
            Self::Info => LOG_INFO,
            Self::Warn => LOG_WARN,
            Self::Error => LOG_ERROR,
        }
    }
}

/// Sink for structured plugin logs, forwarded to the host's logger so every line shares one
/// format. The host keeps the sink valid until the provider is destroyed; a plugin must not use
/// a `Logger` after that (stop worker threads in [`FieldBindingProvider::stop`]).
#[derive(Clone, Copy)]
pub struct Logger {
    func: Option<LogFn>,
    user: *mut c_void,
}

// SAFETY: the host log callback is required to be callable from any thread.
unsafe impl Send for Logger {}
unsafe impl Sync for Logger {}

impl Logger {
    /// A logger that discards everything (used when the host passes no log callback).
    pub const fn disabled() -> Self {
        Self {
            func: None,
            user: std::ptr::null_mut(),
        }
    }

    pub fn log(&self, level: LogLevel, event: &str, message: &str) {
        if let Some(func) = self.func {
            let (event, message) = (to_c_string(event), to_c_string(message));
            // SAFETY: the callback and `user` are valid until the provider is destroyed.
            unsafe { func(self.user, level.to_abi(), event.as_ptr(), message.as_ptr()) };
        }
    }

    pub fn debug(&self, event: &str, message: &str) {
        self.log(LogLevel::Debug, event, message);
    }

    pub fn info(&self, event: &str, message: &str) {
        self.log(LogLevel::Info, event, message);
    }

    pub fn warn(&self, event: &str, message: &str) {
        self.log(LogLevel::Warn, event, message);
    }

    pub fn error(&self, event: &str, message: &str) {
        self.log(LogLevel::Error, event, message);
    }
}

impl Default for Logger {
    fn default() -> Self {
        Self::disabled()
    }
}

/// `plugin.settings` of the collector config plus the host-provided `vel.*` values
/// (`vel.collector_id`, `vel.source_ref`, `vel.resource_id`, `vel.input_queue_depth`,
/// `vel.read_timeout_ms`).
pub struct Settings {
    values: BTreeMap<String, String>,
    pub log: Logger,
}

impl Settings {
    pub fn new(values: BTreeMap<String, String>, log: Logger) -> Self {
        Self { values, log }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn get_or<'a>(&'a self, key: &str, fallback: &'a str) -> &'a str {
        self.get(key).unwrap_or(fallback)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// Failure of [`FieldBindingProvider::start`]: an `ERR_*` code and a message for the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartError {
    pub code: u16,
    pub message: String,
}

impl StartError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn configuration(message: impl Into<String>) -> Self {
        Self::new(ERR_CONFIGURATION, message)
    }

    /// The source is not reachable yet; the host may retry the activation.
    pub fn source_unavailable(message: impl Into<String>) -> Self {
        Self::new(ERR_SOURCE_UNAVAILABLE, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ERR_TIMEOUT, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ERR_INTERNAL, message)
    }
}

/// `IStateFieldBindingProvider` for Rust plugins.
///
/// All methods take `&self` and may be called concurrently from the host thread and from the
/// plugin's own event threads, so use interior mutability (`Mutex`, atomics). Do not hold a
/// lock while calling the update handler: the host may call back into the provider from it.
///
/// Consistency contract for push-based sources: every event becomes ONE immutable snapshot.
/// [`begin_cycle`](Self::begin_cycle) latches the oldest pending snapshot and every
/// [`read_field`](Self::read_field) of that cycle reads from it, so a raw record never mixes
/// two events.
pub trait FieldBindingProvider: Send + Sync {
    /// Names of the fields this provider can supply.
    fn field_names(&self) -> Vec<String>;

    /// Raw native value from the latched snapshot; `None` if absent. A value with an embedded
    /// NUL cannot cross the C ABI unchanged, so the SDK logs `value_contains_nul` and reports
    /// the field as absent instead of cutting the value short.
    fn read_field(&self, name: &str) -> Option<String>;

    /// Register the push callback (`None` removes it). Return `true` if the event-driven path
    /// is registered and `false` for a pull-only source, which never calls the handler.
    fn subscribe(&self, on_update: Option<UpdateHandler>) -> bool {
        let _ = on_update;
        false
    }

    /// Connect to the source. Called before the first `begin_cycle`. If it fails, the host calls
    /// `stop` once to release what the attempt acquired and may then call `start` again.
    fn start(&self) -> Result<(), StartError>;

    /// Disconnect from the source and stop every thread that uses the handler or the logger.
    /// The host calls it at most once per `start`, never after `destroy`; destroying the
    /// provider does not call it, and it need not be idempotent.
    ///
    /// It must not panic: the host unloads the library right after it returns, so a panic
    /// could leave plugin threads running unmapped code. The SDK treats a panic here as fatal
    /// and aborts the process after logging it.
    ///
    /// `stop` also runs as cleanup after a failed `start`, and the host then retries `start`
    /// on the same provider. It must therefore keep what the host set up once (the handler
    /// registered by `subscribe` is released only by `subscribe(None)`) and may discard only
    /// what the ended run produced.
    fn stop(&self);

    /// Latch the oldest pending snapshot. `false` if nothing is pending. A panic in any call is
    /// logged as `plugin_panic` and reported to the host by the next `begin_cycle` as a failure
    /// (`BEGIN_CYCLE_FAILED`), so it is not mistaken for "nothing pending".
    fn begin_cycle(&self) -> bool;

    fn has_pending(&self) -> bool;

    /// Events dropped (input queue full) since the previous call; resets the counter.
    fn take_dropped_events(&self) -> u64;

    /// Events accepted into the input queue since start.
    fn received_events(&self) -> u64;
}

/// Copy diagnostic text (log lines, error messages) into a C string. Text after an embedded
/// NUL is cut off, which is acceptable for a message. Field values never use this: they go
/// through [`checked_c_string`], which rejects a NUL instead of changing the value.
fn to_c_string(text: &str) -> CString {
    let end = text.find('\0').unwrap_or(text.len());
    CString::new(&text.as_bytes()[..end]).unwrap_or_default()
}

/// Copy a provider value or name into a plugin-allocated C string, or `None` if it contains an
/// embedded NUL. A C string cannot carry the NUL, and cutting the text there would turn
/// `RUN\0FAIL` into the valid-looking `RUN`.
fn checked_c_string(text: &str) -> Option<CString> {
    CString::new(text).ok()
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Implementation behind [`vel_define_plugin!`]. Not part of the plugin-facing API.
#[doc(hidden)]
pub mod detail {
    use super::*;

    struct Holder {
        provider: Box<dyn FieldBindingProvider>,
        log: Logger,
        /// Set when a call panicked. The next `begin_cycle` reports it to the host as a failure
        /// (`BEGIN_CYCLE_FAILED`), because only `begin_cycle` can carry an error over the ABI.
        faulted: AtomicBool,
    }

    /// Run `f`; a panic is logged through the host logger (event `plugin_panic`), remembered in
    /// `faulted` and becomes `fallback`, so nothing unwinds across the C boundary. Calls other
    /// than `begin_cycle` have no error result, so the failure reaches the host with the next
    /// `begin_cycle`.
    fn guard<T>(h: &Holder, what: &str, fallback: T, f: impl FnOnce() -> T) -> T {
        match catch_unwind(AssertUnwindSafe(f)) {
            Ok(value) => value,
            Err(payload) => {
                h.faulted.store(true, Ordering::Release);
                h.log.error(
                    "plugin_panic",
                    &format!("panic in {what}(): {}", panic_text(payload.as_ref())),
                );
                fallback
            }
        }
    }

    /// Allocate a returned name or value, or report it and return NULL when it holds a NUL.
    /// NULL reads as an absent field, which the collector never maps to a valid state.
    fn alloc_checked(log: &Logger, what: impl FnOnce() -> String, text: &str) -> *mut c_char {
        match checked_c_string(text) {
            Some(text) => text.into_raw(),
            None => {
                log.error(
                    "value_contains_nul",
                    &format!(
                        "{} contains an embedded NUL byte and is reported as absent",
                        what()
                    ),
                );
                std::ptr::null_mut()
            }
        }
    }

    /// # Safety
    /// `ctx` must be the `ctx` of a table built by [`make_table`] that is not destroyed yet.
    unsafe fn holder<'a>(ctx: *mut c_void) -> &'a Holder {
        &*(ctx as *const Holder)
    }

    pub fn abi_version() -> i32 {
        ABI_VERSION
    }

    /// # Safety
    /// Same contract as `vel_plugin_create_binding_provider`: `raw` is NULL or points to valid
    /// settings, and `error` is NULL or valid for writes of `error_len` bytes.
    pub unsafe fn create(
        factory: Factory,
        raw: *const VelPluginSettings,
        error: *mut c_char,
        error_len: usize,
    ) -> *mut VelBindingProviderV1 {
        let outcome = catch_unwind(AssertUnwindSafe(
            || -> Result<*mut VelBindingProviderV1, String> {
                let settings = read_settings(raw)?;
                let provider = factory(&settings)?;
                Ok(make_table(provider, settings.log))
            },
        ));
        match outcome {
            Ok(Ok(table)) => table,
            Ok(Err(reason)) => {
                let reason = if reason.is_empty() {
                    "plugin factory returned no provider".to_string()
                } else {
                    reason
                };
                write_c_error(error, error_len, &reason);
                std::ptr::null_mut()
            }
            Err(payload) => {
                write_c_error(
                    error,
                    error_len,
                    &format!(
                        "panic while creating the provider: {}",
                        panic_text(payload.as_ref())
                    ),
                );
                std::ptr::null_mut()
            }
        }
    }

    /// # Safety
    /// `raw` is NULL or points to valid settings.
    unsafe fn read_settings(raw: *const VelPluginSettings) -> Result<Settings, String> {
        let mut values = BTreeMap::new();
        let mut log = Logger::disabled();
        if let Some(raw) = raw.as_ref() {
            if raw.count > 0 && raw.entries.is_null() {
                return Err("plugin settings report entries but the entry list is NULL".to_string());
            }
            if raw.count > 0 {
                for entry in std::slice::from_raw_parts(raw.entries, raw.count) {
                    if entry.key.is_null() || entry.value.is_null() {
                        return Err("plugin settings contain a NULL entry".to_string());
                    }
                    values.insert(
                        CStr::from_ptr(entry.key).to_string_lossy().into_owned(),
                        CStr::from_ptr(entry.value).to_string_lossy().into_owned(),
                    );
                }
            }
            log = Logger {
                func: raw.log,
                user: raw.log_user,
            };
        }
        Ok(Settings::new(values, log))
    }

    /// # Safety
    /// `provider` is NULL or a table returned by [`create`] that has not been destroyed yet.
    pub unsafe fn destroy(provider: *mut VelBindingProviderV1) {
        if provider.is_null() {
            return;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let table = Box::from_raw(provider);
            // The host owns `stop`: it calls it at most once per `start` before destroying the
            // provider, so destroying does not stop a second time.
            drop(Box::from_raw(table.ctx as *mut Holder));
        }));
    }

    fn make_table(
        provider: Box<dyn FieldBindingProvider>,
        log: Logger,
    ) -> *mut VelBindingProviderV1 {
        let ctx = Box::into_raw(Box::new(Holder {
            provider,
            log,
            faulted: AtomicBool::new(false),
        }))
        .cast::<c_void>();
        Box::into_raw(Box::new(VelBindingProviderV1 {
            abi_version: ABI_VERSION,
            ctx,
            field_count,
            field_name,
            read_field,
            subscribe,
            start,
            stop,
            begin_cycle,
            has_pending,
            take_dropped_events,
            received_events,
            free_string,
        }))
    }

    unsafe extern "C" fn field_count(ctx: *mut c_void) -> usize {
        let h = holder(ctx);
        guard(h, "field_count", 0, || h.provider.field_names().len())
    }

    unsafe extern "C" fn field_name(ctx: *mut c_void, index: usize) -> *mut c_char {
        let h = holder(ctx);
        guard(h, "field_name", std::ptr::null_mut(), || {
            match h.provider.field_names().get(index) {
                Some(name) => alloc_checked(&h.log, || format!("field name #{index}"), name),
                None => std::ptr::null_mut(),
            }
        })
    }

    unsafe extern "C" fn read_field(ctx: *mut c_void, name: *const c_char) -> *mut c_char {
        let h = holder(ctx);
        guard(h, "read_field", std::ptr::null_mut(), || {
            if name.is_null() {
                return std::ptr::null_mut();
            }
            let name = CStr::from_ptr(name).to_string_lossy();
            match h.provider.read_field(&name) {
                Some(value) => {
                    alloc_checked(&h.log, || format!("the value of field '{name}'"), &value)
                }
                None => std::ptr::null_mut(),
            }
        })
    }

    unsafe extern "C" fn subscribe(
        ctx: *mut c_void,
        cb: Option<UpdateCallback>,
        user: *mut c_void,
    ) -> i32 {
        let h = holder(ctx);
        guard(h, "subscribe", 0, || {
            let provider = &h.provider;
            match cb {
                None => {
                    provider.subscribe(None);
                    0
                }
                Some(cb) => {
                    // The raw pointer is only handed back to the host callback, which the
                    // plugin contract requires to be callable from any thread.
                    let user = user as usize;
                    let handler: UpdateHandler = Box::new(move || cb(user as *mut c_void));
                    i32::from(provider.subscribe(Some(handler)))
                }
            }
        })
    }

    unsafe extern "C" fn start(ctx: *mut c_void, error: *mut c_char, error_len: usize) -> u16 {
        match catch_unwind(AssertUnwindSafe(|| holder(ctx).provider.start())) {
            Ok(Ok(())) => 0,
            Ok(Err(failure)) => {
                write_c_error(error, error_len, &failure.message);
                if failure.code == 0 {
                    ERR_INTERNAL
                } else {
                    failure.code
                }
            }
            Err(payload) => {
                write_c_error(
                    error,
                    error_len,
                    &format!("panic in start(): {}", panic_text(payload.as_ref())),
                );
                ERR_INTERNAL
            }
        }
    }

    /// A panic in `stop` is fatal. `stop` returns nothing, so the host would go on to destroy the
    /// provider and unload the library while worker threads of the plugin may still be running
    /// plugin code or calling host callbacks, which would execute unmapped code. The process
    /// is aborted after the failure is logged instead.
    unsafe extern "C" fn stop(ctx: *mut c_void) {
        let h = holder(ctx);
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| h.provider.stop())) {
            h.log.error(
                "plugin_stop_panicked",
                &format!(
                    "panic in stop(): {}; the plugin may still have running threads, so the \
                     process is aborted instead of unloading the library",
                    panic_text(payload.as_ref())
                ),
            );
            std::process::abort();
        }
    }

    /// `begin_cycle` is the one call that can report a failure: it returns `BEGIN_CYCLE_FAILED`
    /// when it panicked, or when an earlier call (for example `read_field`) panicked since the
    /// last `begin_cycle`. The host turns that into an internal error and moves the collector
    /// to ERROR instead of treating it as "nothing pending".
    unsafe extern "C" fn begin_cycle(ctx: *mut c_void) -> i32 {
        let h = holder(ctx);
        if h.faulted.swap(false, Ordering::AcqRel) {
            return BEGIN_CYCLE_FAILED;
        }
        let result = guard(h, "begin_cycle", BEGIN_CYCLE_FAILED, || {
            i32::from(h.provider.begin_cycle())
        });
        if result == BEGIN_CYCLE_FAILED {
            // Reported right now; do not report the same panic again on the next call.
            h.faulted.store(false, Ordering::Release);
        }
        result
    }

    unsafe extern "C" fn has_pending(ctx: *mut c_void) -> i32 {
        let h = holder(ctx);
        guard(h, "has_pending", 0, || i32::from(h.provider.has_pending()))
    }

    unsafe extern "C" fn take_dropped_events(ctx: *mut c_void) -> u64 {
        let h = holder(ctx);
        guard(h, "take_dropped_events", 0, || {
            h.provider.take_dropped_events()
        })
    }

    unsafe extern "C" fn received_events(ctx: *mut c_void) -> u64 {
        let h = holder(ctx);
        guard(h, "received_events", 0, || h.provider.received_events())
    }

    unsafe extern "C" fn free_string(s: *mut c_char) {
        if !s.is_null() {
            // SAFETY: `s` came from `alloc_string` (CString::into_raw) of this plugin.
            drop(CString::from_raw(s));
        }
    }
}

/// Define the three exported symbols of a plugin around `factory`:
/// `vel_plugin_abi_version`, `vel_plugin_create_binding_provider` and
/// `vel_plugin_destroy_binding_provider`. Use it once per plugin crate.
#[macro_export]
macro_rules! vel_define_plugin {
    ($factory:path) => {
        /// ABI version this plugin was built against.
        #[no_mangle]
        pub extern "C" fn vel_plugin_abi_version() -> i32 {
            $crate::detail::abi_version()
        }

        /// Create the provider table.
        ///
        /// # Safety
        /// `settings` is NULL or valid; `error` is NULL or valid for writes of `error_len` bytes.
        #[no_mangle]
        pub unsafe extern "C" fn vel_plugin_create_binding_provider(
            settings: *const $crate::abi::VelPluginSettings,
            error: *mut ::std::ffi::c_char,
            error_len: usize,
        ) -> *mut $crate::abi::VelBindingProviderV1 {
            $crate::detail::create($factory, settings, error, error_len)
        }

        /// Destroy a table returned by `vel_plugin_create_binding_provider`. It does not call
        /// `stop`; the host does that before destroying.
        ///
        /// # Safety
        /// `provider` is NULL or a table from this plugin that is not destroyed yet.
        #[no_mangle]
        pub unsafe extern "C" fn vel_plugin_destroy_binding_provider(
            provider: *mut $crate::abi::VelBindingProviderV1,
        ) {
            $crate::detail::destroy(provider)
        }
    };
}

#[cfg(test)]
mod tests;
