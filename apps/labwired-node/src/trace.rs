//! Records what the firmware does on its sensor bus and UART.

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    num::{NonZeroU32, NonZeroU64},
    path::Path,
    time::Duration,
};

use labwired_core::bus::{BusPayload, BusTraceEvent, I2cSym, bus_trace::BusDir};
use serde::Serialize;
use wire_protocol::{
    MAX_UART_LINE_BYTES, Message, ReportingConfig, decode_uart_line, encode_uart_line,
};

/// Readings before the reporting interval changes, and after it.
const READINGS: usize = 2;
/// Reporting intervals that a reading may take.
const PATIENCE: u32 = 3;
/// Simulated time between looks at the buses. Short enough that LabWired's
/// buffer never fills up in between.
const SLICE: Duration = Duration::from_millis(1);

/// One I2C transfer or one line on a UART.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Transaction {
    at_us: u64,
    bus: String,
    /// What moved, without its time, so that two traces can be compared.
    what: String,
}

/// Run the device built in `build` through a fixed scenario and write
/// `trace.jsonl` and `trace.vcd` into `out`.
///
/// The firmware sends two readings, gets a `CONFIG` line that halves its
/// interval, and sends two more. Time is simulated, so the same build always
/// gives the same trace.
pub fn run(build: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    let (device, mut simulation) = crate::load(build)?;
    simulation.set_temperature(device.sensor.valid_range.midpoint())?;
    let interval_ms = device.interval_ms();
    let config = Message::DesiredConfig(ReportingConfig {
        node: device.node()?,
        revision: NonZeroU32::MIN,
        interval_ms: NonZeroU32::new(interval_ms.get() / 2).unwrap_or(interval_ms),
    });
    let mut buffer = [0; MAX_UART_LINE_BYTES];
    let config = encode_uart_line(&config, &mut buffer).map_err(|_| "CONFIG line too long")?;

    let patience = Duration::from_millis(interval_ms.get().into()) * PATIENCE;
    let mut events = Vec::new();
    let mut transmitted = Vec::new();
    for wanted in 1..=2 * READINGS {
        let deadline = simulation.elapsed() + patience;
        while readings(&transmitted) < wanted {
            if simulation.elapsed() > deadline {
                return Err(format!("reading {wanted} did not come").into());
            }
            transmitted.extend(simulation.advance(SLICE)?);
            simulation.take_bus_events(&mut events)?;
        }
        if wanted == READINGS {
            simulation.receive(config)?;
        }
    }

    fs::create_dir_all(out)?;
    let mut lines = String::new();
    let transactions = transactions(&events, simulation.core_hz());
    for transaction in &transactions {
        writeln!(lines, "{}", serde_json::to_string(transaction)?)?;
    }
    fs::write(out.join("trace.jsonl"), lines)?;
    fs::write(out.join("trace.vcd"), vcd(&events, simulation.core_hz())?)?;
    println!(
        "Bus trace passed: {} transactions in {} ms of simulated time",
        transactions.len(),
        simulation.elapsed().as_millis()
    );
    Ok(())
}

/// Complete telemetry lines in what the firmware transmitted.
fn readings(transmitted: &[u8]) -> usize {
    transmitted
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| matches!(decode_uart_line(line), Ok(Message::Telemetry(_))))
        .count()
}

fn microseconds(cycle: u64, core_hz: NonZeroU64) -> u64 {
    cycle.saturating_mul(1_000_000) / core_hz
}

/// Join single bytes into I2C transfers and UART lines, in the order in which
/// they started.
fn transactions(events: &[BusTraceEvent], core_hz: NonZeroU64) -> Vec<Transaction> {
    let mut all: Vec<Transaction> = Vec::new();
    // The transaction that each bus, and each direction of a UART, is in.
    let mut open: Vec<(String, usize)> = Vec::new();
    for event in events {
        let (line, starts, ends, text) = match &event.payload {
            BusPayload::I2c { kind, byte, ack } => {
                let nack = if *ack { "" } else { " (no answer)" };
                let (starts, text) = match kind {
                    I2cSym::AddrWrite => (true, format!("write {:#04x}:{nack}", byte >> 1)),
                    I2cSym::AddrRead => (true, format!("read {:#04x}:{nack}", byte >> 1)),
                    I2cSym::Data => (false, format!(" {byte:02x}")),
                };
                (event.bus.clone(), starts, false, text)
            }
            BusPayload::Uart { direction, byte } => {
                let name = match direction {
                    BusDir::Tx => "sent",
                    BusDir::Rx => "received",
                };
                let text = byte.escape_ascii().to_string();
                (format!("{} {name}", event.bus), false, *byte == b'\n', text)
            }
            other => (event.bus.clone(), true, true, other.to_string()),
        };
        let current = open.iter().position(|(name, _)| *name == line);
        let index = match current {
            Some(slot) if !starts => open[slot].1,
            _ => {
                if let Some(slot) = current {
                    open.swap_remove(slot);
                }
                open.push((line.clone(), all.len()));
                all.push(Transaction {
                    at_us: microseconds(event.cycle, core_hz),
                    bus: line.clone(),
                    what: String::new(),
                });
                all.len() - 1
            }
        };
        all[index].what.push_str(&text);
        if ends {
            open.retain(|(name, _)| *name != line);
        }
    }
    all
}

