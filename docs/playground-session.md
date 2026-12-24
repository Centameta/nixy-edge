# Playground Session Schema (`session.jsonl`)

This document freezes the `session.jsonl` schema defined in [`docs/playground.md` §8.2](playground.md#82-the-shared-text-state) so the Centameta page can build against a stable contract.

Status: **historical.** The three-panel `session.jsonl` slice is superseded as the default path by the 2×3 Live Preview in [`docs/playground.md` §6](playground.md#6-live-preview-contract-23-dynamic-windows). The schema and reference fixture stay valid for reference and are not expanded.

- **Schema version:** `1.0`
- **Format:** JSON Lines (one JSON object per line)
- **Ordering:** Monotonically increasing `seq` (u64) per record
- **Record kinds:** `terminal`, `file`, `run`, `trace`, `fidelity`

## Record kinds and fields

### `terminal`
Agent terminal transcript line(s).

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `schema_version` | string | yes | Must be `"1.0"` |
| `seq` | u64 | yes | Monotonic sequence number |
| `kind` | string | yes | Must be `"terminal"` |
| `text` | string | yes | One line or block of terminal output |

```json
{"schema_version":"1.0","seq":1,"kind":"terminal","text":"$ edit board/system.yaml"}
```

### `file`
Full text of a board file the agent wrote (chip YAML or system manifest YAML).

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `schema_version` | string | yes | Must be `"1.0"` |
| `seq` | u64 | yes | Monotonic sequence number |
| `kind` | string | yes | Must be `"file"` |
| `path` | string | yes | Relative path of the board file, e.g. `board/system.yaml` |
| `content` | string | yes | Complete file text (may contain newlines) |

```json
{"schema_version":"1.0","seq":2,"kind":"file","path":"board/system.yaml","content":"name: rc-oscilloscope-lab\nchip: board/chip.yaml\n..."}
```

### `run`
Agent started a simulation run from the terminal. The first `run` record opens the simulation panel.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `schema_version` | string | yes | Must be `"1.0"` |
| `seq` | u64 | yes | Monotonic sequence number |
| `kind` | string | yes | Must be `"run"` |
| `run_id` | string | yes | Unique identifier for this run |
| `system` | string | yes | Path to the system manifest (e.g. `board/system.yaml`) |
| `firmware` | string | yes | Firmware ELF path or identifier |
| `status` | string | yes | Run status: `"ok"`, `"error"`, etc. |
| `stop_reason` | string | yes | Why the run stopped (e.g. `"max_steps"`) |

```json
{"schema_version":"1.0","seq":3,"kind":"run","run_id":"rc-1","system":"board/system.yaml","firmware":"rc.elf","status":"ok","stop_reason":"max_steps"}
```

### `trace`
Optional recorded trace for a run (CSV text, e.g. LabWired `--analog-trace` `waveform.csv`). Used for static replay and for sessions that ran the native CLI.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `schema_version` | string | yes | Must be `"1.0"` |
| `seq` | u64 | yes | Monotonic sequence number |
| `kind` | string | yes | Must be `"trace"` |
| `run_id` | string | yes | Links to the `run` record |
| `format` | string | yes | Trace format, e.g. `"csv"` |
| `columns` | array[string] | yes | Column names, e.g. `["time_ns","rc.v_out"]` |
| `data` | string | yes | CSV text payload (newlines embedded) |

```json
{"schema_version":"1.0","seq":4,"kind":"trace","run_id":"rc-1","format":"csv","columns":["time_ns","rc.v_out"],"data":"0,0.00\n100000,0.31\n"}
```

### `fidelity`
Optional LabWired fidelity gaps for the run (from `FidelityReport::to_gaps()` or `result.json`).

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `schema_version` | string | yes | Must be `"1.0"` |
| `seq` | u64 | yes | Monotonic sequence number |
| `kind` | string | yes | Must be `"fidelity"` |
| `run_id` | string | yes | Links to the `run` record |
| `gaps` | array[object] | yes | Fidelity gap objects (see below) |

Fidelity gap object fields (from LabWired `FidelityGap`):

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `kind` | string | yes | Gap kind, e.g. `"undecoded_instruction"`, `"unmapped_mmio"` |
| `detail` | string | yes | Human-readable detail |
| `pc` | u64 | optional | Program counter where gap occurred |
| `address` | u64 | optional | Memory address for MMIO gaps |

```json
{"schema_version":"1.0","seq":5,"kind":"fidelity","run_id":"rc-1","gaps":[{"kind":"undecoded_instruction","detail":"0xf000d0f0 at pc=0x8001234","pc":134224468},{"kind":"unmapped_mmio","detail":"read 0x40000000 at pc=0x8005678","address":1073741824,"pc":134233720}]}
```

## Derivation rules (from `docs/playground.md` §8.2)

- **Terminal panel** = the `terminal` records in `seq` order.
- **Circuit panel** = the latest `file` record for each board path, parsed as LabWired chip YAML and system manifest YAML. Components and nets come from `cosim_models[].config.netlist_text`; MCU identity from the chip file's `name`, `arch`, and `core`; devices and pins from `board_io` and `external_devices`. Parse errors are rendered as text.
- **Simulation panel** = the first `run` record and its `trace`/`fidelity` records for the latest `run_id`. With no `run` record the panel is not shown.
- All three panels are pure functions of `session.jsonl`. Nothing is stored outside it except an ephemeral replay cursor.

## Reference fixture

The committed reference fixture lives at `examples/playground/rc-oscilloscope-lab/session.jsonl` and contains `terminal`, `file` (chip + system manifest with inline `netlist_text` R1/C1), `run`, `trace`, and `fidelity` records for the LabWired STM32F401 RC lab.

## Validation

A validator is wired into `cargo xtask` (or `ci_local`) that loads the schema and validates the fixture. It fails on any record that does not conform.