//! Analytic RC charge and discharge checks plus the step-size trade-off.
//!
//! The transient solver is fixed-step backward Euler. For a step `dt` with
//! `x = dt / tau`, one step multiplies the capacitor's remaining voltage by
//! `1 / (1 + x)`. Over `n = t / dt` steps this is `(1 + x)^-n` instead of
//! `exp(-t / tau)`, so the solver is first-order accurate: the worst-case
//! voltage error scales roughly with `dt / (4 * tau)` of the source step.
//! The tests below pin the tolerance for `dt = tau / 200` (0.2% of `Vs`) and
//! assert that halving the step monotonically reduces the error. The measured
//! table lives in `crates/sim-core/README.md`.

use circuit_core::Netlist;
use sim_core::Engine;

const CHARGE_FIXTURE: &str = include_str!("fixtures/rc-analytic-charge.json");
const DISCHARGE_FIXTURE: &str = include_str!("fixtures/rc-analytic-discharge.json");

const R_OHM: f64 = 10_000.0;
const C_F: f64 = 1e-7;
const V_S: f64 = 3.3;
const TAU_S: f64 = R_OHM * C_F;
const TAU_NS: u64 = 1_000_000;

fn charge_engine(step_ns: u64) -> Engine {
    let netlist = Netlist::from_json_str(CHARGE_FIXTURE).expect("charge fixture");
    Engine::load_with_step(&netlist, step_ns).expect("charge engine")
}

fn discharge_engine(step_ns: u64) -> Engine {
    let netlist = Netlist::from_json_str(DISCHARGE_FIXTURE).expect("discharge fixture");
    Engine::load_with_step(&netlist, step_ns).expect("discharge engine")
}

fn assert_close(actual: f64, expected: f64, tolerance: f64, context: &str) {
    let error = (actual - expected).abs();
    assert!(
        error <= tolerance,
        "{context}: actual {actual} vs expected {expected}, error {error} > tolerance {tolerance}"
    );
}

#[test]
fn rc_charge_matches_analytic_formula_within_stated_tolerance() {
    // dt = tau / 200 = 5 us; simulate 5 tau (5 ms) in 1000 steps.
    let step_ns = TAU_NS / 200;
    let mut engine = charge_engine(step_ns);
    let tolerance_v = 0.002 * V_S;
    let tolerance_i = 0.002 * V_S / R_OHM;
    let mut max_voltage_error = 0.0_f64;
    let mut max_current_error = 0.0_f64;
    let mut previous = 0.0;

    for _ in 0..1_000 {
        let time_ns = engine.step().expect("step");
        let t_s = time_ns as f64 * 1e-9;
        let expected_v = V_S * (1.0 - (-t_s / TAU_S).exp());
        let expected_i = (V_S - expected_v) / R_OHM;
        let voltage = engine.probe("v_out").expect("v_out").value;
        let current = engine.probe("i_r1").expect("i_r1").value;

        assert!(voltage >= previous, "charge curve must be monotonic");
        previous = voltage;

        let voltage_error = (voltage - expected_v).abs();
        let current_error = (current - expected_i).abs();
        max_voltage_error = max_voltage_error.max(voltage_error);
        max_current_error = max_current_error.max(current_error);
        assert!(
            voltage_error <= tolerance_v,
            "t = {t_s} s: voltage {voltage} vs analytic {expected_v} (error {voltage_error})"
        );
        assert!(
            current_error <= tolerance_i,
            "t = {t_s} s: current {current} vs analytic {expected_i} (error {current_error})"
        );
    }

    // At 5 tau the capacitor is within 0.7% of the supply.
    let final_v = engine.probe("v_out").expect("v_out").value;
    assert!((final_v - V_S).abs() < 0.01 * V_S);
    // Confirm the measured error really is well inside the stated bound.
    assert!(max_voltage_error < tolerance_v);
    assert!(max_current_error < tolerance_i);
    assert_eq!(engine.time_ns(), 5 * TAU_NS);
}

#[test]
fn rc_discharge_matches_analytic_formula_within_stated_tolerance() {
    // dt = tau / 200 = 5 us; simulate 5 tau (5 ms) in 1000 steps.
    let step_ns = TAU_NS / 200;
    let mut engine = discharge_engine(step_ns);
    let tolerance_v = 0.002 * V_S;
    let tolerance_i = 0.002 * V_S / R_OHM;
    let mut previous = V_S;

    // Initial solve must reflect the capacitor's initial voltage.
    let initial_v = engine.probe("v_out").expect("v_out").value;
    assert_close(initial_v, V_S, 0.002 * V_S, "initial capacitor voltage");

    for _ in 0..1_000 {
        let time_ns = engine.step().expect("step");
        let t_s = time_ns as f64 * 1e-9;
        let expected_v = V_S * (-t_s / TAU_S).exp();
        let expected_i = expected_v / R_OHM;
        let voltage = engine.probe("v_out").expect("v_out").value;
        let current = engine.probe("i_r1").expect("i_r1").value;

        assert!(voltage <= previous, "discharge curve must be monotonic");
        previous = voltage;

        assert!(
            (voltage - expected_v).abs() <= tolerance_v,
            "t = {t_s} s: voltage {voltage} vs analytic {expected_v}"
        );
        assert!(
            (current - expected_i).abs() <= tolerance_i,
            "t = {t_s} s: current {current} vs analytic {expected_i}"
        );
    }

    let final_v = engine.probe("v_out").expect("v_out").value;
    assert!(
        final_v < 0.01 * V_S,
        "capacitor should be discharged at 5 tau"
    );
}

fn max_charge_error_fraction(divisor: u64) -> f64 {
    let step_ns = TAU_NS / divisor;
    let mut engine = charge_engine(step_ns);
    let mut max_error = 0.0_f64;
    for _ in 0..5 * divisor {
        let time_ns = engine.step().expect("step");
        let t_s = time_ns as f64 * 1e-9;
        let expected = V_S * (1.0 - (-t_s / TAU_S).exp());
        let actual = engine.probe("v_out").expect("v_out").value;
        max_error = max_error.max((actual - expected).abs() / V_S);
    }
    max_error
}

#[test]
fn smaller_step_size_monotonically_reduces_backward_euler_error() {
    let divisors = [10_u64, 25, 50, 100, 200, 400];
    let errors: Vec<f64> = divisors
        .iter()
        .map(|divisor| max_charge_error_fraction(*divisor))
        .collect();

    for window in errors.windows(2) {
        assert!(
            window[1] < window[0],
            "halving dt must reduce error: {errors:?}"
        );
    }

    // Stated bounds for the worst-case error over 0..5 tau, as a fraction of Vs.
    let bounds = [0.03, 0.012, 0.006, 0.003, 0.0015, 0.001];
    for ((divisor, error), bound) in divisors.iter().zip(&errors).zip(bounds) {
        assert!(
            *error <= bound,
            "dt = tau/{divisor}: error {error} exceeds stated bound {bound}"
        );
    }
    // First-order convergence: 4x smaller step should cut error by roughly 4x.
    let coarse = errors[2]; // tau / 50
    let fine = errors[5]; // tau / 400, 8x smaller
    assert!(
        coarse / fine > 6.0,
        "expected first-order convergence, got ratio {}",
        coarse / fine
    );
}
