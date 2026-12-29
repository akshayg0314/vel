// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `PluginLoader` (source-collector-interface-design.md Section 3.6).
//!
//! Shared VEL-core component, driven only by a collector's `fieldBindingProvider` config. It
//! holds no list of known plugins or modules. For `kind: plugin` it
//!   1. resolves `plugin.library` inside the configured plugin directory (paths that leave
//!      the directory are rejected),
//!   2. loads the shared library,
//!   3. resolves the exported C-ABI entry point named by `plugin.entryPoint`,
//!   4. checks the ABI version reported by the plugin,
//!   5. calls the entry point with `plugin.settings` and wraps the returned provider table.
//!
//! Every failure maps to `CONFIGURATION_ERROR`; the collector does not start and other
//! collectors are not affected.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use libloading::{Library, Symbol};
use serde_yaml::Value;
use vel_plugin_abi::{
    AbiVersionFn, CreateFn, DestroyFn, VelBindingProviderV1, VelKeyValue, VelPluginSettings,
    ABI_VERSION, BEGIN_CYCLE_FAILED, ERR_INTERNAL, LOG_DEBUG, LOG_ERROR, LOG_INFO,
    SYMBOL_ABI_VERSION, SYMBOL_DESTROY,
};

use crate::config::{settings_as_strings, PluginSpec, ProviderKind, ProviderSpec};
use crate::error::{CollectorError, Result};
use crate::provider::{
    GenericFieldBindings, GenericSource, ProviderError, StateFieldBindingProvider, UpdateHandler,
    DEFAULT_COMMAND_TIMEOUT,
};

const ERROR_BUFFER_LEN: usize = 512;

/// Runtime values the host hands to every plugin under the reserved `vel.` prefix.
#[derive(Debug, Clone, Default)]
pub struct HostSettings {
    pub collector_id: String,
    pub source_ref: String,
    pub resource_id: String,
    pub input_queue_depth: u32,
    pub read_timeout_ms: u64,
}

pub struct PluginLoader {
    plugin_dir: PathBuf,
}

impl PluginLoader {
    pub fn new(plugin_dir: impl Into<PathBuf>) -> Self {
        Self {
            plugin_dir: plugin_dir.into(),
        }
    }

    /// `load(fieldBindingProvider config)`: construct the provider the config selects.
    pub fn load(
        &self,
        spec: &ProviderSpec,
        host: &HostSettings,
    ) -> Result<Box<dyn StateFieldBindingProvider>> {
        match spec.kind {
            ProviderKind::Generic => self.load_generic(spec, host),
            ProviderKind::Plugin => self.load_plugin(spec, host),
        }
    }

