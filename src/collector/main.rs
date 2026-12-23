// Copyright (c) 2026 Contributors to the Eclipse Foundation
//
// SPDX-License-Identifier: Apache-2.0

//! `vel_collector`: host process of one VEL source collector.
//!
//! Loads a `VehicleEvidenceCollector` config, builds the `SCoreCollector` (resolving the field
//! binding plugin through the `PluginLoader`), waits for the source to come up, then runs the
//! collection loop. Each raw state record is logged as one structured `stage=EMIT` line; the
//! downstream pipeline (schema validation, normalization, publication) attaches at that point.
//!
//! ```text
//! vel_collector --config <collector.yaml> [--plugin-dir <dir>] [--resource-id ID]
//!               [--setting KEY=VALUE]... [--parameter KEY=VALUE]...
//!               [--trigger periodic|event|on_demand] [--period-secs N]
//!               [--wait-secs N] [--run-secs N] [--health-secs N]
//! ```
//!
//! `--setting` adds or overrides a `plugin.settings` entry that is handed to the binding plugin
//! (for example `KEY=/path/to/file`). `--parameter` adds or overrides a `spec.parameters` entry.
//! `--resource-id` overrides `spec.resourceId` of the config. `--plugin-dir` is required only when
//! the config selects a binding plugin (`kind: plugin`); the `generic` provider loads no library.
//!
//! `--trigger` is the `collection_trigger` input of the collector interface. `event` collects when
//! the source pushes an event, `periodic` collects every `--period-secs` (default 1), `on_demand`
//! runs one collection cycle and stops. Omitted, it is `event` for a source that pushes events
//! and `periodic` for a pull-only source. `event` on a pull-only source is rejected.
//!
//! Exit codes: 0 normal stop, 1 configuration error, 2 the source never became available,
//! 3 the collector reached the ERROR state, 4 the single `on_demand` collection failed,
//! 64 bad command line.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use vel_collector::config::{CollectorConfig, ProviderKind};
use vel_collector::logging::init_logging;
use vel_collector::types::{CollectionTrigger, CollectorLifecycleState, RawStateRecord};
use vel_collector::{SCoreCollector, SourceCollector};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Most events collected before the loop looks at shutdown, run limit and health again.
const MAX_EVENTS_PER_ROUND: usize = 256;

extern "C" fn on_signal(_signal: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

struct Args {
    config: PathBuf,
    plugin_dir: Option<PathBuf>,
    resource_id: Option<String>,
    settings: Vec<(String, String)>,
    trigger: Option<CollectionTrigger>,
    period: Duration,
    wait: Duration,
    run: Option<Duration>,
    health_period: Duration,
    parameters: Vec<(String, String)>,
}

fn parse_trigger(text: &str) -> Result<CollectionTrigger, String> {
    match text {
        "periodic" => Ok(CollectionTrigger::Periodic),
        "event" => Ok(CollectionTrigger::Event),
        "on_demand" => Ok(CollectionTrigger::OnDemand),
        other => Err(format!(
            "--trigger must be periodic, event or on_demand, got '{other}'"
        )),
    }
}

fn parse_args() -> Result<Args, String> {
    let mut config = None;
    let mut plugin_dir = None;
    let mut resource_id = None;
    let mut settings = Vec::new();
    let mut trigger = None;
    let mut period = Duration::from_secs(1);
    let mut wait = Duration::from_secs(60);
    let mut run = None;
    let mut health_period = Duration::from_secs(5);
    let mut parameters = Vec::new();

    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        let secs = |name: &str, text: String| {
            text.parse::<u64>()
                .map(Duration::from_secs)
                .map_err(|_| format!("{name} needs a whole number of seconds, got '{text}'"))
        };
        match flag.as_str() {
            "--config" => config = Some(PathBuf::from(value("--config")?)),
            "--plugin-dir" => plugin_dir = Some(PathBuf::from(value("--plugin-dir")?)),
            "--resource-id" => resource_id = Some(value("--resource-id")?),
            "--setting" => {
                let pair = value("--setting")?;
                let (key, val) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("--setting needs KEY=VALUE, got '{pair}'"))?;
                settings.push((key.to_string(), val.to_string()));
            }
            "--trigger" => trigger = Some(parse_trigger(&value("--trigger")?)?),
            "--period-secs" => {
                period = secs("--period-secs", value("--period-secs")?)?.max(Duration::from_secs(1))
            }
            "--wait-secs" => wait = secs("--wait-secs", value("--wait-secs")?)?,
            "--run-secs" => {
                run = Some(secs("--run-secs", value("--run-secs")?)?).filter(|d| !d.is_zero())
            }
            "--health-secs" => {
                health_period =
                    secs("--health-secs", value("--health-secs")?)?.max(Duration::from_secs(1))
            }
            "--parameter" => {
                let pair = value("--parameter")?;
                let (key, val) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("--parameter needs KEY=VALUE, got '{pair}'"))?;
                parameters.push((key.to_string(), val.to_string()));
            }
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Args {
        config: config.ok_or("--config is required")?,
        plugin_dir,
        resource_id,
        settings,
        trigger,
        period,
        wait,
        run,
        health_period,
        parameters,
    })
}

