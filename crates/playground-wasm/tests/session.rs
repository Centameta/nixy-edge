//! Host-side integration tests for the versioned JSON/WASM facade.
//!
//! Every test drives `Session::handle` directly, so no browser or WASM
//! runtime is required.

use playground_wasm::{SCHEMA_VERSION, Session};
use serde_json::{Value, json};

const RC_FIXTURE: &str = include_str!("../../circuit-core/tests/fixtures/rc-oscilloscope-lab.json");
const TOUCH_FIXTURE: &str =
    include_str!("../../circuit-core/tests/fixtures/capacitive-touch-lab.json");

const BAD_ERC_NETLIST: &str = r#"{
  "schema_version": "1.0",
  "id": "bad-erc",
  "components": [
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "in", "b": "out"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "out", "kind": "signal"}
  ]
}"#;

fn request(command: &str, params: Value) -> String {
    json!({
        "schema_version": SCHEMA_VERSION,
        "command": command,
        "params": params,
    })
    .to_string()
}

fn call(session: &mut Session, command: &str, params: Value) -> Value {
    let raw = session.handle(&request(command, params));
    let response: Value = serde_json::from_str(&raw).expect("response is valid JSON");
    assert_eq!(
        response["schema_version"], SCHEMA_VERSION,
        "response: {raw}"
    );
    let status = response["status"].as_str().expect("status string");
    match status {
        "ok" => {
            assert!(
                response.get("data").is_some(),
                "ok response missing data: {raw}"
            );
            assert!(
                response.get("error").is_none(),
                "ok response has error: {raw}"
            );
        }
        "error" => {
            assert!(
                response.get("error").is_some(),
                "error response missing error: {raw}"
            );
            assert!(
                response.get("data").is_none(),
                "error response has data: {raw}"
            );
        }
        other => panic!("unexpected status {other:?} in {raw}"),
    }
    response
}

fn ok_data(session: &mut Session, command: &str, params: Value) -> Value {
    let response = call(session, command, params);
    assert_eq!(response["status"], "ok", "response: {response}");
    response["data"].clone()
}

fn error_code(session: &mut Session, command: &str, params: Value) -> Value {
    let response = call(session, command, params);
    assert_eq!(response["status"], "error", "response: {response}");
    response["error"].clone()
}

fn netlist_value(json: &str) -> Value {
    serde_json::from_str(json).expect("fixture is JSON")
}

fn loaded_rc_session() -> Session {
    let mut session = Session::new();
    let data = ok_data(
        &mut session,
        "load",
        json!({"netlist": netlist_value(RC_FIXTURE), "step_ns": 10_000}),
    );
    assert_eq!(data["netlist_id"], "rc-oscilloscope-lab");
    assert_eq!(data["step_ns"], 10_000);
    assert_eq!(data["time_ns"], 0);
    session
}

