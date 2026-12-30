# `crates/inference` — schema-1 model artifact, evaluation report, and scoring

Model artifact and scoring library for the baseline `ewma_control` model in
`docs/m5-scale-analytics.md` §4.3.2 and §4.3.3. It depends only on
`crates/features` and the already-pinned `serde`, `serde_json`, `sha2`, and
`hex` crates; it does not link the training stack (`apps/model-trainer`).

Both artifacts are schema 1, integer-only, and serialize to canonical compact
JSON with the fixed struct field order and one trailing newline. Parsing
rejects unknown fields and floating-point numbers.

## `ModelArtifact` (`model.json`, schema 1)

Field order: `schema`, `model_id`, `model_version`, `algorithm`,
`feature_schema`, `parameters`, `training`.

- `schema` must be `1` (`SCHEMA_VERSION`).
- `model_id` is 1..=64 characters of `[a-z0-9-]`; `model_version >= 1`;
  `algorithm == "ewma_control"`.
- `feature_schema` (`FeatureSchema`) must match the `crates/features` schema-1
  constants (`quantity = "temperature"`, `unit = "celsius"`,
  `input = "temperature_centi_c"`, schema `1`) and carry a valid EWMA config
  (`alpha_num >= 1`, `alpha_den >= 1`, `alpha_num <= alpha_den`,
  `warmup_readings >= 1`). `FeatureSchema::default()` /
  `FeatureSchema::schema_1_defaults()` give the `1/4` warmup-4 defaults.
- `parameters` (`ModelParameters`) require `sigma_milli_c >= 1`,
  `training_min_milli_c <= training_max_milli_c`, and
  `1 <= advisory_sigma_milli < high_sigma_milli < novel_sigma_milli`.
- `training` (`TrainingSummary`) requires `rows > 0`, `normal_rows > 0`,
  `normal_rows + anomaly_rows <= rows`, and `dataset_sha256` as 64 lowercase
  hex characters.

`ModelArtifact::from_json_bytes` / `from_json_str` parse and validate;
`validate()` checks a struct directly; `to_canonical_json()` /
`to_canonical_bytes()` validate and emit canonical bytes; `sha256_hex()`
returns the lowercase hex SHA-256 of those exact bytes.

## `EvaluationReport` (`model-eval.json`, schema 1)

Field order: `schema`, `model_id`, `model_version`, `model_sha256`,
`dataset_id`, `dataset_sha256`, `rows`, `normal_rows`, `anomaly_rows`,
`metrics`, `thresholds`, `passed`.

- `rows == normal_rows + anomaly_rows`; `model_sha256` and `dataset_sha256`
  are 64 lowercase hex characters.
- `metrics` (`Metrics`) holds `true_positives`, `false_positives`,
  `true_negatives`, `false_negatives`, `precision_milli`, `recall_milli`,
  `f1_milli`, `false_positive_rate_milli`. `Metrics::from_counts(tp, fp, tn,
  fn)` computes the rates with the §4.4 integer formulas (0 when a
  denominator is 0); `validate(normal_rows, anomaly_rows)` rejects counts or
  rates that do not match.
- `thresholds` (`Thresholds`) default to `min_normal_rows = 50`,
  `min_anomaly_rows = 20`, `min_recall_milli = 800`,
  `min_precision_milli = 800`, `max_false_positive_rate_milli = 50`;
  milli thresholds must be at most 1000.
- `passed` must equal the gate result (`EvaluationReport::gate_passed()`):
  enough normal and anomaly rows, recall and precision at or above their
  minima, and false-positive rate at or below its maximum.

`EvaluationReport::validate_for_model(&model, model_sha256)` additionally
requires a passing report whose `model_id`, `model_version`, and
`model_sha256` match the model and its exact `model.json` bytes — the check
used by `xtask model-package` and `fleet-server`.

## `Engine`, `Advisory`, `Confidence`, `Routing`

`Engine::new(model)` (or `from_json_bytes` / `from_json_str`) validates the
artifact and keeps one `EwmaState` per node. For each reading,
`Engine::score(node, record, temperature_centi_c)`:

1. Converts `temperature_centi_c` to milli-Celsius and updates the node's
   EWMA state with the shared `crates/features` arithmetic.
2. Computes `distance_milli_c = |ewma_milli_c - mean_milli_c|` and
   `score_milli_sigma = distance_milli_c * 1000 / sigma_milli_c` (integer
   division).
3. Emits nothing when `score_milli_sigma < advisory_sigma_milli`.
4. Otherwise marks the reading `novel` when the raw value is outside
   `training_min_milli_c..=training_max_milli_c` or
   `score_milli_sigma >= novel_sigma_milli`, and `warm` when
   `history >= warmup_readings`.

| Condition (in addition to score >= advisory threshold) | `confidence` | `routing` |
| --- | --- | --- |
| `!warm` or `novel` | `low` | `needs_human_inspection` |
| `warm && !novel && score >= high_sigma_milli` | `high` | `advisory` |
| `warm && !novel && score < high_sigma_milli` | `medium` | `advisory` |

`advisory_id(model_id, model_version, node, record)` and the `Advisory` it
produces use the deterministic form
`advisory-<model_id>-<model_version>-<node 32 hex>-<record 32 hex>`.
`detail` is formatted from integers, for example
`EWMA 22.20 °C is 4666 milli-sigma from baseline 21.50 °C`. No advisory is an
actuation command; low-confidence and novel output is routed to
`needs_human_inspection`.

## Checks

```sh
cargo test --locked -p inference
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```

Unit tests cover canonical bytes and SHA-256 of the golden model and
evaluation report, parse/validate rejection of unknown schema, algorithm,
feature-schema mismatch, invalid thresholds/sigma, training summary, and
inconsistent evaluation metrics/passed flags, the medium/high/low confidence
bands and novelty routing (including exact threshold boundaries), the
deterministic advisory ID and detail string, and per-node state isolation.
