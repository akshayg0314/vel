// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! Reference field-binding plugin written with `vel-plugin-sdk`.
//!
//! The "module" it binds is a plain `key=value` text file, so the plugin runs anywhere and
//! shows every part of the plugin contract without a vendor SDK. A real plugin replaces
//! `read_snapshot()` with the calls of its own module API and keeps the rest.
//!
//! `fieldBindingProvider.plugin.settings`:
//!
//! | key       | meaning                                                              |
//! |-----------|----------------------------------------------------------------------|
//! | `file`    | path of the source file (required)                                   |
//! | `fields`  | comma separated field names the provider supplies (required)         |
//! | `mode`    | `pull` (default) or `push`                                           |
//! | `poll_ms` | push mode: how often the worker thread checks the file (default 50)  |
//!
//! Host settings used: `vel.input_queue_depth` bounds the push queue.
//!
//! Pull mode: `begin_cycle` reads the file and always returns true; `subscribe` returns false.
//! Push mode: a worker thread turns every change of the file into one snapshot, queues it
//! (counting drops when the queue is full) and calls the host callback; `begin_cycle` latches
//! the oldest queued snapshot. Values are returned raw; enum mapping stays with the VEL core.

use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use vel_plugin_sdk::{
    vel_define_plugin, FieldBindingProvider, Logger, Settings, StartError, UpdateHandler,
};

type Snapshot = HashMap<String, String>;

const DEFAULT_POLL_MS: u64 = 50;
const DEFAULT_QUEUE_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Pull,
    Push,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Snapshot>,
    latched: Snapshot,
}

struct Shared {
    path: PathBuf,
    fields: Vec<String>,
    queue_depth: usize,
    log: Logger,
    state: Mutex<State>,
    handler: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    running: AtomicBool,
    received: AtomicU64,
    dropped: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    /// Read the source once and keep only the configured fields.
    fn read_snapshot(&self) -> std::io::Result<Snapshot> {
        let text = std::fs::read_to_string(&self.path)?;
        let mut snapshot = Snapshot::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                if self.fields.iter().any(|field| field == key) {
                    snapshot.insert(key.to_string(), value.trim().to_string());
                }
            }
        }
        Ok(snapshot)
    }

    /// Queue one snapshot, or count it as dropped when the queue is full, then notify the host.
    fn push_event(&self, snapshot: Snapshot) {
        {
            let mut state = lock(&self.state);
            if state.queue.len() >= self.queue_depth {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            state.queue.push_back(snapshot);
            self.received.fetch_add(1, Ordering::Relaxed);
        }
        // Clone the handler out so no lock is held while the host runs its callback.
        let handler = lock(&self.handler).clone();
        if let Some(handler) = handler {
            handler();
        }
    }

    /// One poll of the source: queue a snapshot when it differs from the last one seen.
    fn poll_once(&self, last_seen: &mut Option<Snapshot>) {
        match self.read_snapshot() {
            Ok(snapshot) if last_seen.as_ref() != Some(&snapshot) => {
                *last_seen = Some(snapshot.clone());
                self.push_event(snapshot);
            }
            Ok(_) => {}
            Err(error) => self.log.warn(
                "source_read_failed",
                &format!("{}: {error}", self.path.display()),
            ),
        }
    }

    /// Worker loop. A panic in one poll (for example in the host callback) is logged and the
    /// loop keeps running, so event delivery never stops silently.
    fn watch(&self, poll: Duration) {
        let mut last_seen: Option<Snapshot> = None;
        while self.running.load(Ordering::Acquire) {
            if catch_unwind(AssertUnwindSafe(|| self.poll_once(&mut last_seen))).is_err() {
                self.log.error(
                    "worker_panicked",
                    "a poll panicked; the worker keeps running",
                );
            }
            thread::sleep(poll);
        }
    }
}