#[test]
fn end_to_end_session_validate_load_input_run_probe_snapshot_restore() {
    let mut session = Session::new();

    let validated = ok_data(
        &mut session,
        "validate_circuit",
        json!({"netlist": netlist_value(RC_FIXTURE)}),
    );
    assert_eq!(validated["valid"], true);
    assert_eq!(validated["netlist_id"], "rc-oscilloscope-lab");
    assert!(
        validated["diagnostics"]
            .as_array()
            .expect("diagnostics array")
            .is_empty()
    );

    let loaded = ok_data(
        &mut session,
        "load",
        json!({"netlist": netlist_value(RC_FIXTURE), "step_ns": 10_000}),
    );
    assert_eq!(loaded["time_ns"], 0);

    // Drive the output GPIO pad high; time must not advance on set_input.
    let input = ok_data(
        &mut session,
        "set_input",
        json!({"input": {"kind": "pin_drive", "component": "GPIO_PA5", "state": "drive_high"}}),
    );
    assert_eq!(input["time_ns"], 0);

    // One tau (R = 10 kohm, C = 100 nF) with a 10 us step.
    let ran = ok_data(&mut session, "run", json!({"duration_ns": 1_000_000}));
    assert_eq!(ran["time_ns"], 1_000_000);

    let v_out = ok_data(&mut session, "probe", json!({"probe": "v_out"}));
    assert_eq!(v_out["probe"], "v_out");
    assert_eq!(v_out["kind"], "net_voltage");
    assert_eq!(v_out["unit"], "V");
    assert_eq!(v_out["time_ns"], 1_000_000);
    let v_out_at_snapshot = v_out["value"].as_f64().expect("numeric probe value");
    // Analytic 3.3 * (1 - e^-1) = 2.086 V; backward Euler at dt = tau/10.
    assert!(
        (2.0..2.15).contains(&v_out_at_snapshot),
        "unexpected v_out {v_out_at_snapshot}"
    );

    let pin = ok_data(&mut session, "read_pin", json!({"component": "GPIO_PA0"}));
    assert_eq!(pin["component"], "GPIO_PA0");
    assert_eq!(pin["logic"], "high");
    assert_eq!(pin["time_ns"], 1_000_000);
    assert!((pin["voltage_v"].as_f64().expect("voltage") - v_out_at_snapshot).abs() < 1e-12);

    let snapshot = ok_data(&mut session, "snapshot", json!({}));
    assert_eq!(snapshot["schema_version"], "1.0");
    assert_eq!(snapshot["netlist_id"], "rc-oscilloscope-lab");
    assert_eq!(snapshot["time_ns"], 1_000_000);
    assert_eq!(snapshot["step_ns"], 10_000);

    // Branch: run another millisecond from the snapshot point.
    let ran_again = ok_data(&mut session, "run", json!({"duration_ns": 1_000_000}));
    assert_eq!(ran_again["time_ns"], 2_000_000);
    let v_out_branch = ok_data(&mut session, "probe", json!({"probe": "v_out"}));
    let branch_value = v_out_branch["value"].as_f64().expect("numeric probe value");
    assert!(branch_value > v_out_at_snapshot);

    // Restore and replay: the restored probe value and the replayed branch
    // must match bit-for-bit.
    let restored = ok_data(&mut session, "restore", json!({"snapshot": snapshot}));
    assert_eq!(restored["time_ns"], 1_000_000);

    let v_out_restored = ok_data(&mut session, "probe", json!({"probe": "v_out"}));
    assert_eq!(v_out_restored["value"], v_out["value"]);
    assert_eq!(v_out_restored["time_ns"], 1_000_000);

    let replayed = ok_data(&mut session, "run", json!({"duration_ns": 1_000_000}));
    assert_eq!(replayed["time_ns"], 2_000_000);
    let v_out_replayed = ok_data(&mut session, "probe", json!({"probe": "v_out"}));
    assert_eq!(v_out_replayed["value"], v_out_branch["value"]);
}

#[test]
fn switch_input_and_step_commands_work() {
    let mut session = Session::new();
    ok_data(
        &mut session,
        "load",
        json!({"netlist": netlist_value(TOUCH_FIXTURE), "step_ns": 1_000}),
    );
    ok_data(
        &mut session,
        "set_input",
        json!({"input": {"kind": "pin_drive", "component": "GPIO_SEND", "state": "drive_high"}}),
    );

    let stepped = ok_data(&mut session, "step", json!({}));
    assert_eq!(stepped["time_ns"], 1_000);

    ok_data(
        &mut session,
        "set_input",
        json!({"input": {"kind": "switch", "component": "SW_FINGER", "closed": true}}),
    );
    let ran = ok_data(&mut session, "run", json!({"duration_ns": 100_000}));
    assert_eq!(ran["time_ns"], 101_000);

    let pin = ok_data(&mut session, "read_pin", json!({"component": "GPIO_RECV"}));
    assert_eq!(pin["logic"], "high");
}

