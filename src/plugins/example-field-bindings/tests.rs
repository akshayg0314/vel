// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str, content: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("vel-example-plugin-{}-{name}", std::process::id()));
        std::fs::write(&path, content).unwrap();
        Self(path)
    }

    /// Replace the file atomically so a polling reader never sees a half-written file.
    fn write(&self, content: &str) {
        let staging = self.0.with_extension("new");
        std::fs::write(&staging, content).unwrap();
        std::fs::rename(&staging, &self.0).unwrap();
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn settings(pairs: &[(&str, &str)]) -> Settings {
    let values = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect::<BTreeMap<_, _>>();
    Settings::new(values, Logger::disabled())
}

fn provider(pairs: &[(&str, &str)]) -> Box<dyn FieldBindingProvider> {
    create(&settings(pairs)).unwrap_or_else(|e| panic!("create failed: {e}"))
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn factory_rejects_bad_settings() {
    for (pairs, expected) in [
        (vec![("fields", "a")], "'file' is required"),
        (vec![("file", "/x")], "'fields' is required"),
        (vec![("file", "/x"), ("fields", " , ")], "lists no field"),
        (
            vec![("file", "/x"), ("fields", "a"), ("mode", "poll")],
            "'pull' or 'push'",
        ),
        (
            vec![("file", "/x"), ("fields", "a"), ("poll_ms", "soon")],
            "invalid value",
        ),
    ] {
        let Err(error) = create(&settings(&pairs)) else {
            panic!("expected an error for {pairs:?}")
        };
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn start_reports_an_unreadable_source() {
    let provider = provider(&[("file", "/nonexistent/vel-source"), ("fields", "a")]);
    let error = provider.start().unwrap_err();
    assert_eq!(error.code, vel_plugin_sdk::ERR_SOURCE_UNAVAILABLE);
}

#[test]
fn pull_mode_reads_the_file_on_every_cycle() {
    let file = TempFile::new("pull", "# comment\npower = ON\nhealth=OK\nignored=1\n");
    let provider = provider(&[("file", file.path()), ("fields", "power, health, absent")]);
    assert_eq!(provider.field_names(), ["power", "health", "absent"]);
    assert!(!provider.subscribe(Some(Box::new(|| {}))));
    provider.start().unwrap();

    assert!(provider.begin_cycle());
    assert_eq!(provider.read_field("power").as_deref(), Some("ON"));
    assert_eq!(provider.read_field("health").as_deref(), Some("OK"));
    assert_eq!(provider.read_field("absent"), None);
    assert_eq!(provider.read_field("ignored"), None);

    file.write("power=OFF\n");
    assert!(provider.begin_cycle());
    assert_eq!(provider.read_field("power").as_deref(), Some("OFF"));
    assert_eq!(provider.read_field("health"), None);
}

#[test]
fn pull_mode_reports_a_vanished_source_as_missing_fields() {
    let file = TempFile::new("vanish", "power=ON\n");
    let provider = provider(&[("file", file.path()), ("fields", "power")]);
    provider.start().unwrap();
    assert!(provider.begin_cycle());
    assert_eq!(provider.read_field("power").as_deref(), Some("ON"));

    std::fs::remove_file(file.path()).unwrap();
    assert!(provider.begin_cycle());
    assert_eq!(provider.read_field("power"), None);
}

#[test]
fn push_mode_queues_one_snapshot_per_change_and_notifies() {
    let file = TempFile::new("push", "power=ON\n");
    let provider = provider(&[
        ("file", file.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
    ]);

    let notified = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notified);
    assert!(provider.subscribe(Some(Box::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }))));
    assert!(!provider.begin_cycle(), "nothing is pending before start");
    provider.start().unwrap();

    wait_for("the first snapshot", || provider.has_pending());
    assert_eq!(notified.load(Ordering::SeqCst), 1);

    file.write("power=OFF\n");
    wait_for("the second snapshot", || provider.received_events() == 2);

    assert!(provider.begin_cycle());
    assert_eq!(provider.read_field("power").as_deref(), Some("ON"));
    assert!(provider.begin_cycle());
    assert_eq!(provider.read_field("power").as_deref(), Some("OFF"));
    assert!(!provider.begin_cycle());
    assert!(!provider.has_pending());

    provider.stop();
    assert_eq!(notified.load(Ordering::SeqCst), 2);
}

#[test]
fn push_mode_counts_events_dropped_when_the_queue_is_full() {
    let file = TempFile::new("drop", "power=0\n");
    let provider = provider(&[
        ("file", file.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
        ("vel.input_queue_depth", "1"),
    ]);
    provider.start().unwrap();
    wait_for("the first snapshot", || provider.has_pending());

    file.write("power=1\n");
    wait_for("a dropped event", || provider.take_dropped_events() > 0);
    assert_eq!(provider.received_events(), 1);
    provider.stop();
}

#[test]
fn stop_is_idempotent_and_ends_the_worker() {
    let file = TempFile::new("stop", "power=ON\n");
    let provider = provider(&[
        ("file", file.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
    ]);
    provider.start().unwrap();
    provider.stop();
    provider.stop();

    let received = provider.received_events();
    file.write("power=OFF\n");
    thread::sleep(Duration::from_millis(30));
    assert_eq!(provider.received_events(), received);
}

#[test]
fn failed_start_cleanup_stop_keeps_the_handler_for_the_retry() {
    // The host registers its handler once, then on a failed start calls stop and retries.
    let file = TempFile::new("retry", "power=ON\n");
    let provider = provider(&[
        ("file", file.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
    ]);
    let notified = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notified);
    assert!(provider.subscribe(Some(Box::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }))));

    std::fs::remove_file(file.path()).unwrap();
    assert!(provider.start().is_err());
    provider.stop();

    file.write("power=ON\n");
    provider.start().unwrap();
    wait_for("a notification after the retry", || {
        notified.load(Ordering::SeqCst) >= 1
    });
    provider.stop();
}

#[test]
fn stop_discards_events_of_the_ended_run() {
    let file = TempFile::new("restart", "power=ON\n");
    let provider = provider(&[
        ("file", file.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
    ]);
    provider.start().unwrap();
    wait_for("the first snapshot", || provider.has_pending());
    provider.stop();
    assert!(!provider.has_pending());
}

#[test]
fn a_panicking_handler_does_not_stop_event_delivery() {
    let file = TempFile::new("panic", "power=0\n");
    let provider = provider(&[
        ("file", file.path()),
        ("fields", "power"),
        ("mode", "push"),
        ("poll_ms", "5"),
    ]);
    assert!(provider.subscribe(Some(Box::new(|| panic!("handler failure")))));
    provider.start().unwrap();
    wait_for("the first snapshot", || provider.received_events() == 1);

    file.write("power=1\n");
    wait_for("a snapshot after the panic", || {
        provider.received_events() == 2
    });
    provider.stop();
}
