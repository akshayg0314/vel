// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `IStateFieldBindingProvider` (named `StateFieldBindingProvider` in Rust) and the built-in
//! `GenericFieldBindings` (source-collector-interface-design.md Section 3.5).
//!
//! The provider is the one module-neutral interface through which `ConfigDrivenStateMapper`
//! reads field values. It returns RAW native values only (for example `kRunning`); enum
//! conversion is the mapper's job.
//!
//! Consistency contract for push-based sources: every event becomes ONE immutable snapshot.
//! `begin_cycle()` latches the oldest pending snapshot and every `read_field()` of that
//! collection cycle reads from it, so a raw record never mixes two events.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_yaml::Value;

use crate::executor::{self, InFlight, PoolError};
use crate::types::ErrorCategory;

/// Callback a provider invokes (from any thread) when a new snapshot is pending.
pub type UpdateHandler = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderError {
    /// Numeric collector error code (`1001` ... `1999`, Section 5.1).
    pub code: u16,
    pub message: String,
}

impl ProviderError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn category(&self) -> ErrorCategory {
        ErrorCategory::from_code(self.code).unwrap_or(ErrorCategory::InternalError)
    }
}

pub trait StateFieldBindingProvider: Send {
    /// Names of the fields this provider can supply.
    fn field_names(&self) -> Vec<String>;

    /// Raw native value of a field in the latched snapshot; `None` if absent.
    fn read_field(&self, name: &str) -> Option<String>;

    /// Register the push callback. `true` = event-driven path registered, `false` = pull-only
    /// (callback unused). Not an error for a pull-only source.
    fn subscribe(&mut self, on_update: UpdateHandler) -> bool;

    /// Connect to the source. Called once before the first `begin_cycle()`.
    fn start(&mut self) -> Result<(), ProviderError>;

    /// Disconnect from the source.
    fn stop(&mut self);

    /// Latch the oldest pending snapshot. `Ok(false)` if nothing is pending.
    fn begin_cycle(&mut self) -> Result<bool, ProviderError>;

    fn has_pending(&self) -> bool;

    /// Events dropped (input queue full) since the previous call.
    fn take_dropped_events(&mut self) -> u64;

    /// Events accepted into the input queue since start.
    fn received_events(&self) -> u64;
}

/// Most bytes a command source may write per cycle; more is `RESOURCE_EXHAUSTION`.
pub const MAX_COMMAND_OUTPUT_BYTES: u64 = 1024 * 1024;

/// Most bytes a file source may hold; a larger file is `RESOURCE_EXHAUSTION`.
pub const MAX_SOURCE_FILE_BYTES: u64 = 1024 * 1024;

/// Time a file or command source may take per cycle unless `spec.readTimeoutMs` says otherwise.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_millis(5000);

/// Where a [`GenericFieldBindings`] reads its values from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericSource {
    /// A flat YAML or JSON object in a file, re-read on every cycle.
    File { path: PathBuf, timeout: Duration },
    /// An executable run once per cycle; its stdout is a flat YAML or JSON object. It is started
    /// directly (no shell) with an empty environment, and killed when it exceeds `timeout`.
    Command {
        program: PathBuf,
        args: Vec<String>,
        timeout: Duration,
    },
}

impl GenericSource {
    fn describe(&self) -> String {
        match self {
            Self::File { path, .. } => format!("file '{}'", path.display()),
            Self::Command { program, .. } => format!("command '{}'", program.display()),
        }
    }
}

/// Built-in, configuration-driven binding (`kind: generic`). It supports the `file` and
/// `command` transports: the source yields a flat object mapping field names to scalar values,
/// read again on every cycle. An empty `fields` list passes every key through. The binding is
/// pull-only, so `subscribe()` is a no-op that returns `false` and `has_pending()` is `false`;
/// the host decides when to collect (periodic or on demand trigger).
pub struct GenericFieldBindings {
    source: GenericSource,
    fields: Vec<String>,
    snapshot: BTreeMap<String, String>,
    started: bool,
    received: u64,
}

