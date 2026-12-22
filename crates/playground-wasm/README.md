# playground-wasm

Thin, versioned JSON/WASM facade over [`circuit-core`](../circuit-core) and
[`sim-core`](../sim-core). Crate version `0.1.0`.

This crate is adapter glue only. It parses a versioned JSON request envelope,
delegates circuit validation and ERC to `circuit-core` and simulation to
`sim-core`, and encodes a versioned JSON response envelope. It contains no
solver physics, no ERC rules, and no UI/DOM code.

- Library crate types: `cdylib` and `rlib`.
- Host builds expose `Session` and `dispatch` for native tests and embedders.
- `wasm32-unknown-unknown` builds export `playground_command(request_json)`
  through `wasm-bindgen`.

## Build and test

```sh
cargo fmt --all --check
cargo clippy -p playground-wasm --all-targets -- -D warnings
cargo test -p playground-wasm
cargo check -p playground-wasm --target wasm32-unknown-unknown
wasm-pack build crates/playground-wasm --target web --release -- --locked
```

## Entry points

| Entry point | Target | Notes |
| --- | --- | --- |
| `Session::new()`, `Session::handle(&str) -> String` | host + WASM | Explicit stateful session; one loaded engine at most. |
| `dispatch(&str) -> String` | host + WASM | Uses a thread-local default `Session`; never panics. |
| `playground_command(request_json: &str) -> String` | WASM export | `wasm-bindgen` wrapper around `dispatch`. |

`Session::handle` and `dispatch` return compact JSON (no trailing newline) and
never panic. Malformed JSON, invalid requests, ERC failures, and invalid
session state all become structured error responses.

## Response envelope

Every response has `status`, `schema_version`, and exactly one of `data` or
`error`:

```json
{"status":"ok","schema_version":"1.0","data":{"time_ns":10000}}
```

```json
{
  "status": "error",
  "schema_version": "1.0",
  "error": {
    "code": "erc_failed",
    "message": "netlist has 1 error diagnostic(s)",
    "diagnostics": [
      {
        "severity": "error",
        "code": "E_MISSING_GROUND",
        "message": "netlist has no ground net"
      }
    ]
  }
}
```

`error` fields: `code` (stable string), `message` (human-readable),
`diagnostics` (ERC failures only), and `details` (structured context for
domain errors, e.g. `{"component":"R1"}` or `{"duration_ns":15000,"step_ns":10000}`).

## Request envelope

```json
{
  "schema_version": "1.0",
  "command": "load",
  "params": { "netlist": { "schema_version": "1.0", "id": "...", "...": "..." } }
}
```

- `schema_version` (required) must equal the contract version `"1.0"`; any
  other value returns `unsupported_schema_version`.
- `command` (required) is one of the commands below; unknown names return
  `unknown_command`.
- `params` is optional for `step` and `snapshot` (omitted, `null`, or `{}`);
  other commands validate their params strictly and reject unknown fields.
- Unknown fields in the request envelope or params return `invalid_request`.

## Commands

| Command | Params | `data` on success |
| --- | --- | --- |
| `validate_circuit` | `{"netlist": <Circuit Netlist 1.0>}` | `{"valid":true,"netlist_id":"...","diagnostics":[...]}` (warnings only) |
| `load` | `{"netlist": <Circuit Netlist 1.0>, "step_ns": <u64, optional>}` | `{"netlist_id":"...","step_ns":1000,"time_ns":0}` |
| `step` | none | `{"time_ns": <u64>}` |
| `run` | `{"duration_ns": <u64>}` | `{"time_ns": <u64>}` |
| `set_input` | `{"input": <input>}` | `{"time_ns": <u64>}` |
| `read_pin` | `{"component": "<mcu_gpio id>"}` | `{"component":"...","logic":"low"\|"high","voltage_v":...,"threshold_v":...,"time_ns":<u64>}` |
| `probe` | `{"probe": "<probe id>"}` | `{"probe":"...","kind":"net_voltage"\|"gpio_level"\|"current","value":...,"unit":"...","time_ns":<u64>}` |
| `snapshot` | none | snapshot object (see below) |
| `restore` | `{"snapshot": <snapshot object>}` | `{"time_ns": <u64>}` |

Input objects for `set_input`:

```json
{"kind": "switch", "component": "SW_FINGER", "closed": true}
{"kind": "pin_drive", "component": "GPIO_SEND", "state": "hiz" | "drive_high" | "drive_low"}
```

Snapshot `data` (and the `restore` param) uses the `sim-core` snapshot schema
`1.0`: `schema_version`, `netlist_id`, `time_ns`, `step_ns`, `node_voltages`,
`component_currents`, `capacitor_voltages`, `switch_states`, `pin_states`.

### Session semantics

- A session holds at most one loaded circuit. Commands other than
  `validate_circuit` and `load` return `no_session` before a successful `load`.
