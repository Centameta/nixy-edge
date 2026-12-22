//! DC operating point, diode/switch models, pin driver boundary, and
//! structured error paths (no panics on invalid or singular circuits).

use circuit_core::Netlist;
use sim_core::{DriveState, Engine, Input, LogicLevel, PinBank, PinDriver, SimError};

const TOUCH_FIXTURE: &str =
    include_str!("../../circuit-core/tests/fixtures/capacitive-touch-lab.json");
const CHARGE_FIXTURE: &str = include_str!("fixtures/rc-analytic-charge.json");

const DIVIDER_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "divider",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 10, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "in", "b": "mid"}},
    {"id": "R2", "kind": "resistor", "resistance": {"value": 3000, "unit": "ohm"},
     "pins": {"a": "mid", "b": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "mid", "kind": "signal"}
  ],
  "probes": [
    {"id": "i_r1", "kind": "current", "component": "R1", "unit": "A"},
    {"id": "v_mid", "kind": "net_voltage", "net": "mid", "unit": "V"}
  ]
}"#;

const DIODE_FORWARD_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "diode-forward",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 5, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "in", "b": "mid"}},
    {"id": "D1", "kind": "diode", "forward_voltage": {"value": 0.7, "unit": "V"},
     "pins": {"anode": "mid", "cathode": "out"}},
    {"id": "R2", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "out", "b": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "mid", "kind": "signal"},
    {"id": "out", "kind": "signal"}
  ],
  "probes": [
    {"id": "i_d1", "kind": "current", "component": "D1", "unit": "A"},
    {"id": "v_mid", "kind": "net_voltage", "net": "mid", "unit": "V"},
    {"id": "v_out", "kind": "net_voltage", "net": "out", "unit": "V"}
  ]
}"#;

const DIODE_REVERSE_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "diode-reverse",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 5, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "in", "b": "mid"}},
    {"id": "D1", "kind": "diode", "forward_voltage": {"value": 0.7, "unit": "V"},
     "pins": {"anode": "out", "cathode": "mid"}},
    {"id": "R2", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "out", "b": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "mid", "kind": "signal"},
    {"id": "out", "kind": "signal"}
  ],
  "probes": [
    {"id": "i_d1", "kind": "current", "component": "D1", "unit": "A"},
    {"id": "v_mid", "kind": "net_voltage", "net": "mid", "unit": "V"},
    {"id": "v_out", "kind": "net_voltage", "net": "out", "unit": "V"}
  ]
}"#;

const SWITCH_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "switch-lab",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 5, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "SW1", "kind": "switch", "closed": false,
     "pins": {"a": "in", "b": "out"}},
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "out", "b": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "out", "kind": "signal"}
  ],
  "probes": [
    {"id": "v_out", "kind": "net_voltage", "net": "out", "unit": "V"}
  ]
}"#;

const SWITCH_ZERO_ON_RESISTANCE_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "switch-zero-on",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 5, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "SW1", "kind": "switch", "closed": true,
     "on_resistance": {"value": 0, "unit": "ohm"},
     "pins": {"a": "in", "b": "out"}},
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "out", "b": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "out", "kind": "signal"}
  ],
  "probes": [
    {"id": "v_out", "kind": "net_voltage", "net": "out", "unit": "V"}
  ]
}"#;

const SINGULAR_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "parallel-sources",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 3.3, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "V2", "kind": "voltage_source", "voltage": {"value": 3.3, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"}
  ]
}"#;

const MISSING_GROUND_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "no-ground",
  "components": [
    {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "a", "b": "b"}}
  ],
  "nets": [
    {"id": "a", "kind": "signal"},
    {"id": "b", "kind": "signal"}
  ]
}"#;

