# Source Identity and Timestamp Requirements

> **Related:** FR-VEL-006 (Source Identity Metadata), FR-VEL-007 (Observation Time Metadata), FR-VEL-008 (Correlation Metadata), STKH-VEL-006, STKH-VEL-007, STKH-VEL-008
> **Reference example:** [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml)

## 1. Purpose

This document defines how a source record identifies itself (source identity) and how it expresses its observation time (timestamp). These fields are prerequisites for the traceability requirements (FR-VEL-006, FR-VEL-007) and are propagated to the normalized Vehicle Evidence by the Traceability Enricher.

## 2. Design Position

In the VEL architecture, identity and timestamp fields are declared per-source in the Input Interface Definition. They are the common required fields that every source must provide, enabling downstream traceability and correlation. This document specifies the data representation and configuration format only.

## 3. Source Data Model

### 3.1 Source Identity fields

Each Input Interface Definition MUST declare the following identity fields:

| Field | Description | Requiredness | Notes |
| --- | --- | --- | --- |
| `source_id` | Identifies the source (vendor/hardware/OS/S-CORE module) that produced the record. | required | Used as `identity.sourceId` in normalized output. |
| `workload_id` | Identifies the workload or execution context the record belongs to. | required | Used as `identity.workloadId`. |
| `resource_id` | Identifies the specific resource (e.g., NPU-0, CPU-2) being observed. | required | Used as `identity.resourceId`. |
| `execution_id` | Identifies the execution instance. Doubles as the correlation identifier. | required | Used as both `identity.executionInstanceId` and `identity.correlationId`. |
| `message_id` | Unique identifier of the raw message itself. | required | Used as `traceability.sourceMessageId`. Distinct from execution_id; multiple messages may share an execution_id. |

### 3.2 Timestamp requirements

The Input Interface Definition MUST declare a timestamp field. Requirements:

- **Field name convention:** `timestamp_ns` (nanoseconds since epoch or since boot depending on clock domain).
- **Type:** `uint64` (nanoseconds, non-negative).
- **Requiredness:** `required: true`.
- **Clock domain:** not declared in the Input Interface Definition. The raw schema only carries the value; the clock domain (`monotonic` since boot, or `wall-clock` epoch) is declared per source in the Normalization Mapping (`defaults.time.clockDomain` and the `timestamp` transform, see Section 4.2). It defaults to `monotonic` for runtime/hardware metrics (vendor-a mapping) and to `wall-clock` for S-CORE modules. This allows mixed-domain sources to coexist in one deployment. The collector learns the domain only if it is given an `observationClock` (Section 4.3), which it needs only to bound collection by observation time.
- **Precision:** nanoseconds. If the source provides a coarser timestamp, it should be converted to nanoseconds by the normalizer using the transform operation.
- **Collector time strategy:** two times exist and they are never mixed. The *observation time* is the timestamp that the source, or its field binding, supplies in `timestamp_ns`. What it denotes is defined by the source, not by the collector: it may be the time an event occurred (when the source API provides one), or the time the source or plugin handled a callback or read the current state (the Lifecycle plugin, for example, has no activation timestamp from `ILmControl` and records when it handles the callback or the start-up pull). The collector passes the value on exactly as supplied, in the source's own clock domain, and never rewrites or invents it (a conversion made only to compare it with a window is a separate, temporary value and is never stored in the record); a missing required `timestamp_ns` is a `missingRequiredField` violation. The *collection time* is the wall-clock time (UTC, `CLOCK_REALTIME`) at which the collector took the record (`RawStateRecord.timestamp`). A `monotonic` value cannot be compared with a wall-clock window directly, so what a `collection_window` bounds is chosen by its `basis`:
  - `basis: collection` (default) compares the collection time. It behaves the same for every source whatever its clock domain and needs no clock knowledge, but it limits collection by processing time: a record whose observation time lies inside the window and that was collected after it is excluded.
  - `basis: observation` compares the observation time, that is the timestamp the source supplies in `timestamp_ns`. The collector converts it to wall-clock time with the source's declared `observationClock` (Section 4.3) and compares that. The conversion only expresses the value in wall-clock time: it does not change what the timestamp denotes and does not improve its accuracy, so a source that stamps the time it handled a callback is filtered by that time. The conversion is used only for the comparison; `timestamp_ns` stays unchanged in the record. A delayed record whose observation time lies inside the window is kept, and a record collected inside the window whose observation time lies before it is excluded. An observation time in the future of the collection cycle is placed in the future as supplied; the collector does not clamp it and does not judge whether it is plausible, so it is kept only if the window reaches that far.
  - A collector without a declared `observationClock` has no reliable relation between the source clock and wall-clock time. It refuses an observation-time window with a `CONFIGURATION_ERROR` before reading the source; it never guesses. The refusal is not a fault: no event is consumed, the collector state is unchanged and no error is counted. Every collection call is refused in the same way until the window is changed or removed, or a clock is declared.
  - A record that cannot be placed in an observation-time window (no `timestamp_ns`, a value that is not an unsigned integer, or a time that cannot be represented) is excluded and reported by one `WARNING` diagnostic per reason and cycle, with `errorCategory: SCHEMA_VIOLATION` and `failureCategory` `missingRequiredField`, `invalidType` or `outOfRange`. The message of the diagnostic carries the number of excluded records.
  - A record outside the window, and a record that cannot be placed, is discarded. It is not kept for a later cycle and not delivered again. For a source that is read destructively (an event queue), an excluded event is therefore consumed. Only the refusal above leaves the source unread.
  - Both bounds are inclusive (`start <= t <= end`), for either basis. Two adjacent windows that share a bound both contain an event at exactly that instant; for disjoint windows the end is set one nanosecond before the next start.

