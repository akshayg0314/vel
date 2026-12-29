# VEL source code

Rust core with C++ or Rust plugins. A collector instance is one collector YAML, one source and one plugin (or the
built-in generic binding). Several modules are collected by running one instance per module.

```
src/
├── common/                      vel-common: types, errors, logging, RawEvidenceSchema
├── collector/                   vel-collector: Evidence Ingestion (source collectors)
│   ├── main.rs                    CLI entrypoint: vel_collector
│   ├── config.rs                  VehicleEvidenceCollector parsing and validation
│   ├── core.rs                    collector runtime core and diagnostics
│   ├── source_collector.rs        SourceCollector trait and event loop contract
│   ├── evidence_sources/          one file per evidence source (score_collector.rs: SCoreCollector)
│   ├── mapper.rs                  schema-driven native-to-evidence mapping
│   ├── provider.rs                StateFieldBindingProvider trait + generic file/command bindings
│   ├── plugin_loader.rs           shared library loading and ABI checks
│   └── lib.rs
├── plugin-abi/                  vel-plugin-abi: C ABI between core and plugins
│   └── include/vel/               plugin_abi.h, plugin_sdk.hpp (C++ SDK)
├── plugin-sdk/                  vel-plugin-sdk: Rust SDK for plugins (trait + vel_define_plugin!)
└── plugins/
    ├── lifecycle-field-bindings/  C++ binding plugin of one S-CORE module (one directory per module)
    └── example-field-bindings/    Rust reference plugin (cdylib) built with vel-plugin-sdk
```

Each crate keeps its sources directly in its folder and uses one file per module. Code needed by more than one
component goes in `common/`, which must not depend on other VEL crates. The repo root has `MODULE.bazel`, `.bazelrc`,
`.bazelversion` and `Cargo.toml`; each package under `src/` has a `BUILD.bazel`.

## Data flow

```
S-CORE module --module API--> lib<module>-field-bindings.so --C ABI--> vel_collector (Rust)
                              (C++ plugin, owns the module API)        PluginLoader -> SCoreCollector
                                                                       -> ConfigDrivenStateMapper -> raw record
```

## Plugins

- **Loaded at runtime with `dlopen`, never linked.** The collector YAML selects it:
  `fieldBindingProvider: {kind: plugin, plugin: {library: plugins/lib<module>-field-bindings.so, abiVersion: 1}}`.
  A new module needs no change and no rebuild of the core (source-collector-interface-design.md, Section 3.6), and the
  Rust core cannot link the C++ `mw::com` anyway.
- **Load steps:** the path must stay inside `--plugin-dir`, every configured value is validated, the library is opened,
  the YAML and plugin `abiVersion` must both be 1, then the factory is called. A failure is a `CONFIGURATION_ERROR` and
  fails only that collector.
- **Boundary:** a C table of function pointers (`VelBindingProviderV1`). No C++ types, exceptions or shared allocator
  cross it; returned strings are freed through `free_string`.
- **Threads:** the module callback thread only builds an immutable snapshot, queues it and wakes the Rust loop. The
  collector thread latches one snapshot per cycle, so a record never mixes two events.
- **Raw values only:** the plugin returns native values; conversion happens once, in `ConfigDrivenStateMapper`, from the
  schema's `conversion` block.
- **Writing a plugin in Rust:** implement `vel_plugin_sdk::FieldBindingProvider`, write one factory
  `fn(&Settings) -> Result<Box<dyn FieldBindingProvider>, String>`, add `vel_define_plugin!(make)` and build the crate
  with `crate-type = ["cdylib"]`. The SDK exports the C symbols and stops panics at the boundary: a panic in a
  call is logged to the host as `plugin_panic`, a value or name with an embedded NUL is logged as
  `value_contains_nul` and reported as an absent field instead of being truncated, and a panic in `stop` aborts the
  process because the host unloads the library right after it.
  `src/plugins/example-field-bindings` is a complete example (pull and push); the collector test
  `rust_plugin_loader` loads it through `PluginLoader`.
- **One `mw::com` runtime per process:** a plugin contains its own copy, so run each `mw::com` plugin in its own
  collector process.
- **Writing a plugin:** derive from `vel::sdk::FieldBindingProvider`, write one factory, add `VEL_DEFINE_PLUGIN(Make)`.
  The SDK exports the C symbols and stops C++ exceptions at the boundary.

## Build and test

```
bazel build //src/common/... //src/plugin-abi/... //src/plugin-sdk/... //src/collector/...
bazel test //src/...
cargo test --workspace                                # local development; `rust_plugin_loader` builds the example plugin itself
```

The core is independent of every S-CORE module. Only plugin targets depend on the S-CORE modules declared in
`MODULE.bazel` (`score_lifecycle`, `score_communication`, `score_baselibs`, GCC 12.2.0 toolchain, all
`dev_dependency`). A plugin is built with:

```
bazel build --config=x86_64-linux //src/plugins/<module>-field-bindings:lib<module>-field-bindings.so
```

To build against a local module checkout, add a `local_path_override` to `MODULE.bazel` (do not commit it).

A Rust plugin needs no S-CORE toolchain unless its module API requires one:

```
bazel build //src/plugins/example-field-bindings:vel_example_field_bindings
cargo build -p vel-example-field-bindings
```