const ZERO_RESISTOR_JSON: &str = r#"{
  "schema_version": "1.0",
  "id": "zero-resistor",
  "components": [
    {"id": "V1", "kind": "voltage_source", "voltage": {"value": 3.3, "unit": "V"},
     "pins": {"pos": "in", "neg": "gnd"}},
    {"id": "R1", "kind": "resistor", "resistance": {"value": 0, "unit": "ohm"},
     "pins": {"a": "in", "b": "out"}},
    {"id": "R2", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
     "pins": {"a": "out", "b": "gnd"}}
  ],
  "nets": [
    {"id": "gnd", "kind": "ground"},
    {"id": "in", "kind": "signal"},
    {"id": "out", "kind": "signal"}
  ]
}"#;

fn netlist(json: &str) -> Netlist {
    Netlist::from_json_str(json).expect("valid schema fixture")
}

#[test]
fn dc_operating_point_solves_voltage_divider() {
    let engine = Engine::load(&netlist(DIVIDER_JSON)).expect("divider engine");
    let op = engine.operating_point().expect("operating point");
    // GMIN (1e-12 S per node) perturbs node voltages by well under 1 uV here.
    assert!((op.node_voltages["mid"] - 7.5).abs() < 1e-6);
    assert!((op.node_voltages["in"] - 10.0).abs() < 1e-6);
    assert_eq!(op.node_voltages["gnd"], 0.0);
    assert!((op.component_currents["R1"] - 0.0025).abs() < 1e-9);
    assert!((op.component_currents["R2"] - 0.0025).abs() < 1e-9);
    // Voltage source current uses passive sign (pos -> neg), so a source
    // delivering 2.5 mA reports -2.5 mA.
    assert!((op.component_currents["V1"] + 0.0025).abs() < 1e-9);
    // The operating point must not advance time.
    assert_eq!(engine.time_ns(), 0);
}

#[test]
fn dc_operating_point_treats_capacitors_as_open() {
    let engine = Engine::load(&netlist(CHARGE_FIXTURE)).expect("charge engine");
    let op = engine.operating_point().expect("operating point");
    assert!((op.node_voltages["out"] - 3.3).abs() < 1e-6);
    assert!(op.component_currents["R1"].abs() < 1e-9);
    assert_eq!(op.component_currents["C1"], 0.0);
}

#[test]
fn diode_conducts_in_forward_bias_with_piecewise_linear_drop() {
    let engine = Engine::load(&netlist(DIODE_FORWARD_JSON)).expect("diode engine");
    let op = engine.operating_point().expect("operating point");
    // (5 - 0.7) / (1 kohm + 1 ohm + 1 kohm) = 2.1489 mA.
    let expected_current = (5.0 - 0.7) / 2001.0;
    let expected_out = expected_current * 1000.0;
    let v_out = op.node_voltages["out"];
    let v_mid = op.node_voltages["mid"];
    assert!((v_out - expected_out).abs() < 1e-6);
    assert!((op.component_currents["D1"] - expected_current).abs() < 1e-9);
    // Diode drop = Vf + I * Ron = 0.7 + 2.1489 mA * 1 ohm.
    let drop = v_mid - v_out;
    assert!((drop - (0.7 + expected_current)).abs() < 1e-6);
}

#[test]
fn diode_blocks_in_reverse_bias() {
    let engine = Engine::load(&netlist(DIODE_REVERSE_JSON)).expect("diode engine");
    let op = engine.operating_point().expect("operating point");
    assert!((op.node_voltages["mid"] - 5.0).abs() < 1e-6);
    assert!(op.node_voltages["out"].abs() < 1e-6);
    assert!(op.component_currents["D1"].abs() < 1e-9);
}