impl GenericFieldBindings {
    /// Binding over a file source.
    pub fn new(path: impl Into<PathBuf>, fields: Vec<String>) -> Self {
        Self::with_source(
            GenericSource::File {
                path: path.into(),
                timeout: DEFAULT_COMMAND_TIMEOUT,
            },
            fields,
        )
    }

    pub fn with_source(source: GenericSource, fields: Vec<String>) -> Self {
        Self {
            source,
            fields,
            snapshot: BTreeMap::new(),
            started: false,
            received: 0,
        }
    }

    fn read_text(&self) -> Result<String, ProviderError> {
        match &self.source {
            GenericSource::File { path, timeout } => read_file_with_timeout(path, *timeout),
            GenericSource::Command {
                program,
                args,
                timeout,
            } => run_command(program, args, *timeout),
        }
    }
}

/// Map a rejected submission to the collector error it stands for.
fn pool_error(what: &str, error: PoolError) -> ProviderError {
    match error {
        PoolError::Saturated => ProviderError::new(
            1007,
            format!("{what} rejected: the blocking-read queue is full"),
        ),
        PoolError::Unavailable => ProviderError::new(
            1999,
            format!("{what} rejected: no blocking-read worker is running"),
        ),
    }
}

/// Read at most [`MAX_SOURCE_FILE_BYTES`] of `path` as UTF-8 text.
fn read_bounded(path: &Path) -> Result<String, ProviderError> {
    let unreadable = |e: std::io::Error| {
        ProviderError::new(
            1002,
            format!("cannot read source file '{}': {e}", path.display()),
        )
    };
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(MAX_SOURCE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_SOURCE_FILE_BYTES {
        return Err(ProviderError::new(
            1007,
            format!(
                "source file '{}' is larger than {MAX_SOURCE_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        ProviderError::new(
            1005,
            format!("source file '{}' is not UTF-8", path.display()),
        )
    })
}

/// Read a file on the file-read pool and wait at most `timeout` for it. The timeout does not
/// cancel the read: a read stuck in the kernel keeps its worker and its path claim until it
/// returns, and meanwhile further reads of that path fail fast with `TIMEOUT` instead of
/// occupying more workers. A full queue fails with `RESOURCE_EXHAUSTION`.
fn read_file_with_timeout(path: &Path, timeout: Duration) -> Result<String, ProviderError> {
    static READS: OnceLock<InFlight<PathBuf>> = OnceLock::new();
    let path = path.to_path_buf();
    let Some(claim) = READS.get_or_init(InFlight::new).try_acquire(path.clone()) else {
        return Err(ProviderError::new(
            1004,
            format!(
                "an earlier read of source file '{}' has not returned yet",
                path.display()
            ),
        ));
    };
    let (sender, receiver) = mpsc::channel();
    let job_path = path.clone();
    executor::file_pool()
        .submit(move || {
            let result = read_bounded(&job_path);
            // Release the path claim before the result is sent, so the next read of this path
            // is not rejected while the earlier one has already finished.
            drop(claim);
            let _ = sender.send(result);
        })
        .map_err(|e| pool_error(&format!("read of source file '{}'", path.display()), e))?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(ProviderError::new(
            1004,
            format!(
                "source file '{}' read did not finish within {} ms",
                path.display(),
                timeout.as_millis()
            ),
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(ProviderError::new(
            1999,
            format!("source file '{}' reader ended unexpectedly", path.display()),
        )),
    }
}

/// Run `program` and return its stdout. Failures map to the Section 5.1 categories: cannot
/// start or non-zero exit is `SOURCE_UNAVAILABLE`, running over `timeout` is `TIMEOUT`, output
/// over [`MAX_COMMAND_OUTPUT_BYTES`] is `RESOURCE_EXHAUSTION`.
fn run_command(
    program: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<String, ProviderError> {
    let shown = program.display();
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ProviderError::new(1002, format!("cannot start command '{shown}': {e}")))?;
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(ProviderError::new(
            1999,
            format!("output of command '{shown}' was not captured"),
        ));
    };

    // Read on a command-pool worker (separate from the file-read pool) so a full pipe never
    // blocks the child while we wait for it, and a command that blocks cannot use up file-read
    // capacity. The reader ends when the child exits or is killed. If a descendant keeps the pipe
    // open, the reader stays blocked, but it only occupies one command worker of a bounded pool,
    // and a saturated pool fails fast with `RESOURCE_EXHAUSTION`.
    let (sender, receiver) = mpsc::channel();
    let submitted = executor::command_pool().submit(move || {
        let mut buffer = Vec::new();
        let result = stdout
            .take(MAX_COMMAND_OUTPUT_BYTES + 1)
            .read_to_end(&mut buffer)
            .map(|_| buffer);
        let _ = sender.send(result);
    });
    if let Err(error) = submitted {
        kill_and_reap(&mut child);
        return Err(pool_error(
            &format!("output reader of command '{shown}'"),
            error,
        ));
    }

    let deadline = Instant::now() + timeout;
    let mut status = None;
    let mut output: Option<std::io::Result<Vec<u8>>> = None;
    loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(done) => status = done,
                Err(e) => {
                    kill_and_reap(&mut child);
                    return Err(ProviderError::new(
                        1002,
                        format!("cannot wait for command '{shown}': {e}"),
                    ));
                }
            }
        }
        if output.is_none() {
            match receiver.try_recv() {
                Ok(result) => output = Some(result),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    kill_and_reap(&mut child);
                    return Err(ProviderError::new(
                        1999,
                        format!("output reader of command '{shown}' ended unexpectedly"),
                    ));
                }
            }
        }
        if let Some(Ok(bytes)) = &output {
            if bytes.len() as u64 > MAX_COMMAND_OUTPUT_BYTES {
                kill_and_reap(&mut child);
                return Err(ProviderError::new(
                    1007,
                    format!("command '{shown}' wrote more than {MAX_COMMAND_OUTPUT_BYTES} bytes"),
                ));
            }
        }
        if status.is_some() && output.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            kill_and_reap(&mut child);
            return Err(ProviderError::new(
                1004,
                format!(
                    "command '{shown}' did not finish within {} ms",
                    timeout.as_millis()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let (Some(status), Some(output)) = (status, output) else {
        return Err(ProviderError::new(
            1999,
            format!("command '{shown}' finished without a result"),
        ));
    };
    if !status.success() {
        return Err(ProviderError::new(
            1002,
            format!("command '{shown}' exited with {status}"),
        ));
    }
    let bytes = output.map_err(|e| {
        ProviderError::new(
            1002,
            format!("cannot read the output of command '{shown}': {e}"),
        )
    })?;
    String::from_utf8(bytes).map_err(|_| {
        ProviderError::new(
            1005,
            format!("command '{shown}' wrote output that is not UTF-8"),
        )
    })
}

fn kill_and_reap(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl StateFieldBindingProvider for GenericFieldBindings {
    fn field_names(&self) -> Vec<String> {
        if self.fields.is_empty() {
            self.snapshot.keys().cloned().collect()
        } else {
            self.fields.clone()
        }
    }

    fn read_field(&self, name: &str) -> Option<String> {
        self.snapshot.get(name).cloned()
    }

    fn subscribe(&mut self, _on_update: UpdateHandler) -> bool {
        false
    }

    fn start(&mut self) -> Result<(), ProviderError> {
        match &self.source {
            GenericSource::File { path, .. } => {
                if !path.exists() {
                    return Err(ProviderError::new(
                        1002,
                        format!("source file '{}' does not exist", path.display()),
                    ));
                }
            }
            GenericSource::Command { program, .. } => {
                if !program.is_absolute() {
                    return Err(ProviderError::new(
                        1001,
                        format!("command '{}' must be an absolute path", program.display()),
                    ));
                }
                if !program.is_file() {
                    return Err(ProviderError::new(
                        1002,
                        format!("command '{}' does not exist", program.display()),
                    ));
                }
            }
        }
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) {
        self.started = false;
    }

    fn begin_cycle(&mut self) -> Result<bool, ProviderError> {
        if !self.started {
            return Err(ProviderError::new(
                1001,
                "generic binding used before start()",
            ));
        }
        let text = self.read_text()?;
        let values: BTreeMap<String, Value> = serde_yaml::from_str(&text).map_err(|e| {
            ProviderError::new(
                1005,
                format!(
                    "{} did not yield a flat object: {e}",
                    self.source.describe()
                ),
            )
        })?;
        self.snapshot = values
            .into_iter()
            .filter(|(name, _)| self.fields.is_empty() || self.fields.contains(name))
            .filter_map(|(name, value)| match value {
                Value::String(s) => Some((name, s)),
                Value::Bool(b) => Some((name, b.to_string())),
                Value::Number(n) => Some((name, n.to_string())),
                _ => None,
            })
            .collect();
        self.received += 1;
        Ok(true)
    }

    fn has_pending(&self) -> bool {
        false
    }

    fn take_dropped_events(&mut self) -> u64 {
        0
    }

    fn received_events(&self) -> u64 {
        self.received
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("vel_provider_{}_{name}", std::process::id()));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn file_source_yields_scalar_fields() {
        let path = temp_file("ok.yaml", "a: 1\nb: text\nc: true\n");
        let mut binding = GenericFieldBindings::new(&path, Vec::new());
        binding.start().unwrap();
        assert!(binding.begin_cycle().unwrap());
        assert_eq!(binding.read_field("a").as_deref(), Some("1"));
        assert_eq!(binding.read_field("b").as_deref(), Some("text"));
        assert_eq!(binding.read_field("c").as_deref(), Some("true"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_file_is_source_unavailable() {
        let mut binding = GenericFieldBindings::new("/nonexistent/vel_state.yaml", Vec::new());
        assert_eq!(binding.start().unwrap_err().code, 1002);
    }

    #[test]
    fn invalid_content_is_schema_violation() {
        let path = temp_file("bad.yaml", "- not\n- an object\n");
        let mut binding = GenericFieldBindings::new(&path, Vec::new());
        binding.start().unwrap();
        assert_eq!(binding.begin_cycle().unwrap_err().code, 1005);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn slow_command_times_out() {
        let source = GenericSource::Command {
            program: PathBuf::from("/bin/sleep"),
            args: vec!["5".to_string()],
            timeout: Duration::from_millis(100),
        };
        let mut binding = GenericFieldBindings::with_source(source, Vec::new());
        binding.start().unwrap();
        assert_eq!(binding.begin_cycle().unwrap_err().code, 1004);
    }

    #[test]
    fn oversized_file_is_resource_exhaustion() {
        let content = "k: ".to_string() + &"x".repeat(MAX_SOURCE_FILE_BYTES as usize);
        let path = temp_file("big.yaml", &content);
        let mut binding = GenericFieldBindings::new(&path, Vec::new());
        binding.start().unwrap();
        assert_eq!(binding.begin_cycle().unwrap_err().code, 1007);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn path_with_unreturned_read_fails_fast() {
        // A FIFO without a writer blocks the open() of the first read.
        let path = std::env::temp_dir().join(format!("vel_provider_{}_fifo", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let made = Command::new("/usr/bin/mkfifo").arg(&path).status();
        if !matches!(made, Ok(status) if status.success()) {
            return;
        }
        let timeout = Duration::from_millis(100);
        let first = read_file_with_timeout(&path, timeout).unwrap_err();
        assert_eq!(first.code, 1004);
        // The first read is still blocked: the second is refused without taking a worker.
        let second = read_file_with_timeout(&path, timeout).unwrap_err();
        assert_eq!(second.code, 1004);
        assert!(second.message.contains("has not returned"));
        // Unblock the stuck reader (it sees EOF) and clean up.
        drop(std::fs::OpenOptions::new().write(true).open(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_before_start_is_configuration_error() {
        let mut binding = GenericFieldBindings::new("/tmp/x.yaml", Vec::new());
        assert_eq!(binding.begin_cycle().unwrap_err().code, 1001);
    }
}