#[test]
fn repeated_runs_are_byte_identical() {
    fn run_sequence() -> Vec<String> {
        let mut session = Session::new();
        let mut outputs = Vec::new();
        let mut send = |session: &mut Session, command: &str, params: Value| {
            outputs.push(session.handle(&request(command, params)));
        };
        send(
            &mut session,
            "validate_circuit",
            json!({"netlist": netlist_value(RC_FIXTURE)}),
        );
        send(
            &mut session,
            "load",
            json!({"netlist": netlist_value(RC_FIXTURE), "step_ns": 10_000}),
        );
        send(
            &mut session,
            "set_input",
            json!({"input": {"kind": "pin_drive", "component": "GPIO_PA5", "state": "drive_high"}}),
        );
        send(&mut session, "run", json!({"duration_ns": 400_000}));
        send(&mut session, "probe", json!({"probe": "v_out"}));
        send(&mut session, "probe", json!({"probe": "pa5_level"}));
        send(&mut session, "read_pin", json!({"component": "GPIO_PA0"}));
        send(&mut session, "snapshot", json!({}));
        send(&mut session, "snapshot", json!({}));
        outputs
    }

    let first = run_sequence();
    let second = run_sequence();
    assert_eq!(first.len(), 9);
    assert_eq!(first, second);
    // Repeated snapshot calls on an unchanged engine are byte-identical.
    assert_eq!(first[7], first[8]);
    // The snapshot response matches the golden sample value from sim-core.
    let snapshot: Value = serde_json::from_str(&first[7]).expect("snapshot response JSON");
    assert_eq!(
        snapshot["data"]["node_voltages"]["out"],
        json!(1.0834568662878028)
    );
}