    /// Build the built-in generic binding from `fieldBindingProvider.settings`:
    ///
    /// ```yaml
    /// settings:
    ///   transport: file | command      # omitted: file when `path` is given
    ///   path: /some/state.yaml         # transport file
    ///   command: /usr/bin/tool         # transport command: absolute path, run without a shell
    ///   args: ["--json"]               # transport command: optional argument list
    ///   timeout_ms: 5000               # transport command: overrides the collector readTimeoutMs
    ///   fields: [a, b]                 # optional include list; omitted: every key is passed on
    /// ```
    fn load_generic(
        &self,
        spec: &ProviderSpec,
        host: &HostSettings,
    ) -> Result<Box<dyn StateFieldBindingProvider>> {
        let settings = settings_as_strings(&spec.settings);
        let transport = match settings.get("transport").map(String::as_str) {
            Some(transport) => transport,
            None if settings.contains_key("path") => "file",
            None => {
                return Err(CollectorError::configuration(
                    "fieldBindingProvider.kind 'generic' needs settings.transport ('file' or 'command')",
                ))
            }
        };
        let source = match transport {
            "file" => {
                let path = settings
                    .get("path")
                    .filter(|path| !path.trim().is_empty())
                    .ok_or_else(|| CollectorError::configuration("generic transport 'file' needs settings.path"))?;
                let timeout = if host.read_timeout_ms > 0 {
                    Duration::from_millis(host.read_timeout_ms)
                } else {
                    DEFAULT_COMMAND_TIMEOUT
                };
                GenericSource::File { path: PathBuf::from(path), timeout }
            }
            "command" => {
                let program = settings
                    .get("command")
                    .filter(|command| !command.trim().is_empty())
                    .ok_or_else(|| CollectorError::configuration("generic transport 'command' needs settings.command"))?;
                if !Path::new(program).is_absolute() {
                    return Err(CollectorError::configuration(format!(
                        "settings.command '{program}' must be an absolute path (the command is run without a shell and without PATH lookup)"
                    )));
                }
                let timeout = match settings.get("timeout_ms") {
                    None if host.read_timeout_ms > 0 => Duration::from_millis(host.read_timeout_ms),
                    None => DEFAULT_COMMAND_TIMEOUT,
                    Some(text) => match text.parse::<u64>() {
                        Ok(millis) if millis > 0 => Duration::from_millis(millis),
                        _ => {
                            return Err(CollectorError::configuration(format!(
                                "settings.timeout_ms must be a positive number of milliseconds, got '{text}'"
                            )))
                        }
                    },
                };
                GenericSource::Command { program: PathBuf::from(program), args: args_list(spec.settings.get("args"))?, timeout }
            }
            "dds" | "os-interface" | "s-core-api" => {
                return Err(CollectorError::configuration(format!(
                    "the built-in generic binding does not implement transport '{transport}'; use fieldBindingProvider.kind 'plugin' for it"
                )))
            }
            other => {
                return Err(CollectorError::configuration(format!(
                    "unknown generic transport '{other}'; the built-in generic binding supports 'file' and 'command'"
                )))
            }
        };
        tracing::info!(
            stage = "PLUGIN",
            event = "generic_binding_selected",
            transport = transport,
            "using built-in generic bindings"
        );
        Ok(Box::new(GenericFieldBindings::with_source(
            source,
            fields_list(spec.settings.get("fields")),
        )))
    }

    fn load_plugin(
        &self,
        spec: &ProviderSpec,
        host: &HostSettings,
    ) -> Result<Box<dyn StateFieldBindingProvider>> {
        let plugin = spec.plugin.as_ref().ok_or_else(|| {
            CollectorError::configuration(
                "fieldBindingProvider.kind 'plugin' without a plugin block",
            )
        })?;

        if plugin.abi_version != ABI_VERSION {
            return Err(self.fail(
                &plugin.library,
                "abi_mismatch",
                format!(
                    "config requests plugin ABI {} but this VEL core supports ABI {ABI_VERSION}",
                    plugin.abi_version
                ),
            ));
        }

        let path = self.resolve_library(&plugin.library)?;
        // Every configured value is validated before the library is opened, because opening it
        // runs the plugin's initializers.
        let table = self.settings_table(plugin, host)?;
        tracing::info!(
            stage = "PLUGIN", event = "loading", library = %plugin.library, path = %path.display(),
            entry_point = %plugin.entry_point, "loading binding plugin"
        );

        // SAFETY: loading a shared library runs its initializers. The library path is confined
        // to the configured plugin directory and chosen by the deployer through configuration.
        let library = unsafe { Library::new(&path) }.map_err(|e| {
            self.fail(
                &plugin.library,
                "library_load_failed",
                format!("{}: {e}", path.display()),
            )
        })?;

        // SAFETY: the symbol types are the documented plugin ABI of vel-plugin-abi.
        let (create, destroy, plugin_abi) = unsafe {
            let abi: Symbol<AbiVersionFn> =
                library.get(SYMBOL_ABI_VERSION.as_bytes()).map_err(|e| {
                    self.fail(
                        &plugin.library,
                        "symbol_missing",
                        format!("{SYMBOL_ABI_VERSION}: {e}"),
                    )
                })?;
            let create: Symbol<CreateFn> =
                library.get(plugin.entry_point.as_bytes()).map_err(|e| {
                    self.fail(
                        &plugin.library,
                        "symbol_missing",
                        format!("{}: {e}", plugin.entry_point),
                    )
                })?;
            let destroy: Symbol<DestroyFn> =
                library.get(SYMBOL_DESTROY.as_bytes()).map_err(|e| {
                    self.fail(
                        &plugin.library,
                        "symbol_missing",
                        format!("{SYMBOL_DESTROY}: {e}"),
                    )
                })?;
            (*create, *destroy, abi())
        };
        if plugin_abi != ABI_VERSION {
            return Err(self.fail(
                &plugin.library,
                "abi_mismatch",
                format!("plugin reports ABI {plugin_abi}, VEL core supports ABI {ABI_VERSION}"),
            ));
        }

        let mut error = vec![0 as c_char; ERROR_BUFFER_LEN];
        // SAFETY: `table` and `error` outlive the call; the plugin must not keep the pointers.
        let raw = unsafe { create(table.as_abi(), error.as_mut_ptr(), error.len()) };
        if raw.is_null() {
            let reason = c_buffer_to_string(&error);
            return Err(self.fail(&plugin.library, "instantiation_failed", reason));
        }
        // SAFETY: non-null table returned by the plugin factory.
        let reported = unsafe { (*raw).abi_version };
        if reported != ABI_VERSION {
            // SAFETY: the pointer came from this plugin's factory.
            unsafe { destroy(raw) };
            return Err(self.fail(
                &plugin.library,
                "abi_mismatch",
                format!(
                    "provider table reports ABI {reported}, VEL core supports ABI {ABI_VERSION}"
                ),
            ));
        }

        tracing::info!(stage = "PLUGIN", event = "loaded", library = %plugin.library, abi_version = plugin_abi, "binding plugin ready");
        Ok(Box::new(PluginProvider {
            raw,
            destroy,
            handler: None,
            retired: Vec::new(),
            started: false,
            library: Some(library),
            library_name: plugin.library.clone(),
        }))
    }

