//! Golden fixture round-trip and ERC-clean tests for Circuit Netlist 1.0.

use circuit_core::Netlist;

const RC_FIXTURE: &str = include_str!("fixtures/rc-oscilloscope-lab.json");
const TOUCH_FIXTURE: &str = include_str!("fixtures/capacitive-touch-lab.json");

#[test]
fn fixtures_parse_validate_and_are_erc_clean() {
    for fixture in [RC_FIXTURE, TOUCH_FIXTURE] {
        let netlist = Netlist::from_json_str(fixture).expect("fixture must parse");
        assert!(
            netlist.validate().is_empty(),
            "fixture must pass schema validation: {:?}",
            netlist.validate()
        );
        assert!(
            netlist.erc().is_empty(),
            "fixture must be ERC clean: {:?}",
            netlist.erc()
        );
        assert!(netlist.is_erc_clean());
    }
}

#[test]
fn fixtures_round_trip_byte_identically() {
    for fixture in [RC_FIXTURE, TOUCH_FIXTURE] {
        let netlist = Netlist::from_json_str(fixture).expect("fixture must parse");
        let canonical = netlist
            .to_canonical_json()
            .expect("fixture must serialize canonically");
        assert_eq!(
            canonical, fixture,
            "canonical output must match fixture bytes"
        );

        let reparsed = Netlist::from_json_str(&canonical).expect("canonical output must parse");
        assert_eq!(
            reparsed.to_canonical_json().expect("second round trip"),
            fixture
        );
    }
}

#[test]
fn capacitive_touch_fixture_has_expected_components() {
    let netlist = Netlist::from_json_str(TOUCH_FIXTURE).expect("fixture must parse");
    let resistor = netlist
        .components
        .iter()
        .find(|component| component.id().as_str() == "R1")
        .expect("R1 present");
    match resistor {
        circuit_core::Component::Resistor(resistor) => {
            assert_eq!(resistor.resistance.value, 1_000_000.0);
        }
        other => panic!("R1 must be a resistor, got {other:?}"),
    }
    let pad = netlist
        .components
        .iter()
        .find(|component| component.id().as_str() == "C_PAD")
        .expect("C_PAD present");
    match pad {
        circuit_core::Component::Capacitor(capacitor) => {
            assert_eq!(capacitor.capacitance.value, 2e-11);
        }
        other => panic!("C_PAD must be a capacitor, got {other:?}"),
    }
    let finger = netlist
        .components
        .iter()
        .find(|component| component.id().as_str() == "SW_FINGER")
        .expect("SW_FINGER present");
    assert!(matches!(
        finger,
        circuit_core::Component::Switch(switch) if !switch.closed
    ));
    assert!(
        netlist
            .probes
            .iter()
            .any(|probe| probe.id().as_str() == "i_r1")
    );
}

#[test]
fn canonicalization_sorts_unsorted_input() {
    let mut netlist = Netlist::from_json_str(RC_FIXTURE).expect("fixture must parse");
    netlist.components.reverse();
    netlist.nets.reverse();
    netlist.probes.reverse();

    assert_eq!(
        netlist
            .to_canonical_json()
            .expect("canonical serialization"),
        RC_FIXTURE
    );
    assert_eq!(
        netlist
            .canonicalized()
            .to_canonical_json()
            .expect("canonical serialization"),
        RC_FIXTURE
    );
}

#[test]
fn canonical_output_is_deterministic_across_repeated_calls() {
    let netlist = Netlist::from_json_str(TOUCH_FIXTURE).expect("fixture must parse");
    let first = netlist.to_canonical_json().expect("canonical");
    let second = netlist.to_canonical_json().expect("canonical");
    assert_eq!(first, second);
    assert!(first.ends_with('\n'));
    assert!(!first.contains('\r'));
}
