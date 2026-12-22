//! Capacitive touch-pad regression: a 20 pF pad charges through 1 Mohm; a
//! closed 100 pF finger branch makes the pad charge clearly more slowly.
//!
//! This uses the shared `circuit-core` contract fixture
//! `capacitive-touch-lab.json` (GPIO_SEND on `send`, GPIO_RECV on `receive`,
//! R1 1 Mohm, C_PAD 20 pF, C_FINGER 100 pF behind SW_FINGER). The model is a
//! lumped RC network only: no pad geometry, noise, or human grounding path.

use circuit_core::Netlist;
use sim_core::{DriveState, Engine, Input, LogicLevel};

const TOUCH_FIXTURE: &str =
    include_str!("../../circuit-core/tests/fixtures/capacitive-touch-lab.json");
const STEP_NS: u64 = 1_000;
const MAX_STEPS: u64 = 2_000;

fn touch_engine() -> Engine {
    let netlist = Netlist::from_json_str(TOUCH_FIXTURE).expect("touch fixture");
    let mut engine = Engine::load_with_step(&netlist, STEP_NS).expect("touch engine");
    engine
        .set_input(Input::PinDrive {
            component: "GPIO_SEND".to_owned(),
            state: DriveState::DriveHigh,
        })
        .expect("drive send pin");
    engine
}

/// Steps until GPIO_RECV reads logic high and returns the elapsed time in ns.
fn time_to_threshold(finger_closed: bool) -> (u64, f64) {
    let mut engine = touch_engine();
    engine
        .set_input(Input::Switch {
            component: "SW_FINGER".to_owned(),
            closed: finger_closed,
        })
        .expect("set finger switch");
    assert_eq!(
        engine.read_pin("GPIO_RECV").expect("pin").logic,
        LogicLevel::Low,
        "pad must start discharged"
    );

    for _ in 0..MAX_STEPS {
        let time_ns = engine.step().expect("step");
        if engine.read_pin("GPIO_RECV").expect("pin").logic == LogicLevel::High {
            let voltage = engine.probe("v_receive").expect("v_receive").value;
            return (time_ns, voltage);
        }
    }
    panic!("receive pad never reached the logic threshold");
}

#[test]
fn finger_branch_clearly_increases_pad_charge_time() {
    let (open_time_ns, open_voltage) = time_to_threshold(false);
    let (closed_time_ns, closed_voltage) = time_to_threshold(true);

    // Analytic time constants: tau_open = 1 Mohm * 20 pF = 20 us;
    // tau_closed = 1 Mohm * (20 pF + 100 pF) = 120 us. With backward Euler at
    // 1 us steps the threshold crossing is slightly later than tau * ln(2):
    // about 15 us open and 84 us closed.
    assert!(
        (10_000..=25_000).contains(&open_time_ns),
        "open pad threshold time {open_time_ns} ns outside expected window"
    );
    assert!(
        (70_000..=110_000).contains(&closed_time_ns),
        "closed finger threshold time {closed_time_ns} ns outside expected window"
    );
    assert!(
        closed_time_ns > 4 * open_time_ns,
        "closed finger time {closed_time_ns} ns must be clearly longer than open {open_time_ns} ns"
    );
    assert!(open_voltage > 1.65 && open_voltage < 3.3);
    assert!(closed_voltage > 1.65 && closed_voltage < 3.3);

    // Charge-time ratio tracks the 6x capacitance ratio within backward-Euler
    // step error.
    let ratio = closed_time_ns as f64 / open_time_ns as f64;
    assert!(
        (4.5..=7.0).contains(&ratio),
        "charge-time ratio {ratio} should track the 6x capacitance ratio"
    );
}

#[test]
fn both_configurations_eventually_charge_to_supply() {
    for finger_closed in [false, true] {
        let mut engine = touch_engine();
        engine
            .set_input(Input::Switch {
                component: "SW_FINGER".to_owned(),
                closed: finger_closed,
            })
            .expect("set finger switch");
        // 1 ms is more than 8 tau in both configurations.
        engine.run(1_000_000).expect("run 1 ms");
        let reading = engine.read_pin("GPIO_RECV").expect("pin");
        assert_eq!(reading.logic, LogicLevel::High);
        assert!(
            reading.voltage_v > 3.2,
            "pad voltage {} did not approach 3.3 V (finger_closed = {finger_closed})",
            reading.voltage_v
        );
        let level_probe = engine.probe("pa0_level").expect("pa0_level");
        assert_eq!(level_probe.value, 1.0);
        assert_eq!(level_probe.unit, "logic");
    }
}

#[test]
fn driving_send_low_keeps_the_pad_low() {
    let netlist = Netlist::from_json_str(TOUCH_FIXTURE).expect("touch fixture");
    let mut engine = Engine::load_with_step(&netlist, STEP_NS).expect("touch engine");
    engine
        .set_input(Input::PinDrive {
            component: "GPIO_SEND".to_owned(),
            state: DriveState::DriveLow,
        })
        .expect("drive send low");
    engine.run(100_000).expect("run 100 us");
    let reading = engine.read_pin("GPIO_RECV").expect("pin");
    assert_eq!(reading.logic, LogicLevel::Low);
    assert!(reading.voltage_v.abs() < 1e-6);
}

#[test]
fn hiz_pad_reads_low_when_undriven() {
    let netlist = Netlist::from_json_str(TOUCH_FIXTURE).expect("touch fixture");
    let mut engine = Engine::load_with_step(&netlist, STEP_NS).expect("touch engine");
    // GPIO_SEND stays HiZ: no path charges the pad.
    engine.run(100_000).expect("run 100 us");
    let reading = engine.read_pin("GPIO_RECV").expect("pin");
    assert_eq!(reading.logic, LogicLevel::Low);
    assert!(reading.voltage_v.abs() < 1e-6);
}