    /// The settings handed to the plugin: the configured `plugin.settings` plus the host values
    /// under the reserved `vel.` prefix.
    fn settings_table(
        &self,
        plugin: &PluginSpec,
        host: &HostSettings,
    ) -> Result<Box<SettingsTable>> {
        let mut settings = settings_as_strings(&plugin.settings);
        // The `vel.` prefix is reserved for host values; a configured key would be overwritten
        // silently below, so it is rejected instead.
        if let Some(key) = settings.keys().find(|key| key.starts_with("vel.")) {
            return Err(self.fail(
                &plugin.library,
                "reserved_setting",
                format!(
                    "plugin setting '{key}' uses the reserved 'vel.' prefix, which the host sets"
                ),
            ));
        }
        settings.insert("vel.collector_id".into(), host.collector_id.clone());
        settings.insert("vel.source_ref".into(), host.source_ref.clone());
        settings.insert("vel.resource_id".into(), host.resource_id.clone());
        settings.insert(
            "vel.input_queue_depth".into(),
            host.input_queue_depth.to_string(),
        );
        settings.insert(
            "vel.read_timeout_ms".into(),
            host.read_timeout_ms.to_string(),
        );
        SettingsTable::new(&settings)
    }

    /// `unload(provider)`: dropping a plugin-backed provider stops it, destroys it through the
    /// plugin and only then unloads the library.
    pub fn unload(&self, provider: Box<dyn StateFieldBindingProvider>) {
        drop(provider);
    }

    /// Resolve `library` against the plugin directory; reject anything that leaves it.
    pub fn resolve_library(&self, library: &str) -> Result<PathBuf> {
        let relative = Path::new(library);
        if relative.is_absolute()
            || relative
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return Err(self.fail(
                library,
                "path_outside_plugin_dir",
                format!("path must stay inside '{}'", self.plugin_dir.display()),
            ));
        }
        let joined = self.plugin_dir.join(relative);
        let resolved = joined.canonicalize().map_err(|e| {
            self.fail(
                library,
                "library_not_found",
                format!("{}: {e}", joined.display()),
            )
        })?;
        let root = self.plugin_dir.canonicalize().map_err(|e| {
            self.fail(
                library,
                "plugin_dir_unavailable",
                format!("{}: {e}", self.plugin_dir.display()),
            )
        })?;
        if !resolved.starts_with(&root) {
            return Err(self.fail(
                library,
                "path_outside_plugin_dir",
                format!("'{}' resolves outside '{}'", library, root.display()),
            ));
        }
        Ok(resolved)
    }

    fn fail(&self, library: &str, event: &str, message: String) -> CollectorError {
        tracing::error!(stage = "PLUGIN", event = event, library = %library, reason = %message, "plugin load failed");
        CollectorError::configuration(format!("plugin '{library}': {event}: {message}"))
    }
}