- `load` replaces the active circuit only on success. A failed `load`
  (malformed netlist, ERC error, invalid step size) leaves the previous
  circuit, time, and state untouched.
- `set_input` and `restore` take effect immediately in engine state; `set_input`
  does not advance time and applies on the next `step`/`run`.
- `restore` validates the snapshot against the loaded netlist and step size
  before mutating state; a rejected snapshot leaves the engine unchanged.
- `step` advances by `step_ns`; `run` requires `duration_ns` to be a multiple
  of `step_ns` (`invalid_duration` otherwise).
- The WASM export keeps one default session per module instance; host
  embedders that need isolation can construct separate `Session` values.

## Error codes

| Code | Meaning |
| --- | --- |
| `invalid_json` | Request body is not syntactically valid JSON. |
| `invalid_request` | Valid JSON but bad envelope, params, or unknown fields. |
| `unsupported_schema_version` | Request `schema_version` is not `"1.0"`. |
| `unknown_command` | Command name is not recognized. |
| `invalid_netlist` | Netlist JSON failed Circuit Netlist 1.0 schema parsing. |
| `erc_failed` | ERC reported one or more error-severity diagnostics; `error.diagnostics` lists them. |
| `no_session` | Command requires a loaded circuit; call `load` first. |
| `session_busy` | Re-entrant call on the default session (defensive; never panics). |
| `no_ground` | Netlist has no ground net to anchor node voltages. |
| `unknown_net` | Component pin references an undeclared net. |
| `unknown_component` | Component id does not exist or has the wrong kind. |
| `unknown_probe` | Probe id does not exist in the loaded netlist. |
| `invalid_input` | Input change or pin threshold was rejected. |
| `invalid_step_size` | `step_ns` must be greater than zero. |
| `invalid_duration` | `duration_ns` is not a multiple of `step_ns`. |
| `time_overflow` | Simulation time would overflow `u64` nanoseconds. |
| `singular_matrix` | MNA matrix was singular at a simulation time. |
| `non_convergent` | Diode iteration did not settle. |
| `non_finite` | Numerical solve produced a non-finite value. |
| `invalid_snapshot` | Snapshot JSON is malformed or does not match the loaded circuit. |
| `serialization_failed` | Defensive fallback if a response cannot be encoded. |

## Determinism

- All simulation time is integer nanoseconds (`u64`); there is no wall-clock,
  randomness, filesystem, or thread dependence in the facade.
- Envelope field order is fixed by the response struct; `data` objects are
  built from `serde_json::Value` maps, whose keys are sorted lexicographically,
  and snapshot state maps are `BTreeMap`s keyed by id, so identical state
  produces byte-identical JSON.
- `serde_json` is built with the `float_roundtrip` feature so f64 readings and
  snapshot values parse and re-serialize bit-exactly. Snapshot/restore and
  replayed runs therefore match bit-for-bit.
- Native and `wasm32-unknown-unknown` builds run the same command handler over
  the same `sim-core` arithmetic in the same order.

## SemVer compatibility

The crate version (`0.1.0`) follows the workspace release rules. The wire
contract is versioned independently by `schema_version` (`"1.0"`):

- **Major contract bump** (`"2.0"`) for breaking changes to the envelope,
  command names, params, or success/error payload shapes. A `"1.0"` server
  rejects any other request `schema_version` with
  `unsupported_schema_version`.
- **Minor contract bump** (`"1.1"`) for additive commands, additive optional
  request params, or additive response fields. Clients must ignore unknown
  response fields; this crate rejects unknown request fields, so clients must
  only send fields documented for the contract version they declare.
- **Patch contract bump** (`"1.0.x"` is not used on the wire) for non-contract
  fixes; `schema_version` stays `"1.0"` when only messages or internals change.
- Because the crate is pre-`1.0.0`, Cargo SemVer allows breaking crate API
  changes in `0.x` minors; the `schema_version` field is the authoritative
  compatibility signal for JS/WASM consumers.

## Tests

`cargo test -p playground-wasm` runs host-side integration tests in
`tests/session.rs` (no browser required):

- end-to-end session: `validate_circuit` -> `load` -> `set_input` -> `run` ->
  `probe` -> `snapshot` -> `restore` with bit-exact replay;
- switch input, `step`, and capacitive-touch pin readback;
- determinism: two independent sessions produce byte-identical responses,
  repeated snapshots are identical, and snapshot node voltages match the
  `sim-core` golden value;
- malformed JSON, bad envelopes, unknown commands, ERC failure diagnostics
  (with the previous session preserved), invalid session state, and
  domain errors (`unknown_probe`, `unknown_component`, `invalid_duration`,
  `invalid_step_size`, `invalid_snapshot`).

## Not in this crate

Solver modeling limits (ideal sources, linear switches, piecewise-linear
diodes, fixed-step backward Euler, `GMIN`, metadata-only power nets) are
documented in [`sim-core`](../sim-core/README.md). ERC rules and the netlist
schema are documented in [`circuit-core`](../circuit-core).
