// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! The tests act as the host: they reach the plugin only through the exported C symbols and
//! the `VelBindingProviderV1` function table, exactly as `PluginLoader` does.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::*;
use vel_plugin_abi::VelKeyValue;

crate::vel_define_plugin!(make);

/// Observation point shared between a test and the provider it creates (keyed by the `probe` setting).
#[derive(Default)]
struct Probe {
    stopped: AtomicUsize,
    dropped: AtomicBool,
    handler: Mutex<Option<UpdateHandler>>,
}

impl Probe {
    fn fire(&self) {
        if let Some(handler) = self.handler.lock().unwrap().as_ref() {
            handler();
        }
    }
}

fn probe(id: &str) -> Arc<Probe> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Probe>>>> = OnceLock::new();
    let mut registry = REGISTRY.get_or_init(Default::default).lock().unwrap();
    registry.entry(id.to_string()).or_default().clone()
}

struct TestProvider {
    probe: Arc<Probe>,
    mode: String,
    pull_only: bool,
    resource_id: String,
}

impl Drop for TestProvider {
    fn drop(&mut self) {
        self.probe.dropped.store(true, Ordering::SeqCst);
    }
}

impl FieldBindingProvider for TestProvider {
    fn field_names(&self) -> Vec<String> {
        if self.mode == "panic-names" {
            panic!("field_names exploded");
        }
        vec!["alpha".into(), "beta".into(), "resource".into()]
    }

    fn read_field(&self, name: &str) -> Option<String> {
        if self.mode == "panic-read" {
            panic!("read_field exploded");
        }
        match name {
            "alpha" => Some("one".into()),
            "beta" => Some("two\0hidden".into()),
            "resource" => Some(self.resource_id.clone()),
            _ => None,
        }
    }

    fn subscribe(&self, on_update: Option<UpdateHandler>) -> bool {
        if self.pull_only {
            return false;
        }
        *self.probe.handler.lock().unwrap() = on_update;
        true
    }

    fn start(&self) -> Result<(), StartError> {
        match self.mode.as_str() {
            "start-error" => Err(StartError::source_unavailable("source not up")),
            "start-error-zero" => Err(StartError::new(0, "no code given")),
            "panic-start" => panic!("start exploded"),
            _ => Ok(()),
        }
    }

    fn stop(&self) {
        if self.mode == "panic-stop" {
            panic!("stop exploded");
        }
        self.probe.stopped.fetch_add(1, Ordering::SeqCst);
    }

    fn begin_cycle(&self) -> bool {
        if self.mode == "panic-cycle" {
            panic!("begin_cycle exploded");
        }
        true
    }

    fn has_pending(&self) -> bool {
        true
    }

    fn take_dropped_events(&self) -> u64 {
        3
    }

    fn received_events(&self) -> u64 {
        7
    }
}

fn make(settings: &Settings) -> Result<Box<dyn FieldBindingProvider>, String> {
    match settings.get("factory") {
        Some("fail") => return Err("no source configured".to_string()),
        Some("empty-error") => return Err(String::new()),
        Some("panic") => panic!("factory exploded"),
        _ => {}
    }
    settings.log.info("created", "test provider created");
    Ok(Box::new(TestProvider {
        probe: probe(settings.get_or("probe", "default")),
        mode: settings.get_or("mode", "ok").to_string(),
        pull_only: settings.get("pull_only") == Some("true"),
        resource_id: settings.get_or("vel.resource_id", "").to_string(),
    }))
}

/// Owned C strings behind a `VelPluginSettings`.
struct HostSettings {
    _strings: Vec<CString>,
    _entries: Vec<VelKeyValue>,
    raw: VelPluginSettings,
}

fn host_settings(
    pairs: &[(&str, &str)],
    log: Option<LogFn>,
    log_user: *mut c_void,
) -> HostSettings {
    let strings: Vec<CString> = pairs
        .iter()
        .flat_map(|(k, v)| [CString::new(*k).unwrap(), CString::new(*v).unwrap()])
        .collect();
    let entries: Vec<VelKeyValue> = strings
        .chunks(2)
        .map(|pair| VelKeyValue {
            key: pair[0].as_ptr(),
            value: pair[1].as_ptr(),
        })
        .collect();
    let raw = VelPluginSettings {
        count: entries.len(),
        entries: entries.as_ptr(),
        log,
        log_user,
    };
    HostSettings {
        _strings: strings,
        _entries: entries,
        raw,
    }
}

type LogLines = Mutex<Vec<(i32, String, String)>>;

unsafe extern "C" fn capture_log(
    user: *mut c_void,
    level: i32,
    event: *const c_char,
    message: *const c_char,
) {
    let lines = &*(user as *const LogLines);
    let text = |p: *const c_char| CStr::from_ptr(p).to_string_lossy().into_owned();
    lines
        .lock()
        .unwrap()
        .push((level, text(event), text(message)));
}

