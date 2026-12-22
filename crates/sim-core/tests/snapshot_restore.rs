//! Snapshot / restore must reproduce an uninterrupted run bit-for-bit.

use circuit_core::Netlist;
use sim_core::{DriveState, Engine, Input, SimError, Snapshot};

const RC_LAB_FIXTURE: &str =
    include_str!("../../circuit-core/tests/fixtures/rc-oscilloscope-lab.json");
const CHARGE_FIXTURE: &str = include_str!("fixtures/rc-analytic-charge.json");
const STEP_NS: u64 = 10_000;

fn lab_engine(step_ns: u64) -> Engine {
    let netlist = Netlist::from_json_str(RC_LAB_FIXTURE).expect("rc lab fixture");
    let mut engine = Engine::load_with_step(&netlist, step_ns).expect("rc lab engine");
    engine
        .set_input(Input::PinDrive {
            component: "GPIO_PA5".to_owned(),
            state: DriveState::DriveHigh,
        })
        .expect("drive PA5");
    engine
}

fn assert_probes_identical(left: &Engine, right: &Engine) {
    for probe in ["v_out", "pa5_level"] {
        let a = left.probe(probe).expect("probe left");
        let b = right.probe(probe).expect("probe right");
        assert_eq!(a, b, "probe {probe} differs after restore");
        assert_eq!(
            a.value.to_bits(),
            b.value.to_bits(),
            "probe {probe} is not bit-identical"
        );
    }
}

#[test]
fn snapshot_restore_reproduces_uninterrupted_run_bit_for_bit() {
    // Reference: 80 steps without interruption.
    let mut reference = lab_engine(STEP_NS);
    reference.run(40 * STEP_NS).expect("run 400 us");
    let midpoint = reference.snapshot();
    let midpoint_probe = reference.probe("v_out").expect("v_out");
    let midpoint_pin = reference.read_pin("GPIO_PA0").expect("pin");
    reference.run(40 * STEP_NS).expect("run 400 us");
    let reference_snapshot = reference.snapshot();
    let reference_json = reference_snapshot
        .to_json()
        .expect("reference snapshot json");

    // Branched run: fresh engine restored from the midpoint snapshot.
    let mut branched = lab_engine(STEP_NS);
    branched.restore(&midpoint).expect("restore midpoint");
    assert_eq!(branched.time_ns(), midpoint.time_ns);
    assert_eq!(
        branched.probe("v_out").expect("v_out").value.to_bits(),
        midpoint_probe.value.to_bits()
    );
    assert_eq!(branched.read_pin("GPIO_PA0").expect("pin"), midpoint_pin);
    branched.run(40 * STEP_NS).expect("run 400 us");
    let branched_snapshot = branched.snapshot();
    let branched_json = branched_snapshot.to_json().expect("branched snapshot json");

    assert_eq!(reference.time_ns(), branched.time_ns());
    assert_eq!(reference_snapshot, branched_snapshot);
    assert_eq!(
        reference_json, branched_json,
        "snapshot JSON must be byte-identical after restore"
    );
    assert_probes_identical(&reference, &branched);

    // Snapshot JSON round-trip must preserve every bit.
    let round_tripped = Snapshot::from_json(&midpoint.to_json().expect("json")).expect("parse");
    assert_eq!(round_tripped, midpoint);
    assert_eq!(
        round_tripped.to_json().expect("json"),
        midpoint.to_json().expect("json")
    );

    // Restoring the t = 0 snapshot into a fresh engine must match a full run.
    let fresh = lab_engine(STEP_NS);
    let origin = fresh.snapshot();
    let mut from_origin = lab_engine(STEP_NS);
    from_origin.restore(&origin).expect("restore origin");
    from_origin.run(80 * STEP_NS).expect("run 800 us");
    assert_eq!(
        from_origin.snapshot().to_json().expect("json"),
        reference_json
    );
}

#[test]
fn restore_rejects_snapshots_from_other_netlists_steps_or_with_bad_state() {
    let mut engine = lab_engine(STEP_NS);
    engine.run(10 * STEP_NS).expect("run");
    let snapshot = engine.snapshot();

    // Different netlist.
    let other_netlist = Netlist::from_json_str(CHARGE_FIXTURE).expect("charge fixture");
    let mut other = Engine::load_with_step(&other_netlist, STEP_NS).expect("other engine");
    assert!(matches!(
        other.restore(&snapshot),
        Err(SimError::InvalidSnapshot { .. })
    ));

    // Different step size.
    let mut different_step = lab_engine(2 * STEP_NS);
    assert!(matches!(
        different_step.restore(&snapshot),
        Err(SimError::InvalidSnapshot { .. })
    ));

    // Non-zero ground voltage.
    let mut bad_ground = snapshot.clone();
    bad_ground.node_voltages.insert("gnd".to_owned(), 1.0);
    assert!(matches!(
        engine.restore(&bad_ground),
        Err(SimError::InvalidSnapshot { .. })
    ));

    // Missing capacitor state.
    let mut missing_capacitor = snapshot.clone();
    missing_capacitor.capacitor_voltages.remove("C1");
    assert!(matches!(
        engine.restore(&missing_capacitor),
        Err(SimError::InvalidSnapshot { .. })
    ));

    // Non-finite node voltage.
    let mut non_finite = snapshot.clone();
    non_finite.node_voltages.insert("out".to_owned(), f64::NAN);
    assert!(matches!(
        engine.restore(&non_finite),
        Err(SimError::InvalidSnapshot { .. })
    ));

    // Wrong schema version.
    let mut wrong_version = snapshot.clone();
    wrong_version.schema_version = "2.0".to_owned();
    assert!(matches!(
        engine.restore(&wrong_version),
        Err(SimError::InvalidSnapshot { .. })
    ));

    // A rejected restore must leave the engine state untouched.
    assert_eq!(engine.snapshot(), snapshot);
}

#[test]
fn step_after_snapshot_near_max_time_reports_overflow() {
    let mut engine = lab_engine(STEP_NS);
    let mut snapshot = engine.snapshot();
    snapshot.time_ns = u64::MAX - (STEP_NS - 1);
    engine.restore(&snapshot).expect("restore");
    assert_eq!(
        engine.step(),
        Err(SimError::TimeOverflow),
        "time overflow must be a structured error"
    );
}
