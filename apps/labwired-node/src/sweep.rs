//! Records what the firmware reports at several sensor temperatures.

use std::{error::Error, fs::File, io::Write as _, path::Path, time::Duration};

use serde_json::json;
use wire_protocol::{Message, decode_uart_line};

/// Positions in the sensor's valid range to measure at.
const FRACTIONS: [f64; 5] = [0.1, 0.3, 0.5, 0.7, 0.9];
/// Reporting intervals to wait for a reading before giving up on it.
const PATIENCE: u32 = 3;
/// Simulated time between looks at the UART.
const SLICE: Duration = Duration::from_millis(1);

/// Sweep the device built in `build` and write one JSON line per temperature
/// to `out`. `reported_centi_c` is null when no reading came, and the sweep
/// ends there: the firmware halts for good when it cannot use its sensor.
///
/// Time is simulated, so the same build always gives the same output.
pub fn run(build: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    let (device, mut simulation) = crate::load(build)?;
    let patience = Duration::from_millis(device.interval_ms().get().into()) * PATIENCE;
    let mut out = File::create(out).map_err(|error| format!("{}: {error}", out.display()))?;
    let mut lines = Lines::default();
    for fraction in FRACTIONS {
        let celsius = device.sensor.valid_range.at(fraction);
        simulation.set_temperature(celsius)?;
        let deadline = simulation.elapsed() + patience;
        let mut reported = None;
        while reported.is_none() && simulation.elapsed() < deadline {
            reported = lines.push(&simulation.advance(SLICE)?);
        }
        let point = json!({
            "set_centi_c": (celsius * 100.0).round() as i32,
            "reported_centi_c": reported,
            "at_ms": u64::try_from(simulation.elapsed().as_millis())?,
        });
        writeln!(out, "{point}")?;
        if reported.is_none() {
            break;
        }
    }
    Ok(())
}

/// Splits UART output into field-link lines.
#[derive(Default)]
struct Lines(Vec<u8>);

impl Lines {
    /// Take in `bytes` and return the last temperature they complete.
    fn push(&mut self, bytes: &[u8]) -> Option<i16> {
        self.0.extend(bytes);
        let mut temperature = None;
        while let Some(end) = self.0.iter().position(|byte| *byte == b'\n') {
            let line: Vec<_> = self.0.drain(..=end).collect();
            if let Ok(Message::Telemetry(reading)) = decode_uart_line(&line) {
                temperature = Some(reading.temperature_centi_c);
            }
        }
        temperature
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_protocol::{MAX_UART_LINE_BYTES, NodeId, Reading, RecordId, encode_uart_line};

    #[test]
    fn a_reading_counts_once_its_line_is_complete() {
        let mut buffer = [0; MAX_UART_LINE_BYTES];
        let message = Message::Telemetry(Reading {
            node: NodeId([2; 16]),
            record: RecordId([0; 16]),
            temperature_centi_c: -250,
        });
        let line = encode_uart_line(&message, &mut buffer).expect("line fits");
        let mut lines = Lines::default();
        assert_eq!(lines.push(b"noise\r\n"), None);
        assert_eq!(lines.push(&line[..10]), None);
        assert_eq!(lines.push(&line[10..]), Some(-250));
        assert_eq!(lines.push(b""), None);
    }
}
