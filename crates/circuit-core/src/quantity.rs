//! Explicit-unit physical quantities used by the circuit netlist schema.

use serde::Deserialize;
use serde::de::{self, Deserializer};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQuantity {
    value: f64,
    unit: String,
}

fn parse_quantity<'de, D>(deserializer: D, expected_unit: &'static str) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = RawQuantity::deserialize(deserializer)?;
    if raw.unit != expected_unit {
        return Err(de::Error::custom(format!(
            "unit must be {expected_unit:?} (got {:?})",
            raw.unit
        )));
    }
    // Normalize negative zero to positive zero so canonical output is stable.
    Ok(if raw.value == 0.0 { 0.0 } else { raw.value })
}

macro_rules! quantity_type {
    ($(#[$meta:meta])* $name:ident, $unit:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq)]
        pub struct $name {
            /// Numeric value in the quantity's SI unit.
            pub value: f64,
        }

        impl $name {
            /// SI unit string required by the JSON schema.
            pub const UNIT: &'static str = $unit;

            /// Creates a quantity from a raw numeric value.
            pub const fn new(value: f64) -> Self {
                Self { value }
            }

            /// Returns whether the value is finite.
            pub fn is_finite(&self) -> bool {
                self.value.is_finite()
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                Ok(Self {
                    value: parse_quantity(deserializer, $unit)?,
                })
            }
        }
    };
}

quantity_type!(
    /// Resistance in ohms (`ohm`).
    Resistance,
    "ohm"
);

quantity_type!(
    /// Capacitance in farads (`F`).
    Capacitance,
    "F"
);

quantity_type!(
    /// Voltage in volts (`V`).
    Voltage,
    "V"
);

#[cfg(test)]
mod tests {
    use super::{Capacitance, Resistance, Voltage};

    #[test]
    fn parses_explicit_units_and_normalizes_negative_zero() {
        let resistance: Resistance =
            serde_json::from_str(r#"{"value": 10000, "unit": "ohm"}"#).unwrap();
        assert_eq!(resistance.value, 10000.0);

        let capacitance: Capacitance =
            serde_json::from_str(r#"{"value": -0, "unit": "F"}"#).unwrap();
        assert!(capacitance.value.is_sign_positive());

        let voltage: Voltage = serde_json::from_str(r#"{"value": 3.3, "unit": "V"}"#).unwrap();
        assert_eq!(voltage.value, 3.3);
    }

    #[test]
    fn rejects_wrong_units_unknown_fields_and_non_numbers() {
        assert!(serde_json::from_str::<Resistance>(r#"{"value": 10, "unit": "kohm"}"#).is_err());
        assert!(serde_json::from_str::<Resistance>(r#"{"value": "10k", "unit": "ohm"}"#).is_err());
        assert!(
            serde_json::from_str::<Resistance>(r#"{"value": 10, "unit": "ohm", "x": 1}"#).is_err()
        );
        assert!(serde_json::from_str::<Voltage>(r#"{"value": 1}"#).is_err());
        assert!(serde_json::from_str::<Capacitance>(r#"null"#).is_err());
    }
}
