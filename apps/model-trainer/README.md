# `apps/model-trainer` — offline dataset export, training, and evaluation

`model-trainer` is the offline analytics CLI for the schema-1 EWMA baseline
model in `docs/m5-scale-analytics.md` §4.2.1 and §4.4. It exports recorded
fleet telemetry into dataset JSONL, fits the integer baseline into a canonical
`model.json`, and evaluates that model through `crates/inference` into a
canonical `model-eval.json` with the §4.4 validation gate.

The crate depends only on `crates/features`, `crates/inference`, and the
already-pinned `rusqlite`, `serde`, `serde_json`, `sha2`, and `hex` crates.
It adds no training stack and no new external crate.

## Dataset JSONL schema 1

One reading per line, in per-node chronological order:

```json
{"node":"02020202020202020202020202020202","record":"00000000000000000000000000000001","received_at_ms":1798585000000,"temperature_centi_c":2150,"label":"normal","source":"synthetic"}
```

| Field | Type | Rules |
| --- | --- | --- |
| `node` | string | 32 lowercase hex characters (16-byte `NodeId`). |
| `record` | string | 32 lowercase hex characters (16-byte `RecordId`). |
| `received_at_ms` | integer | Unix milliseconds; ordering/evidence only, not used by the EWMA. |
| `temperature_centi_c` | integer | `i16`, hundredths of a degree Celsius. |
| `label` | string | `normal`, `anomaly`, or `unlabeled`. |
| `source` | string | `synthetic` or `recorded`. |

Parsing rejects empty input, blank lines, unknown fields, unknown labels or
sources, non-integer fields, and node/record IDs that are not 32 lowercase hex
characters, naming the offending line. Committed fixtures use
`source: "synthetic"` and explicit `normal`/`anomaly` labels; exported rows use
`label: "unlabeled"` and `source: "recorded"`.

## Commands

All flags accept `--flag value` and `--flag=value`, reject unknown options,
empty values, missing files, and positional arguments. Boolean flags
(`--allow-unlabeled`, `--gate`) take no value.

### `export`

```sh
model-trainer export --db <fleet.db> [--node <32 hex>] --out <dataset.jsonl>
```

Opens the fleet SQLite database read-only, reads `readings` in insertion order
(`ORDER BY id`, optional exact 16-byte node filter), and writes dataset schema 1
rows with `label: "unlabeled"` and `source: "recorded"`. Export is an offline
copy: the database is never mutated.

### `train`

```sh
model-trainer train --dataset <file.jsonl> --model-id <id> --model-version <n> \
  --out <model.json> [--allow-unlabeled]
```

Fits baseline parameters from `normal` rows only; `unlabeled` rows are ignored
unless `--allow-unlabeled` is given, in which case they are included in the
fit and `training.used_unlabeled` is `true`. `anomaly` rows are never used to
fit. The integer arithmetic is:

- `mean_milli_c = sum(value_milli_c) / n` (truncating toward zero),
- `variance = sum((value_milli_c - mean_milli_c)^2) / n`,
- `sigma_milli_c = max(1, isqrt(variance))` (floor integer square root),
- `training_min_milli_c` / `training_max_milli_c` = fitted value extrema.

`value_milli_c = temperature_centi_c * 10` via `crates/features`. The artifact
uses the `crates/features` schema-1 defaults (EWMA `1/4`, warmup `4`) and the
§4.3.2 threshold defaults `advisory_sigma_milli = 3000`,
`high_sigma_milli = 5000`, `novel_sigma_milli = 8000`.

It rejects zero normal rows (even with `--allow-unlabeled`), unknown labels,
invalid model metadata (`model_id` is 1..=64 characters of `[a-z0-9-]`,
`model_version >= 1`), and invalid threshold/parameter combinations. The
canonical artifact is written compact with fixed field order and one trailing
newline. `training.dataset_id` is the input file stem; `training.rows` is the
total row count; `training.normal_rows` and `training.anomaly_rows` count the
labeled rows; `training.dataset_sha256` is the SHA-256 of the exact input bytes.