### 3.3 Identity/timestamp placement in contract

Identity and timestamp fields are part of the Input Interface Definition's `spec.fields` list. They are distinguishable by their declared `name`, and downstream components reference them by name.

### 3.4 Uniqueness and correlation semantics

- Each raw message MUST have a unique `message_id` to allow exact provenance. A `message_id` supplied by the source is kept unchanged, so a source that supplies one is responsible for its uniqueness. If the source supplies none, VEL generates a synthetic message id; a missing `message_id` is therefore not a schema violation.
- A synthetic message id identifies the collected event, not the record contents: two events with identical values get different ids. It is built from the collector id, the start time of the collector instance and a per-instance sequence number (`vel.synthetic.<collector_id>.<instance>.<sequence>`), so ids do not repeat after a collector restart. A source event that is delivered again after a restart is a new event and gets a new id; the synthetic id does not deduplicate redeliveries.
- An empty or whitespace-only `message_id` from the source is treated as missing and replaced by the synthetic id. If no usable id exists at all, the record is rejected with a `missingRequiredField` violation for `message_id`.
- `execution_id` is always the correlation identifier (FR-VEL-008). It MAY be shared across multiple messages (e.g., all messages from one inference run), enabling downstream consumers to group evidence records belonging to the same source event. No separate correlation field is needed.
- VEL does not guarantee cross-source clock synchronization; each source's Normalization Mapping declares its own clock domain, and consumers must account for domain differences when aggregating records from multiple sources.

## 4. Configuration Format

### 4.1 Identity and timestamp fields in Input Interface Definition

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
    # ... additional source-specific fields omitted for brevity
```

### 4.2 Clock domain declaration (Normalization Mapping)

The clock domain is a property of the normalized output (`time.clockDomain` is required by the output schema), so it is declared in the Normalization Mapping, not in the Input Interface Definition. The collector passes `timestamp_ns` on unchanged and does not need to know the domain (except to bound collection by observation time, Section 4.3); the domain is attached later, during normalization.

```yaml
spec:
  defaults:
    time: {clockDomain: monotonic}   # or wall-clock
  commonMappings:
    - sourcePath: $.timestamp_ns
      targetPath: $.time.eventTimestampNs
      required: true
      transform: {operation: timestamp, sourceUnit: ns, clockDomain: monotonic}
```

A deployment may override the default for one source (for example `monotonic` for a steady-clock hardware source) in that source's `EvidenceNormalizationRule`. A separate `time` block in the raw schema is not required.

### 4.3 Observation clock (collector configuration)

To bound collection by observation time, the collector needs to know which clock a source's `timestamp_ns` is in and how it relates to wall-clock time. The relation is stated by the deployment and is never measured from the source. This is declared in the source's `VehicleEvidenceCollector` (`spec.observationClock`, see [Source Collector Interface Design](../../evidence-ingestion/source-collector-interface-design.md#6-common-collector-configuration)), not in the Input Interface Definition:

```yaml
spec:
  observationClock: {domain: wall-clock}                         # timestamp_ns counts from the Unix epoch
  # observationClock: {domain: monotonic, relation: host}        # CLOCK_MONOTONIC of the collector's host
  # observationClock: {domain: monotonic, epochOffsetNs: 1700000000000000000}  # clock read 0 at this epoch time (fixed value)