## Run a collector

```
vel_collector --config <collector.yaml> [--plugin-dir <dir>] [--resource-id ID] [--setting KEY=VALUE]...
              [--parameter KEY=VALUE]... [--trigger periodic|event|on_demand] [--period-secs N]
              [--wait-secs N] [--run-secs N] [--health-secs N]
```

| Option | Meaning |
|---|---|
| `--config` | `VehicleEvidenceCollector` YAML (required). |
| `--plugin-dir` | Directory the plugin library is loaded from; required for `kind: plugin`, not for `generic`. `plugin.library` is resolved inside it and must not leave it. |
| `--resource-id` | Overrides `spec.resourceId`. |
| `--setting KEY=VALUE` | Adds or overrides one `plugin.settings` entry handed to the plugin (repeatable). Keys starting with `vel.` are reserved. |
| `--parameter KEY=VALUE` | Adds or overrides one `spec.parameters` entry (repeatable, string values). |
| `--trigger` | `event` collects when the source pushes, `periodic` every `--period-secs`, `on_demand` runs one cycle and stops. Default: `event` for a pushing source, `periodic` for a pull-only one; `event` on a pull-only source is rejected. |
| `--period-secs` | Pause between `periodic` collections (default 1, minimum 1). |
| `--wait-secs` | How long to retry while the source is not available yet (default 60). |
| `--run-secs` | Stop after N seconds; without it, or with 0, run until SIGINT or SIGTERM. |
| `--health-secs` | Period of the `stage=HEALTH` heartbeat (default 5, minimum 1). |

Exit codes: 0 normal stop, 1 configuration error, 2 the source never became available, 3 the collector reached
`ERROR`, 4 the single `on_demand` collection failed, 64 bad command line.

```
bazel-bin/src/collector/vel_collector_bin --config interfaces/<package>/collectors/<module>-collector.yaml \
  --plugin-dir <dir> --resource-id <node-id> --setting <plugin-specific-key>=<value>
```

Which `--setting` keys exist is defined by each plugin. A step-by-step run against a real Launch Manager is in
`src/plugins/lifecycle-field-bindings/README.md`.

Output is structured `key=value` log text on stdout. Each collected raw record is one `stage=EMIT event=raw_state_record`
line; the downstream pipeline attaches there. `VEL_LOG` sets the level, for example `VEL_LOG=debug`.

Each raw record is validated against the input schema (required fields, types, allowed values, ranges, patterns,
additional fields). A violating record is dropped and reported as a `SCHEMA_VIOLATION` diagnostic; collection
continues. A record without `message_id` gets an event-unique synthetic one
(`vel.synthetic.<collector id>.<instance start>.<event sequence>`); a `message_id` from the source is kept.

### Generic binding (`kind: generic`)

A source reachable through a file or a command needs no plugin. The binding is pull-only (`--trigger periodic` or
`on_demand`) and reads one flat YAML or JSON object (field name to scalar) on every cycle.

```yaml
fieldBindingProvider:
  kind: generic
  settings:
    transport: command          # file | command (omitted: file when `path` is given)
    command: /usr/bin/tool      # absolute path, started directly without a shell, empty environment
    args: ["--json"]            # optional
    timeout_ms: 5000            # optional, overrides spec.readTimeoutMs
    fields: [temp, state]       # optional include list; omitted: every key is passed on
    # transport: file
    # path: /run/vel/state.yaml
```

Every read is bounded by `spec.readTimeoutMs` (default 5000 ms). File reads run on a shared, fixed-size worker pool with
a bounded queue; a read still blocked after its timeout keeps its worker, and further reads of that path fail fast with
`TIMEOUT` until it returns. Error mapping:

| Condition | Category |
|---|---|
| Read or command runs over the timeout (a command is killed) | `TIMEOUT` |
| Full queue, file or command output larger than 1 MiB (a command is killed) | `RESOURCE_EXHAUSTION` |
| Command cannot start or exits non-zero | `SOURCE_UNAVAILABLE` |
| `dds`, `os-interface` or `s-core-api` transport selected with `kind: generic` | `CONFIGURATION_ERROR` (plugin transports) |

Retryable errors use exponential backoff (Section 5.3 of the collector interface design).

### Limits and library inputs

- `spec.readTimeoutMs`: longest single source read (greater than 0).
- `spec.diagnosticRateLimit` (`maxPerWindow`, `windowSeconds`, both greater than 0): further diagnostics in a window are
  suppressed and summarized.
- `resourceLimits.maximumMessageRate`: most raw records per second (fixed one-second windows, greater than 0). Records
  over the limit are dropped, not queued, and reported as one `RESOURCE_EXHAUSTION` diagnostic per cycle.
- `collection_window` (`CollectorCore::set_window`): records whose collection time (not the source's `timestamp_ns`,
  which may be monotonic) is outside the window are discarded. The CLI does not expose it.
- Asynchronous collection (Section 3.4): `collect_async(&Arc<Mutex<collector>>)` runs one cycle on a shared, fixed-size
  worker pool with a bounded queue and returns a `CollectionHandle` (`poll()`, `wait_timeout()`). Only one cycle per
  collector runs at a time; a request that arrives while one runs, or on a full queue, completes immediately with
  `RESOURCE_EXHAUSTION`. The CLI collects synchronously.
