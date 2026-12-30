# M5 scale and analytics: storage/ingestion measurement, baseline anomaly model, validation/canary rules, and advisory alerts

Status: **active plan for the M5 scale and analytics slice** · Last checked: 2026-12-29

This document fixes the next milestone from
[`docs/architecture.md` §Milestones](architecture.md#milestones) and serves
**company roadmap Phase 4** (Hardware Track A: edge telemetry collector —
Operational Governance "Closed-Loop Technician Feedback & ML Retraining
Pipeline", "Canary Model Rollouts", "Confidence Thresholds & Escalation", and
"Advisory Positioning"). It closes the **M5 outcome**: measure storage and
ingestion needs, train on collected telemetry, validate a model before
deployment, and prove that edge or server inference can surface an advisory
alert.

That roadmap is background only: the built stack replaces its component choices
([decision 16](decisions.md#16-the-built-stack-replaces-older-roadmaps)).

The slice splits in two:

- **Container-verifiable (M5-1 .. M5-11):** storage and ingestion measurement
  plus configurable growth caps (`bench/check-scale.sh`, `crates/storage`),
  shared fixed-point feature extraction (`crates/features`), a versioned model
  artifact and scoring library (`crates/inference`), an offline
  export/train/evaluate CLI (`apps/model-trainer`), signed `NIXYOTA1` model
  packages using the existing `crates/ota` trust list, server-side inference
  in `fleet-server` with a durable `advisories` table and `GET /advisories`,
  a read-only advisory panel in `apps/dashboard`, deterministic dataset replay
  in `apps/node-sim`, and two new bench checks. All of it runs with `cargo`,
  `trunk`, `bash`, `python3`, and headless Chrome in this container.
- **Hardware-gated (M5-H1, M5-H2, M5-H3):** measuring inference latency,
  memory, CPU, and storage growth on a real Raspberry Pi and deciding whether
  edge inference is eligible; capturing and labeling real field telemetry and
  evaluating baseline accuracy; and running a canary model rollout on real
  hardware with technician ground-truth capture. These need hardware the
  owner must provide; their procedures and the evidence to record are in
  [§6](#6-physical-hardware-validation-hardware-gated).

Simulation, synthetic, and container results (SQLite probes, synthetic
fixtures, loopback Zenoh benches, headless Chrome, cross-target builds) and
physical measurements stay separate, per [`AGENTS.md`](../AGENTS.md):
container checks never qualify Pi CPU/memory behavior, SD-card durability, or
real field accuracy, and physical evidence is recorded only in
`hosts/rpi/README.md` (and `firmware/stm32-node/README.md` for MCU-side
observations). There is **no LLM in the raw-data processing path**: feature
extraction, scoring, confidence bands, and routing are deterministic Rust and
integer math, and every output is advisory-only.

## 1. Current state (verified at `935df8f9`)

- **M1, M2, M3, and M4 container slices are merged.** `main` is at
  `935df8f9` (M4-14 docs close-out, PR #107). M2-13..M2-16, M3-H1/M3-H2, and
  M4-H1..M4-H3 remain blocked `needs_input` pending owner hardware.
- **Fleet storage:** `crates/storage` is at `PRAGMA user_version = 4`
  (`0001_readings`, `0002_faults`, `0003_configs`, `0004_ota`). `readings` is
  keyed by `(node_id, record_id)` with `temperature_centi_c` and
  `received_at_ms`; `faults` stores deterministic fault records; OTA tables
  store packages, devices, rollouts, and per-device rollout rows. There is no
  advisory table, model table, or readings retention cap.
- **Fleet server today:** Zenoh queryables `bench/gateway/telemetry` (v1
  frames in, v2 `Ack` out), `bench/gateway/config` (JSON `schema: 1`), and
  `bench/gateway/ota`; loopback-only HTTP on `127.0.0.1:8080` serving
  `GET /readings`, `GET /faults`, `GET /config`, `GET /config/desired`,
  `POST /config`, `POST /ota/packages`, `POST /ota/rollouts`, and
  `GET /ota/status`, plus the built dashboard. `GET /faults` returns the
  latest 128 deterministic faults, oldest first, `Cache-Control: no-store`.
  Fault detection is the rule-based `apps/fleet-server/src/faults.rs` watch
  over `dropped`, `delayed`, `out_of_range`, and `silent` from
  `crates/node-faults`; there is no model inference or advisory API.
- **Dashboard:** `apps/dashboard` is a Leptos/WASM CSR app that polls
  `/readings`, `/faults`, and `/ota/status` once a second and renders the
  latest temperature, telemetry chart, deterministic fault list
  (`id="fault-list"`), and read-only OTA panel (`id="ota-status"`). There is
  no advisory panel.
- **Analytics placeholders:** `crates/features`, `crates/inference`, and
  `apps/model-trainer` are README + empty `src/` placeholders with no
  `Cargo.toml` and are not workspace members. Their READMEs state the intended
  boundaries: shared feature definitions, versioned model loading/scoring
  without the training stack, and offline training/export.
- **Wire protocol:** `crates/wire-protocol` has v1 `Telemetry`,
  `DesiredConfig`, `AppliedConfig` and v2 `Ack`; the bench telemetry message
  carries one fixed-point temperature (`temperature_centi_c`). M5 adds no
  wire-protocol message and does not change the v1 bench schema.
- **Bench checks in CI:** `check.sh --dashboard`, `check-controller.sh`,
  `check-replay.sh`, `check-field-link.sh`, `check-capacity.sh`,
  `check-batch.sh`, `check-restart.sh`, `check-mobile-ui.sh`,
  `check-mobile-gateway.sh`, `check-mobile-dedupe.sh`,
  `check-mobile-config.sh`, `check-ota-agent.sh`, `check-ota-rollout.sh`,
  `check-mobile-ota.sh`, `check-ota-mcu.sh`; `check-dashboard.sh`,
  `check-faults.sh`, `check-sim-link.sh`, and `check-swap-part.sh` run in
  other jobs. There is no scale or advisory bench.
- **M4 open items carried into M5:** unauthenticated control surfaces
  (`bench/gateway/*`, `bench/device/ota`, Zenoh telemetry), manual key
  management/rotation, store growth caps for OTA blobs, and paused-rollout
  recovery UX. M5 keeps HTTP APIs loopback-only, reuses the existing Ed25519
  trust list for model packages, adds readings/advisories caps, and leaves
  auth/TLS and command authorization open.

## 2. Container facts and feasibility (verified 2026-12-29)

| Fact | Verified result |
| --- | --- |
| OS and disk | Debian GNU/Linux 13 (trixie), x86_64 container; 44 GB free on `/workspace` at check. |
| Rust | `rustc`/`cargo` 1.98.1 (1.95.0 also installed). Installed targets include `x86_64-unknown-linux-gnu`, `wasm32-unknown-unknown`, `thumbv7m-none-eabi`, `thumbv7em-none-eabi`, `thumbv7em-none-eabihf`, `thumbv6m-none-eabi`, `thumbv8m.main-none-eabi`, and `riscv32*`. **No** `aarch64-unknown-linux-gnu` target is installed; Pi runs build on the Pi or add the target. |
| Tools | `python3` 3.14.9 (stdlib `sqlite3` 3.53.1), `sqlite3` CLI 3.46.1, `jq`, `curl`, `sha256sum`, `trunk`; no Python `polars` module. `openssl`, `ssh-keygen`, `objcopy`, `arm-none-eabi-objcopy`, `readelf`, `objdump`, `gzip`, `tar` were verified for M4 and remain available. |
| Crate availability | `Cargo.lock` has 696 packages. It already pins `serde` 1.0.228, `serde_json` 1.0.157, `sha2` 0.10.9, `hex` 0.4.3, `rusqlite` 0.44.0, `turso` 0.8.4, `ed25519-dalek` 2.2.0, `axum` 0.8.9, `zenoh` 1.10.2, and `tokio` 1.54.1. **No** `polars`, `burn`, `ndarray`, `nalgebra`, `linfa`, `smartcore`, `tract`, `candle`, or `ort` appears in `Cargo.lock`. `https://index.crates.io` is reachable (HTTP 200), but M5 adds **no external crate**; `crates/features` uses std/core only, `crates/inference` uses already-pinned serde/serde_json/sha2/hex, `apps/model-trainer` uses already-pinned rusqlite/serde_json, and `apps/node-sim` uses already-pinned serde_json. Polars/Burn stay deferred per [decision 7](decisions.md#7-select-rust-components-by-milestone) until real data warrants the build, license, and memory cost. |
| SQLite storage probe | Python `sqlite3` 3.53.1 (close to bundled SQLite 3.55.0) on the container filesystem, using the exact `0001_readings.sql` schema and `journal_mode=WAL`, `synchronous=FULL`: 20,000 rows in one transaction produced a 2,314,240-byte database = **115.7 bytes/row** (table 1,036,288 B; `readings_received_at` index 323,584 B; unique autoindex 946,176 B; schema/sequence 8,192 B). 500 autocommit rows took 0.537 s = **931 rows/s, 1.07 ms/commit**; WAL was 4.1 MB after the 500 commits (bounded by SQLite autocheckpoint). This is a container x86_64 probe, not a Pi or Ubuntu target measurement. |
| Storage projection | At 115.7 bytes/row: 1 Hz = 86,400 rows/day ≈ **9.53 MiB/day per node**; 10 Hz = 864,000 rows/day ≈ **95.3 MiB/day per node**; 100 Hz = 8,640,000 rows/day ≈ **953 MiB/day per node**; 1 Hz × 10 nodes ≈ 95.3 MiB/day. A 10,000,000-row cap is ≈ **1.08 GiB** (~116 days at 1 Hz × 1 node, ~11.6 days at 10 Hz × 1 node, ~1.16 days at 100 Hz × 1 node, ~1.16 days at 10 Hz × 10 nodes). |
| Gateway spool | M1/M2 measured a 36-byte telemetry frame and ~150 bytes/row for 10,000 rows; M2's Turso probe showed 500 rows with 200-byte payloads at 110,592 bytes before compaction and 20,480 bytes after `VACUUM`. The spool caps remain 10,000 rows / 16 MiB payload bytes. M5-10 re-measures the spool with real binaries. |
| Hardware | No `/dev/ttyUSB*`, `/dev/ttyACM*`, `/dev/mmcblk*`, phone, Pi, or STM32 device is visible; `probe-rs` is not installed. Hardware gates stand. |

## 3. Scope and decisions

M5 answers six design questions before implementation cards start:

| Question | M5 decision |
| --- | --- |
| What data does M5 train on? | Committed, deterministic **synthetic labeled fixtures** (`bench/fixtures/analytics/`) plus **recorded telemetry exported from the fleet SQLite store** (`model-trainer export`). Field telemetry is not available in the container and is captured in M5-H2. Simulation/synthetic rows are labeled `source: "synthetic"`; exported rows are `source: "recorded"`; physical evidence is never mixed into fixture metrics. |
| What is the baseline model? | A deterministic **integer fixed-point EWMA control chart** over `temperature_centi_c` (`algorithm: "ewma_control"`), implemented in shared `crates/features` (feature state) and `crates/inference` (artifact loading, scoring, bands). No LLM, no new crate, no floating-point math in the artifact. A future data-driven model can replace the algorithm behind the same artifact/eval contract; Polars/Burn evaluation stays deferred. |
| How is a model validated and canaried? | Offline **historical-label evaluation gate**: `model-trainer eval --gate` requires at least 50 normal and 20 anomaly rows, recall ≥ 0.80, precision ≥ 0.80, and false-positive rate ≤ 0.05; the evaluation report records `passed: true`. A signed model package must contain a passing report matching the model SHA-256, and `fleet-server` re-validates it at startup. Server canary is an explicit `--advisory-canary-node` scope (only that node is scored/emitted) until the operator promotes by restarting without the flag; edge/Pi bundles use the M4 ordered-device canary rollout. No second rollout engine is added. |
| How does a model artifact connect to M4 signed packages? | A **new `NIXYOTA1` package kind `model`** in `crates/ota` (`target: "fleet-server"` for M5 server inference; `pi-gateway` allowed for the hardware-gated edge decision), signed with the existing Ed25519 key/`key_id` trust list (`--ota-trusted-keys`), built by `xtask model-package`. Payload files are `model.json` and `model-eval.json`, each hashed in the signed manifest. The same trust list, key rotation, and verification rules apply; no second key format is introduced. |
| Where does inference run? | **Server-side inference in `fleet-server`** for M5: readings already land durably there, the dashboard/HTTP API is already there, and no Pi runtime or new Zenoh advisory message is required. `crates/features` and `crates/inference` stay platform-neutral and `no_std`-friendly so the same artifact can run on a Pi; edge inference is selected only after M5-H1 measures Pi compatibility, latency, memory, and CPU against the budget in [§6.1](#61-pi-inference-latency-memory-cpu-and-storage-measurement-m5-h1). |
| How does an advisory alert surface? | A new durable `advisories` table (migration `0005_advisories.sql`) and loopback `GET /advisories` endpoint, rendered in a new read-only dashboard panel `id="advisory-alerts"`. `GET /faults` and the deterministic fault rules stay unchanged so the existing S1/M2/M4 fault contract is not blurred with model output. Every advisory carries an explicit confidence band (`high`/`medium`/`low`) and routing (`advisory` or `needs_human_inspection`); low-confidence and novel anomalies route to **Needs Human Inspection**. Advisory is decision-support only; it never commands a device or actuates anything. |

Growth caps settled here: `fleet-server` gains `--readings-max-rows` (default
`10000000`, ≈1.08 GiB at the measured container bytes/row) and
`--advisories-max-rows` (default `100000`), with oldest-first eviction in the
same transaction as the insert. Existing gateway spool caps (10,000 rows /
16 MiB), phone store caps, and OTA package caps (64 MiB) are unchanged.
Retention is cap-based in M5; time-based retention/archival is a follow-up for
a deployment profile that needs it.

## 4. Design

### 4.1 Components and data flow

```text
telemetry (node-sim, node-sim --replay, LabWired, future Pi)
  -> edge-gateway (Turso spool, unchanged)
       Zenoh bench/gateway/telemetry (v1 frames in, v2 Ack out, unchanged)
  -> fleet-server (SQLite when --db)
       commit reading (readings cap --readings-max-rows)
       -> crates/inference Engine (model from verified model package)
            -> advisory? -> storage advisories (cap --advisories-max-rows)
       -> GET /readings, GET /faults (deterministic rules, unchanged),
          GET /advisories (schema 1, model metadata, scope, advisories)
  -> apps/dashboard: telemetry, faults, OTA status, advisory-alerts panel
       confidence band + routing; "Needs Human Inspection" for low/novel

offline training/validation:
  fleet SQLite --(model-trainer export)--> dataset JSONL (source=recorded)
  synthetic labeled fixtures -------------> dataset JSONL (source=synthetic)
  dataset --(model-trainer train)--------> model.json
  model.json + eval dataset --(model-trainer eval --gate)--> model-eval.json
  model.json + model-eval.json --(xtask model-package)-----> model-v1.nixyota
       Ed25519 over manifest; files model.json + model-eval.json hashed
       -> verified by fleet-server with --ota-trusted-keys (M4 trust list)
```

New/changed components:

- **`crates/features`** (new workspace member, library): schema-1 feature
  constants and the fixed-point EWMA state machine. Kept `no_std`-compatible
  (no allocation, no serde, no floating point) so the same routines can be
  compiled for the Pi or a future STM32 path.
- **`crates/inference`** (new workspace member, library): `ModelArtifact`,
  `EvaluationReport`, model/feature compatibility validation, `Engine`
  (per-node EWMA state), `Advisory`, `Confidence`, `Routing`, and advisory-ID
  derivation. It does not link the training stack.
- **`apps/model-trainer`** (new workspace member, binary `model-trainer`):
  `export`, `train`, and `eval` subcommands over the JSONL dataset contract;
  writes canonical model artifacts and evaluation reports; `eval --gate`
  enforces the validation thresholds.
- **`crates/ota`**: adds `PackageKind::Model` and `ModelManifest` (schema 1),
  `build_model_package`, verification through the existing `TrustStore`, and
  a `model_files()` accessor returning the verified `model.json` and
  `model-eval.json` slices. Existing `pi-os` and `stm32-node` packages and
  manifests are unchanged.
- **`xtask`**: adds `model-package` to build and sign a model package from
  `model.json` and `model-eval.json` using the same test seed/key-id
  conventions as `ota-package`.
- **`crates/storage`**: migration `0005_advisories.sql`, advisory record
  types, `record_advisory_capped`, `recent_advisories`, and
  `ingest_capped`/readings eviction; schema version 5.
- **`apps/fleet-server`**: verifies and loads a signed model package with
  `--ota-trusted-keys`, scores newly committed readings, records advisories
  (in memory without `--db`, SQLite with `--db`), serves `GET /advisories`,
  logs advisory events, applies the readings/advisories caps, and supports
  the canary node scope.
- **`apps/dashboard`**: polls `/advisories` once a second and renders a
  read-only `id="advisory-alerts"` panel.
- **`apps/node-sim`**: adds `--replay <dataset.jsonl>` (and `--interval-ms
  <n>`) to publish fixture readings as ordinary v1 `Telemetry` frames without
  changing the wire format.
- **`bench/`**: `check-advisory.sh`, `check-scale.sh`, analytics fixtures,
  and updated `check-dashboard.sh` assertions; `serve-dashboard-fixture.py`
  serves `/advisories`.
- **`crates/wire-protocol`** is **unchanged**: advisory alerts are a
  server-local HTTP/UI surface in M5; no new Zenoh key or wire message is
  introduced. M5 does not change the `wire-protocol` v1 bench schema.

### 4.2 Training data, dataset schema, and storage/ingestion measurement

#### 4.2.1 Dataset JSONL schema 1

Training and evaluation inputs are line-delimited JSON, one reading per line,
in per-node chronological order:

```json
{"node":"02020202020202020202020202020202","record":"00000000000000000000000000000001","received_at_ms":1798585000000,"temperature_centi_c":2150,"label":"normal","source":"synthetic"}
```

| Field | Type | Rules |
| --- | --- | --- |
| `node` | string | 32 lowercase hex chars (16-byte `NodeId`). |
| `record` | string | 32 lowercase hex chars (16-byte `RecordId`, boot prefix + sequence). |
| `received_at_ms` | integer | Unix milliseconds; used for ordering/evidence, not by the EWMA baseline. |
| `temperature_centi_c` | integer | `i16`, hundredths of a degree Celsius. |
| `label` | string | `normal`, `anomaly`, or `unlabeled`. |
| `source` | string | `synthetic` or `recorded`. |

- `model-trainer export --db <fleet.db> [--node <32 hex>] --out <file.jsonl>`
  reads `readings` rows in insertion order and writes `label: "unlabeled"`,
  `source: "recorded"`. Export is an offline copy; it does not mutate the
  fleet database.
- Committed fixtures use `source: "synthetic"` and explicit `normal`/`anomaly`
  labels. `model-trainer train` estimates baseline parameters from `normal`
  rows only; `unlabeled` rows are ignored unless `--allow-unlabeled` is given,
  in which case they are included and `training.used_unlabeled` is `true` in
  the artifact. Anomaly rows are never used to fit baseline parameters.
- Evaluation requires `normal` and `anomaly` labels; `unlabeled` rows are
  rejected in `eval`. Rows are grouped by `node` preserving file order; each
  node gets a fresh engine state, matching live per-node scoring.

#### 4.2.2 Storage and ingestion measurement

The M5 outcome starts with **measure**, not guess. M5-10 adds
`bench/check-scale.sh`:

- Start `edge-gateway` and `fleet-server --db <path> --readings-max-rows
  <n> --device devices/stm32-bme280/device.yaml 127.0.0.1:0`.
- Run `node-sim` at a short interval (`NIXY_INTERVAL_MS=10`, pinned
  `NIXY_RECORD_PREFIX=0`) long enough to commit at least 100 readings; wait
  for the server's `Committed` lines to reach the expected count.
- Measure database bytes, WAL bytes, spool bytes, committed row count, and
  elapsed time with `python3` (stdlib `sqlite3` and `os.path.getsize`); compute
  rows/second, bytes/row, and projected rows/day and MiB/day for 1 Hz, 10 Hz,
  and 100 Hz (single node and 10 nodes). Assertions are bounds, not exact
  throughput: committed count matches published records, bytes/row is in
  50..=300, and projections are printed in the summary.
- Cap check: with `--readings-max-rows 50`, commit at least 100 records and
  assert `SELECT COUNT(*) FROM readings` is 50, `/readings` returns only the
  newest 50 records (the oldest committed record is absent, the newest is
  present), and the server logs `Evicted readings count=<n> (readings
  max_rows=50)`.
- The bench prints one line such as `Scale bench passed: 120 rows in 1.2 s
  (100 rows/s), 116 bytes/row, 86400 rows/day and 9.5 MiB/day at 1 Hz per
  node, 50-row cap enforced, spool bounded`.

Measured container facts are in [§2](#2-container-facts-and-feasibility-verified-2026-12-29).
The plan's arithmetic (115.7 bytes/row, ~931 autocommit rows/s on this
container filesystem) is the baseline for budgets; M5-10 re-measures with the
real binaries and records the method and numbers in its PR. If a deployment
profile needs more than the measured autocommit rate, batching reading
commits or relaxing `synchronous` is a follow-up (see [§9](#9-risks-and-follow-ups));
M5 does not silently change the ack-after-commit durability contract.

### 4.3 Feature schema and baseline model

#### 4.3.1 Fixed-point feature schema (`crates/features`, schema 1)

- `FEATURE_SCHEMA_VERSION = 1`; `ALGORITHM = "ewma_control"`; `INPUT =
  "temperature_centi_c"`; `QUANTITY = "temperature"`; `UNIT = "celsius"`.
- One unit: `milli_c = temperature_centi_c * 10` (thousandths of a degree
  Celsius). All model parameters, scores, and thresholds are integers; the
  artifact contains no floating-point numbers.
- EWMA config: `alpha_num`, `alpha_den`, `warmup_readings`, validated with
  `alpha_num >= 1`, `alpha_den >= 1`, `alpha_num <= alpha_den`, and
  `warmup_readings >= 1`. Defaults: `alpha_num = 1`, `alpha_den = 4`,
  `warmup_readings = 4`.
- State: `EwmaState { ewma_milli_c: i64, history: u32 }`. The first reading
  for a node sets `ewma_milli_c = value_milli_c` and `history = 1`. Each later
  reading updates `ewma_milli_c += ((value_milli_c - ewma_milli_c) *
  alpha_num as i64) / alpha_den as i64` using integer division **truncating
  toward zero** (Rust's `/`), and sets `history = min(history + 1,
  warmup_readings)`.
- The same `crates/features` update is used by `model-trainer` during
  evaluation and by `crates/inference` during live scoring; training and
  inference therefore interpret readings identically. No wall clock or
  timestamps participate in features or scores.

#### 4.3.2 Model artifact (`model.json`, schema 1)

```json
{
  "schema": 1,
  "model_id": "temp-ewma-baseline",
  "model_version": 1,
  "algorithm": "ewma_control",
  "feature_schema": {
    "schema": 1,
    "quantity": "temperature",
    "unit": "celsius",
    "input": "temperature_centi_c",
    "alpha_num": 1,
    "alpha_den": 4,
    "warmup_readings": 4
  },
  "parameters": {
    "mean_milli_c": 21500,
    "sigma_milli_c": 150,
    "advisory_sigma_milli": 3000,
    "high_sigma_milli": 5000,
    "novel_sigma_milli": 8000,
    "training_min_milli_c": 20500,
    "training_max_milli_c": 22500
  },
  "training": {
    "dataset_id": "synthetic-normal-v1",
    "dataset_sha256": "<64 lowercase hex>",
    "rows": 240,
    "normal_rows": 240,
    "anomaly_rows": 0,
    "used_unlabeled": false
  }
}
```

Validation rules (`crates/inference`, also enforced by `xtask model-package`
and `fleet-server`):

- `schema == 1`; `model_id` is 1..=64 chars of `[a-z0-9-]`; `model_version >=
  1`; `algorithm == "ewma_control"`.
- `feature_schema` matches the `crates/features` schema-1 constants and valid
  EWMA config; a mismatch is a model/feature incompatibility and is rejected
  before scoring.
- `sigma_milli_c >= 1`; `training_min_milli_c <= training_max_milli_c`;
  `1 <= advisory_sigma_milli < high_sigma_milli < novel_sigma_milli`.
- `training.rows > 0`, `training.normal_rows > 0`, and `dataset_sha256` is 64
  lowercase hex chars.
- Canonical JSON: fixed field order from the Rust structs, compact separators,
  one trailing newline, no floats; `model_sha256` is the SHA-256 of the exact
  `model.json` bytes. Golden fixtures assert byte-for-byte determinism.

#### 4.3.3 Scoring, confidence bands, and routing

For each reading of a node, after updating the EWMA state:

- `distance_milli_c = |ewma_milli_c - mean_milli_c|`.
- `score_milli_sigma = (distance_milli_c * 1000) / sigma_milli_c` (integer
  division; `sigma_milli_c >= 1`).
- If `score_milli_sigma < advisory_sigma_milli`, emit nothing.
- Otherwise compute `novel = value_milli_c < training_min_milli_c ||
  value_milli_c > training_max_milli_c || score_milli_sigma >=
  novel_sigma_milli`, and `warm = history >= warmup_readings`.
- Confidence and routing:

| Condition (in addition to score ≥ advisory threshold) | `confidence` | `routing` |
| --- | --- | --- |
| `!warm` (insufficient history) or `novel` (outside training envelope or score ≥ novel threshold) | `low` | `needs_human_inspection` |
| `warm && !novel && score >= high_sigma_milli` | `high` | `advisory` |
| `warm && !novel && score < high_sigma_milli` | `medium` | `advisory` |

- Advisory ID is deterministic: `advisory-<model_id>-<model_version>-<node
  32 hex>-<record 32 hex>`. `detected_at_ms` is the server's Unix millisecond
  clock when the advisory is recorded; it does not participate in the ID.
- `detail` is human-readable evidence with the EWMA value, baseline mean,
  and score, formatted from integers (for example `EWMA 22.20 °C is 4666
  milli-sigma from baseline 21.50 °C`); tests assert structured fields and
  substrings, not float formatting.
- **No advisory is ever an actuation command.** Low-confidence/novel output
  is explicitly routed to `needs_human_inspection`; a qualified technician or
  operator makes the final decision.

### 4.4 Training, validation, and evaluation pipeline (`apps/model-trainer`)

CLI (all flags reject unknown options, empty values, and missing files; use
the same `--flag value` / `--flag=value` style as the other binaries):

| Command | Behavior |
| --- | --- |
| `model-trainer export --db <fleet.db> [--node <32 hex>] --out <dataset.jsonl>` | Reads fleet `readings` (insertion order, optional node filter) and writes dataset schema 1 with `label: "unlabeled"`, `source: "recorded"`. |
| `model-trainer train --dataset <file.jsonl> --model-id <id> --model-version <n> --out <model.json> [--allow-unlabeled]` | Fits baseline parameters from `normal` rows (and `unlabeled` rows only with `--allow-unlabeled`): `mean_milli_c = sum(value_milli_c) / n` (truncating toward zero), `variance = sum((value_milli_c - mean)^2) / n`, `sigma_milli_c = max(1, isqrt(variance))` (floor integer square root), `training_min/max` = min/max normal values. Rejects zero normal rows, unknown labels, invalid model metadata, or invalid threshold defaults. Writes canonical `model.json`; `training.dataset_id` is the input file stem, `training.dataset_sha256` is the SHA-256 of the exact input bytes. |
| `model-trainer eval --model <model.json> --dataset <file.jsonl> --out <model-eval.json> [--gate]` | Loads the model through `crates/inference`, groups rows by node preserving file order, scores each row, and writes the evaluation report. With `--gate`, exits non-zero when `passed` is false; without `--gate`, still writes the report and exits zero (used to produce failing fixtures). |

Evaluation metrics are per-reading and integer-only:

- Predicted positive means an advisory was emitted (either `advisory` or
  `needs_human_inspection`); predicted negative means no advisory.
- `true_positives`, `false_positives`, `true_negatives`, `false_negatives`
  come from the `anomaly`/`normal` labels.
- `precision_milli = tp*1000/(tp+fp)` (0 when denominator is 0),
  `recall_milli = tp*1000/(tp+fn)` (0 when denominator is 0),
  `f1_milli = 2*tp*1000/(2*tp+fp+fn)` (0 when denominator is 0),
  `false_positive_rate_milli = fp*1000/(fp+tn)` (0 when denominator is 0).
- Thresholds (stored in the report and enforced by `passed`):
  `min_normal_rows = 50`, `min_anomaly_rows = 20`, `min_recall_milli = 800`,
  `min_precision_milli = 800`, `max_false_positive_rate_milli = 50`.
- `passed` is true only when `normal_rows >= min_normal_rows`,
  `anomaly_rows >= min_anomaly_rows`, `recall_milli >= min_recall_milli`,
  `precision_milli >= min_precision_milli`, and `false_positive_rate_milli <=
  max_false_positive_rate_milli`.

Evaluation report (`model-eval.json`, schema 1):

```json
{
  "schema": 1,
  "model_id": "temp-ewma-baseline",
  "model_version": 1,
  "model_sha256": "<64 lowercase hex>",
  "dataset_id": "synthetic-eval-v1",
  "dataset_sha256": "<64 lowercase hex>",
  "rows": 160,
  "normal_rows": 120,
  "anomaly_rows": 40,
  "metrics": {
    "true_positives": 36,
    "false_positives": 2,
    "true_negatives": 118,
    "false_negatives": 4,
    "precision_milli": 947,
    "recall_milli": 900,
    "f1_milli": 923,
    "false_positive_rate_milli": 16
  },
  "thresholds": {
    "min_normal_rows": 50,
    "min_anomaly_rows": 20,
    "min_recall_milli": 800,
    "min_precision_milli": 800,
    "max_false_positive_rate_milli": 50
  },
  "passed": true
}
```

`model_sha256` is the SHA-256 of the exact `model.json` bytes; `dataset_sha256`
is the SHA-256 of the exact evaluation dataset bytes. `model-eval.json` is
canonical compact JSON with fixed field order and a trailing newline.

**Validation before deployment:** a model package is only accepted when its
evaluation report has `passed: true`, its `model_sha256` matches the packaged
`model.json` bytes, and its `model_id`/`model_version` match the model and
manifest. `xtask model-package` refuses to sign a model with a missing,
mismatched, or failing report; `fleet-server` repeats the check at startup so
a manually edited package cannot bypass the gate. The evaluation dataset is a
versioned, historical labeled fixture (`bench/fixtures/analytics/` in the
container; field-labeled data in M5-H2). This is the **canary validation**
rule from the roadmap: validate against historical labeled cases before
rollout.

### 4.5 Signed model packages (`crates/ota` and trust list)

M5 adds a third `NIXYOTA1` package kind alongside `pi-os` and `stm32-node`:

- `PackageKind::Model` with manifest/wire string `"model"`; default target
  `"fleet-server"` (M5 server inference). `pi-gateway` is a valid target for
  the hardware-gated edge decision; `fleet-server` verifies with
  `verify_for(&store, PackageKind::Model, "fleet-server")`.
- `ModelManifest` schema 1 fields (fixed order): `schema`, `kind`, `target`,
  `version`, `label`, `key_id`, `payload_sha256`, `payload_size`, `model_id`,
  `algorithm`, `feature_schema`, and `files`.
- Payload layout: the concatenation of exactly two files in this order:
  `model.json` then `model-eval.json`. `files` has exactly two entries with
  those paths, modes `0644`, sizes, and SHA-256 hashes; `payload_size` is the
  sum of sizes and `payload_sha256` covers the concatenation. Paths are fixed
  (no traversal or extra files), and `model_id`/`algorithm`/`feature_schema`
  in the manifest must match the parsed `model.json`; `version` must match
  `model_version`; `model-eval.json` must be schema 1, `passed: true`, and
  reference the same `model_id`/`model_version`/`model_sha256`.
- The container is signed exactly like M4: Ed25519 over
  `b"nixy-edge-ota-package-v1\0" || manifest_bytes`, `key_id` selected from a
  1..=4 entry trusted-key list (`--ota-trusted-keys`). Key rotation remains a
  manual trust-list update; the fixture seed
  `bench/fixtures/ota/test-seed.txt` is test-only and never valid for a field
  deployment.
- `xtask model-package --model <model.json> --eval <model-eval.json>
  [--target fleet-server] --version <n> --label <l> --key-file <32-byte seed>
  --key-id <k> --out <file>` validates the pair, builds `ModelManifest`, and
  writes a deterministic `NIXYOTA1` package.
- `crates/ota::Package::verify_for(&store, PackageKind::Model, target)` checks
  signature, manifest, payload hash/size, file hashes/sizes, and the model/eval
  consistency rules. `Package::model_files()` returns the verified
  `model.json` and `model-eval.json` byte slices for `fleet-server`.
- **Edge delivery:** in M5 the server path is `fleet-server` target. For the
  hardware-gated edge decision (M5-H1), the same `model` package may target
  `pi-gateway` or the two files may be included under `models/<model_id>/` in
  a signed `pi-os` host bundle (the existing manifest `files` hashes already
  cover them). `ota-agent` does not install `model` packages in M5; adding
  that is a follow-up if M5-H1 selects edge inference. M4's `pi-os` and
  `stm32-node` verification paths are unchanged.

### 4.6 Fleet-server inference, advisory storage, and alert path

#### 4.6.1 Storage migration `0005_advisories.sql`

`crates/storage` advances to `PRAGMA user_version = 5`:

```sql
CREATE TABLE advisories (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    advisory_id       TEXT    NOT NULL UNIQUE,
    model_id          TEXT    NOT NULL,
    model_version     INTEGER NOT NULL CHECK (model_version > 0),
    model_sha256      TEXT    NOT NULL CHECK (length(model_sha256) = 64),
    node_id           BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id         BLOB    NOT NULL CHECK (length(record_id) = 16),
    detected_at_ms    INTEGER NOT NULL,
    score_milli_sigma INTEGER NOT NULL CHECK (score_milli_sigma >= 0),
    confidence        TEXT    NOT NULL CHECK (confidence IN ('high','medium','low')),
    routing           TEXT    NOT NULL CHECK (routing IN ('advisory','needs_human_inspection')),
    detail            TEXT    NOT NULL
);

CREATE INDEX advisories_detected_at ON advisories (detected_at_ms);
```

Atomic storage methods (each write in one `IMMEDIATE` transaction):

- `record_advisory_capped(advisory, max_rows: Option<u64>) -> Result<bool,
  StorageError>`: `INSERT ... ON CONFLICT(advisory_id) DO NOTHING`; returns
  whether the row is new. When `max_rows` is `Some(n)` and the insert was new,
  delete the oldest rows by `id` until `COUNT(*) <= n` in the same transaction.
  `record_advisory(advisory)` delegates with `None`.
- `recent_advisories(limit) -> Result<Vec<AdvisoryRecord>, StorageError>`:
  latest `limit` advisories, oldest first (matching `GET /advisories` order),
  and `count_advisories() -> Result<u64, StorageError>`.
- `ingest_capped(reading, received_at_ms, max_rows: Option<u64>) ->
  Result<IngestOutcome, StorageError>`: existing idempotent insert plus
  oldest-first `readings` deletion until `COUNT(*) <= max_rows` when the insert
  is new; duplicate inserts evict nothing. `ingest(reading, received_at_ms)`
  delegates with `None`, so existing callers/tests keep their behavior.
- `Storage` exposes `AdvisoryRecord` with `advisory_id`, `model_id`,
  `model_version`, `model_sha256`, `node`, `record`, `detected_at_ms`,
  `score_milli_sigma`, `ConfidenceBand` (`High`/`Medium`/`Low`), `AdvisoryRouting`
  (`Advisory`/`NeedsHumanInspection`), and `detail`. The storage crate owns
  these DB-facing types (following the M4 `OtaKind` precedent); `fleet-server`
  converts from `crates/inference::Advisory`.

#### 4.6.2 Flags, startup verification, and ingest behavior

| Flag | Environment | Default |
| --- | --- | --- |
| `--advisory-model-package <path>` / `--advisory-model-package=<path>` | — | unset: advisory inference disabled |
| `--advisory-canary-node <32 hex>` | — | unset: all nodes scored; requires `--advisory-model-package` |
| `--readings-max-rows <n>` / `--readings-max-rows=<n>` | `NIXY_READINGS_MAX_ROWS` | `10000000` (must be > 0) |
| `--advisories-max-rows <n>` / `--advisories-max-rows=<n>` | `NIXY_ADVISORIES_MAX_ROWS` | `100000` (must be > 0) |

- Advisory inference is disabled unless `--advisory-model-package` is set;
  existing checks and the S1/M2/M4 fault path run unchanged. When it is set,
  `--ota-trusted-keys` is **required** (the same M4 trust list); missing keys
  or an invalid/tampered/unknown-key/wrong-target/failing-eval package fails
  startup with `Advisory model rejected detail=<reason>` and a non-zero exit.
- Startup loads and verifies the package with `crates/ota` (`parse_with_limit`
  → `verify_for(PackageKind::Model, "fleet-server")` → `model_files()`), parses
  `model.json`/`model-eval.json` with `crates/inference`, checks the eval gate
  and hash/id/version consistency, and logs `Advisory model loaded
  id=<id> version=<v> sha256=<hex> algorithm=<alg> target=fleet-server`.
  With `--advisory-canary-node`, it logs `Advisory canary scope node=<32 hex>`
  and scores only that node.
- Ingest order: commit the reading through `Storage::ingest_capped` (or the
  in-memory window when `--db` is unset) first, exactly as before; only an
  `Inserted` reading (not a duplicate/replay) is scored. Scoring is local
  integer math with one `EwmaState` per node (a `BTreeMap` guarded by the same
  state lock as the advisory engine). If an advisory is emitted, record it
  through `record_advisory_capped`; if recording fails, log `Advisory storage
  failed advisory_id=<id> detail=<error>` and continue to acknowledge the
  reading (the durable reading contract is unaffected; advisories are
  best-effort derived output). Duplicate readings are acknowledged as before
  and produce no new advisory.
- Logs:
  - `Advisory model loaded id=<id> version=<v> sha256=<hex> algorithm=<alg> target=fleet-server`
  - `Advisory canary scope node=<32 hex>`
  - `Advisory alert advisory_id=<id> node=<32 hex> record=<32 hex> confidence=<high|medium|low> routing=<advisory|needs_human_inspection> score_milli_sigma=<n>`
  - `Advisory storage failed advisory_id=<id> detail=<error>`
  - `Evicted readings count=<n> (readings max_rows=<m>)`
  - `Evicted advisories count=<n> (advisories max_rows=<m>)`
  - `Advisory model rejected detail=<reason>` (startup error)
- Without `--db`, advisories are kept in the same bounded 128-entry in-memory
  window style as faults and `GET /advisories` still works; with `--db` they
  survive restarts. On restart the EWMA per-node state starts cold, so until
  enough new readings arrive an advisory has `confidence:"low"` and
  `routing:"needs_human_inspection"` (§4.3.3; the persisted advisories remain
  readable).
- `GET /advisories` sends `Cache-Control: no-store` and returns:

```json
{
  "schema": 1,
  "enabled": true,
  "model": {
    "model_id": "temp-ewma-baseline",
    "model_version": 1,
    "model_sha256": "<64 hex>",
    "algorithm": "ewma_control"
  },
  "scope": {"kind": "all", "node": null},
  "advisories": [
    {
      "advisory_id": "advisory-temp-ewma-baseline-1-0202...-0000...",
      "model_id": "temp-ewma-baseline",
      "model_version": 1,
      "model_sha256": "<64 hex>",
      "node": [2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
      "record": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 12],
      "detected_at_ms": 1798585001200,
      "score_milli_sigma": 4666,
      "confidence": "medium",
      "routing": "advisory",
      "detail": "EWMA 22.20 °C is 4666 milli-sigma from baseline 21.50 °C"
    }
  ]
}
```

When disabled, it returns `{"schema":1,"enabled":false,"model":null,
"scope":null,"advisories":[]}`. With `--advisory-canary-node`, `scope` is
`{"kind":"canary","node":[16 bytes]}`. The endpoint returns the latest 128
advisories oldest first (same bound as `/faults`); the SQLite table retains up
to `--advisories-max-rows`. `GET /faults` is unchanged and remains the
deterministic-rule surface; advisories are never inserted into the `faults`
table and the existing exact-fault-ID checks stay valid.

### 4.7 Dashboard advisory panel

`apps/dashboard` polls `GET /advisories` once a second alongside `/readings`,
`/faults`, and `/ota/status` and renders a read-only section
`id="advisory-alerts"` below the fault list:

- When disabled or the request fails, show `Advisory analytics unavailable`.
- When enabled, show model id and `version <n>`, scope (`all nodes` or
  `canary <node prefix>`), and each advisory with confidence band
  (`high`/`medium`/`low`), routing (`Advisory` or `Needs Human Inspection`),
  node/record, score, detail, and advisory ID.
- Any advisory with `routing == "needs_human_inspection"` renders the literal
  text `Needs Human Inspection` so operators and the headless check can see
  it. There are no advisory action buttons or device commands.

Fixture `bench/fixtures/dashboard/advisories.json` holds an enabled model and
three advisories: one medium/`advisory`, one high/`advisory`, and one
low/`needs_human_inspection` (novel). `bench/serve-dashboard-fixture.py` serves
`/advisories`; `bench/check-dashboard.sh` requires `id="advisory-alerts"` to
contain `temp-ewma-baseline`, `version 1`, `medium`, `high`, `low`,
`Advisory`, and `Needs Human Inspection`, while keeping the latest
temperature, every fault ID, and `ota-status` assertions.

### 4.8 Failure modes kept separate

| Fault / case | What happens | Where proved |
| --- | --- | --- |
| Advisory model package tampered / wrong signature / unknown key | Startup fails `Advisory model rejected detail=...`; no scoring; readings/faults path not started | `cargo test -p ota`, `bench/check-advisory.sh` |
| Model package wrong target (e.g. `pi-gateway` offered to `fleet-server`) | Rejected `wrong_target`; startup fails | `cargo test -p ota`, `bench/check-advisory.sh` |
| Missing or failing evaluation report / model hash mismatch | `xtask model-package` refuses to sign; `fleet-server` rejects at startup (`eval` detail) | `cargo test -p model-trainer`, `cargo test -p xtask`, `bench/check-advisory.sh` |
| Advisory disabled (no `--advisory-model-package`) | `GET /advisories` returns `enabled:false`; no scoring; all existing checks unchanged | `cargo test -p fleet-server`, existing bench checks |
| Normal telemetry | No advisory emitted; deterministic `/faults` unchanged | `cargo test -p inference`, `bench/check-advisory.sh` |
| In-envelope drift (medium/high score) | Advisory emitted with `routing:"advisory"`, confidence `medium`/`high` | `cargo test -p inference`, `bench/check-advisory.sh` |
| Low confidence (warmup incomplete) or novel anomaly (outside training envelope or ≥ novel threshold) | Advisory emitted with `confidence:"low"`, `routing:"needs_human_inspection"`; dashboard shows `Needs Human Inspection` | `cargo test -p inference`, `bench/check-advisory.sh` |
| Replayed/duplicate reading | Duplicate acknowledged; not re-scored; no duplicate advisory row | `cargo test -p storage`, `bench/check-advisory.sh` restart/replay |
| Fleet server restart with `--db` | Readings, faults, advisories, OTA state persist; EWMA state cold-starts, so early advisories are `low` confidence | `cargo test -p storage`, `bench/check-advisory.sh` |
| Advisory storage failure | Reading ack still succeeds; `Advisory storage failed ...` logged; advisory may be lost (best-effort derived output) | `cargo test -p fleet-server` (test fault hook), risk in §9 |
| Readings cap exceeded | Oldest readings evicted in the same transaction; newest retained; `Evicted readings count=...` logged | `cargo test -p storage`, `bench/check-scale.sh` |
| Canary scope | Only `--advisory-canary-node` is scored/emitted; other nodes produce none until restart without the flag | `cargo test -p fleet-server`, `bench/check-advisory.sh` |
| Deterministic fault + advisory coexist | `GET /faults` still contains only the four deterministic kinds; advisory appears only in `/advisories` | `bench/check-advisory.sh`, `bench/check-faults.sh` |

## 5. Verification in this container

All checks are bash scripts in `bench/` using `bench/lib.sh` (fresh
`mktemp -d`, one bench per machine, `CHROME` for headless Chrome, `python3`
for JSON/SQLite assertions) plus `cargo test --locked -p <crate>` unit tests.
They print one summary line and fail loudly on a missing log line, wrong
advisory band/routing, duplicate advisory, wrong cap count, missing dashboard
text, or a rejected package that was accepted.

### 5.1 Fixtures

`bench/fixtures/analytics/` holds deterministic, non-sensitive fixtures:

- `dataset-normal-v1.jsonl` — synthetic normal training rows (two nodes, 1 s
  cadence, values within 20.50..22.50 °C, `label: "normal"`,
  `source: "synthetic"`, at least 100 rows).
- `dataset-eval-v1.jsonl` — synthetic labeled evaluation rows (normal
  sequences plus in-envelope drift anomalies for medium/high bands, a novel
  excursion outside the training envelope, and a warmup anomaly), with at
  least 50 normal and 20 anomaly rows; `eval --gate` must pass.
- `dataset-eval-fail-v1.jsonl` — labeled rows whose anomalies the baseline
  misses (or an otherwise insufficient report), so `eval --gate` fails; used
  to build the failing-eval package.
- `model-v1.json` — golden `temp-ewma-baseline` version 1 artifact trained
  from `dataset-normal-v1.jsonl` (deterministic bytes; fixed SHA-256 in
  tests).
- `model-eval-v1.json` — passing evaluation report for `model-v1.json` on
  `dataset-eval-v1.jsonl`.
- `model-eval-fail-v1.json` — failing evaluation report for the negative
  package fixture.
- `advisory-replay-v1.jsonl` — replay dataset for `node-sim --replay` (two
  nodes: node A is `devices/stm32-bme280/device.yaml`'s node ID, node B a
  second ID): normal prefix, medium/high in-envelope drift, and a novel
  excursion; `label`/`source` present for readability; replay uses node,
  record, and temperature only.
- `model-v1.nixyota` — signed `NIXYOTA1` model package for
  `model-v1.json` + `model-eval-v1.json`, target `fleet-server`, version 1,
  key id 1, using `bench/fixtures/ota/test-seed.txt` and
  `bench/fixtures/ota/test-trusted-keys.json`.
- `model-v1-tampered.nixyota` — one payload byte flipped, signature
  unchanged.
- `model-v1-bad-eval.nixyota` — signed package containing a failing or
  mismatched evaluation report.
- `model-v1-wrong-target.nixyota` — signed for target `pi-gateway` (valid
  package, wrong target for `fleet-server`).

`bench/fixtures/dashboard/advisories.json` holds the enabled model and three
advisories for the dashboard fixture. The existing `bench/fixtures/ota/`
test seed and trusted-key JSON are reused for model package signing; no
production key material is committed.

### 5.2 Checks

- `cargo test --locked -p features` — schema constants; EWMA first reading,
  update with positive/negative deltas, truncating division, warmup cap,
  deterministic golden sequence, invalid config rejection.
- `cargo test --locked -p inference` — model artifact round-trip/canonical
  validation; unknown schema/algorithm/feature mismatch rejected; invalid
  thresholds/sigma rejected; evaluation report validation; medium/high/low
  confidence and `needs_human_inspection` routing; novelty outside training
  envelope; deterministic advisory ID; per-node state isolation.
- `cargo test --locked -p model-trainer` — dataset parse/validation; export
  from a temp SQLite store; train golden `model-v1.json` byte-for-byte; eval
  golden `model-eval-v1.json`; `--gate` passes on `dataset-eval-v1.jsonl` and
  fails on `dataset-eval-fail-v1.jsonl`; unlabeled handling; invalid inputs
  rejected.
- `cargo test --locked -p ota` — existing `pi-os`/`stm32-node` tests
  unchanged; new `model` manifest build/parse/verify round-trip; tampered
  payload/signature, wrong target, unknown key, missing/extra/wrong file,
  eval hash mismatch, and failing eval rejected; deterministic model package
  bytes.
- `cargo test --locked -p xtask` — existing OTA commands unchanged;
  `model-package` builds deterministic fixtures; missing/failing/mismatched
  eval rejected; invalid inputs rejected.
- `cargo test --locked -p storage` — migration 0005, schema version 5,
  advisory record duplicate/ordering/count, advisory cap eviction, readings
  cap eviction and duplicate no-evict, reopen persistence, existing
  readings/faults/config/OTA tests unchanged.
- `cargo test --locked -p fleet-server` — CLI flag parsing/defaults; startup
  model package verification/rejection; disabled `/advisories` shape; ingest
  scoring only on inserted readings; advisory storage and cap logs; canary
  scope; restart durability with `--db`; advisory storage failure hook keeps
  reading ack; existing faults/config/OTA tests unchanged.
- `cargo test --locked -p node-sim` — existing tests unchanged; `--replay`
  dataset parsing/validation and sequence selection; invalid rows rejected.
- `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`, and `cargo test --workspace --locked`; add
  `cargo check --locked -p features --target thumbv7em-none-eabihf` if the
  crate keeps its `no_std` target claim (it should; `crates/features` uses
  core only).
- `(cd apps/dashboard && trunk build --locked)` and
  `cargo clippy --locked -p dashboard --target wasm32-unknown-unknown
  --features browser -- -D warnings`; `CHROME=... bash
  bench/check-dashboard.sh` passes with the new `advisory-alerts` assertions
  and still passes the latest temperature, fault IDs, and `ota-status`.
- `bash bench/check-advisory.sh` — starts `edge-gateway` (bench router),
  `fleet-server --db $logs/fleet.db --device
  devices/stm32-bme280/device.yaml --ota-trusted-keys
  bench/fixtures/ota/test-trusted-keys.json --advisory-model-package
  bench/fixtures/analytics/model-v1.nixyota 127.0.0.1:0`, and replays
  `bench/fixtures/analytics/advisory-replay-v1.jsonl` with `node-sim --replay
  ... --interval-ms 20`. Asserts: `Advisory model loaded` line with the
  fixture model id/version/sha256; normal prefix produces no advisories;
  replay produces at least one `confidence=medium routing=advisory`, one
  `confidence=high routing=advisory`, and one `confidence=low
  routing=needs_human_inspection`; `GET /advisories` schema/model/scope/entries
  match the log and deterministic advisory IDs; `GET /faults` is empty with
  `--device` watched (advisories do not leak into faults); headless Chrome
  renders `id="advisory-alerts"` with the model and `Needs Human Inspection`;
  a `kill -9` server restart with the same `--db` keeps the advisories, and
  replaying the same records yields `Committed ... outcome=duplicate` with no
  duplicate advisories; a second server with `--advisory-canary-node` scores
  only the canary node, and restarting without the flag promotes the second
  node; tampered, bad-eval, wrong-target, and missing-trusted-keys starts fail
  with `Advisory model rejected` and non-zero exit. Prints `Advisory bench
  passed: signed model verified, N advisories (medium/high advisory, low
  needs_human_inspection), faults unchanged, dashboard rendered, restart
  durable, canary scope gated, tampered/bad-eval/wrong-target rejected`.
- `bash bench/check-scale.sh` — starts gateway + server with `--db`,
  `--readings-max-rows 5000` for the measurement phase and a small cap (50)
  for the cap phase; runs `node-sim` at 10 ms; measures rows/second,
  bytes/row, database/WAL/spool bytes, projects 1/10/100 Hz rows and MiB/day;
  asserts committed count, bytes/row range, cap count/oldest eviction/log,
  and bounded spool. Prints the §4.2.2 summary line.
- Existing checks stay green: `bash bench/check.sh --dashboard`,
  `bash bench/check-controller.sh`, `bash bench/check-config.sh`,
  `bash bench/check-replay.sh`, `bash bench/check-field-link.sh`,
  `bash bench/check-capacity.sh`, `bash bench/check-batch.sh`,
  `bash bench/check-restart.sh`, `bash bench/check-mobile-ui.sh`,
  `bash bench/check-mobile-gateway.sh`, `bash bench/check-mobile-dedupe.sh`,
  `bash bench/check-mobile-config.sh`, `bash bench/check-ota-agent.sh`,
  `bash bench/check-ota-rollout.sh`, `bash bench/check-mobile-ota.sh`,
  `bash bench/check-ota-mcu.sh`, `bash bench/check-faults.sh`,
  `bash bench/check-sim-link.sh`, `cargo xtask slice --clean`,
  `cargo xtask firmware-check`, and the cross-target checks in
  `.github/workflows/ci.yml`.

Container note: `CHROME` must point at an installed browser; in this container
use `CHROME=/path/to/chrome-linux64/chrome`. CI's `ubuntu-latest` runners
provide `google-chrome`, which `find_chrome` finds.

### 5.3 CI impact

- This plan PR changes only Markdown (`docs/m5-scale-analytics.md`,
  `docs/decisions.md`, `docs/architecture.md`, `README.md`); `.github/ci-changes.sh`
  reports `code=false circuit=false`, so only the `check` job runs and it must
  be green.
- Implementation cards add to `.github/workflows/ci.yml`:
  - `rust` job: workspace tests/clippy automatically include `crates/features`,
    `crates/inference`, and `apps/model-trainer` once they are workspace
    members; add `cargo check --locked -p features --target
    thumbv7em-none-eabihf` if the `no_std` check is kept (M5-2).
  - `bench` job: `bash bench/check-advisory.sh` and
    `bash bench/check-scale.sh` after the existing bench checks (M5-9, M5-10).
  - `slice` job already runs `bench/check-dashboard.sh`; M5-8 updates its
    assertions, so no new workflow step is needed for the dashboard fixture.
  - `ci-changes.sh` needs no edit: `crates/*`, `apps/*`, and `bench/*`
    fall through to `code=true`; only `*.md` is skipped.
- Companion task-tracker card adds
  `"bench-advisory|bash bench/check-advisory.sh"` and
  `"bench-scale|bash bench/check-scale.sh"` to `STEPS` in
  `helpers/scripts/ci_local.sh` in the same order as `ci.yml`, and verifies
  with `bash -n`, shellcheck, `--list`, and `python3 -m pytest
  helpers/scripts/tests -q`.
- Time budget: `check-advisory.sh` is a few seconds of replay plus headless
  Chrome and two server restarts (~10–20 s); `check-scale.sh` is a short
  high-rate run plus a cap run (~5–15 s). No new external crate is compiled,
  so the only new build cost is the small workspace members.

## 6. Physical hardware validation (hardware-gated)

These steps need hardware the owner must attach. They are not runnable in
this container (no Pi, NUCLEO, serial device, or `probe-rs`). Record every
physical run in `hosts/rpi/README.md` (and `firmware/stm32-node/README.md` for
MCU observations) with the date, commit SHA, exact hardware revisions/serials,
commands, measured values, and log excerpts. Keep those sections clearly
labelled as physical measurements and never mix them into the container
results above. The owner-hardware checklist is repeated in each hardware
card body on the board.

### 6.1 Pi inference latency, memory, CPU, and storage measurement (M5-H1)

**Exact hardware needed:** a Raspberry Pi (bench Pi, 64-bit; Pi 4 or Pi 5
recommended), power supply, microSD/SSD with a 64-bit OS and the pinned Rust
1.98.1 toolchain (or an aarch64 cross-build), Ethernet or Wi-Fi link, the
Ubuntu fleet-server host from M2-13, and a recorded telemetry dataset exported
from the bench/field run (or the committed analytics fixtures if no field
capture exists yet).

**Procedure:**

1. **Build and artifact setup.** On the Pi (or cross-build for aarch64), build
   release `model-trainer`, `fleet-server`, and `edge-gateway` at the task
   commit; record the commit SHA, target triple, Rust version, and binary
   SHA-256s. Copy `model-v1.nixyota`, the trusted-key JSON (public keys only),
   and a recorded dataset (or `dataset-eval-v1.jsonl` plus its hash).
2. **Offline scoring measurement.** Run `model-trainer eval --model
   <model.json> --dataset <dataset.jsonl> --out /tmp/model-eval.json` under
   `/usr/bin/time -v` (or `/usr/bin/time -l`) and record wall time, user/sys
   CPU, maximum RSS, and dataset row count. Compute per-reading scoring time
   (`wall_ms / rows`) and compare with the budget: **model load ≤ 100 ms,
   per-reading score ≤ 1 ms, incremental RSS ≤ 16 MiB, binary-size increase
   ≤ 5 MiB** on the Pi for the 1 Hz/10 Hz workloads. Also record the
   `model-trainer` binary size and the `crates/inference` model-load timing.
3. **Server-path measurement on the Pi.** Start `fleet-server --db <path>
   --ota-trusted-keys <keys> --advisory-model-package <model-v1.nixyota>
   --device <device.yaml> 127.0.0.1:0` on the Pi and replay the dataset or
   run the simulated chain; record process RSS before/after model load, CPU
   time, `GET /advisories` latency, and advisory log lines. This measures the
   same server-side scoring path on Pi hardware; it does not claim edge
   deployment.
4. **Storage measurement on the Pi.** Run a short high-rate or recorded
   replay into `fleet-server --db` and `edge-gateway --spool`; record
   `readings` row count, SQLite database/WAL bytes, spool bytes, filesystem
   type, and bytes/row; compare with the container probe (115.7 bytes/row) and
   record any SD-card/fsync differences. Do not claim SD-card power-loss
   durability from this run.
5. **Edge-vs-server decision.** Record whether the Pi meets the budget. If it
   does, edge inference is **eligible** for a later slice (a Pi-side
   `crates/inference` runner plus model delivery via `pi-gateway` model package
   or `pi-os` bundle); if not, server inference remains the M5/M6 default.
   Never infer edge eligibility from container x86_64 numbers.
6. **Record evidence** in `hosts/rpi/README.md`: Pi model/OS/kernel/
   filesystem, commit SHA, target, Rust version, binary/artifact SHA-256s,
   model id/version/sha256, dataset id/sha256/rows, exact commands, wall/CPU/
   RSS/latency/size numbers, storage measurements, the budget comparison, and
   log excerpts. Never record private keys.

### 6.2 Real field telemetry capture and baseline accuracy evaluation (M5-H2)

**Exact hardware needed:** the Pi gateway + NUCLEO-F103RB/BME280 bench from
M2-14/M2-15 (or an equivalent real sensor node), the Ubuntu fleet-server
host, and an operator/technician able to label ground truth for the captured
period (normal vs anomaly, and the root cause when known).

**Procedure:**

1. **Capture.** Run the real chain for an agreed observation window (at least
   24 hours of normal operation if available, plus any induced or naturally
   occurring anomalies the owner can label). Record commit SHA, hardware
   revisions/serials, sensor calibration/conditions, reporting interval,
   `--readings-max-rows` setting, and start/end timestamps.
2. **Export and label.** Stop or snapshot the fleet database; run
   `model-trainer export --db <fleet.db> --out field-v1.jsonl`; label rows
   using technician/operator ground truth (never infer labels from the model
   output). Record the dataset id, SHA-256, row counts, label counts, and how
   labels were obtained.
3. **Evaluate.** Run `model-trainer eval --model <model.json> --dataset
   field-v1.jsonl --out field-eval-v1.json --gate` (and also record the
   non-gated report if the gate fails). Record confusion matrix, precision,
   recall, F1, false-positive rate, band counts, and the pass/fail result.
   Compare with the synthetic fixture metrics; do not mix synthetic and field
   rows in one claim.
4. **Record evidence** in `hosts/rpi/README.md` (and
   `firmware/stm32-node/README.md` for MCU-side observations): hardware,
   environment/installation profile, capture window, dataset/artifact
   SHA-256s, labeling method, metrics, failures, and limitations. A failed
   gate is valid evidence; do not edit labels or thresholds to force a pass
   without recording why.

### 6.3 Real fleet canary model rollout and technician feedback (M5-H3)

**Exact hardware needed:** at least one real Pi running `ota-agent`/gateway
from M4-H1 (canary) and a second real device or the Ubuntu server for
comparison, the fleet-server host with the operator trust list, a signed
model package (and a signed `pi-os` bundle if edge delivery is being tested),
and a technician/operator to review advisory alerts.

**Procedure:**

1. **Canary validation.** Before rollout, run `model-trainer eval --gate`
   against the historical labeled cases from M5-H2 (and the synthetic
   fixture) and record the passing reports and hashes. Build and sign the
   model package with `xtask model-package` using the operator key; record
   public key/key id only.
2. **Canary scope.** Start `fleet-server` with `--advisory-canary-node
   <canary node hex>` and the signed package; verify advisories are emitted
   only for the canary node in `GET /advisories` and on the dashboard. For
   edge/Pi bundle delivery, use the M4 ordered-device canary rollout with the
   Pi as the first device and pause on failure.
3. **Observe and decide.** Run the canary for the agreed window; collect
   advisory alerts, technician feedback (`Confirmed Fault`, `False Positive`,
   `Actual Root Cause / Part Replaced`), and any false positives/negatives.
   Promote by restarting `fleet-server` without `--advisory-canary-node` (or
   completing the M4 rollout) only after reviewing the canary evidence; do not
   hot-swap models.
4. **Record evidence** in `hosts/rpi/README.md`: commit SHA, hardware,
   public keys/key ids, model/package SHA-256s, eval reports, canary window,
   advisories shown, technician feedback outcomes, promotion decision, and
   any discrepancies. Do not claim fleet-wide accuracy from one canary run.

## 7. Milestone breakdown

Each card is one ~20–30 minute run, chained with `--parent` so it starts
only after the previous card is done (M5-1's parent is the plan card). Every
card keeps `main` green and updates `Cargo.lock` in the same commit when a
workspace member is added; **no new external crate** is added. Cards M5-1 ..
M5-11 are **container-verifiable**. M5-H1, M5-H2, and M5-H3 are
**hardware-gated** and are created blocked `needs_input`; they stay held
until the owner confirms the hardware.

**Dependency chain:** plan card → M5-1 → M5-2 → M5-3 → M5-4 → M5-5 → M5-6 →
M5-7 → M5-8 → M5-9 → M5-10 → M5-11 → M5-H1/M5-H2/M5-H3; the companion
task-tracker card is chained on M5-10. Each card's acceptance criteria and
commands are its done checks; a card is not done until its own commands pass
and `main` stays green.

**Hotspots:** keep edits small and late in files shared with other cards or
open PRs: root `Cargo.toml`/`Cargo.lock` (M5-2, M5-3, M5-4, M5-5, M5-6,
M5-7), `crates/storage/src/lib.rs` (M5-1), `crates/ota/src/lib.rs` (M5-5),
`apps/fleet-server/src/main.rs` (M5-6), `apps/dashboard/src/main.rs` and
`bench/check-dashboard.sh` (M5-8), `bench/serve-dashboard-fixture.py` (M5-8),
`docs/development.md` and `.github/workflows/ci.yml` (M5-9, M5-10, M5-11),
`docs/architecture.md` and `README.md` (this plan PR, M5-11), and
`docs/decisions.md` (this plan PR). Merge `origin/main` into the task branch
before editing a hotspot and check open PRs for collisions.

### M5-1 — `crates/storage`: migration `0005_advisories.sql`, advisory store, and readings/advisories caps (container-verifiable)

- Outcome: migration `0005_advisories.sql` adds `advisories` and
  `advisories_detected_at` (§4.6.1); `Storage` adds `AdvisoryRecord`,
  `ConfidenceBand`, `AdvisoryRouting`, `record_advisory_capped`,
  `recent_advisories`, `count_advisories`, and `ingest_capped` with
  oldest-first eviction rules; schema version 5.
- Files: `crates/storage/migrations/0005_advisories.sql`,
  `crates/storage/src/lib.rs`, `crates/storage/README.md`.
- Acceptance: unit tests cover migration 0005 and schema version 5; advisory
  insert/duplicate/ordering/count/cap eviction; readings cap eviction and
  duplicate no-evict; reopen persistence; existing readings/faults/config/OTA
  tests updated only where the schema version changes from 4 to 5 and
  otherwise unchanged; clippy/fmt pass.
- Commands: `cargo test --locked -p storage`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M5-2 — `crates/features`: shared schema-1 feature constants and fixed-point EWMA state (container-verifiable)

- Outcome: `crates/features` becomes a workspace member implementing §4.3.1:
  schema constants, validated `EwmaConfig`, `EwmaState`, truncating integer
  update, warmup cap; `no_std`-compatible (core only).
- Files: `crates/features/Cargo.toml`, `crates/features/src/lib.rs`,
  `crates/features/README.md`, root `Cargo.toml`, `Cargo.lock`.
- Acceptance: unit tests cover schema constants, first reading, positive and
  negative deltas, truncating division, warmup cap, golden sequence, invalid
  config rejection; `cargo test --locked -p features`,
  `cargo check --locked -p features --target thumbv7em-none-eabihf`,
  workspace clippy, and fmt pass.
- Commands: `cargo test --locked -p features`,
  `cargo check --locked -p features --target thumbv7em-none-eabihf`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M5-3 — `crates/inference`: model artifact, evaluation report, scoring, bands, and routing (container-verifiable)

- Outcome: `crates/inference` becomes a workspace member implementing §4.3.2
  and §4.3.3: canonical `ModelArtifact`/`FeatureSchema`/`TrainingSummary`,
  `EvaluationReport`/`Metrics`/`Thresholds`, validation, `Engine` with
  per-node EWMA state, `Advisory`, `Confidence`, `Routing`, deterministic
  advisory IDs; rejects unknown schema/algorithm/feature mismatch and invalid
  parameters.
- Files: `crates/inference/Cargo.toml`, `crates/inference/src/lib.rs`,
  `crates/inference/README.md`, root `Cargo.toml`, `Cargo.lock`.
- Acceptance: unit tests cover model/eval parse/validate/canonical bytes;
  unknown schema/algorithm/feature mismatch rejected; invalid thresholds/sigma
  rejected; medium/high/low bands and novelty routing; deterministic advisory
  ID; per-node state isolation; clippy/fmt pass.
- Commands: `cargo test --locked -p inference`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M5-4 — `apps/model-trainer`: dataset export/train/eval CLI and committed analytics fixtures (container-verifiable)

- Outcome: `apps/model-trainer` becomes a workspace member implementing §4.2.1
  and §4.4: dataset JSONL schema 1, `export` (fleet SQLite via `rusqlite`),
  `train` (integer mean/sigma/isqrt), `eval` (per-node scoring, metrics,
  thresholds, `--gate`), canonical artifacts/reports; committed fixtures in
  `bench/fixtures/analytics/` per §5.1 (datasets, golden `model-v1.json`,
  `model-eval-v1.json`, failing eval fixture).
- Files: `apps/model-trainer/Cargo.toml`, `apps/model-trainer/src/main.rs`
  (and modules as needed), `apps/model-trainer/README.md`,
  `bench/fixtures/analytics/*`, root `Cargo.toml`, `Cargo.lock`.
- Acceptance: unit tests cover dataset validation, export, golden train/eval
  determinism, gate pass/fail, unlabeled handling, invalid inputs;
  `cargo test --locked -p model-trainer`, workspace clippy, fmt pass.
- Commands: `cargo test --locked -p model-trainer`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M5-5 — `crates/ota` + `xtask`: `model` package kind, `model-package` CLI, and signed model fixtures (container-verifiable)

- Outcome: `crates/ota` adds `PackageKind::Model`, `ModelManifest` schema 1,
  `build_model_package`, `verify_for(Model, target)`, and `model_files()`
  (§4.5); `xtask model-package` builds deterministic signed packages from
  `model.json` + `model-eval.json`, refusing missing/failing/mismatched eval;
  fixtures `model-v1.nixyota`, `model-v1-tampered.nixyota`,
  `model-v1-bad-eval.nixyota`, `model-v1-wrong-target.nixyota`.
- Files: `crates/ota/src/lib.rs`, `crates/ota/README.md`, `xtask/src/main.rs`,
  `xtask/src/ota.rs` (or `model.rs`), `crates/ota/tests/` as needed,
  `bench/fixtures/analytics/model-v1*.nixyota`, `Cargo.lock` if needed.
- Acceptance: existing `ota`/`xtask` tests unchanged and pass; new tests cover
  model manifest/verify/tamper/wrong-target/unknown-key/file-set/eval-hash/
  failing-eval rejection and deterministic fixture bytes; clippy/fmt pass.
- Commands: `cargo test --locked -p ota`, `cargo test --locked -p xtask`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M5-6 — `apps/fleet-server`: signed model load, advisory scoring/storage, `GET /advisories`, canary scope, and caps (container-verifiable)

- Outcome: `fleet-server` implements §4.6: new flags/defaults; startup model
  package verification with `--ota-trusted-keys` and rejection logs; scoring
  only inserted readings after commit; advisory recording via storage or
  in-memory window; `GET /advisories` schema 1 shape; canary node scope;
  readings/advisories caps and eviction logs; advisory logs; existing
  faults/config/OTA behavior unchanged.
- Files: `apps/fleet-server/Cargo.toml`, `apps/fleet-server/src/main.rs`,
  `apps/fleet-server/README.md`, `Cargo.lock` if needed.
- Acceptance: unit tests cover flag parsing/defaults, startup accept/reject
  (tampered, bad eval, wrong target, missing keys), disabled/enabled
  `/advisories`, scoring only inserted readings, band/routing output,
  advisory cap and eviction log, readings cap log, canary scope, restart
  durability with `--db`, advisory storage failure keeps reading ack, existing
  tests unchanged; clippy/fmt pass.
- Commands: `cargo test --locked -p fleet-server`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-replay.sh`, `bash bench/check-config.sh`,
  `cargo fmt --all --check`.

### M5-7 — `apps/node-sim`: deterministic `--replay <dataset.jsonl>` mode (container-verifiable)

- Outcome: `node-sim` accepts `--replay <dataset.jsonl>` and `--interval-ms
  <n>` (default 1000) and publishes each dataset row as an ordinary v1
  `Telemetry` frame preserving `node`, `record`, and `temperature_centi_c`,
  ignoring `label`/`source`/`received_at_ms`, then exits with `Replayed N
  readings`; normal node-sim behavior and existing env vars unchanged.
- Files: `apps/node-sim/Cargo.toml`, `apps/node-sim/src/main.rs`,
  `apps/node-sim/README.md`, `Cargo.lock` if needed.
- Acceptance: unit tests cover replay parsing/validation and row selection;
  invalid dataset rows rejected; existing node-sim tests pass; clippy/fmt
  pass.
- Commands: `cargo test --locked -p node-sim`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M5-8 — `apps/dashboard`: advisory alerts panel, fixture, and `check-dashboard.sh` assertions (container-verifiable)

- Outcome: dashboard polls `/advisories` and renders read-only
  `id="advisory-alerts"` per §4.7 (model/version/scope, confidence, routing,
  `Needs Human Inspection`, `Advisory analytics unavailable`); fixture
  `bench/fixtures/dashboard/advisories.json`; `serve-dashboard-fixture.py`
  serves `/advisories`; `check-dashboard.sh` asserts the new strings while
  keeping existing assertions; README updated.
- Files: `apps/dashboard/src/main.rs`, `apps/dashboard/README.md`,
  `bench/fixtures/dashboard/advisories.json`,
  `bench/serve-dashboard-fixture.py`, `bench/check-dashboard.sh`.
- Acceptance: `(cd apps/dashboard && trunk build --locked)` succeeds;
  `cargo clippy --locked -p dashboard --target wasm32-unknown-unknown
  --features browser -- -D warnings` passes; `CHROME=... bash
  bench/check-dashboard.sh` passes with the new assertions and all existing
  ones.
- Commands: `cargo clippy --locked -p dashboard --target
  wasm32-unknown-unknown --features browser -- -D warnings`,
  `(cd apps/dashboard && trunk build --locked)`,
  `CHROME=/path/to/chrome-linux64/chrome bash bench/check-dashboard.sh`.

### M5-9 — `bench/check-advisory.sh`: end-to-end signed model, advisory bands, dashboard, restart, canary, and rejection checks (container-verifiable)

- Outcome: the §5.2 `check-advisory.sh` script and fixture replay per §5.1,
  wired into `.github/workflows/ci.yml` and `docs/development.md`.
- Files: `bench/check-advisory.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; script passes and fails on missing model log,
  missing medium/high/low routing, advisory leaking into `/faults`, missing
  dashboard `Needs Human Inspection`, lost advisories across restart,
  duplicate advisories on replay, canary scope leak, or tampered/bad-eval/
  wrong-target/missing-keys package accepted; existing checks pass.
- Commands: `bash bench/check-advisory.sh`, `bash bench/check-faults.sh`,
  `bash bench/check-replay.sh`, `bash bench/check-dashboard.sh`.

### M5-10 — `bench/check-scale.sh`: storage/ingestion measurement and readings cap bench (container-verifiable)

- Outcome: the §4.2.2/§5.2 `check-scale.sh` script measuring rows/second,
  bytes/row, DB/WAL/spool bytes, 1/10/100 Hz projections, and enforcing a
  small `--readings-max-rows` cap with oldest eviction/log; wired into
  `.github/workflows/ci.yml` and `docs/development.md`.
- Files: `bench/check-scale.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; script passes and fails on wrong committed
  count, out-of-range bytes/row, cap not enforced, oldest not evicted, or
  missing eviction log; existing checks pass.
- Commands: `bash bench/check-scale.sh`, `bash bench/check-replay.sh`,
  `bash bench/check-capacity.sh`.

### M5-11 — docs close-out for the M5 container slices (container-verifiable)

- Outcome: clear the §10 drift for the container slices: `README.md` status
  and monorepo layout (`crates/features`, `crates/inference`,
  `apps/model-trainer`, new bench checks); `docs/development.md` new flags,
  `GET /advisories`, `model-trainer`/`xtask model-package` commands, analytics
  fixtures, new bench checks; `docs/architecture.md` M5 status pointer and
  blueprint alignment row 3; component READMEs (`crates/features`,
  `crates/inference`, `apps/model-trainer`, `crates/ota`, `crates/storage`,
  `apps/fleet-server`, `apps/dashboard`, `apps/node-sim`,
  `hosts/rpi/README.md` pointers for M5-H1..M5-H3). `AGENTS.md` is a
  protected instruction file: flag its status/key-files/bench-checks refresh
  for the owner session instead of editing it unattended.
- Files: `README.md`, `docs/development.md`, `docs/architecture.md`,
  `hosts/rpi/README.md`, `crates/features/README.md`,
  `crates/inference/README.md`, `apps/model-trainer/README.md`,
  `crates/ota/README.md`, `crates/storage/README.md`,
  `apps/fleet-server/README.md`, `apps/dashboard/README.md`,
  `apps/node-sim/README.md`.
- Acceptance: no doc still says analytics is unimplemented or lacks the new
  flags/APIs/checks; every M5 container check is documented and passes;
  docs-only diff keeps checks green; owner follow-up for `AGENTS.md` is
  present.
- Commands: `cargo fmt --all --check`, `cargo test --workspace --locked`,
  `(cd apps/dashboard && trunk build --locked)`,
  `bash bench/check-advisory.sh`, `bash bench/check-scale.sh`.

Companion card (task tracker, parent M5-10): add
`"bench-advisory|bash bench/check-advisory.sh"` and
`"bench-scale|bash bench/check-scale.sh"` to `STEPS` in
`helpers/scripts/ci_local.sh` in the same order as `ci.yml`, and verify with
`bash -n`, shellcheck, `--list`, and
`python3 -m pytest helpers/scripts/tests -q`.

### M5-H1 — Pi inference latency, memory, CPU, and storage measurement; edge-vs-server decision (hardware-gated)

- Hardware: Raspberry Pi (64-bit, Pi 4/5 recommended), power supply,
  SD/SSD with 64-bit OS and Rust 1.98.1 (or aarch64 cross-build), network
  link, Ubuntu fleet-server host from M2-13, recorded dataset or analytics
  fixtures, operator trust-list public keys only.
- Outcome: §6.1 procedure executed and recorded in `hosts/rpi/README.md`:
  release `model-trainer`/`fleet-server`/`edge-gateway` measurements
  (wall/CPU/RSS/latency/binary size), server-path measurement on the Pi,
  storage bytes/row and WAL/spool measurements, budget comparison, and an
  explicit edge-vs-server eligibility decision.
- Files: `hosts/rpi/README.md`.
- Acceptance: all §6.1 measurements recorded with hardware/OS/commit/
  artifact/dataset hashes; budget comparison stated; decision recorded; no
  private key material; physical evidence separated from container results.
- Commands: on the Pi `cargo build --locked --release --bin model-trainer
  --bin fleet-server --bin edge-gateway`; `/usr/bin/time -v ./target/release/model-trainer
  eval --model <model.json> --dataset <dataset.jsonl> --out /tmp/model-eval.json`;
  `./target/release/fleet-server --db <path> --ota-trusted-keys <keys>
  --advisory-model-package <model-v1.nixyota> --device <device.yaml>
  127.0.0.1:0`; `curl --fail http://127.0.0.1:8080/advisories`.

### M5-H2 — Real field telemetry capture, labeling, and baseline accuracy evaluation (hardware-gated)

- Hardware: Pi gateway + NUCLEO-F103RB/BME280 bench from M2-14/M2-15 (or
  equivalent real sensor node), Ubuntu fleet-server host, operator/technician
  able to label ground truth.
- Outcome: §6.2 procedure executed and recorded in `hosts/rpi/README.md`:
  real capture window, exported labeled dataset, `model-trainer eval` report
  (metrics and gate result), and limitations.
- Files: `hosts/rpi/README.md`, `firmware/stm32-node/README.md` (if MCU-side
  observations are recorded).
- Acceptance: capture window and hardware recorded; dataset exported and
  labeled by ground truth with SHA-256; evaluation report recorded (pass or
  fail); synthetic and field metrics kept separate; no claim of field accuracy
  without labeled evidence.
- Commands: `./target/release/model-trainer export --db <fleet.db> --out
  field-v1.jsonl`; `./target/release/model-trainer eval --model <model.json>
  --dataset field-v1.jsonl --out field-eval-v1.json --gate`.

### M5-H3 — Real fleet canary model rollout and technician feedback capture (hardware-gated)

- Hardware: at least one real Pi running `ota-agent`/gateway from M4-H1
  (canary), a second real device or the Ubuntu server for comparison,
  fleet-server host with operator trust list, signed model package (and a
  signed `pi-os` bundle if edge delivery is being tested), technician/operator
  reviewer.
- Outcome: §6.3 procedure executed and recorded in `hosts/rpi/README.md`:
  pre-rollout historical-label evaluation reports, signed package hashes,
  canary scope observation, technician feedback outcomes, promotion decision,
  and discrepancies.
- Files: `hosts/rpi/README.md`.
- Acceptance: model package verified with the operator trust list; canary
  node receives advisories only until promotion; technician feedback
  (`Confirmed Fault`/`False Positive`/`Actual Root Cause`) recorded; M4
  canary rollout rules honored for any `pi-os` delivery; evidence separated
  from container results.
- Commands: as recorded in `hosts/rpi/README.md` (`xtask model-package`,
  `fleet-server --advisory-canary-node ...`, `curl --fail
  http://127.0.0.1:8080/advisories`, M4 `POST /ota/rollouts` commands).

## 8. Out of scope

- Implementing M5 code in the plan PR; follow-up cards do that.
- M2-13..M2-16, M3-H1/M3-H2, and M4-H1..M4-H3 physical hardware runs
  (owner-gated); M6+.
- Any LLM in the raw-data processing path; LLM-generated advisories or
  operator copilots.
- Adopting Polars/Burn or other ML crates; adding any new external crate;
  neural-network training or GPU inference.
- Deploying edge inference on a Pi before M5-H1 measures latency/memory/CPU
  and selects it; `ota-agent` installation of `model` packages (M5 uses the
  server target and reserves `pi-gateway` for the hardware-gated edge
  decision).
- A model registry, hot model swap, automatic model rollback API, percentage
  canaries beyond `--advisory-canary-node` and the M4 ordered-device rollout,
  or multi-server/HA model state.
- Time-based retention/archival, database partitioning, or changing the
  ack-after-commit durability contract; phone/mobile-ui advisory view;
  technician-feedback UI/storage (M5-H3 records the procedure only).
- Uplink auth/TLS, dashboard command authorization, and non-loopback
  `fleet-server`/`ota-agent`/`mobile-gateway` HTTP (M2 §9 remains open);
  M5 model packages authenticate artifacts, not callers, and the advisory
  HTTP surface stays loopback-only.
- Changes under `third_party/labwired/`; incompatible changes to the
  `wire-protocol` v1 bench schema; `AGENTS.md` edits (owner session).

## 9. Risks and follow-ups

- **Baseline accuracy is unproven on real data.** The EWMA control chart is a
  deliberately simple statistical baseline trained on synthetic fixtures in
  the container; field accuracy, sensor noise, and false-positive rates are
  proven only by M5-H2. Do not present synthetic fixture metrics as field
  accuracy or as a safety claim.
- **Thresholds may need calibration.** The default `3σ`/`5σ`/`8σ` bands and
  training-envelope novelty rule are fixed for the fixture; real deployments
  may need different thresholds or per-node baselines. Changing them requires
  a new model version and a fresh passing evaluation report; never edit a
  signed package or evaluation report by hand.
- **One model fits one kind of node.** A model has a single baseline, so a node
  that normally runs at another temperature scores as abnormal all the time:
  the example's 21.5 °C baseline against the 2 to 8 °C of
  `devices/cold-storage-bme280`. Until a model can be chosen per device
  description, score only nodes of the kind it was trained on, with
  `--advisory-canary-node`. Decide this before scoring a mixed fleet.
- **A lasting anomaly fills the store.** Advisories are per reading, so one node
  at one reading per second adds 86,400 a day against a cap of 100,000, and
  pushes out the others. An advisory per episode, like the `silent` fault,
  would avoid that.
- **Advisory scoring is best-effort after the reading commit.** A storage
  failure while recording an advisory logs `Advisory storage failed` and
  still acknowledges the reading; duplicate replays are not re-scored, so a
  lost advisory is not automatically recreated. If a deployment requires
  transactional advisory durability, a follow-up should commit the reading
  and advisory together (and re-score on recovery). This is acceptable for
  M5's advisory-only positioning but must be stated honestly.
- **EWMA state resets on restart.** The per-node EWMA state is in memory; a
  server restart cold-starts, and advisories are `low` confidence until enough
  readings arrive. Persisted advisories remain readable. A follow-up could
  warm state from stored recent readings; M5 documents the gap.
- **New `model` package kind is a format extension.** Existing `crates/ota`
  verifiers reject unknown kinds; the M5 implementation updates the shared
  crate in the same PR. `ota_packages.kind` in M4's SQLite schema does not
  include `model`; M5 does not store model packages in the OTA tables
  (server loads `--advisory-model-package` directly), so no migration of
  `ota_packages` is needed. If a later slice wants model packages listed in
  `/ota/status`, it must add a migration and rollout semantics.
- **Model package version floor/rollback on the server.** `fleet-server`
  loads the package path given at startup; there is no persisted model
  version floor or automatic rollback. Operators keep the previous signed
  package file and restart to revert; the signed manifest and evaluation
  report prevent tampering but do not prevent an operator from loading an
  older valid package. A server model floor/rollback is a follow-up.
- **Unauthenticated control surface.** The M4 open items remain: Zenoh keys,
  `bench/device/ota`, and the model package path have no caller auth/TLS.
  Model package signatures and the evaluation gate prevent unauthorized
  *model installation*; caller authentication is required before a field
  pilot and stays tracked with M2 §9.
- **Key management remains manual.** The fixture seed is non-secret;
  production model packages use operator Ed25519 keys and the same 1..=4
  entry `--ota-trusted-keys` trust list as M4. Rotation adds a new `key_id`
  and removes the old one manually; a stolen key can sign model packages for
  its `key_id` until removed. There is no HSM custody or automated revocation
  in M5.
- **Rollout recovery UX remains open.** M5 does not add a rollout abort/resume
  API or a server-side model rollback API; a paused M4 rollout is replaced by
  a new higher-version rollout, and a server model canary is promoted by
  restarting without `--advisory-canary-node`. The previous signed model
  package file is kept by the operator for manual rollback.
- **Storage measurements are container x86_64 numbers.** The 115.7 bytes/row
  and ~931 autocommit rows/s probe used Python SQLite 3.53.1 on this
  container filesystem, not bundled SQLite 3.55.0, a Pi SD card, or the
  Ubuntu deployment. M5-10 re-measures with the real binaries; M5-H1 measures
  the Pi. If a profile needs more than the measured per-reading commit rate
  (for example 100 Hz × 10 nodes ≈ 1,000 rows/s), batching commits or
  changing the durability mode is a follow-up and must be recorded as a
  durability trade-off.
- **Retention is row-cap based only.** `--readings-max-rows` (10M ≈ 1.08 GiB)
  and `--advisories-max-rows` (100k) bound growth but do not archive data or
  enforce time-based retention; a deployment profile must choose caps and
  storage provisioning. M5-10 prints the rows/day and MiB/day arithmetic to
  make that choice explicit.
- **Fixed-point integer semantics.** `crates/features` uses truncating
  integer division; all implementations must use the same order of
  operations and Rust `/` semantics, and `crates/inference` rejects a
  feature-schema mismatch. Tests pin a golden sequence so training and
  inference cannot drift.
- **`crates/features` `no_std` claim.** The crate should stay `core`-only and
  pass `cargo check --locked -p features --target thumbv7em-none-eabihf`; if
  a dependency or API prevents that, update the plan/README and record the
  trade-off rather than silently dropping the check.
- **CI time and ports.** Two new bench checks add roughly 15–35 s and use
  loopback ports/headless Chrome; keep one bench per machine, keep fixtures
  small, and use `127.0.0.1:0` for the new servers. `check-advisory.sh` must
  leave the existing S1/M2/M4 checks unaffected because advisory inference is
  disabled without `--advisory-model-package`.
- **`AGENTS.md` is protected.** M5-11 flags its status/key-files/bench-checks
  refresh for the owner session rather than editing it unattended.

## 10. Documentation drift

| Document | Drift after M5 (or already stale) | Updated by |
| --- | --- | --- |
| `README.md` | Status paragraph says S1 + M2/M3/M4 container slices; monorepo layout lacks `crates/features`, `crates/inference`, `apps/model-trainer` implementations and new bench checks; Documentation lacks this plan | this plan PR adds the Documentation bullet; M5-11 refreshes status and layout |
| `AGENTS.md` | Current status, key files, and bench checks lack M5 crates/apps and new checks | owner-approved session (protected file; flagged by M5-11, not edited unattended) |
| `docs/development.md` | New flags (`fleet-server` advisory/caps, `node-sim --replay`), `GET /advisories`, `model-trainer`/`xtask model-package` commands, analytics fixtures, new bench checks | M5-4, M5-5, M5-6, M5-7, M5-9, M5-10, M5-11 |
| `docs/architecture.md` | M5 row links this plan (done in this PR) and needs a status pointer after close-out; blueprint alignment row 3 ("M1 targets durable ingestion and dashboard visibility before M5 adds analytics") and component boundaries status | this plan PR, M5-11 |
| `docs/decisions.md` | New §15 records the M5 baseline model, data, validation/canary, signed model package, server inference/advisory path, and growth-cap decisions | this plan PR |
| `crates/storage/README.md` | Lacks migration `0005_advisories.sql`, advisory methods, and readings/advisories caps | M5-1 |
| `crates/ota/README.md` | Lacks `model` package kind, `ModelManifest`, `model-package`, and `model_files()` | M5-5 |
| `crates/features/README.md` | Placeholder; needs schema-1 feature constants, fixed-point EWMA state, and `no_std` note | M5-2 |
| `crates/inference/README.md` | Placeholder; needs model artifact/eval report schema, validation, scoring, bands/routing | M5-3 |
| `apps/model-trainer/README.md` | Placeholder; needs dataset JSONL schema, `export`/`train`/`eval`, thresholds, fixtures | M5-4 |
| `apps/fleet-server/README.md` | Lacks `GET /advisories`, advisory/cap flags, model package verification, advisory logs, canary scope | M5-6 |
| `apps/node-sim/README.md` | Lacks `--replay` dataset mode and `--interval-ms` | M5-7 |
| `apps/dashboard/README.md` | Lacks the advisory alerts panel and `/advisories` fixture | M5-8 |
| `hosts/rpi/README.md` | Placeholder for M4-H1; needs M5-H1/H2/H3 physical evidence sections and inference measurement procedure pointers | M5-11 (pointers), M5-H1, M5-H2, M5-H3 |
| `.github/workflows/ci.yml` + the task tracker's `ci_local.sh` | Two new bench checks need CI and local-parity entries | M5-9, M5-10; companion task-tracker card |
