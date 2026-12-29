// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Loads the Rust reference plugin (`src/plugins/example-field-bindings`) through the real
//! `PluginLoader`, which proves that a plugin built with `vel-plugin-sdk` satisfies the C ABI
//! the VEL core expects.
//!
//! The shared library is taken from `VEL_EXAMPLE_PLUGIN` (set by the Bazel target) or, under
//! Cargo, from `cargo build --package vel-example-field-bindings`, which the test runs itself
//! and which reports the artifact path. That works from a clean workspace and does not depend
//! on where Cargo puts the test binary.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_yaml::Value;
use vel_collector::config::{PluginSpec, ProviderKind, ProviderSpec};
use vel_collector::plugin_loader::{update_handler, HostSettings, PluginLoader};
use vel_collector::provider::StateFieldBindingProvider;

const LIBRARY: &str = "libvel_example_field_bindings.so";

/// Ask Cargo to build the reference plugin and return the `cdylib` it reports. Cargo is the
/// only reliable source for the path: where the test binary lives relative to the artifact
/// depends on the Cargo version and on `target-dir`/`build-dir` settings, and `cargo test`
/// alone does not build a `cdylib` dependency. Building here also works from a clean workspace
/// and is a no-op when the library is up to date.
fn build_with_cargo() -> PathBuf {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = std::process::Command::new(cargo)
        .args([
            "build",
            "--package",
            "vel-example-field-bindings",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(option_env!("CARGO_MANIFEST_DIR").unwrap_or("."))
        .stderr(std::process::Stdio::inherit())
        .output()
        .expect("run cargo to build the reference plugin");
    assert!(
        output.status.success(),
        "`cargo build --package vel-example-field-bindings` failed; set VEL_EXAMPLE_PLUGIN to a \
         prebuilt library to skip the build"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter(|line| {
            line.contains("\"reason\":\"compiler-artifact\"")
                && line.contains("\"name\":\"vel_example_field_bindings\"")
        })
        .filter_map(|line| {
            let list = line.split_once("\"filenames\":[")?.1.split_once(']')?.0;
            list.split('"')
                .find(|name| name.ends_with(".so") || name.ends_with(".dylib"))
                .map(PathBuf::from)
        })
        .next_back()
        .expect("cargo did not report a shared library for vel-example-field-bindings")
}

fn plugin_path() -> PathBuf {
    if let Ok(path) = std::env::var("VEL_EXAMPLE_PLUGIN") {
        return PathBuf::from(path);
    }
    build_with_cargo()
}

/// A loader whose plugin directory holds a private copy of the library. Bazel exposes runfiles
/// as symlinks, which the loader's directory confinement check would reject.
fn loader() -> PluginLoader {
    // Copied once: overwriting a library that another test has mapped would crash it.
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("vel-plugin-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("plugin directory");
        std::fs::copy(plugin_path(), dir.join(LIBRARY)).expect("copy plugin library");
        dir
    });
    PluginLoader::new(dir)
}

fn spec(settings: &[(&str, &str)]) -> ProviderSpec {
    ProviderSpec {
        kind: ProviderKind::Plugin,
        plugin: Some(PluginSpec {
            library: LIBRARY.to_string(),
            abi_version: vel_plugin_abi::ABI_VERSION,
            entry_point: vel_plugin_abi::SYMBOL_CREATE_DEFAULT.to_string(),
            settings: settings
                .iter()
                .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect::<BTreeMap<_, _>>(),
        }),
        settings: BTreeMap::new(),
    }
}

fn host() -> HostSettings {
    HostSettings {
        collector_id: "example-collector".into(),
        source_ref: "example-source".into(),
        resource_id: "node-1".into(),
        input_queue_depth: 8,
        read_timeout_ms: 1000,
    }
}

fn load(settings: &[(&str, &str)]) -> Box<dyn StateFieldBindingProvider> {
    loader()
        .load(&spec(settings), &host())
        .unwrap_or_else(|e| panic!("load failed: {e}"))
}

struct SourceFile(PathBuf);

impl SourceFile {
    fn new(name: &str, content: &str) -> Self {
        let file = Self(
            std::env::temp_dir().join(format!("vel-loader-test-{}-{name}", std::process::id())),
        );
        file.write(content);
        file
    }

    fn write(&self, content: &str) {
        let staging = self.0.with_extension("new");
        std::fs::write(&staging, content).unwrap();
        std::fs::rename(&staging, &self.0).unwrap();
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for SourceFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn pull_plugin_loads_and_serves_raw_values() {
    let source = SourceFile::new("pull", "power=ON\nhealth=OK\n");
    let mut provider = load(&[("file", source.path()), ("fields", "power,health")]);

    assert_eq!(provider.field_names(), ["power", "health"]);
    assert!(
        !provider.subscribe(update_handler(|| {})),
        "pull-only plugin must report no push path"
    );
    provider.start().expect("start");

    assert!(provider.begin_cycle().expect("cycle"));
    assert_eq!(provider.read_field("power").as_deref(), Some("ON"));
    assert_eq!(provider.read_field("health").as_deref(), Some("OK"));

    source.write("power=OFF\nhealth=OK\n");
    assert!(provider.begin_cycle().expect("cycle"));
    assert_eq!(provider.read_field("power").as_deref(), Some("OFF"));
    provider.stop();
}

#[test]
fn push_plugin_delivers_events_through_the_host_callback() {
    let source = SourceFile::new("push", "power=ON\n");
    let mut provider = load(&[
        ("file", source.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
    ]);

    let notified = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notified);
    assert!(provider.subscribe(update_handler(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })));
    provider.start().expect("start");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !provider.has_pending() {
        assert!(Instant::now() < deadline, "no event arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(notified.load(Ordering::SeqCst) >= 1);
    assert!(provider.begin_cycle().expect("cycle"));
    assert_eq!(provider.read_field("power").as_deref(), Some("ON"));
    assert_eq!(provider.received_events(), 1);
    assert_eq!(provider.take_dropped_events(), 0);

    loader().unload(provider);
}

#[test]
fn host_settings_and_factory_errors_cross_the_boundary() {
    let error = loader()
        .load(&spec(&[("fields", "power")]), &host())
        .err()
        .expect("missing 'file' must fail");
    assert!(
        error.to_string().contains("setting 'file' is required"),
        "{error}"
    );
}

#[test]
fn start_failure_is_reported_to_the_host() {
    let mut provider = load(&[("file", "/nonexistent/vel-source"), ("fields", "power")]);
    let error = provider
        .start()
        .expect_err("unreadable source must fail start");
    assert_eq!(error.code, vel_plugin_abi::ERR_SOURCE_UNAVAILABLE);
    assert!(
        error.message.contains("/nonexistent/vel-source"),
        "{}",
        error.message
    );
}
