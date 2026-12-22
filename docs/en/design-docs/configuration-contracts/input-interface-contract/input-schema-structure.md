# Input Schema Structure and Required Fields

> **Related:** FR-VEL-013 (Input Interface Configuration), STKH-VEL-013
> **Reference example:** [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml)

## 1. Purpose

This document defines the **Input Interface Definition** configuration artifact: the structure and required fields of the raw source data VEL accepts from a given source. It is the foundational contract for the input side of the Evidence Layer, upon which collectors, validation, normalization, quality, and persistence all depend.

## 2. Design Position

In the VEL architecture, the input contract is configuration-driven. Each source (runtime vendor, hardware device, S-CORE module) provides its own Input Interface Definition. Platform-specific collectors are kept separate from the common Evidence Layer (FR-VEL-012). This document specifies the data representation and configuration format only; it does not define collector implementation, transport behavior, or pipeline processing.

## 3. Source Data Model

### 3.1 Input Interface Definition as a Configuration Artifact

The input interface is defined in configuration, not hard-coded. Each source provides its own Input Interface Definition, which enables adding new sources without modifying the common Evidence Layer (FR-VEL-013).

### 3.2 Canonical Contract Kind: RawEvidenceSchema

The input contract uses the `RawEvidenceSchema` kind, mirroring the reference example package.

### 3.3 Contract Structure

Each Input Interface Definition has:

