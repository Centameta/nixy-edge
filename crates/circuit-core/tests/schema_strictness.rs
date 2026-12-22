//! Strict serde validation tests for Circuit Netlist 1.0.

use circuit_core::{DiagnosticCode, Netlist};

const MINIMAL: &str = r#"{
  "schema_version": "1.0",
  "id": "minimal-lab",
  "title": "Minimal RC",
  "mcu": {
    "id": "mcu1",
    "chip": "stm32f401",
    "core_clock_hz": 84000000
  },
  "components": [
    {
      "id": "R1",
      "kind": "resistor",
      "resistance": {
        "value": 1000,
        "unit": "ohm"
      },
      "pins": {
        "a": "in",
        "b": "out"
      }
    },
    {
      "id": "C1",
      "kind": "capacitor",
      "capacitance": {
        "value": 1e-7,
        "unit": "F"
      },
      "pins": {
        "a": "out",
        "b": "gnd"
      }
    },
    {
      "id": "GPIO_IN",
      "kind": "mcu_gpio",
      "mcu": "mcu1",
      "pin": "PA5",
      "direction": "output",
      "pins": {
        "pad": "in"
      }
    }
  ],
  "nets": [
    {
      "id": "gnd",
      "kind": "ground"
    },
    {
      "id": "in",
      "kind": "signal"
    },
    {
      "id": "out",
      "kind": "signal"
    }
  ],
  "probes": [
    {
      "id": "v_out",
      "kind": "net_voltage",
      "net": "out",
      "unit": "V"
    }
  ]
}
"#;

fn mutate(old: &str, new: &str) -> String {
    assert!(MINIMAL.contains(old), "test mutation target missing: {old}");
    MINIMAL.replacen(old, new, 1)
}

fn parse(json: &str) -> Result<Netlist, serde_json::Error> {
    Netlist::from_json_str(json)
}

#[test]
fn minimal_netlist_parses_and_is_clean() {
    let netlist = parse(MINIMAL).expect("minimal netlist must parse");
    assert!(netlist.validate().is_empty());
    assert!(netlist.erc().is_empty());
}

#[test]
fn rejects_unknown_top_level_field() {
    let json = mutate(
        "\"title\": \"Minimal RC\",",
        "\"title\": \"Minimal RC\",\n  \"extra\": 1,",
    );
    assert!(parse(&json).is_err());
}

#[test]
fn rejects_unsupported_schema_version() {
    let json = mutate("\"schema_version\": \"1.0\"", "\"schema_version\": \"1.1\"");
    assert!(parse(&json).is_err());
}

#[test]
fn rejects_null_optional_fields() {
    assert!(parse(&mutate("\"title\": \"Minimal RC\"", "\"title\": null")).is_err());
}

#[test]
fn rejects_unknown_component_kind_and_fields() {
    assert!(parse(&mutate("\"kind\": \"resistor\"", "\"kind\": \"inductor\"")).is_err());
    assert!(
        parse(&mutate(
            "\"kind\": \"resistor\",",
            "\"kind\": \"resistor\",\n      \"temperature\": 25,"
        ))
        .is_err()
    );
    assert!(parse(&mutate(
        "\"kind\": \"resistor\",",
        "\"kind\": \"resistor\",\n      \"capacitance\": {\n        \"value\": 1,\n        \"unit\": \"F\"\n      },"
    ))
    .is_err());
}

#[test]
fn rejects_missing_required_component_fields() {
    assert!(parse(&mutate(
        "\"resistance\": {\n        \"value\": 1000,\n        \"unit\": \"ohm\"\n      },\n      ",
        ""
    ))
    .is_err());
}

#[test]
fn rejects_wrong_units_and_string_quantities() {
    assert!(parse(&mutate("\"unit\": \"ohm\"", "\"unit\": \"kohm\"")).is_err());
    assert!(
        parse(&mutate(
            "\"value\": 1000,\n        \"unit\": \"ohm\"",
            "\"value\": \"1k\",\n        \"unit\": \"ohm\""
        ))
        .is_err()
    );
    assert!(
        parse(&mutate(
            "\"value\": 1e-7,\n        \"unit\": \"F\"",
            "\"value\": 1e-7,\n        \"unit\": \"uF\""
        ))
        .is_err()
    );
}