#[test]
fn switch_input_toggles_dc_operating_point() {
    let mut engine = Engine::load(&netlist(SWITCH_JSON)).expect("switch engine");
    let open = engine.operating_point().expect("open op");
    assert!(
        open.node_voltages["out"].abs() < 1e-6,
        "open switch should isolate the load"
    );
    let time_before = engine.time_ns();
    engine
        .set_input(Input::Switch {
            component: "SW1".to_owned(),
            closed: true,
        })
        .expect("close switch");
    assert_eq!(
        engine.time_ns(),
        time_before,
        "set_input must not advance time"
    );
    let closed = engine.operating_point().expect("closed op");
    assert!((closed.node_voltages["out"] - 4.999_95).abs() < 1e-4);

    engine
        .set_input(Input::Switch {
            component: "SW1".to_owned(),
            closed: false,
        })
        .expect("open switch");
    let reopened = engine.operating_point().expect("reopened op");
    assert!(reopened.node_voltages["out"].abs() < 1e-6);
}

#[test]
fn switch_with_zero_on_resistance_uses_a_floor_without_panicking() {
    let engine = Engine::load(&netlist(SWITCH_ZERO_ON_RESISTANCE_JSON)).expect("switch engine");
    let op = engine.operating_point().expect("operating point");
    assert!((op.node_voltages["out"] - 5.0).abs() < 1e-6);
    assert!((op.component_currents["R1"] - 0.005).abs() < 1e-9);
}

#[test]
fn probe_reports_kind_unit_and_time() {
    let mut engine = Engine::load(&netlist(DIVIDER_JSON)).expect("divider engine");
    engine.run(2_000).expect("run 2 us");
    let v_mid = engine.probe("v_mid").expect("v_mid");
    assert_eq!(v_mid.probe, "v_mid");
    assert_eq!(v_mid.kind, "net_voltage");
    assert_eq!(v_mid.unit, "V");
    assert_eq!(v_mid.time_ns, 2_000);
    let i_r1 = engine.probe("i_r1").expect("i_r1");
    assert_eq!(i_r1.kind, "current");
    assert_eq!(i_r1.unit, "A");
    assert!((i_r1.value - 0.0025).abs() < 1e-9);
}

#[test]
fn pin_driver_trait_drives_pads_and_sets_threshold() {
    struct ThresholdDriver;

    impl PinDriver for ThresholdDriver {
        fn drive_state(&self, component: &str) -> DriveState {
            if component == "GPIO_SEND" {
                DriveState::DriveHigh
            } else {
                DriveState::HiZ
            }
        }

        fn logic_threshold_v(&self, _component: &str) -> f64 {
            2.0
        }
    }

    let mut engine = Engine::load_with_step(&netlist(TOUCH_FIXTURE), 1_000).expect("touch engine");
    engine
        .apply_pin_driver(&ThresholdDriver)
        .expect("apply driver");
    assert_eq!(engine.read_pin("GPIO_RECV").expect("pin").threshold_v, 2.0);
    assert_eq!(
        engine.read_pin("GPIO_RECV").expect("pin").logic,
        LogicLevel::Low
    );
    engine.run(1_000_000).expect("run 1 ms");
    let reading = engine.read_pin("GPIO_RECV").expect("pin");
    assert_eq!(reading.logic, LogicLevel::High);
    assert!(reading.voltage_v > 3.2);
}

#[test]
fn pin_bank_and_threshold_override_are_supported() {
    let mut engine = Engine::load_with_step(&netlist(TOUCH_FIXTURE), 1_000).expect("touch engine");
    let mut bank = PinBank::new();
    bank.set_drive("GPIO_SEND", DriveState::DriveHigh);
    bank.set_threshold("GPIO_RECV", 3.0);
    engine.apply_pin_driver(&bank).expect("apply bank");
    assert_eq!(engine.read_pin("GPIO_RECV").expect("pin").threshold_v, 3.0);
    engine.run(1_000_000).expect("run 1 ms");
    // 3.0 V threshold is above the final pad voltage (~3.299 V? no: 3.3 V
    // through 1 ohm and 1 Mohm gives 3.299997 V, still above 3.0).
    assert_eq!(
        engine.read_pin("GPIO_RECV").expect("pin").logic,
        LogicLevel::High
    );

    engine
        .set_logic_threshold("GPIO_RECV", 3.31)
        .expect("set threshold");
    assert_eq!(
        engine.read_pin("GPIO_RECV").expect("pin").logic,
        LogicLevel::Low,
        "3.31 V threshold must read the 3.3 V pad as low"
    );
}