struct FileProvider {
    shared: Arc<Shared>,
    mode: Mode,
    poll: Duration,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl FieldBindingProvider for FileProvider {
    fn field_names(&self) -> Vec<String> {
        self.shared.fields.clone()
    }

    fn read_field(&self, name: &str) -> Option<String> {
        lock(&self.shared.state).latched.get(name).cloned()
    }

    fn subscribe(&self, on_update: Option<UpdateHandler>) -> bool {
        if self.mode == Mode::Pull {
            return false;
        }
        *lock(&self.shared.handler) =
            on_update.map(|handler| Arc::from(handler) as Arc<dyn Fn() + Send + Sync>);
        true
    }

    fn start(&self) -> Result<(), StartError> {
        let path = self.shared.path.display();
        self.shared
            .read_snapshot()
            .map_err(|e| StartError::source_unavailable(format!("{path}: {e}")))?;
        if self.mode == Mode::Push && !self.shared.running.swap(true, Ordering::AcqRel) {
            let shared = Arc::clone(&self.shared);
            let poll = self.poll;
            *lock(&self.worker) = Some(thread::spawn(move || shared.watch(poll)));
        }
        Ok(())
    }

    fn stop(&self) {
        // The host also calls stop to clean up after a failed start and then retries start on
        // the same provider. Its handler is registered once through `subscribe` and is released
        // only by `subscribe(None)`, so stop must keep it. Events queued by a previous run are
        // discarded only when a run actually ended, so a cleanup stop never loses state.
        let was_running = self.shared.running.swap(false, Ordering::AcqRel);
        if let Some(worker) = lock(&self.worker).take() {
            let _ = worker.join();
        }
        if was_running {
            let mut state = lock(&self.shared.state);
            state.queue.clear();
            state.latched.clear();
        }
    }

    fn begin_cycle(&self) -> bool {
        match self.mode {
            Mode::Pull => {
                // A pull source reports true on every cycle; a failed read yields an empty
                // snapshot so the core sees missing fields instead of stale values.
                let snapshot = self.shared.read_snapshot().unwrap_or_else(|error| {
                    self.shared.log.warn(
                        "source_read_failed",
                        &format!("{}: {error}", self.shared.path.display()),
                    );
                    Snapshot::new()
                });
                lock(&self.shared.state).latched = snapshot;
                true
            }
            Mode::Push => {
                let mut state = lock(&self.shared.state);
                match state.queue.pop_front() {
                    Some(snapshot) => {
                        state.latched = snapshot;
                        true
                    }
                    None => false,
                }
            }
        }
    }

    fn has_pending(&self) -> bool {
        !lock(&self.shared.state).queue.is_empty()
    }

    fn take_dropped_events(&self) -> u64 {
        self.shared.dropped.swap(0, Ordering::Relaxed)
    }

    fn received_events(&self) -> u64 {
        self.shared.received.load(Ordering::Relaxed)
    }
}

fn parse<T: std::str::FromStr>(settings: &Settings, key: &str, default: T) -> Result<T, String> {
    match settings.get(key) {
        None => Ok(default),
        Some(text) => text
            .parse()
            .map_err(|_| format!("setting '{key}' has an invalid value '{text}'")),
    }
}

fn create(settings: &Settings) -> Result<Box<dyn FieldBindingProvider>, String> {
    let path = settings.get("file").ok_or("setting 'file' is required")?;
    let fields: Vec<String> = settings
        .get("fields")
        .ok_or("setting 'fields' is required")?
        .split(',')
        .map(|field| field.trim().to_string())
        .filter(|field| !field.is_empty())
        .collect();
    if fields.is_empty() {
        return Err("setting 'fields' lists no field".to_string());
    }
    let mode = match settings.get_or("mode", "pull") {
        "pull" => Mode::Pull,
        "push" => Mode::Push,
        other => {
            return Err(format!(
                "setting 'mode' must be 'pull' or 'push', got '{other}'"
            ))
        }
    };

    let shared = Arc::new(Shared {
        path: PathBuf::from(path),
        fields,
        queue_depth: parse(settings, "vel.input_queue_depth", DEFAULT_QUEUE_DEPTH)?.max(1),
        log: settings.log,
        state: Mutex::new(State::default()),
        handler: Mutex::new(None),
        running: AtomicBool::new(false),
        received: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
    });
    Ok(Box::new(FileProvider {
        shared,
        mode,
        poll: Duration::from_millis(parse(settings, "poll_ms", DEFAULT_POLL_MS)?.max(1)),
        worker: Mutex::new(None),
    }))
}

vel_define_plugin!(create);

#[cfg(test)]
mod tests;
