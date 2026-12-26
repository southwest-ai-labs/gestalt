# Atlas ADR-003: Headless JSON Telemetry Contract

## 1. Overview

This normative document specifies the machine-checkable telemetry contract for the Gestalt headless agent JSON telemetry emitter (`TelemetryRunRecord`). This definition conforms to the Atlas observer pattern for headless agent telemetry.

**Traceability:**
- Feature Tracking Issue: #645
- Implementation Emitter Pull Request: #646 (merged; implemented in `gestalt-router/src/telemetry_contract.rs` and `gestalt_cli/src/commands/telemetry.rs`)

## 2. Transport and Framing Rules

- **Single-Line Compact JSON Framing:** Each emitted record MUST be formatted as a single compact JSON object per line (NDJSON-compatible).
- **Line Rule:** `gestalt run` emits one complete, valid `TelemetryRunRecord` JSON object upon run completion. Multi-run logs or archives MAY store multiple `TelemetryRunRecord` objects with one object per line.
- **Whitespace:** No pretty-printing (no internal line breaks). The stream or file MUST end with exactly one trailing newline (`\n`). Blank lines are STRICTLY PROHIBITED.
- **Producer Commands:** Telemetry is produced via:
  ```bash
  gestalt run --telemetry-json [--telemetry-out <path>]
  ```
  - `--telemetry-json`: Emits the compact `TelemetryRunRecord` JSON line to `stdout` when the run completes.
  - `--telemetry-out <path>`: Writes the compact `TelemetryRunRecord` JSON line (with one trailing newline) to `<path>` instead of `stdout`, creating parent directories if needed. Providing `--telemetry-out <path>` enables telemetry emission even if `--telemetry-json` is omitted.

## 3. Normative Schema: `TelemetryRunRecord` (`atlas-adr003-v1`)

Every emitted telemetry line MUST serialize the `TelemetryRunRecord` object (`gestalt-router/src/telemetry_contract.rs`) containing all 11 required root-level fields:

| Field                     | JSON Type       | Rust Type     | Status   | Format / Notes |
|---------------------------|-----------------|---------------|----------|----------------|
| `schema_version`          | string          | `String`      | Required | Contract schema version. MUST equal `"atlas-adr003-v1"` (`TELEMETRY_SCHEMA_VERSION`). |
| `run_id`                  | string          | `String`      | Required | Non-empty unique correlation identifier for the run (UUID from `RunReport::run_id`). |
| `project_namespace`       | string          | `String`      | Required | Non-empty project scope label (typically `app/<name>/instance/<inst>`, falling back to the raw `GESTALT_PROJECT` label if namespace parsing fails). |
| `started_at`              | string          | `String`      | Required | Run start timestamp in RFC3339 UTC format (`chrono::DateTime<Utc>::to_rfc3339()`). May include fractional seconds and either `Z` or `+00:00` UTC offset. |
| `duration_ms`             | integer (>= 0)  | `u64`         | Required | Elapsed wall-clock duration of the run in milliseconds. |
| `agents_total`            | integer (>= 0)  | `usize`       | Required | Total number of agents executed in the run. |
| `agents_succeeded`        | integer (>= 0)  | `usize`       | Required | Count of agents finishing in `Success` or `NoChanges` state. |
| `agents_failed`           | integer (>= 0)  | `usize`       | Required | Count of agents that did not succeed (`agents_total - agents_succeeded`). |
| `review_blocked_branches` | array of string | `Vec<String>` | Required | Branch names blocked pending review; may be an empty array `[]`. |
| `conflicts_detected`      | integer (>= 0)  | `usize`       | Required | Number of write-set conflicts detected across agents in the run. |
| `tokens_estimated`        | integer (>= 0)  | `u64`         | Required | Aggregate estimated token count across agent outputs. |

### 3.1. Non-Normative Note on Event Streaming

Fine-grained per-step event streaming (`StepProgress`, `ToolInvoked`, `ErrorCaptured`) is **not** emitted by `atlas-adr003-v1`. Under `atlas-adr003-v1`, `gestalt run --telemetry-json [--telemetry-out <path>]` emits a single aggregate `TelemetryRunRecord` summary line at run completion.

## 4. Machine Conformance Rules

The following structural rules MUST be statically validated by any conformance harness (such as `tools/verify-adr003-contract.sh`):

1. `Rule 1 (Framing Hygiene):` The stream or file MUST contain at least one record, conclude with exactly one trailing newline, and contain zero blank lines.
2. `Rule 2 (JSON Object Integrity):` Every line MUST parse as a valid compact JSON object without exceptions.
3. `Rule 3 (Required Fields):` Every parsed object MUST include all 11 `TelemetryRunRecord` keys: `schema_version`, `run_id`, `project_namespace`, `started_at`, `duration_ms`, `agents_total`, `agents_succeeded`, `agents_failed`, `review_blocked_branches`, `conflicts_detected`, and `tokens_estimated`.
4. `Rule 4 (Strict Versioning):` The `schema_version` value MUST explicitly equal `"atlas-adr003-v1"`.
5. `Rule 5 (Identifiers & Timestamp):` `run_id` and `project_namespace` MUST be non-empty strings, and `started_at` MUST parse as a valid RFC3339 UTC timestamp (accepting optional fractional seconds and `Z` or `+00:00` UTC offset).
6. `Rule 6 (Numeric & Array Types):` `duration_ms`, `agents_total`, `agents_succeeded`, `agents_failed`, `conflicts_detected`, and `tokens_estimated` MUST be non-negative integers; `review_blocked_branches` MUST be a JSON array of strings.

## 5. Backward Compatibility Rules

When modifying schemas in the future, adhere to standard telemetry schema versioning principles:
- **Additive Changes:** New optional fields can be added without bumping the schema version.
- **Breaking Changes:** Removing or renaming a required field requires a new schema version. In this contract, only `"atlas-adr003-v1"` is currently valid.

## 6. Verification and Delivery Instructions

Developers and consumers can validate example or captured telemetry files using the repository conformance checker:

```bash
bash tools/verify-adr003-contract.sh
bash tools/verify-adr003-contract.sh --file path/to/telemetry.json
```

Committed reference payloads live in `docs/ATLAS_ADR003_EXAMPLES.ndjson`.
