# `crates/features` — schema-1 fixed-point temperature features

Shared feature contract for the baseline `ewma_control` model in
`docs/m5-scale-analytics.md` §4.3.1. Training (`apps/model-trainer`) and live
inference (`crates/inference`) call the same EWMA update so readings are
interpreted identically; no wall clock or timestamps participate.

The crate is `#![no_std]` and `core`-only: no allocation, no serde, and no
floating point. It passes
`cargo check --locked -p features --target thumbv7em-none-eabihf`.

## Constants

| Constant | Value | Meaning |
| --- | --- | --- |
| `FEATURE_SCHEMA_VERSION` | `1` | Schema version of this feature contract |
| `ALGORITHM` | `"ewma_control"` | Baseline model algorithm consuming these features |
| `INPUT` | `"temperature_centi_c"` | Telemetry field used as input |
| `QUANTITY` | `"temperature"` | Physical quantity |
| `UNIT` | `"celsius"` | Unit of the scaled feature value |
| `MILLI_C_PER_CENTI_C` | `10` | `milli_c = temperature_centi_c * 10` |

`centi_c_to_milli_c(temperature_centi_c: i16) -> i64` converts a raw reading to
thousandths of a degree Celsius (`2150` → `21_500`).

## `EwmaConfig`

`EwmaConfig::new(alpha_num, alpha_den, warmup_readings)` validates the schema-1
rules before returning a config:

- `alpha_num >= 1`
- `alpha_den >= 1`
- `alpha_num <= alpha_den`
- `warmup_readings >= 1`

Violations return `EwmaConfigError`. Defaults (`EwmaConfig::default()` and
`EwmaConfig::DEFAULT`): `alpha_num = 1`, `alpha_den = 4`,
`warmup_readings = 4`. Values are read through `alpha_num()`, `alpha_den()`,
and `warmup_readings()`.

## `EwmaState`

`EwmaState { ewma_milli_c: i64, history: u32 }` holds per-node state.

- Before any reading, `history == 0`.
- The first reading sets `ewma_milli_c = value_milli_c` and `history = 1`.
- Each later reading updates
  `ewma_milli_c += ((value_milli_c - ewma_milli_c) * alpha_num) / alpha_den`
  with integer division truncating toward zero (Rust `/`), and sets
  `history = min(history + 1, warmup_readings)`.
- `is_warm(&config)` is `history >= warmup_readings`.

`update(value_milli_c, &config)` returns the new `ewma_milli_c`.
`value_milli_c` is expected in milli-Celsius (from `centi_c_to_milli_c`); with
that domain the `i64` arithmetic cannot overflow.

## Checks

```sh
cargo test --locked -p features
cargo check --locked -p features --target thumbv7em-none-eabihf
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```

Unit tests cover the schema constants, unit conversion, config validation and
defaults, first-reading initialization, positive and negative deltas,
truncating-toward-zero division, warmup capping, and a deterministic golden
sequence.
