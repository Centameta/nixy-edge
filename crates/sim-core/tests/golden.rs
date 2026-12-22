//! Golden JSON determinism: repeated fresh runs must produce byte-identical
//! output, and that output must match the checked-in fixture.

use circuit_core::Netlist;
use sim_core::{DriveState, Engine, Input};

const RC_LAB_FIXTURE: &str =
    include_str!("../../circuit-core/tests/fixtures/rc-oscilloscope-lab.json");
const GOLDEN_FIXTURE: &str = include_str!("fixtures/rc-charge-golden.json");
const STEP_NS: u64 = 10_000;
const STEPS: u64 = 100;

/// Rounds to six decimal places so the golden file is readable and stable;
/// rounding is deterministic and the same on native and WASM.
fn round6(value: f64) -> f64 {
    let rounded = (value * 1_000_000.0).round() / 1_000_000.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

fn run_golden() -> String {
    let netlist = Netlist::from_json_str(RC_LAB_FIXTURE).expect("rc lab fixture");
    let mut engine = Engine::load_with_step(&netlist, STEP_NS).expect("engine");
    engine
        .set_input(Input::PinDrive {
            component: "GPIO_PA5".to_owned(),
            state: DriveState::DriveHigh,
        })
        .expect("drive PA5");

    let mut samples = Vec::new();
    for index in 1..=STEPS {
        let time_ns = engine.step().expect("step");
        if index % 5 == 0 {
            let v_out = round6(engine.probe("v_out").expect("v_out").value);
            let pa5_level = round6(engine.probe("pa5_level").expect("pa5_level").value);
            samples.push(serde_json::json!({
                "time_ns": time_ns,
                "v_out": v_out,
                "pa5_level": pa5_level,
            }));
        }
    }
    let document = serde_json::json!({
        "netlist_id": engine.netlist_id(),
        "step_ns": engine.step_ns(),
        "samples": samples,
    });
    let mut text = serde_json::to_string_pretty(&document).expect("serialize golden");
    text.push('\n');
    text
}

#[test]
fn golden_output_is_byte_identical_across_repeated_runs() {
    let first = run_golden();
    let second = run_golden();
    assert_eq!(first, second, "repeated runs must be byte-identical");
    assert_eq!(
        first, GOLDEN_FIXTURE,
        "golden output changed; actual output:\n{first}"
    );
}

#[test]
fn golden_samples_track_the_analytic_rc_charge() {
    let value: serde_json::Value = serde_json::from_str(GOLDEN_FIXTURE).expect("golden json");
    assert_eq!(value["netlist_id"], "rc-oscilloscope-lab");
    assert_eq!(value["step_ns"], STEP_NS);
    let samples = value["samples"].as_array().expect("samples array");
    assert_eq!(samples.len(), 20);

    let tau_s = 10_000.0 * 1e-7; // R1 10 kohm, C1 100 nF = 1 ms
    let supply = 3.3;
    let mut previous = 0.0_f64;
    for sample in samples {
        let time_ns = sample["time_ns"].as_u64().expect("time_ns");
        let v_out = sample["v_out"].as_f64().expect("v_out");
        let expected = supply * (1.0 - (-(time_ns as f64 * 1e-9) / tau_s).exp());
        assert!(
            (v_out - expected).abs() < 0.01 * supply,
            "t = {time_ns} ns: v_out {v_out} vs analytic {expected}"
        );
        assert!(v_out >= previous, "golden samples must be monotonic");
        previous = v_out;
        assert_eq!(sample["pa5_level"].as_f64(), Some(1.0));
    }
    // Final sample is at 1 ms = one time constant; backward Euler at 10 us
    // steps gives about 2.081 V against the analytic 2.080 V.
    let last = &samples[19];
    let last_v = last["v_out"].as_f64().expect("v_out");
    assert!(
        (2.0..2.2).contains(&last_v),
        "unexpected final v_out {last_v}"
    );
}