fn c_text(buffer: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

/// Call the exported factory; returns the table (NULL on failure) and the error message.
fn try_create(pairs: &[(&str, &str)], error_len: usize) -> (*mut VelBindingProviderV1, String) {
    let host = host_settings(pairs, None, std::ptr::null_mut());
    let mut error = vec![0 as c_char; error_len];
    let table =
        unsafe { vel_plugin_create_binding_provider(&host.raw, error.as_mut_ptr(), error.len()) };
    (table, c_text(&error))
}

/// A created plugin, destroyed through the exported destructor on drop.
struct Plugin {
    table: *mut VelBindingProviderV1,
}

impl Plugin {
    fn create(pairs: &[(&str, &str)]) -> Self {
        let (table, error) = try_create(pairs, 512);
        assert!(!table.is_null(), "create failed: {error}");
        Self { table }
    }

    /// Like `create`, with the host log callback writing into `lines` (which must outlive the
    /// plugin).
    fn create_logged(pairs: &[(&str, &str)], lines: &LogLines) -> Self {
        let host = host_settings(
            pairs,
            Some(capture_log),
            lines as *const LogLines as *mut c_void,
        );
        let mut error = vec![0 as c_char; 512];
        let table = unsafe {
            vel_plugin_create_binding_provider(&host.raw, error.as_mut_ptr(), error.len())
        };
        assert!(!table.is_null(), "create failed: {}", c_text(&error));
        Self { table }
    }

    fn table(&self) -> &VelBindingProviderV1 {
        unsafe { &*self.table }
    }

    fn take(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { (self.table().free_string)(ptr) };
        Some(text)
    }

    fn field_count(&self) -> usize {
        unsafe { (self.table().field_count)(self.table().ctx) }
    }

    fn names(&self) -> Vec<String> {
        let t = self.table();
        (0..self.field_count())
            .filter_map(|i| self.take(unsafe { (t.field_name)(t.ctx, i) }))
            .collect()
    }

    fn read(&self, name: &str) -> Option<String> {
        let t = self.table();
        let name = CString::new(name).unwrap();
        self.take(unsafe { (t.read_field)(t.ctx, name.as_ptr()) })
    }

    fn start(&self) -> (u16, String) {
        let t = self.table();
        let mut error = vec![0 as c_char; 512];
        let code = unsafe { (t.start)(t.ctx, error.as_mut_ptr(), error.len()) };
        (code, c_text(&error))
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        unsafe { vel_plugin_destroy_binding_provider(self.table) };
    }
}

unsafe extern "C" fn count_update(user: *mut c_void) {
    (*(user as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
}

#[test]
fn exported_abi_version_matches_the_contract() {
    assert_eq!(vel_plugin_abi_version(), ABI_VERSION);
}

#[test]
fn table_reports_abi_version_and_serves_fields() {
    let plugin = Plugin::create(&[]);
    assert_eq!(plugin.table().abi_version, ABI_VERSION);
    assert_eq!(plugin.names(), ["alpha", "beta", "resource"]);
    assert_eq!(plugin.read("alpha").as_deref(), Some("one"));
    assert_eq!(plugin.read("missing"), None);

    let t = plugin.table();
    assert!(unsafe { (t.field_name)(t.ctx, 99) }.is_null());
    assert!(unsafe { (t.read_field)(t.ctx, std::ptr::null()) }.is_null());
}

#[test]
fn value_with_an_embedded_nul_is_rejected_and_reported_not_truncated() {
    let lines: LogLines = Mutex::new(Vec::new());
    let plugin = Plugin::create_logged(&[], &lines);

    // `two\0hidden` must not reach the collector as the valid-looking `two`.
    assert_eq!(plugin.read("beta"), None);
    assert_eq!(plugin.read("alpha").as_deref(), Some("one"));

    let lines = lines.lock().unwrap();
    let rejected: Vec<_> = lines
        .iter()
        .filter(|(_, event, _)| event == "value_contains_nul")
        .collect();
    assert_eq!(rejected.len(), 1, "{lines:?}");
    assert_eq!(rejected[0].0, abi::LOG_ERROR);
    assert!(rejected[0].2.contains("'beta'"), "{}", rejected[0].2);
}

#[test]
fn host_settings_reach_the_factory() {
    let plugin = Plugin::create(&[("vel.resource_id", "node-1")]);
    assert_eq!(plugin.read("resource").as_deref(), Some("node-1"));
}

#[test]
fn plugin_logs_through_the_host_callback() {
    let lines: LogLines = Mutex::new(Vec::new());
    let host = host_settings(
        &[],
        Some(capture_log),
        &lines as *const LogLines as *mut c_void,
    );
    let mut error = vec![0 as c_char; 64];
    let table =
        unsafe { vel_plugin_create_binding_provider(&host.raw, error.as_mut_ptr(), error.len()) };
    assert!(!table.is_null());
    unsafe { vel_plugin_destroy_binding_provider(table) };

    let lines = lines.lock().unwrap();
    assert_eq!(
        lines.as_slice(),
        [(
            abi::LOG_INFO,
            "created".to_string(),
            "test provider created".to_string()
        )]
    );
}

#[test]
fn factory_error_is_returned_in_the_buffer() {
    let (table, error) = try_create(&[("factory", "fail")], 512);
    assert!(table.is_null());
    assert_eq!(error, "no source configured");
}

#[test]
fn empty_factory_error_still_gets_a_message() {
    let (table, error) = try_create(&[("factory", "empty-error")], 512);
    assert!(table.is_null());
    assert_eq!(error, "plugin factory returned no provider");
}

#[test]
fn factory_panic_is_contained_and_reported() {
    let (table, error) = try_create(&[("factory", "panic")], 512);
    assert!(table.is_null());
    assert!(error.contains("factory exploded"), "{error}");
}

#[test]
fn error_message_is_truncated_to_the_buffer() {
    let (table, error) = try_create(&[("factory", "fail")], 8);
    assert!(table.is_null());
    assert_eq!(error, "no sour");
}

#[test]
fn null_settings_are_accepted() {
    let mut error = vec![0 as c_char; 64];
    let table = unsafe {
        vel_plugin_create_binding_provider(std::ptr::null(), error.as_mut_ptr(), error.len())
    };
    assert!(!table.is_null());
    unsafe { vel_plugin_destroy_binding_provider(table) };
}

#[test]
fn null_settings_entry_is_rejected() {
    let entries = [VelKeyValue {
        key: std::ptr::null(),
        value: std::ptr::null(),
    }];
    let raw = VelPluginSettings {
        count: 1,
        entries: entries.as_ptr(),
        log: None,
        log_user: std::ptr::null_mut(),
    };
    let mut error = vec![0 as c_char; 64];
    let table =
        unsafe { vel_plugin_create_binding_provider(&raw, error.as_mut_ptr(), error.len()) };
    assert!(table.is_null());
    assert_eq!(c_text(&error), "plugin settings contain a NULL entry");
}

#[test]
fn start_success_returns_zero() {
    assert_eq!(Plugin::create(&[]).start().0, 0);
}

#[test]
fn start_failure_returns_the_code_and_message() {
    let plugin = Plugin::create(&[("mode", "start-error")]);
    assert_eq!(
        plugin.start(),
        (ERR_SOURCE_UNAVAILABLE, "source not up".to_string())
    );
}

#[test]
fn start_failure_without_a_code_becomes_internal_error() {
    let plugin = Plugin::create(&[("mode", "start-error-zero")]);
    assert_eq!(plugin.start(), (ERR_INTERNAL, "no code given".to_string()));
}

#[test]
fn start_panic_is_contained() {
    let plugin = Plugin::create(&[("mode", "panic-start")]);
    let (code, message) = plugin.start();
    assert_eq!(code, ERR_INTERNAL);
    assert!(message.contains("start exploded"), "{message}");
}

#[test]
fn panics_in_field_access_do_not_cross_the_boundary() {
    let reading = Plugin::create(&[("mode", "panic-read")]);
    assert_eq!(reading.read("alpha"), None);

    let naming = Plugin::create(&[("mode", "panic-names")]);
    assert_eq!(naming.field_count(), 0);
    assert!(naming.names().is_empty());
}

#[test]
fn a_panic_is_reported_through_the_host_logger() {
    let lines: LogLines = Mutex::new(Vec::new());
    let reading = Plugin::create_logged(&[("mode", "panic-read")], &lines);
    assert_eq!(reading.read("alpha"), None);
    let cycling = Plugin::create_logged(&[("mode", "panic-cycle")], &lines);
    let t = cycling.table();
    assert_eq!(unsafe { (t.begin_cycle)(t.ctx) }, abi::BEGIN_CYCLE_FAILED);

    let lines = lines.lock().unwrap();
    let panics: Vec<_> = lines
        .iter()
        .filter(|(level, event, _)| *level == abi::LOG_ERROR && event == "plugin_panic")
        .map(|(_, _, message)| message.as_str())
        .collect();
    assert_eq!(
        panics,
        [
            "panic in read_field(): read_field exploded",
            "panic in begin_cycle(): begin_cycle exploded"
        ]
    );
}

#[test]
fn a_panic_in_begin_cycle_is_a_failure_not_an_empty_queue() {
    let plugin = Plugin::create(&[("mode", "panic-cycle")]);
    let t = plugin.table();
    assert_eq!(unsafe { (t.begin_cycle)(t.ctx) }, abi::BEGIN_CYCLE_FAILED);
    // It is reported once per panic, and every further panic is reported again.
    assert_eq!(unsafe { (t.begin_cycle)(t.ctx) }, abi::BEGIN_CYCLE_FAILED);
}

#[test]
fn a_panic_in_read_field_is_reported_by_the_next_begin_cycle() {
    let plugin = Plugin::create(&[("mode", "panic-read")]);
    let t = plugin.table();
    assert_eq!(
        unsafe { (t.begin_cycle)(t.ctx) },
        1,
        "healthy before the panic"
    );

    assert_eq!(plugin.read("alpha"), None);
    assert_eq!(unsafe { (t.begin_cycle)(t.ctx) }, abi::BEGIN_CYCLE_FAILED);
    assert_eq!(
        unsafe { (t.begin_cycle)(t.ctx) },
        1,
        "one panic is reported once"
    );
}

/// Set in the child process that provokes the fatal `stop` panic.
const STOP_PANIC_CHILD: &str = "VEL_SDK_TEST_STOP_PANIC_CHILD";

#[test]
fn a_panic_in_stop_aborts_instead_of_letting_the_host_unload() {
    if std::env::var_os(STOP_PANIC_CHILD).is_some() {
        let plugin = Plugin::create(&[("mode", "panic-stop")]);
        let t = plugin.table();
        unsafe { (t.stop)(t.ctx) };
        // Only reached if the SDK swallowed the panic, which is the bug under test.
        std::process::exit(0);
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::a_panic_in_stop_aborts_instead_of_letting_the_host_unload",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(STOP_PANIC_CHILD, "1")
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "the process survived a stop panic"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(output.status.signal(), Some(6), "expected SIGABRT");
    }
}

#[test]
fn event_driven_provider_calls_the_host_callback() {
    let count = AtomicUsize::new(0);
    let plugin = Plugin::create(&[("probe", "subscribe-test")]);
    let t = plugin.table();
    let registered = unsafe {
        (t.subscribe)(
            t.ctx,
            Some(count_update),
            &count as *const AtomicUsize as *mut c_void,
        )
    };
    assert_eq!(registered, 1);

    probe("subscribe-test").fire();
    assert_eq!(count.load(Ordering::SeqCst), 1);

    let removed = unsafe { (t.subscribe)(t.ctx, None, std::ptr::null_mut()) };
    assert_eq!(removed, 0);
    probe("subscribe-test").fire();
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn pull_only_provider_reports_zero_and_drops_the_callback() {
    let count = AtomicUsize::new(0);
    let plugin = Plugin::create(&[("probe", "pull-only-test"), ("pull_only", "true")]);
    let t = plugin.table();
    let registered = unsafe {
        (t.subscribe)(
            t.ctx,
            Some(count_update),
            &count as *const AtomicUsize as *mut c_void,
        )
    };
    assert_eq!(registered, 0);

    probe("pull-only-test").fire();
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn cycle_and_counter_calls_are_forwarded() {
    let plugin = Plugin::create(&[]);
    let t = plugin.table();
    unsafe {
        assert_eq!((t.begin_cycle)(t.ctx), 1);
        assert_eq!((t.has_pending)(t.ctx), 1);
        assert_eq!((t.take_dropped_events)(t.ctx), 3);
        assert_eq!((t.received_events)(t.ctx), 7);
    }
}

#[test]
fn destroy_drops_the_provider_without_stopping_it_again() {
    let observed = probe("destroy-test");
    let plugin = Plugin::create(&[("probe", "destroy-test")]);
    assert!(!observed.dropped.load(Ordering::SeqCst));
    {
        let t = plugin.table();
        unsafe { (t.stop)(t.ctx) };
    }
    assert_eq!(observed.stopped.load(Ordering::SeqCst), 1);

    drop(plugin);
    assert_eq!(
        observed.stopped.load(Ordering::SeqCst),
        1,
        "destroy must not call stop again: the host owns stop"
    );
    assert!(observed.dropped.load(Ordering::SeqCst));
}

#[test]
fn destroy_and_free_accept_null() {
    unsafe { vel_plugin_destroy_binding_provider(std::ptr::null_mut()) };
    let plugin = Plugin::create(&[]);
    unsafe { (plugin.table().free_string)(std::ptr::null_mut()) };
}

#[test]
fn settings_lookup_helpers() {
    let settings = Settings::new(
        BTreeMap::from([("a".to_string(), "1".to_string())]),
        Logger::disabled(),
    );
    assert_eq!(settings.get("a"), Some("1"));
    assert_eq!(settings.get("b"), None);
    assert_eq!(settings.get_or("b", "fallback"), "fallback");
    assert_eq!(settings.iter().collect::<Vec<_>>(), [("a", "1")]);
}