/// The bytes on each bus as a Value Change Dump, for a waveform viewer.
fn vcd(events: &[BusTraceEvent], core_hz: NonZeroU64) -> Result<String, Box<dyn Error>> {
    let mut signals: Vec<String> = Vec::new();
    let mut changes = String::new();
    let mut now = 0;
    for event in events {
        let (name, byte) = match &event.payload {
            BusPayload::I2c { byte, .. } => (event.bus.clone(), byte),
            BusPayload::Uart { direction, byte } => {
                let direction = match direction {
                    BusDir::Tx => "tx",
                    BusDir::Rx => "rx",
                };
                (format!("{}_{direction}", event.bus), byte)
            }
            _ => continue,
        };
        let signal = signals.iter().position(|known| *known == name);
        let signal = signal.unwrap_or_else(|| {
            signals.push(name);
            signals.len() - 1
        });
        // Bytes that LabWired moves in one cycle get a nanosecond each, or a
        // viewer would show only the last one.
        now = (event.cycle.saturating_mul(1_000_000_000) / core_hz).max(now + 1);
        writeln!(changes, "#{now}\nb{byte:08b} s{signal}")?;
    }
    let mut dump = String::from("$timescale 1 ns $end\n$scope module node $end\n");
    for (signal, name) in signals.iter().enumerate() {
        writeln!(dump, "$var wire 8 s{signal} {name} $end")?;
    }
    writeln!(dump, "$upscope $end\n$enddefinitions $end\n{changes}")?;
    Ok(dump.trim_end().to_owned() + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(cycle: u64, bus: &str, payload: BusPayload) -> BusTraceEvent {
        BusTraceEvent {
            seq: cycle,
            cycle,
            bus: bus.into(),
            payload,
        }
    }

    fn i2c(cycle: u64, kind: I2cSym, byte: u8) -> BusTraceEvent {
        event(
            cycle,
            "i2c1",
            BusPayload::I2c {
                kind,
                byte,
                ack: true,
            },
        )
    }

    fn uart(cycle: u64, direction: BusDir, byte: u8) -> BusTraceEvent {
        event(cycle, "uart2", BusPayload::Uart { direction, byte })
    }

    /// An I2C read whose bytes mix with a line sent and one received.
    fn events() -> [BusTraceEvent; 9] {
        [
            i2c(8, I2cSym::AddrWrite, 0xee),
            i2c(16, I2cSym::Data, 0xd0),
            uart(24, BusDir::Tx, b'A'),
            i2c(32, I2cSym::AddrRead, 0xef),
            uart(40, BusDir::Rx, b'B'),
            i2c(48, I2cSym::Data, 0x60),
            uart(56, BusDir::Tx, b'\n'),
            uart(56, BusDir::Rx, b'\n'),
            uart(72, BusDir::Tx, b'C'),
        ]
    }

    const MEGAHERTZ_8: NonZeroU64 = NonZeroU64::new(8_000_000).expect("not zero");

    #[test]
    fn bytes_join_into_transfers_and_lines() {
        let seen: Vec<_> = transactions(&events(), MEGAHERTZ_8)
            .into_iter()
            .map(|t| (t.at_us, t.bus, t.what))
            .collect();
        let expected = [
            (1, "i2c1", "write 0x77: d0"),
            (3, "uart2 sent", "A\\n"),
            (4, "i2c1", "read 0x77: 60"),
            (5, "uart2 received", "B\\n"),
            (9, "uart2 sent", "C"),
        ];
        assert_eq!(
            seen,
            expected.map(|(at, bus, what)| (at, bus.into(), what.into()))
        );
    }

    #[test]
    fn the_dump_has_one_signal_per_bus_and_direction() {
        let dump = vcd(&events(), MEGAHERTZ_8).expect("a string takes any text");
        for wanted in [
            "$var wire 8 s0 i2c1 $end",
            "$var wire 8 s1 uart2_tx $end",
            "$var wire 8 s2 uart2_rx $end",
            "#1000\nb11101110 s0\n",
            "#3000\nb01000001 s1\n",
            "#7000\nb00001010 s1\n#7001\nb00001010 s2\n",
        ] {
            assert!(dump.contains(wanted), "{wanted} is missing from:\n{dump}");
        }
    }
}