### `eval`

```sh
model-trainer eval --model <model.json> --dataset <file.jsonl> \
  --out <model-eval.json> [--gate]
```

Loads and validates the model through `crates/inference`, rejects `unlabeled`
rows in the evaluation dataset, groups rows by node preserving file order, and
scores each node with fresh engine state, matching live per-node scoring. A
predicted positive is any emitted advisory (either `advisory` or
`needs_human_inspection`). The report stores the §4.4 thresholds
(`min_normal_rows = 50`, `min_anomaly_rows = 20`, `min_recall_milli = 800`,
`min_precision_milli = 800`, `max_false_positive_rate_milli = 50`) and
`passed` is true only when all five are satisfied. `model_sha256` and
`dataset_sha256` are the SHA-256 of the exact input file bytes, and
`dataset_id` is the dataset file stem.

Without `--gate` the canonical report is always written and the command exits
zero (used to build failing fixtures). With `--gate` the report is still
written, then the command exits non-zero when `passed` is false.

## Fixtures

`bench/fixtures/analytics/` holds deterministic, synthetic, non-sensitive
fixtures:

| File | Contents |
| --- | --- |
| `dataset-normal-v1.jsonl` | 240 normal rows (two nodes, 1 s cadence, 20.50..22.50 °C, `source: "synthetic"`), mean 21.50 °C, sigma 0.15 °C. |
| `dataset-eval-v1.jsonl` | 160 rows (120 normal, 40 anomaly): normal sequences, in-envelope medium/high drift, a novel excursion outside the training envelope, and a warmup anomaly; `eval --gate` passes (36 TP, 2 FP, 118 TN, 4 FN; precision 947, recall 900, F1 923, FPR 16 milli). |
| `dataset-eval-fail-v1.jsonl` | 80 rows (60 normal, 20 anomaly) whose mild spikes the baseline misses; `eval --gate` fails (recall 0). |
| `model-v1.json` | Golden `temp-ewma-baseline` version 1 artifact trained from `dataset-normal-v1.jsonl` (mean 21500, sigma 150, envelope 20500..22500). |
| `model-eval-v1.json` | Passing evaluation report for `model-v1.json` on `dataset-eval-v1.jsonl`. |
| `model-eval-fail-v1.json` | Failing evaluation report for `model-v1.json` on `dataset-eval-fail-v1.jsonl`. |
| `advisory-replay-v1.jsonl` | Two-node replay dataset (node A is `devices/stm32-bme280/device.yaml`'s node ID) with a normal prefix, medium/high in-envelope drift, and a novel excursion for `node-sim --replay` / `check-advisory.sh`. |

Golden SHA-256 values are asserted in the tests:

- `model-v1.json`: `c7cd5eba4ece52547dc8172419ff56a72dc6a207641476498af168a121f0317d`
- `model-eval-v1.json`: `a77a246eeb681c0e4a203d51afaaaa7ab372b91b088909f2eb4676901c9e5bbd`
- `model-eval-fail-v1.json`: `cf4b5763fd24ba83bc0993794718625fbb2217eb872819b37e822ee1aea59135`

## Checks

```sh
cargo test --locked -p model-trainer
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```

Unit tests cover dataset parse/validation, CLI flag parsing, export from a
temporary SQLite database (including node filtering, read-only behaviour, and
bad-row rejection), integer fitting and `isqrt`, golden `train`
byte-for-byte against `model-v1.json`, golden `eval` byte-for-byte against
`model-eval-v1.json` and `model-eval-fail-v1.json`, `--gate` pass/fail exit
codes (including process-level exit status), unlabeled handling in `train` and
its rejection in `eval`, exact-bytes hashing, and invalid inputs.

Container checks use synthetic fixtures only. They do not qualify real field
telemetry accuracy (M5-H2) or Pi CPU/memory behaviour (M5-H1), and no advisory
is ever an actuation command.