#[test]
fn malformed_json_and_envelope_errors_are_structured() {
    let mut session = Session::new();

    let response: Value =
        serde_json::from_str(&session.handle("{not json")).expect("valid error envelope");
    assert_eq!(response["status"], "error");
    assert_eq!(response["schema_version"], "1.0");
    assert_eq!(response["error"]["code"], "invalid_json");

    let response: Value =
        serde_json::from_str(&session.handle("[]")).expect("valid error envelope");
    assert_eq!(response["error"]["code"], "invalid_request");

    let response: Value = serde_json::from_str(&session.handle(r#"{"command":"step"}"#))
        .expect("valid error envelope");
    assert_eq!(response["error"]["code"], "invalid_request");

    let response: Value =
        serde_json::from_str(&session.handle(r#"{"schema_version":"2.0","command":"step"}"#))
            .expect("valid error envelope");
    assert_eq!(response["error"]["code"], "unsupported_schema_version");

    let response: Value =
        serde_json::from_str(&session.handle(r#"{"schema_version":"1.0","command":"explode"}"#))
            .expect("valid error envelope");
    assert_eq!(response["error"]["code"], "unknown_command");

    let response: Value = serde_json::from_str(
        &session.handle(r#"{"schema_version":"1.0","command":"step","params":{"unexpected":1}}"#),
    )
    .expect("valid error envelope");
    assert_eq!(response["error"]["code"], "invalid_request");

    let response: Value = serde_json::from_str(
        &session.handle(r#"{"schema_version":"1.0","command":"load","params":{"netlist":"nope"}}"#),
    )
    .expect("valid error envelope");
    assert_eq!(response["error"]["code"], "invalid_netlist");
}

#[test]
fn erc_failures_return_diagnostics_and_leave_session_unchanged() {
    let mut session = loaded_rc_session();
    ok_data(&mut session, "run", json!({"duration_ns": 20_000}));
    let before = session.handle(&request("probe", json!({"probe": "v_out"})));

    let validation_error = error_code(
        &mut session,
        "validate_circuit",
        json!({"netlist": netlist_value(BAD_ERC_NETLIST)}),
    );
    assert_eq!(validation_error["code"], "erc_failed");
    let diagnostics = validation_error["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(!diagnostics.is_empty());
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "E_MISSING_GROUND")
    );

    let load_error = error_code(
        &mut session,
        "load",
        json!({"netlist": netlist_value(BAD_ERC_NETLIST)}),
    );
    assert_eq!(load_error["code"], "erc_failed");
    assert!(load_error["diagnostics"].is_array());

    // The previously loaded circuit is still active at its old time.
    assert!(session.is_loaded());
    let after = session.handle(&request("probe", json!({"probe": "v_out"})));
    assert_eq!(before, after);
}

#[test]
fn invalid_session_state_and_domain_errors_are_structured() {
    let mut session = Session::new();
    for (command, params) in [
        ("step", json!({})),
        ("run", json!({"duration_ns": 1_000})),
        (
            "set_input",
            json!({"input": {"kind": "pin_drive", "component": "GPIO_PA5", "state": "drive_high"}}),
        ),
        ("read_pin", json!({"component": "GPIO_PA0"})),
        ("probe", json!({"probe": "v_out"})),
        ("snapshot", json!({})),
        ("restore", json!({"snapshot": {}})),
    ] {
        let error = error_code(&mut session, command, params);
        assert_eq!(error["code"], "no_session", "command {command}: {error}");
    }

    let mut session = loaded_rc_session();
    let error = error_code(&mut session, "probe", json!({"probe": "missing"}));
    assert_eq!(error["code"], "unknown_probe");
    assert_eq!(error["details"]["probe"], "missing");

    let error = error_code(&mut session, "read_pin", json!({"component": "R1"}));
    assert_eq!(error["code"], "unknown_component");
    assert_eq!(error["details"]["component"], "R1");

    let error = error_code(
        &mut session,
        "set_input",
        json!({"input": {"kind": "pin_drive", "component": "GPIO_NOPE", "state": "drive_high"}}),
    );
    assert_eq!(error["code"], "unknown_component");

    let error = error_code(
        &mut session,
        "set_input",
        json!({"input": {"kind": "pin_drive", "component": "GPIO_PA5", "state": "sideways"}}),
    );
    assert_eq!(error["code"], "invalid_request");

    let error = error_code(&mut session, "run", json!({"duration_ns": 15_000}));
    assert_eq!(error["code"], "invalid_duration");
    assert_eq!(error["details"]["duration_ns"], 15_000);
    assert_eq!(error["details"]["step_ns"], 10_000);

    let error = error_code(
        &mut session,
        "load",
        json!({"netlist": netlist_value(RC_FIXTURE), "step_ns": 0}),
    );
    assert_eq!(error["code"], "invalid_step_size");

    // Malformed snapshot object and mismatched snapshot both fail cleanly and
    // leave the engine untouched.
    let error = error_code(&mut session, "restore", json!({"snapshot": {"time_ns": 1}}));
    assert_eq!(error["code"], "invalid_snapshot");

    let snapshot = ok_data(&mut session, "snapshot", json!({}));
    let mut wrong = snapshot.clone();
    wrong["netlist_id"] = json!("some-other-netlist");
    let error = error_code(&mut session, "restore", json!({"snapshot": wrong}));
    assert_eq!(error["code"], "invalid_snapshot");
    assert!(session.is_loaded());

    let after = ok_data(&mut session, "snapshot", json!({}));
    assert_eq!(after, snapshot);
}

#[test]
fn default_dispatch_session_is_usable_without_browser() {
    let validate = playground_wasm::dispatch(&request(
        "validate_circuit",
        json!({"netlist": netlist_value(RC_FIXTURE)}),
    ));
    let validate: Value = serde_json::from_str(&validate).expect("valid response");
    assert_eq!(validate["status"], "ok");

    let load = playground_wasm::dispatch(&request(
        "load",
        json!({"netlist": netlist_value(RC_FIXTURE), "step_ns": 10_000}),
    ));
    let load: Value = serde_json::from_str(&load).expect("valid response");
    assert_eq!(load["status"], "ok");

    let step = playground_wasm::dispatch(&request("step", json!({})));
    let step: Value = serde_json::from_str(&step).expect("valid response");
    assert_eq!(step["status"], "ok");
    assert_eq!(step["data"]["time_ns"], 10_000);

    assert_eq!(
        playground_wasm::PLAYGROUND_WASM_VERSION,
        env!("CARGO_PKG_VERSION")
    );
}