/// Text of a YAML scalar setting.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `settings.fields`: a YAML list or a comma separated string; absent means no filtering.
fn fields_list(value: Option<&Value>) -> Vec<String> {
    let names: Vec<String> = match value {
        Some(Value::Sequence(items)) => items.iter().filter_map(scalar_text).collect(),
        Some(Value::String(list)) => list.split(',').map(str::to_string).collect(),
        _ => Vec::new(),
    };
    names
        .into_iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

/// `settings.args`: a YAML list of scalars. A plain string is rejected because splitting it
/// would need shell quoting rules, and the command is never run through a shell.
fn args_list(value: Option<&Value>) -> Result<Vec<String>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Sequence(items)) => items
            .iter()
            .map(|item| {
                scalar_text(item).ok_or_else(|| {
                    CollectorError::configuration(
                        "settings.args entries must be strings, numbers or booleans",
                    )
                })
            })
            .collect(),
        Some(_) => Err(CollectorError::configuration(
            "settings.args must be a list, for example [\"--json\"]",
        )),
    }
}

/// Owned C strings for `VelPluginSettings`.
struct SettingsTable {
    _strings: Vec<CString>,
    entries: Vec<VelKeyValue>,
    abi: VelPluginSettings,
}

impl SettingsTable {
    fn new(settings: &BTreeMap<String, String>) -> Result<Box<Self>> {
        let mut strings = Vec::with_capacity(settings.len() * 2);
        for (key, value) in settings {
            for text in [key, value] {
                strings.push(CString::new(text.as_str()).map_err(|_| {
                    CollectorError::configuration(format!(
                        "plugin setting '{key}' contains a NUL byte"
                    ))
                })?);
            }
        }
        let entries: Vec<VelKeyValue> = strings
            .chunks(2)
            .map(|pair| VelKeyValue {
                key: pair[0].as_ptr(),
                value: pair[1].as_ptr(),
            })
            .collect();
        let mut table = Box::new(Self {
            _strings: strings,
            abi: VelPluginSettings {
                count: entries.len(),
                entries: std::ptr::null(),
                log: Some(host_log),
                log_user: std::ptr::null_mut(),
            },
            entries,
        });
        table.abi.entries = table.entries.as_ptr();
        Ok(table)
    }

    fn as_abi(&self) -> *const VelPluginSettings {
        &self.abi
    }
}

/// Host log sink handed to every plugin: plugin lines share the host's structured format.
unsafe extern "C" fn host_log(
    _user: *mut c_void,
    level: i32,
    event: *const c_char,
    message: *const c_char,
) {
    let text = |p: *const c_char| {
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    };
    let (event, message) = (text(event), text(message));
    match level {
        LOG_DEBUG => tracing::debug!(stage = "PLUGIN", event = %event, "{message}"),
        LOG_INFO => tracing::info!(stage = "PLUGIN", event = %event, "{message}"),
        LOG_ERROR => tracing::error!(stage = "PLUGIN", event = %event, "{message}"),
        _ => tracing::warn!(stage = "PLUGIN", event = %event, "{message}"),
    }
}

fn c_buffer_to_string(buffer: &[c_char]) -> String {
    // SAFETY: the buffer is NUL-terminated by `write_c_error`, or zero-initialized.
    let text = unsafe { CStr::from_ptr(buffer.as_ptr()) };
    let message = text.to_string_lossy().into_owned();
    if message.is_empty() {
        "plugin returned no error message".to_string()
    } else {
        message
    }
}

/// A provider table loaded from a plugin, adapted to [`StateFieldBindingProvider`].
struct PluginProvider {
    raw: *mut VelBindingProviderV1,
    destroy: DestroyFn,
    /// Boxed so the pointer handed to the plugin as `user` stays stable.
    handler: Option<*mut UpdateHandler>,
    /// Handlers replaced by a later `subscribe`. A plugin thread may still be inside the old
    /// callback when the plugin is told to forget it, so they are freed only after `destroy`.
    retired: Vec<*mut UpdateHandler>,
    /// `start` was called and no `stop` has followed. The host is the only caller of the
    /// plugin's `stop`: it calls it at most once per `start` (also after a failed `start`) and
    /// never on a plugin that was not started. `destroy` does not call `stop`, so a plugin does
    /// not have to make `stop` idempotent.
    started: bool,
    /// Declared last so it is dropped after the provider has been destroyed.
    library: Option<Library>,
    library_name: String,
}