- **Metadata** — name, version, owner.
- **Encoding** — the serialization format of the raw source record. `json` is the canonical encoding; other encodings (protobuf, CBOR) are future extensions.
- **Message type** — the logical message type name of the source record.
- **Field list** — each field with:
  - `name` — logical field name used in configuration references.
  - `path` — JSONPath (RFC 9535) to the field in the raw record.
  - `type` — the data type (string, number, int32, uint64, bool, enum, etc.).
  - `required` — whether the field must be present.
  - Optional constraints: `range`, `allowedValues`, `pattern`, `minimum`, `maximum`.
  - Optional `conversion` — see Section 3.7 (common collector internals) of [source-collector-interface-design.md](../../evidence-ingestion/source-collector-interface-design.md#37-field-value-conversion-common-collector-internals). Used for fields whose raw values originate from an interface-specific, potentially open-ended value set (e.g. a native enum that may grow in future source releases): declares a `values` map from currently known raw labels to their evidence string form, plus an `unmappedValue` (default `"unknown"`) for values not yet in that map — an unrecognized raw value is surfaced as that canonical string rather than rejected or preserved verbatim. The collector records the name of every such field in `RawStateRecord.unmapped_fields`, so normalization reports `mappingQuality: unmapped` for evidence built from it instead of the mapping's default `exact`. A record's values are addressed by the schema `path` of each field (for example `$.details.pid`, resolved with `RawStateRecord::value_at`); no nested object has to be rebuilt. **Fields using `conversion` are declared `type: string`, not `type: enum`/`allowedValues`** — see Section 3.5 below for when to prefer one over the other.
- **Additional fields policy** — `reject` or `allow` for fields not declared in the schema.

The input contract is **validator-agnostic**: the contract format is independent of any specific schema validator engine. The concrete validator and its supported constraint types are selected by the deployment.

### 3.4 Required Fields

The following field categories are **required** in every Input Interface Definition because downstream processing depends on them:

| Category | Purpose |
| --- | --- |
| `message_id` | A unique identifier for the raw source message, used for traceability. |
| `source_id` | Identifies the source that produced the record. |
| `workload_id` | Identifies the workload or execution context. |
| `execution_id` | Identifies the execution instance; also used as correlation identifier. |
| `resource_id` | Identifies the specific hardware/software resource being observed. |
| `timestamp_ns` | The observation timestamp in nanoseconds. |

These are the **common required fields**. Source-specific fields (e.g., `inference_latency_us`, `device_state`) are declared as additional fields with their own requiredness.

### 3.5 Field Type Taxonomy

The input contract supports the following field types:

| Type | Description | Example |
| --- | --- | --- |
| `string` | UTF-8 text | `source_id` |
| `uint64` / `uint32` / `uint16` / `uint8` | Unsigned integers | `timestamp_ns`, `device_state` |
| `int64` / `int32` / `int16` / `int8` | Signed integers | signed metrics |
| `number` | Floating point | latency in ms |
| `bool` | True/false | flags |
| `enum` | Restricted set of values | `device_state` allowed values |
| `array` | List of values | multi-value metrics |

The collector's `ConfigDrivenStateMapper` supports `string`, `enum`, `bool`, `number` and the integer types above. It checks every raw value against the width of its declared type (for example, `300` is not a valid `uint8`). A schema that declares any other type, such as `array`, is rejected with `CONFIGURATION_ERROR` when the collector is built, instead of passing validation unchecked. The same applies to a `pattern` that is not a valid regular expression and to a `minimum`, `maximum` or `range` limit that is not a number: they are rejected once at build time, not reported against every record.

### 3.6 Constraints

Fields may declare constraints that the Schema Validator enforces:

- `range: {minimum, maximum}` — numeric bounds.
- `allowedValues: [..]` — enumerated values. **Reserve `type: enum`/`allowedValues` for genuinely closed, VEL-owned/VEL-controlled value sets** (e.g. a fixed configuration choice). For a field whose value set is defined by an external, interface-specific source (an upstream module's native enum, an error code table, etc.) that may add new members over time, prefer `type: string` with a `conversion` block (Section 3.3) instead — this lets the raw record always carry a valid, non-rejected value even when the source introduces something VEL's configuration does not yet recognize (surfaced as the canonical `"unknown"` string via `unmappedValue`).
- `pattern` — regex pattern for strings.
- `required: true/false` — presence requirement.

## 4. Configuration Format

### 4.1 Example Input Interface Definition

```yaml
apiVersion: score.dev/v1alpha1
kind: RawEvidenceSchema
metadata:
  name: vendor-a-npu-status
  version: 1.2.0
spec:
  owner: runtime-vendor
  encoding: json
  messageType: VendorANpuStatus
  additionalFields: reject
  fields:
    - {name: message_id, path: $.message_id, type: string, required: true}
    - {name: source_id, path: $.source_id, type: string, required: true}
    - {name: workload_id, path: $.workload_id, type: string, required: true}
    - {name: execution_id, path: $.execution_id, type: string, required: true}
    - {name: resource_id, path: $.resource_id, type: string, required: true}
    - {name: timestamp_ns, path: $.timestamp_ns, type: uint64, required: true}
    - name: inference_latency_us
      path: $.inference_latency_us
      type: uint32
      required: false
      range: {minimum: 0, maximum: 10000000}
    - name: device_state
      path: $.device_state
      type: uint8
      required: true
      allowedValues: [0, 1, 2, 3]
    - {name: vendor_error_code, path: $.vendor_error_code, type: string, required: false}
```

### 4.2 Example Raw Source Record (JSON)

```json
{
  "message_id": "msg-0001",
  "source_id": "vendor-a-npu",
  "workload_id": "inference-workload",
  "execution_id": "exec-42",
  "resource_id": "npu-0",
  "timestamp_ns": 1710000000000000000,
  "inference_latency_us": 38400,
  "device_state": 2,
  "vendor_error_code": "0xA17"
}
```

## 5. Behavioral Semantics

- A source record is **schema-valid** when all `required: true` fields are present, present fields match their declared type, and all declared constraints are satisfied.
- The `additionalFields` policy determines whether undeclared fields cause rejection (`reject`) or are tolerated (`allow`). The default recommendation is `reject` to enforce strict contracts.

## 6. Traceability

| Item | Reference |
| --- | --- |
| Requirements | FR-VEL-013, STKH-VEL-013 |
| Reference example | [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml) |
