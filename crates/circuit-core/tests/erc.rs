//! ERC diagnostic coverage tests.

mod common;

use circuit_core::{
    Component, Diagnostic, DiagnosticCode, GpioDirection, Mcu, NetKind, Resistance, Severity,
    Switch,
};
use common::*;

fn codes(diagnostics: &[Diagnostic]) -> Vec<DiagnosticCode> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

fn with_code(diagnostics: &[Diagnostic], code: DiagnosticCode) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == code)
        .collect()
}

#[test]
fn duplicate_ids_across_collections() {
    let netlist = base_netlist(
        vec![
            resistor("R1", 1000.0, "in", "gnd"),
            resistor("R1", 2000.0, "in", "gnd"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
            net("in", NetKind::Signal, None),
        ],
        vec![net_voltage_probe("p1", "in"), net_voltage_probe("p1", "in")],
    );
    let diagnostics = netlist.erc();
    let duplicates = with_code(&diagnostics, DiagnosticCode::DuplicateId);
    assert_eq!(duplicates.len(), 3);
    assert_eq!(duplicates[0].element_id.as_deref(), Some("R1"));
    assert_eq!(duplicates[1].net_id.as_deref(), Some("in"));
    assert_eq!(duplicates[2].element_id.as_deref(), Some("p1"));
    assert!(duplicates.iter().all(|d| d.severity == Severity::Error));
}

#[test]
fn dangling_and_empty_nets() {
    let netlist = base_netlist(
        vec![resistor("R1", 1000.0, "in", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
            net("lonely", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = netlist.erc();

    let dangling = with_code(&diagnostics, DiagnosticCode::DanglingNet);
    assert_eq!(dangling.len(), 1);
    assert_eq!(dangling[0].net_id.as_deref(), Some("in"));

    let empty = with_code(&diagnostics, DiagnosticCode::EmptyNet);
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].net_id.as_deref(), Some("lonely"));
}

#[test]
fn missing_ground_and_unconnected_ground() {
    let no_ground = base_netlist(
        vec![resistor("R1", 1000.0, "in", "out")],
        vec![
            net("in", NetKind::Signal, None),
            net("out", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = no_ground.erc();
    let missing = with_code(&diagnostics, DiagnosticCode::MissingGround);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].net_id, None);

    let unconnected_ground = base_netlist(
        vec![resistor("R1", 1000.0, "in", "in")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = unconnected_ground.erc();
    let missing = with_code(&diagnostics, DiagnosticCode::MissingGround);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].net_id.as_deref(), Some("gnd"));
    assert_eq!(with_code(&diagnostics, DiagnosticCode::EmptyNet).len(), 1);
}

#[test]
fn unknown_net_reference() {
    let netlist = base_netlist(
        vec![resistor("R1", 1000.0, "in", "missing")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = netlist.erc();
    let unknown = with_code(&diagnostics, DiagnosticCode::UnknownNet);
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].element_id.as_deref(), Some("R1"));
    assert_eq!(unknown[0].net_id.as_deref(), Some("missing"));
}

#[test]
fn invalid_and_non_positive_component_values() {
    let mut switch_bad = switch("SW_BAD", true, Some(-1.0), "in", "gnd");
    if let Component::Switch(inner) = &mut switch_bad {
        inner.off_resistance = Some(Resistance::new(0.0));
    }
    let mut capacitor_init = capacitor("C_INIT", 1e-9, "in", "gnd");
    if let Component::Capacitor(inner) = &mut capacitor_init {
        inner.initial_voltage = Some(circuit_core::Voltage::new(-1.0));
    }
    let mut diode_bad = diode("D_BAD", Some(""), "in", "gnd");
    if let Component::Diode(inner) = &mut diode_bad {
        inner.forward_voltage = Some(circuit_core::Voltage::new(-0.1));
    }
    let mut gpio_bad = gpio("GPIO_BAD", "", "bad-pin!", GpioDirection::Input, "in");
    if let Component::McuGpio(inner) = &mut gpio_bad {
        inner.logic_voltage = Some(circuit_core::Voltage::new(0.0));
    }

    let netlist = base_netlist(
        vec![
            resistor("R_ZERO", 0.0, "in", "gnd"),
            resistor("R_NEG", -5.0, "in", "gnd"),
            capacitor("C_ZERO", 0.0, "in", "gnd"),
            capacitor("C_NEG", -1e-9, "in", "gnd"),
            capacitor_init,
            voltage_source("V_NEG", -1.0, "in", "gnd"),
            switch_bad,
            diode_bad,
            gpio_bad,
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = netlist.erc();
    let invalid: Vec<_> = with_code(&diagnostics, DiagnosticCode::InvalidValue)
        .into_iter()
        .map(|diagnostic| diagnostic.element_id.clone().expect("element id"))
        .collect();
    for expected in [
        "R_ZERO", "R_NEG", "C_ZERO", "C_NEG", "C_INIT", "V_NEG", "SW_BAD", "D_BAD", "GPIO_BAD",
    ] {
        assert!(
            invalid.iter().any(|id| id == expected),
            "missing E_INVALID_VALUE for {expected}: {diagnostics:?}"
        );
    }
    assert!(invalid.iter().filter(|id| *id == "GPIO_BAD").count() >= 3);
    assert!(
        with_code(&diagnostics, DiagnosticCode::UnknownMcu)
            .iter()
            .any(|diagnostic| diagnostic.element_id.as_deref() == Some("GPIO_BAD"))
    );
}

#[test]
fn non_finite_values_are_reported_and_rejected_by_canonical_json() {
    let netlist = base_netlist(
        vec![resistor("R_NAN", f64::NAN, "in", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = netlist.erc();
    assert!(
        with_code(&diagnostics, DiagnosticCode::InvalidValue)
            .iter()
            .any(|diagnostic| diagnostic.element_id.as_deref() == Some("R_NAN"))
    );
    assert!(netlist.to_canonical_json().is_err());
}

#[test]
fn netlist_level_and_power_rail_value_checks() {
    let netlist = base_netlist(
        vec![resistor("R1", 1000.0, "in", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
            net("vdd", NetKind::Power, Some(0.0)),
            net("weird", NetKind::Signal, Some(1.0)),
            net("open_rail", NetKind::Power, None),
        ],
        vec![],
    );
    let mut netlist = netlist;
    netlist.title = Some("x".repeat(121));
    netlist.mcu = Some(Mcu {
        id: eid("mcu1"),
        chip: String::new(),
        core_clock_hz: 0,
    });

    let diagnostics = netlist.erc();
    let invalid = with_code(&diagnostics, DiagnosticCode::InvalidValue);
    assert!(
        invalid
            .iter()
            .any(|d| d.element_id.is_none() && d.net_id.is_none())
    );
    assert!(
        invalid
            .iter()
            .any(|d| d.element_id.as_deref() == Some("mcu1"))
    );
    assert!(invalid.iter().any(|d| d.net_id.as_deref() == Some("vdd")));
    assert!(invalid.iter().any(|d| d.net_id.as_deref() == Some("weird")));
    assert!(
        invalid
            .iter()
            .any(|d| d.net_id.as_deref() == Some("open_rail"))
    );
}

#[test]
fn unknown_mcu_reference_or_missing_mcu_section() {
    let mut netlist = base_netlist(
        vec![
            resistor("R1", 1000.0, "in", "gnd"),
            gpio("GPIO1", "mcu2", "PA0", GpioDirection::Input, "in"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = netlist.erc();
    let unknown = with_code(&diagnostics, DiagnosticCode::UnknownMcu);
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].element_id.as_deref(), Some("GPIO1"));

    netlist.mcu = None;
    let diagnostics = netlist.erc();
    let unknown = with_code(&diagnostics, DiagnosticCode::UnknownMcu);
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].element_id.as_deref(), Some("GPIO1"));
}

#[test]
fn unknown_probe_targets_and_valid_targets() {
    let netlist = base_netlist(
        vec![
            resistor("R1", 1000.0, "in", "gnd"),
            gpio("GPIO1", "mcu1", "PA0", GpioDirection::Input, "in"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![
            net_voltage_probe("p_ok_net", "in"),
            gpio_level_probe("p_ok_gpio", "GPIO1"),
            current_probe("p_ok_curr", "R1"),
            net_voltage_probe("p_missing_net", "nope"),
            gpio_level_probe("p_missing_component", "NOPE"),
            gpio_level_probe("p_wrong_kind_gpio", "R1"),
            current_probe("p_wrong_kind_curr", "GPIO1"),
        ],
    );
    let diagnostics = netlist.erc();
    let unknown = with_code(&diagnostics, DiagnosticCode::UnknownProbeTarget);
    let mut ids: Vec<_> = unknown
        .iter()
        .map(|diagnostic| diagnostic.element_id.clone().expect("element id"))
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec![
            "p_missing_component",
            "p_missing_net",
            "p_wrong_kind_curr",
            "p_wrong_kind_gpio"
        ]
    );
}

#[test]
fn duplicate_probe_is_a_serialized_warning() {
    let netlist = base_netlist(
        vec![
            resistor("R1", 1000.0, "in", "gnd"),
            resistor("R2", 2000.0, "in", "gnd"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
        ],
        vec![net_voltage_probe("p1", "in"), net_voltage_probe("p2", "in")],
    );
    let diagnostics = netlist.erc();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code, DiagnosticCode::DuplicateProbe);
    assert_eq!(diagnostic.severity, Severity::Warning);
    assert_eq!(diagnostic.element_id.as_deref(), Some("p2"));

    let value = serde_json::to_value(diagnostic).expect("diagnostic serializes");
    assert_eq!(value["severity"], "warning");
    assert_eq!(value["code"], "E_DUPLICATE_PROBE");
    assert_eq!(value["element_id"], "p2");
    assert!(value.get("net_id").is_none());
    assert!(netlist.is_erc_clean());
}

#[test]
fn conflicting_voltage_sources_and_power_rail_mismatch() {
    let conflicting = base_netlist(
        vec![
            voltage_source("V1", 3.3, "n1", "gnd"),
            voltage_source("V2", 5.0, "n1", "gnd"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("n1", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = conflicting.erc();
    let conflicts = with_code(&diagnostics, DiagnosticCode::VoltageSourceConflict);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].element_id.as_deref(), Some("V2"));

    let agreeing = base_netlist(
        vec![
            voltage_source("V1", 3.3, "n1", "gnd"),
            voltage_source("V2", 3.3, "n1", "gnd"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("n1", NetKind::Signal, None),
        ],
        vec![],
    );
    assert!(agreeing.erc().is_empty());

    let reversed = base_netlist(
        vec![
            voltage_source("V1", 3.3, "n1", "gnd"),
            voltage_source("V2", 3.3, "gnd", "n1"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("n1", NetKind::Signal, None),
        ],
        vec![],
    );
    let diagnostics = reversed.erc();
    assert_eq!(
        with_code(&diagnostics, DiagnosticCode::VoltageSourceConflict).len(),
        1
    );

    let rail_mismatch = base_netlist(
        vec![voltage_source("V1", 5.0, "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    let diagnostics = rail_mismatch.erc();
    let conflicts = with_code(&diagnostics, DiagnosticCode::VoltageSourceConflict);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].element_id.as_deref(), Some("V1"));
    assert_eq!(conflicts[0].net_id.as_deref(), Some("vdd"));

    let rail_match = base_netlist(
        vec![voltage_source("V1", 3.3, "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    let diagnostics = rail_match.erc();
    assert!(with_code(&diagnostics, DiagnosticCode::VoltageSourceConflict).is_empty());
}

#[test]
fn power_to_ground_short_through_zero_resistance() {
    let closed_zero_switch = base_netlist(
        vec![switch("SW1", true, Some(0.0), "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    let diagnostics = closed_zero_switch.erc();
    let shorts = with_code(&diagnostics, DiagnosticCode::PowerGroundShort);
    assert_eq!(shorts.len(), 1);
    assert_eq!(shorts[0].element_id.as_deref(), Some("SW1"));

    let closed_default_switch = base_netlist(
        vec![switch("SW1", true, None, "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    assert!(
        with_code(
            &closed_default_switch.erc(),
            DiagnosticCode::PowerGroundShort
        )
        .is_empty()
    );

    let zero_ohm_resistor = base_netlist(
        vec![resistor("R1", 0.0, "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    let diagnostics = zero_ohm_resistor.erc();
    assert_eq!(
        with_code(&diagnostics, DiagnosticCode::PowerGroundShort).len(),
        1
    );
    assert_eq!(
        with_code(&diagnostics, DiagnosticCode::InvalidValue).len(),
        1
    );

    let switch_to_signal = base_netlist(
        vec![
            switch("SW1", true, Some(0.0), "vdd", "n1"),
            resistor("R1", 1000.0, "n1", "gnd"),
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("n1", NetKind::Signal, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    assert!(with_code(&switch_to_signal.erc(), DiagnosticCode::PowerGroundShort).is_empty());

    let open_switch = base_netlist(
        vec![switch("SW1", false, Some(0.0), "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    assert!(with_code(&open_switch.erc(), DiagnosticCode::PowerGroundShort).is_empty());
}

#[test]
fn unused_component_warning_does_not_block() {
    let netlist = base_netlist(
        vec![resistor("R1", 1000.0, "vdd", "gnd")],
        vec![
            net("gnd", NetKind::Ground, None),
            net("vdd", NetKind::Power, Some(3.3)),
        ],
        vec![],
    );
    let diagnostics = netlist.erc();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, DiagnosticCode::UnusedComponent);
    assert_eq!(diagnostics[0].severity, Severity::Warning);
    assert_eq!(diagnostics[0].element_id.as_deref(), Some("R1"));
    assert!(netlist.is_erc_clean());
}

#[test]
fn erc_output_is_deterministic_and_ordered() {
    let mut switch_short = switch("SW1", true, Some(0.0), "vdd", "gnd");
    if let Component::Switch(inner) = &mut switch_short {
        inner.off_resistance = None;
    }
    assert!(matches!(switch_short, Component::Switch(Switch { .. })));

    let netlist = base_netlist(
        vec![
            resistor("R1", 0.0, "in", "missing"),
            resistor("R1", 1000.0, "in", "gnd"),
            gpio("GPIO1", "mcu2", "PA0", GpioDirection::Input, "in"),
            voltage_source("V1", 3.3, "n1", "gnd"),
            voltage_source("V2", 5.0, "n1", "gnd"),
            switch_short,
        ],
        vec![
            net("gnd", NetKind::Ground, None),
            net("in", NetKind::Signal, None),
            net("n1", NetKind::Signal, None),
            net("vdd", NetKind::Power, Some(3.3)),
            net("lonely", NetKind::Signal, None),
        ],
        vec![
            net_voltage_probe("p1", "in"),
            net_voltage_probe("p2", "in"),
            net_voltage_probe("p3", "nope"),
        ],
    );

    let first = netlist.erc();
    let second = netlist.erc();
    assert_eq!(first, second);
    assert_eq!(
        codes(&first),
        vec![
            DiagnosticCode::DuplicateId,
            DiagnosticCode::UnknownNet,
            DiagnosticCode::EmptyNet,
            DiagnosticCode::UnknownMcu,
            DiagnosticCode::InvalidValue,
            DiagnosticCode::DuplicateProbe,
            DiagnosticCode::UnknownProbeTarget,
            DiagnosticCode::VoltageSourceConflict,
            DiagnosticCode::PowerGroundShort,
            DiagnosticCode::UnusedComponent,
        ]
    );

    let serialized = serde_json::to_string(&first).expect("diagnostics serialize");
    assert!(serialized.starts_with(
        r#"[{"severity":"error","code":"E_DUPLICATE_ID","message":"duplicate id \"R1\" (component and component)","element_id":"R1"}"#
    ));
    assert!(!netlist.is_erc_clean());
}