#[test]
fn rejects_invalid_pin_sets() {
    assert!(
        parse(&mutate(
            "\"a\": \"in\",\n        \"b\": \"out\"",
            "\"a\": \"in\""
        ))
        .is_err()
    );
    assert!(
        parse(&mutate(
            "\"a\": \"in\",\n        \"b\": \"out\"",
            "\"a\": \"in\",\n        \"b\": \"out\",\n        \"c\": \"gnd\""
        ))
        .is_err()
    );
    assert!(
        parse(&mutate(
            "\"pins\": {\n        \"a\": \"in\",\n        \"b\": \"out\"\n      }",
            "\"pins\": {\n        \"pos\": \"in\",\n        \"neg\": \"out\"\n      }"
        ))
        .is_err()
    );
}

#[test]
fn rejects_identifiers_outside_schema_patterns() {
    assert!(
        parse(&mutate(
            "\"id\": \"minimal-lab\"",
            "\"id\": \"Minimal Lab\""
        ))
        .is_err()
    );
    assert!(parse(&mutate("\"id\": \"R1\"", "\"id\": \"1R\"")).is_err());
    assert!(parse(&mutate("\"id\": \"mcu1\"", "\"id\": \"mcu one\"")).is_err());
}

#[test]
fn rejects_power_net_without_voltage_and_non_power_net_with_voltage() {
    let power_without_voltage = mutate(
        "{\n      \"id\": \"out\",\n      \"kind\": \"signal\"\n    }",
        "{\n      \"id\": \"out\",\n      \"kind\": \"signal\"\n    },\n    {\n      \"id\": \"vdd\",\n      \"kind\": \"power\"\n    }",
    );
    assert!(parse(&power_without_voltage).is_err());

    let power_with_voltage = mutate(
        "{\n      \"id\": \"out\",\n      \"kind\": \"signal\"\n    }",
        "{\n      \"id\": \"out\",\n      \"kind\": \"signal\"\n    },\n    {\n      \"id\": \"vdd\",\n      \"kind\": \"power\",\n      \"voltage\": {\n        \"value\": 3.3,\n        \"unit\": \"V\"\n      }\n    }",
    );
    assert!(parse(&power_with_voltage).is_ok());

    let ground_with_voltage = mutate(
        "{\n      \"id\": \"gnd\",\n      \"kind\": \"ground\"\n    }",
        "{\n      \"id\": \"gnd\",\n      \"kind\": \"ground\",\n      \"voltage\": {\n        \"value\": 3.3,\n        \"unit\": \"V\"\n      }\n    }",
    );
    assert!(parse(&ground_with_voltage).is_err());
}

#[test]
fn rejects_probe_unit_mismatch_and_wrong_target_field() {
    assert!(parse(&mutate("\"unit\": \"V\"", "\"unit\": \"A\"")).is_err());
    assert!(
        parse(&mutate(
            "\"kind\": \"net_voltage\",\n      \"net\": \"out\"",
            "\"kind\": \"net_voltage\",\n      \"component\": \"R1\""
        ))
        .is_err()
    );
    assert!(
        parse(&mutate(
            "\"kind\": \"net_voltage\",\n      \"net\": \"out\"",
            "\"kind\": \"net_voltage\",\n      \"net\": \"out\",\n      \"component\": \"R1\""
        ))
        .is_err()
    );
}

#[test]
fn rejects_unknown_mcu_fields_and_directions() {
    assert!(
        parse(&mutate(
            "\"chip\": \"stm32f401\",",
            "\"chip\": \"stm32f401\",\n    \"package\": \"lqfp64\","
        ))
        .is_err()
    );
    assert!(
        parse(&mutate(
            "\"direction\": \"output\"",
            "\"direction\": \"sideways\""
        ))
        .is_err()
    );
}

#[test]
fn duplicate_ids_parse_but_erc_reports_them() {
    let json = mutate("\"id\": \"C1\"", "\"id\": \"R1\"");
    let netlist = parse(&json).expect("duplicate ids are a semantic ERC error");
    let duplicates: Vec<_> = netlist
        .erc()
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::DuplicateId)
        .collect();
    assert_eq!(duplicates.len(), 1);
    assert_eq!(duplicates[0].element_id.as_deref(), Some("R1"));
}
