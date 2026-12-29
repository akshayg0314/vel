# Example Rust field-binding plugin

This directory contains a reference plugin for the `vel-plugin-sdk`. It demonstrates how to implement a Rust field-binding plugin and how the plugin C ABI is used.

This is an example, not a production source implementation.

The example reads `key=value` pairs from a plain text file. It does not connect to S-CORE modules or replace a real module adapter. The Lifecycle plugin provides the real S-CORE module integration.

## Plugin behavior

The plugin supports two modes:

- `pull`: `start()` checks that the file is readable. Every `begin_cycle()` reads the file again.
- `push`: `subscribe()` registers a host callback. A worker thread polls the file and queues each changed snapshot. The callback wakes the collector. A full queue counts dropped events.

The plugin returns raw values from the file. Evidence schema validation and enum or unit conversion belong to the VEL collector and `ConfigDrivenStateMapper`, not to the plugin.

## Settings

| Setting | Required | Meaning |
|---|---:|---|
| `file` | yes | Path to the `key=value` source file |
| `fields` | yes | Comma-separated field names exported by the plugin |
| `mode` | no | `pull` or `push`; default is `pull` |
| `poll_ms` | push only | Poll interval in milliseconds; default is `50`; minimum is `1` |
| `vel.input_queue_depth` | no | Maximum push queue depth; default is `16`; minimum is `1` |

Example pull settings:

```text
file=/tmp/example-fields.txt
fields=power,health,run_target
mode=pull
```

Example push settings:

```text
file=/tmp/example-fields.txt
fields=power,health
mode=push
poll_ms=20
vel.input_queue_depth=64
```

## Test the plugin implementation

Run the workspace from the repository root:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The collector test `rust_plugin_loader` runs `cargo build --package vel-example-field-bindings` itself,
so no separate build step is needed. Set `VEL_EXAMPLE_PLUGIN` to a prebuilt library to skip that build.

The package-specific test command is:

```bash
cargo test -p vel-example-field-bindings
```

The tests cover factory settings, unreadable files, pull reads, push queue behavior, host callbacks, dropped events, and idempotent stop behavior.

These tests exercise the Rust provider implementation. They do not load the shared library through `dlopen` or run the VEL collector binary.

## Load the plugin through VEL

The example plugin is not loaded by this plugin package alone. Loading is performed by the VEL plugin loader when a collector config selects `kind: plugin`.

Before a runtime test, build and stage the library in a plugin directory:

```bash
mkdir -p ~/vel_run/plugins
cp -f bazel-bin/src/plugins/example-field-bindings/libvel_example_field_bindings.so \
  ~/vel_run/plugins/
```

Cargo may be used instead of Bazel. In that case, copy `target/debug/libvel_example_field_bindings.so` to the plugin directory.

Create a source file:

```bash
cat > /tmp/example-fields.txt <<'EOF'
power=ON
health=OK
EOF
```

The collector YAML must use `kind: plugin` and set the library path relative to the plugin directory:

```yaml
fieldBindingProvider:
  kind: plugin
  plugin:
    library: plugins/libvel_example_field_bindings.so
    abiVersion: 1
    entryPoint: vel_plugin_create_binding_provider
    settings:
      file: /tmp/example-fields.txt
      fields: power,health
      mode: pull
```

The plugin directory is a containment boundary. `plugin.library` must be a relative path that resolves inside `--plugin-dir`; absolute paths and parent-directory components are rejected.

Run the VEL collector binary with a matching configuration:

```bash
/path/to/vel_collector_bin \
  --config /path/to/example-collector.yaml \
  --plugin-dir ~/vel_run \
  --trigger on_demand \
  --resource-id node-1
```

For a runtime test, VEL:

1. Loads the shared library with `dlopen`.
2. Checks ABI version 1.
3. Calls `vel_plugin_create_binding_provider` with collector and plugin settings.
4. Calls `subscribe` and `start`.
5. Calls `begin_cycle` and `read_field` for each configured field.
6. Maps and validates the raw values in the VEL collector core.
7. Calls `stop` and `destroy` when the provider is released.

In pull mode, change `/tmp/example-fields.txt` and start another on-demand collection cycle. In push mode, use `--trigger event` or a continuous run and change the file to produce a callback and one queued snapshot.

## What this plugin demonstrates

- A plugin implemented as a Rust `cdylib`.
- Implementation of `FieldBindingProvider`.
- Export of the three C ABI entry points through `vel_define_plugin!`.
- Pull and push field-source behavior.
- Host callbacks and a bounded push queue.
- Panic and error handling at the ABI boundary.

It does not demonstrate a real S-CORE module API, real communication transport, evidence schema design, or production lifecycle integration.