const USAGE: &str =
    "usage: vel_collector --config <collector.yaml> [--plugin-dir <dir>] [--resource-id ID] \
[--setting KEY=VALUE]... [--trigger periodic|event|on_demand] [--period-secs N] \
[--wait-secs N] [--run-secs N] [--health-secs N] [--parameter KEY=VALUE]...";

fn emit(record: &RawStateRecord) {
    // The collector is module-independent: it does not know which fields a source provides, so it logs
    // the message id (every source supplies one) and then all raw fields as they were collected.
    let msg_id = record
        .fields
        .get("message_id")
        .map(String::as_str)
        .unwrap_or("-");
    let all = record
        .fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",");
    tracing::info!(
        stage = "EMIT",
        event = "raw_state_record",
        msg_id = msg_id,
        schema = %record.schema_name,
        fields = %all,
        "raw state record collected"
    );
}

/// Run one collection cycle and log its records. `false` if the cycle failed.
fn collect_and_emit(collector: &mut SCoreCollector, emitted: &mut u64) -> bool {
    match collector.collect() {
        Ok(records) => {
            for record in &records {
                emit(record);
                *emitted += 1;
            }
            true
        }
        Err(error) => {
            tracing::error!(stage = "COLLECT", event = "collect_failed", category = %error.category, reason = %error.message, "collection cycle failed");
            false
        }
    }
}