// SAFETY: the plugin contract requires all provider functions to be callable from any thread, so
// moving the provider to another thread is sound. It is deliberately not `Sync`: the collector
// calls it through `&mut self` (or behind the collector's mutex), never from two threads at once.
unsafe impl Send for PluginProvider {}

unsafe extern "C" fn trampoline(user: *mut c_void) {
    // SAFETY: `user` is the `*mut UpdateHandler` registered in `subscribe`, kept alive until drop.
    let handler = &*(user as *const UpdateHandler);
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler())).is_err() {
        tracing::error!(
            stage = "PLUGIN",
            event = "update_handler_panicked",
            "update handler panicked; the notification was dropped"
        );
    }
}

impl PluginProvider {
    fn table(&self) -> &VelBindingProviderV1 {
        // SAFETY: non-null and valid until `destroy` runs in `drop`.
        unsafe { &*self.raw }
    }

    fn take_string(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: the plugin returned a NUL-terminated string that must be released with `free_string`.
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { (self.table().free_string)(ptr) };
        Some(text)
    }
}

impl StateFieldBindingProvider for PluginProvider {
    fn field_names(&self) -> Vec<String> {
        let table = self.table();
        // SAFETY: calls into the plugin through its documented ABI.
        let count = unsafe { (table.field_count)(table.ctx) };
        (0..count)
            .filter_map(|i| self.take_string(unsafe { (table.field_name)(table.ctx, i) }))
            .collect()
    }

    fn read_field(&self, name: &str) -> Option<String> {
        let table = self.table();
        let name = CString::new(name).ok()?;
        self.take_string(unsafe { (table.read_field)(table.ctx, name.as_ptr()) })
    }

    fn subscribe(&mut self, on_update: UpdateHandler) -> bool {
        if let Some(old) = self.handler.take() {
            // SAFETY: the plugin is told to drop the old callback. The box itself stays alive in
            // `retired` because a callback already in flight may still use it.
            unsafe { (self.table().subscribe)(self.table().ctx, None, std::ptr::null_mut()) };
            self.retired.push(old);
        }
        let boxed = Box::into_raw(Box::new(on_update));
        let registered =
            unsafe { (self.table().subscribe)(self.table().ctx, Some(trampoline), boxed.cast()) };
        if registered == 1 {
            self.handler = Some(boxed);
            true
        } else {
            // SAFETY: the plugin did not keep the pointer.
            unsafe { drop(Box::from_raw(boxed)) };
            false
        }
    }

    fn start(&mut self) -> std::result::Result<(), ProviderError> {
        // Set before the call: a start that fails half-way may still hold resources `stop` frees.
        self.started = true;
        let mut error = vec![0 as c_char; ERROR_BUFFER_LEN];
        let code =
            unsafe { (self.table().start)(self.table().ctx, error.as_mut_ptr(), error.len()) };
        if code == 0 {
            Ok(())
        } else {
            let error = ProviderError::new(code, c_buffer_to_string(&error));
            // Release whatever the failed attempt acquired before the collector's activation
            // retry calls `start` again, so attempts never overlap. This is the one `stop`
            // of this `start`; the provider is not started afterwards.
            self.stop();
            Err(error)
        }
    }

    fn stop(&mut self) {
        if std::mem::take(&mut self.started) {
            unsafe { (self.table().stop)(self.table().ctx) };
        }
    }

    fn begin_cycle(&mut self) -> std::result::Result<bool, ProviderError> {
        match unsafe { (self.table().begin_cycle)(self.table().ctx) } {
            1 => Ok(true),
            BEGIN_CYCLE_FAILED => {
                tracing::error!(
                    stage = "PLUGIN",
                    event = "begin_cycle_failed",
                    library = %self.library_name,
                    "plugin reported a failure in begin_cycle"
                );
                Err(ProviderError::new(
                    ERR_INTERNAL,
                    format!(
                        "plugin '{}' failed in begin_cycle; see the plugin log",
                        self.library_name
                    ),
                ))
            }
            _ => Ok(false),
        }
    }

    fn has_pending(&self) -> bool {
        unsafe { (self.table().has_pending)(self.table().ctx) == 1 }
    }