#[test]
fn invalid_pin_driver_threshold_is_rejected_without_partial_updates() {
    let mut engine = Engine::load_with_step(&netlist(TOUCH_FIXTURE), 1_000).expect("touch engine");
    let mut bank = PinBank::new();
    bank.set_drive("GPIO_SEND", DriveState::DriveHigh);
    bank.set_threshold("GPIO_RECV", -1.0);
    let result = engine.apply_pin_driver(&bank);
    assert!(matches!(result, Err(SimError::InvalidInput { .. })));
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.pin_states["GPIO_SEND"].drive, DriveState::HiZ);
    assert_eq!(snapshot.pin_states["GPIO_RECV"].threshold_v, 1.65);

    for bad in [0.0, -2.0, f64::NAN, f64::INFINITY] {
        let result = engine.set_logic_threshold("GPIO_RECV", bad);
        assert!(
            matches!(result, Err(SimError::InvalidInput { .. })),
            "threshold {bad} must be rejected"
        );
    }
}

#[test]
fn singular_circuit_returns_structured_error_instead_of_panicking() {
    let result = Engine::load(&netlist(SINGULAR_JSON));
    match result {
        Err(SimError::Singular { time_ns, .. }) => assert_eq!(time_ns, 0),
        other => panic!("expected Singular error, got {other:?}"),
    }
}

#[test]
fn invalid_netlists_return_structured_diagnostics() {
    let missing_ground = Engine::load(&netlist(MISSING_GROUND_JSON));
    match missing_ground {
        Err(SimError::InvalidNetlist { diagnostics }) => {
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code.as_str() == "E_MISSING_GROUND"),
                "expected E_MISSING_GROUND in {diagnostics:?}"
            );
        }
        other => panic!("expected InvalidNetlist, got {other:?}"),
    }

    let zero_resistor = Engine::load(&netlist(ZERO_RESISTOR_JSON));
    match zero_resistor {
        Err(SimError::InvalidNetlist { diagnostics }) => {
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code.as_str() == "E_INVALID_VALUE"),
                "expected E_INVALID_VALUE in {diagnostics:?}"
            );
        }
        other => panic!("expected InvalidNetlist, got {other:?}"),
    }
}

#[test]
fn malformed_json_and_invalid_requests_return_structured_errors() {
    assert!(matches!(Engine::load_json("{"), Err(SimError::Json(_))));

    let netlist = netlist(DIVIDER_JSON);
    assert!(matches!(
        Engine::load_with_step(&netlist, 0),
        Err(SimError::InvalidStepSize { step_ns: 0 })
    ));

    let mut engine = Engine::load_with_step(&netlist, 1_000).expect("divider engine");
    assert!(matches!(
        engine.run(1_500),
        Err(SimError::InvalidDuration {
            duration_ns: 1_500,
            step_ns: 1_000
        })
    ));
    assert!(matches!(
        engine.set_input(Input::Switch {
            component: "R1".to_owned(),
            closed: true,
        }),
        Err(SimError::UnknownComponent { .. })
    ));
    assert!(matches!(
        engine.set_input(Input::PinDrive {
            component: "GPIO_MISSING".to_owned(),
            state: DriveState::DriveHigh,
        }),
        Err(SimError::UnknownComponent { .. })
    ));
    assert!(matches!(
        engine.read_pin("R1"),
        Err(SimError::UnknownComponent { .. })
    ));
    assert!(matches!(
        engine.probe("missing_probe"),
        Err(SimError::UnknownProbe { .. })
    ));
    assert!(matches!(
        engine.set_logic_threshold("R1", 1.0),
        Err(SimError::UnknownComponent { .. })
    ));
}