fn main() -> ExitCode {
    init_logging();
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("error: {message}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(if message.is_empty() { 0 } else { 64 });
        }
    };

    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as libc::sighandler_t);
    }

    let mut config = match CollectorConfig::load(&args.config) {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(stage = "CONFIG", event = "config_load_failed", reason = %error.message, "cannot load the collector config");
            return ExitCode::from(1);
        }
    };
    if let Some(resource_id) = args.resource_id {
        config.spec.resource_id = Some(resource_id);
    }
    if let Some(plugin) = config.spec.field_binding_provider.plugin.as_mut() {
        for (key, value) in &args.settings {
            plugin
                .settings
                .insert(key.clone(), serde_yaml::Value::String(value.clone()));
        }
    } else if !args.settings.is_empty() {
        tracing::warn!(
            stage = "CONFIG",
            event = "settings_ignored",
            "--setting given but the config selects no plugin"
        );
    }

    for (key, value) in &args.parameters {
        config
            .spec
            .parameters
            .get_or_insert_with(std::collections::BTreeMap::new)
            .insert(key.clone(), value.clone());
    }

    let plugin_dir = match (args.plugin_dir, config.spec.field_binding_provider.kind) {
        (Some(dir), _) => dir,
        // The generic provider never opens a library, so the directory is not used.
        (None, ProviderKind::Generic) => PathBuf::new(),
        (None, ProviderKind::Plugin) => {
            eprintln!(
                "error: --plugin-dir is required because the config selects a binding plugin"
            );
            eprintln!("{USAGE}");
            return ExitCode::from(64);
        }
    };
    let mut collector = match SCoreCollector::from_config(&config, &args.config, &plugin_dir) {
        Ok(collector) => collector,
        Err(error) => {
            tracing::error!(stage = "CONFIG", event = "collector_build_failed", category = %error.category, reason = %error.message, "cannot build the collector");
            return ExitCode::from(1);
        }
    };

    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    let notifier = Arc::clone(&wake);
    let push = collector.subscribe(Arc::new(move || {
        if let Ok(mut pending) = notifier.0.lock() {
            *pending = true;
            notifier.1.notify_one();
        }
    }));

    let trigger = match args.trigger {
        Some(CollectionTrigger::Event) if !push => {
            tracing::error!(
                stage = "CONFIG",
                event = "trigger_not_supported",
                "--trigger event needs a source that pushes events; use periodic or on_demand"
            );
            return ExitCode::from(1);
        }
        Some(trigger) => trigger,
        None if push => CollectionTrigger::Event,
        None => CollectionTrigger::Periodic,
    };
    collector.core_mut().set_trigger(trigger);

    // The source may start after this process (start-before-daemon): keep trying until the wait expires.
    let deadline = Instant::now() + args.wait;
    loop {
        match collector.activate() {
            Ok(()) => break,
            Err(error) => {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    tracing::info!(
                        stage = "LIFECYCLE",
                        event = "stopped_before_activation",
                        "stop requested while waiting for the source"
                    );
                    return ExitCode::SUCCESS;
                }
                if !error.category.is_recoverable() || Instant::now() >= deadline {
                    tracing::error!(stage = "LIFECYCLE", event = "activation_failed", category = %error.category, reason = %error.message, "collector could not be activated");
                    return ExitCode::from(2);
                }
                tracing::warn!(
                    stage = "LIFECYCLE",
                    event = "waiting_for_source",
                    remaining_secs = deadline.saturating_duration_since(Instant::now()).as_secs(),
                    "source not available yet; retrying"
                );
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    tracing::info!(
        stage = "LIFECYCLE", event = "collector_running", collector_id = collector.collector_id(), source_ref = collector.source_ref(),
        trigger = %trigger, "collection loop started"
    );

    let started = Instant::now();
    let mut next_health = Instant::now() + args.health_period;
    let mut next_collect = Instant::now();
    let mut emitted: u64 = 0;
    let mut exit = ExitCode::SUCCESS;
    while !SHUTDOWN.load(Ordering::Relaxed) && args.run.is_none_or(|run| started.elapsed() < run) {
        match trigger {
            CollectionTrigger::Event => {
                {
                    let (lock, cvar) = &*wake;
                    if let Ok(pending) = lock.lock() {
                        if let Ok((mut pending, _)) =
                            cvar.wait_timeout_while(pending, Duration::from_millis(200), |p| !*p)
                        {
                            *pending = false;
                        }
                    }
                }
                collector.report_dropped_events();
                // Bounded per round so a flood of events cannot starve the shutdown check, the
                // run limit and the health heartbeat.
                let mut round = 0;
                while round < MAX_EVENTS_PER_ROUND
                    && !SHUTDOWN.load(Ordering::Relaxed)
                    && collector.has_pending()
                {
                    if !collect_and_emit(&mut collector, &mut emitted) {
                        break;
                    }
                    round += 1;
                }
            }
            CollectionTrigger::Periodic => {
                collector.report_dropped_events();
                let now = Instant::now();
                if now >= next_collect {
                    collect_and_emit(&mut collector, &mut emitted);
                    next_collect = Instant::now() + args.period;
                }
                std::thread::sleep(
                    next_collect
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(200)),
                );
            }
            CollectionTrigger::OnDemand => {
                if !collect_and_emit(&mut collector, &mut emitted) {
                    exit = ExitCode::from(4);
                }
                break;
            }
        }
        if collector.state() == CollectorLifecycleState::Error {
            tracing::error!(
                stage = "LIFECYCLE",
                event = "collector_failed",
                collector_id = collector.collector_id(),
                "collector reached the ERROR state; stopping"
            );
            exit = ExitCode::from(3);
            break;
        }
        if Instant::now() >= next_health {
            let health = collector.health_probe();
            tracing::info!(
                stage = "HEALTH", event = "heartbeat", collector_id = collector.collector_id(), state = %health.state,
                collections = health.collection_count, errors = health.error_count,
                last_error = health.last_error.as_deref().unwrap_or(""), uptime_secs = health.uptime_seconds, "collector health"
            );
            next_health = Instant::now() + args.health_period;
        }
    }

    // Events dropped since the last loop pass (and any in on_demand mode) would otherwise go unreported.
    collector.report_dropped_events();
    let events = collector.received_events();
    if let Err(error) = collector.terminate() {
        tracing::warn!(stage = "LIFECYCLE", event = "terminate_failed", reason = %error.message, "terminate reported an error");
    }
    let health = collector.health_probe();
    tracing::info!(
        stage = "HEALTH", event = "shutdown_summary", collector_id = collector.collector_id(), source_events = events,
        raw_records_emitted = emitted, collections = health.collection_count, errors = health.error_count, state = %health.state,
        "collector stopped"
    );
    exit
}