    fn take_dropped_events(&mut self) -> u64 {
        unsafe { (self.table().take_dropped_events)(self.table().ctx) }
    }

    fn received_events(&self) -> u64 {
        unsafe { (self.table().received_events)(self.table().ctx) }
    }
}

impl Drop for PluginProvider {
    fn drop(&mut self) {
        // SAFETY: stop first so no callback fires, then destroy through the plugin, then free
        // the callback box, and only then let `library` unload.
        self.stop();
        unsafe {
            (self.table().subscribe)(self.table().ctx, None, std::ptr::null_mut());
            (self.destroy)(self.raw);
            for handler in self
                .handler
                .take()
                .into_iter()
                .chain(self.retired.drain(..))
            {
                drop(Box::from_raw(handler));
            }
        }
        tracing::info!(stage = "PLUGIN", event = "unloaded", library = %self.library_name, "binding plugin unloaded");
        self.library.take();
    }
}

/// Convenience for hosts that keep the handler as an `Arc` closure.
pub fn update_handler(f: impl Fn() + Send + Sync + 'static) -> UpdateHandler {
    Arc::new(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A scratch plugin directory holding an empty file named like a library. It is never
    /// opened: every case below must be rejected before `dlopen`.
    struct PluginDir(PathBuf);

    impl PluginDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("vel_loader_{}_{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("libfake.so"), b"").unwrap();
            Self(dir)
        }
    }

    impl Drop for PluginDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn host() -> HostSettings {
        HostSettings {
            collector_id: "test-collector".into(),
            source_ref: "score.test".into(),
            resource_id: "node-1".into(),
            input_queue_depth: 8,
            read_timeout_ms: 100,
        }
    }

    fn spec(yaml: &str) -> ProviderSpec {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn plugin_spec(library: &str, extra: &str) -> ProviderSpec {
        spec(&format!(
            "kind: plugin\nplugin:\n  library: {library}\n  abiVersion: 1\n  settings:\n{extra}"
        ))
    }

    fn load_error(loader: &PluginLoader, spec: &ProviderSpec) -> String {
        match loader.load(spec, &host()) {
            Ok(_) => panic!("load must fail"),
            Err(error) => {
                assert_eq!(
                    error.category,
                    crate::types::ErrorCategory::ConfigurationError
                );
                error.message
            }
        }
    }

    #[test]
    fn library_outside_the_plugin_dir_is_rejected() {
        let dir = PluginDir::new("confine");
        let loader = PluginLoader::new(&dir.0);
        for library in ["../libfake.so", "/etc/passwd", "sub/../../libfake.so"] {
            let message = load_error(&loader, &plugin_spec(library, "    k: v\n"));
            assert!(
                message.contains("path_outside_plugin_dir"),
                "{library}: {message}"
            );
        }
    }

    #[test]
    fn symlink_leaving_the_plugin_dir_is_rejected() {
        let dir = PluginDir::new("symlink");
        let outside =
            std::env::temp_dir().join(format!("vel_loader_{}_outside.so", std::process::id()));
        std::fs::write(&outside, b"").unwrap();
        std::os::unix::fs::symlink(&outside, dir.0.join("liblink.so")).unwrap();
        let message = load_error(
            &PluginLoader::new(&dir.0),
            &plugin_spec("liblink.so", "    k: v\n"),
        );
        let _ = std::fs::remove_file(&outside);
        assert!(message.contains("path_outside_plugin_dir"), "{message}");
    }

    #[test]
    fn missing_library_is_a_configuration_error() {
        let dir = PluginDir::new("missing");
        let message = load_error(
            &PluginLoader::new(&dir.0),
            &plugin_spec("libnone.so", "    k: v\n"),
        );
        assert!(message.contains("library_not_found"), "{message}");
    }

    #[test]
    fn abi_version_other_than_the_supported_one_is_rejected_before_loading() {
        let dir = PluginDir::new("abi");
        let mut provider = plugin_spec("libfake.so", "    k: v\n");
        provider.plugin.as_mut().unwrap().abi_version = 2;
        let message = load_error(&PluginLoader::new(&dir.0), &provider);
        assert!(message.contains("abi_mismatch"), "{message}");
    }

    #[test]
    fn reserved_vel_setting_is_rejected_before_the_library_is_opened() {
        // `libfake.so` is empty: had the loader opened it, the error would be
        // `library_load_failed`, not `reserved_setting`.
        let dir = PluginDir::new("reserved");
        let message = load_error(
            &PluginLoader::new(&dir.0),
            &plugin_spec("libfake.so", "    vel.resource_id: other\n"),
        );
        assert!(message.contains("reserved_setting"), "{message}");
    }

    #[test]
    fn setting_with_a_nul_byte_is_rejected_before_the_library_is_opened() {
        let dir = PluginDir::new("nul");
        let message = load_error(
            &PluginLoader::new(&dir.0),
            &plugin_spec("libfake.so", "    k: \"a\\0b\"\n"),
        );
        assert!(message.contains("NUL"), "{message}");
    }

    #[test]
    fn generic_binding_rejects_incomplete_or_unsafe_settings() {
        let loader = PluginLoader::new(Path::new("/nonexistent"));
        let cases = [
            ("kind: generic\nsettings: {}\n", "needs settings.transport"),
            ("kind: generic\nsettings: {transport: file}\n", "needs settings.path"),
            ("kind: generic\nsettings: {transport: command}\n", "needs settings.command"),
            (
                "kind: generic\nsettings: {transport: command, command: tool}\n",
                "must be an absolute path",
            ),
            (
                "kind: generic\nsettings: {transport: command, command: /bin/true, timeout_ms: 0}\n",
                "positive number",
            ),
            (
                "kind: generic\nsettings: {transport: command, command: /bin/true, args: '--json'}\n",
                "must be a list",
            ),
            ("kind: generic\nsettings: {transport: dds}\n", "use fieldBindingProvider.kind 'plugin'"),
            ("kind: generic\nsettings: {transport: carrier-pigeon}\n", "unknown generic transport"),
        ];
        for (yaml, expected) in cases {
            let message = load_error(&loader, &spec(yaml));
            assert!(message.contains(expected), "{yaml}: {message}");
        }
    }

    /// Call counters behind a hand-made provider table, so the host's start/stop/destroy
    /// sequence can be observed without a real shared library.
    #[derive(Default)]
    struct Calls {
        start: std::sync::atomic::AtomicU32,
        stop: std::sync::atomic::AtomicU32,
        destroy: std::sync::atomic::AtomicU32,
        start_code: std::sync::atomic::AtomicU32,
    }

    fn calls<'a>(ctx: *mut c_void) -> &'a Calls {
        // SAFETY: `ctx` is the `Calls` the test keeps alive for the whole provider lifetime.
        unsafe { &*(ctx as *const Calls) }
    }

    unsafe extern "C" fn fake_field_count(_: *mut c_void) -> usize {
        0
    }
    unsafe extern "C" fn fake_field_name(_: *mut c_void, _: usize) -> *mut c_char {
        std::ptr::null_mut()
    }
    unsafe extern "C" fn fake_read_field(_: *mut c_void, _: *const c_char) -> *mut c_char {
        std::ptr::null_mut()
    }
    unsafe extern "C" fn fake_subscribe(
        _: *mut c_void,
        _: Option<vel_plugin_abi::UpdateCallback>,
        _: *mut c_void,
    ) -> i32 {
        0
    }
    unsafe extern "C" fn fake_start(ctx: *mut c_void, _: *mut c_char, _: usize) -> u16 {
        use std::sync::atomic::Ordering::SeqCst;
        calls(ctx).start.fetch_add(1, SeqCst);
        calls(ctx).start_code.load(SeqCst) as u16
    }
    unsafe extern "C" fn fake_stop(ctx: *mut c_void) {
        calls(ctx)
            .stop
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    unsafe extern "C" fn fake_zero_i32(_: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn fake_failed_cycle(_: *mut c_void) -> i32 {
        BEGIN_CYCLE_FAILED
    }
    unsafe extern "C" fn fake_latched_cycle(_: *mut c_void) -> i32 {
        1
    }
    unsafe extern "C" fn fake_zero_u64(_: *mut c_void) -> u64 {
        0
    }
    unsafe extern "C" fn fake_free_string(_: *mut c_char) {}
    unsafe extern "C" fn fake_destroy(provider: *mut VelBindingProviderV1) {
        // Like the SDK: destroy releases the provider but does not call `stop`.
        let table = Box::from_raw(provider);
        calls(table.ctx)
            .destroy
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn fake_provider(calls: &Calls) -> PluginProvider {
        let table = Box::new(VelBindingProviderV1 {
            abi_version: ABI_VERSION,
            ctx: calls as *const Calls as *mut c_void,
            field_count: fake_field_count,
            field_name: fake_field_name,
            read_field: fake_read_field,
            subscribe: fake_subscribe,
            start: fake_start,
            stop: fake_stop,
            begin_cycle: fake_zero_i32,
            has_pending: fake_zero_i32,
            take_dropped_events: fake_zero_u64,
            received_events: fake_zero_u64,
            free_string: fake_free_string,
        });
        PluginProvider {
            raw: Box::into_raw(table),
            destroy: fake_destroy,
            handler: None,
            retired: Vec::new(),
            started: false,
            library: None,
            library_name: "fake".into(),
        }
    }

    #[test]
    fn begin_cycle_distinguishes_pending_none_and_failed() {
        let calls = Calls::default();
        let mut provider = fake_provider(&calls);
        let set_cycle = |provider: &PluginProvider, f: unsafe extern "C" fn(*mut c_void) -> i32| {
            // SAFETY: the table is owned by the provider and not shared with another thread.
            unsafe { (*provider.raw).begin_cycle = f };
        };

        set_cycle(&provider, fake_latched_cycle);
        assert!(provider.begin_cycle().unwrap());
        set_cycle(&provider, fake_zero_i32);
        assert!(!provider.begin_cycle().unwrap());

        set_cycle(&provider, fake_failed_cycle);
        let error = provider
            .begin_cycle()
            .expect_err("a plugin failure is an error");
        assert_eq!(error.code, ERR_INTERNAL);
        assert!(error.message.contains("begin_cycle"), "{}", error.message);
    }

    #[test]
    fn stop_is_called_exactly_once_per_start_across_stop_and_drop() {
        use std::sync::atomic::Ordering::SeqCst;
        let calls = Calls::default();
        let mut provider = fake_provider(&calls);
        provider.start().unwrap();
        provider.stop();
        provider.stop();
        drop(provider);
        assert_eq!(calls.start.load(SeqCst), 1);
        assert_eq!(
            calls.stop.load(SeqCst),
            1,
            "explicit stop, repeated stop and drop"
        );
        assert_eq!(calls.destroy.load(SeqCst), 1);
    }

    #[test]
    fn drop_stops_a_started_provider_once_and_never_an_unstarted_one() {
        use std::sync::atomic::Ordering::SeqCst;
        let calls = Calls::default();
        let mut provider = fake_provider(&calls);
        provider.start().unwrap();
        drop(provider);
        assert_eq!(calls.stop.load(SeqCst), 1);
        assert_eq!(calls.destroy.load(SeqCst), 1);

        let calls = Calls::default();
        drop(fake_provider(&calls));
        assert_eq!(calls.stop.load(SeqCst), 0, "never started, never stopped");
        assert_eq!(calls.destroy.load(SeqCst), 1);
    }

    #[test]
    fn failed_start_is_cleaned_up_before_the_next_attempt() {
        use std::sync::atomic::Ordering::SeqCst;
        let calls = Calls::default();
        calls.start_code.store(1002, SeqCst);
        let mut provider = fake_provider(&calls);

        let error = provider.start().expect_err("start fails");
        assert_eq!(error.code, 1002);
        assert_eq!(calls.stop.load(SeqCst), 1, "the failed attempt is stopped");

        // The activation retry starts again on the same provider.
        calls.start_code.store(0, SeqCst);
        provider.start().unwrap();
        assert_eq!(calls.start.load(SeqCst), 2);
        assert_eq!(
            calls.stop.load(SeqCst),
            1,
            "no stop while the retry is running"
        );

        drop(provider);
        assert_eq!(calls.stop.load(SeqCst), 2, "one stop per start");
        assert_eq!(calls.destroy.load(SeqCst), 1);
    }

    #[test]
    fn generic_file_binding_is_built_from_settings() {
        let loader = PluginLoader::new(Path::new("/nonexistent"));
        let provider = loader
            .load(
                &spec("kind: generic\nsettings: {path: /tmp/state.yaml}\n"),
                &host(),
            )
            .unwrap();
        assert!(!provider.has_pending());
    }
}