```

- **Intended guarantee.** `observationClock` declares how to compare the source's timestamps with wall-clock time. It does not guarantee that the source clock and the wall clock are synchronized, nor that the declared relation stays accurate. The collector does not detect or report a wall-clock step, a host suspend, a stale `epochOffsetNs` or a domain mismatch (see the bullets below). The result of an observation-time window is therefore only as accurate as the timestamp the source supplies and the relation the deployment declares; a record can be included or excluded wrongly when such a change falls between its observation time and its collection. Accepting and documenting these limits is the intended scope of the first implementation. Detection is deliberately not part of it: it would need a tolerance value (a new setting) and could not recognize a stale fixed offset at all. A deployment that cannot accept these limits uses `basis: collection`, which needs no clock relation.
- **Domain.** `domain` uses the same names as `clockDomain` in the Normalization Mapping and must equal the `clockDomain` of the same source. The collector does not read the mapping, so that collection never depends on normalization, and it cannot detect a mismatch; a mismatch makes the window compare the wrong instants without any error. The Evidence Runtime, which knows both declarations, SHOULD compare `observationClock.domain` with the `clockDomain` of the same source when it registers them and report a difference as a configuration error. Until that check exists, keeping them equal is a deployment responsibility.
- **Clocks.** `wall-clock` is the Unix epoch in UTC (`CLOCK_REALTIME`). `monotonic` with `relation: host` is `CLOCK_MONOTONIC` as defined by POSIX, of the host the collector runs on; on Linux it does not count the time the system is suspended. A source that reads any other clock (`CLOCK_BOOTTIME`, `CLOCK_MONOTONIC_RAW`, a hardware counter) is not covered by `relation: host`; it needs `epochOffsetNs`, or it cannot be used for an observation-time window.
- **Relation.** `monotonic` has no relation to wall-clock time by itself, so it must be given one: `relation: host` (source and collector read the same `CLOCK_MONOTONIC`) or an explicit `epochOffsetNs` (the epoch time in ns at which the source's clock read 0). Giving neither, both, or an unknown domain is a configuration error when the collector config is loaded.
- **Limit of `epochOffsetNs`.** It is one fixed value in the collector configuration, so it is correct only while the source's clock keeps its zero point. A clock that restarts from 0 when the source restarts (for example the steady clock of a process) gets a new zero point at every restart, and from then on the fixed value misplaces every event without any error. The collector does not track source restarts. The integrator who writes the configuration owns the value and uses `epochOffsetNs` only for a source whose clock zero point stays fixed for the lifetime of the deployment; any other source declares `wall-clock` or `relation: host`.
- **Accuracy of `relation: host`.** The collector reads the wall clock and `CLOCK_MONOTONIC` one after the other (not atomically) once per collection cycle and places an event at `sample.wall + (timestamp_ns - sample.monotonic)`. The placement is accurate to the time between the two reads (typically microseconds) as long as the offset between the two clocks did not change between the event and the sample. The offset changes when the wall clock is stepped (an NTP step or a manual change) and when the host is suspended (the monotonic clock stops, the wall clock continues). Rate adjustment of both clocks by NTP does not change the offset in this way. A record from before a step or a suspend that is collected after it is placed off by the size of the step or of the suspended time; a record after it is placed correctly, because every cycle samples again. This accuracy is about the conversion only; it says nothing about when the source took the timestamp. This is why `monotonic` sources without a relation are refused instead of approximated.
- A collector with no `observationClock` is unaffected as long as its windows are on the collection time.

## 5. Behavioral Semantics

- A record missing any required identity or timestamp field is schema-invalid and MUST be handled per the validation failure handling policy.
- The identity values are copied into the normalized output by the Traceability Enricher into the `identity` and `traceability` sections.
- Timestamp is propagated as `time.eventTimestampNs` along with the clock domain as `time.clockDomain` in the normalized Vehicle Evidence record.

## 6. Traceability

| Item | Reference |
| --- | --- |
| Requirements | FR-VEL-006, FR-VEL-007, FR-VEL-008, STKH-VEL-006, STKH-VEL-007, STKH-VEL-008 |
| Reference example | [`vendor-a-npu-status-v1.2.0.yaml`](../../../../../interfaces/vendor-a-npu-evidence-layer-package/schemas/vendor-a-npu-status-v1.2.0.yaml) |
