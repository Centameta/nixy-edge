//! Applies a [`Scenario`] to the lines a node sends over its field link.

use std::{collections::VecDeque, time::Duration};

use device_description::Device;
use serde::Serialize;
use wire_protocol::{MAX_UART_LINE_BYTES, Message, Reading, decode_uart_line, encode_uart_line};

use crate::{
    FaultKind, RecordNumber, Scenario, fault_id,
    scenario::{Action, PlannedFault},
};

/// Log entry for one injected fault.
///
/// It holds no timestamps, so equal scenarios produce equal logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Injected {
    /// ID that a detector must report for this fault.
    pub fault_id: String,
    /// Kind of fault.
    pub kind: FaultKind,
    /// What was done to the telemetry.
    pub detail: String,
}

/// Rewrites one node's field-link output according to a scenario.
///
/// Only readings are faulted. Configuration confirmations pass through, because
/// the firmware sends each one once.
///
/// Lines leave in the order they arrived, as on a serial link: a delayed line
/// also holds back the ones behind it.
#[derive(Debug)]
pub struct Injector {
    pending: VecDeque<PlannedFault>,
    range: (i16, i16),
    interval: Duration,
    partial: Vec<u8>,
    queue: VecDeque<(Duration, Vec<u8>)>,
    /// First sequence number after the current silence.
    silent_until: Option<u64>,
}

impl Injector {
    /// Create an injector for telemetry from `device`.
    pub fn new(scenario: Scenario, device: &Device) -> Self {
        Self {
            pending: scenario.faults.into(),
            range: device.sensor.valid_range.centi(),
            interval: Duration::from_millis(u64::from(device.interval_ms().get())),
            partial: Vec::new(),
            queue: VecDeque::new(),
            silent_until: None,
        }
    }

    /// Take bytes the node sent at `now`.
    ///
    /// Returns the faults injected into them. [`Injector::due`] returns the
    /// bytes to pass on.
    pub fn push(&mut self, now: Duration, bytes: &[u8]) -> Vec<Injected> {
        let mut injected = Vec::new();
        for &byte in bytes {
            self.partial.push(byte);
            if byte == b'\n' {
                let line = std::mem::take(&mut self.partial);
                injected.extend(self.line(now, line));
            }
        }
        injected
    }

    /// Take the bytes that are due by `now`.
    pub fn due(&mut self, now: Duration) -> Vec<u8> {
        let mut bytes = Vec::new();
        while self.queue.front().is_some_and(|(at, _)| *at <= now) {
            let (_, line) = self.queue.pop_front().expect("queue has a front");
            bytes.extend(line);
        }
        bytes
    }

    fn line(&mut self, now: Duration, line: Vec<u8>) -> Option<Injected> {
        let reading = match decode_uart_line(&line) {
            Ok(Message::Telemetry(reading)) => reading,
            other => {
                if let Ok(Message::AppliedConfig(config)) = other {
                    self.interval = Duration::from_millis(u64::from(config.interval_ms.get()));
                }
                self.queue.push_back((now, line));
                return None;
            }
        };
        let record = RecordNumber::from(reading.record);
        if let Some(end) = self.silent_until {
            if record.sequence < end {
                return None;
            }
            self.silent_until = None;
        }
        let Some(fault) = self
            .pending
            .pop_front_if(|fault| fault.sequence == record.sequence)
        else {
            self.queue.push_back((now, line));
            return None;
        };
        let detail = self.apply(now, fault.action, line, reading);
        let kind = fault.action.kind();
        Some(Injected {
            fault_id: fault_id(kind, reading.node, record),
            kind,
            detail,
        })
    }

    /// Carry out `action` on `line` and describe it.
    fn apply(&mut self, now: Duration, action: Action, line: Vec<u8>, reading: Reading) -> String {
        let sequence = RecordNumber::from(reading.record).sequence;
        match action {
            Action::Drop => format!("removed reading {sequence}"),
            Action::Delay(intervals) => {
                self.queue
                    .push_back((now + self.interval.mul_f64(intervals), line));
                format!("held reading {sequence} for {intervals} intervals")
            }
            Action::LeaveRange(distance) => {
                let value = outside(self.range, distance);
                self.queue.push_back((
                    now,
                    encode(&Message::Telemetry(Reading {
                        temperature_centi_c: value,
                        ..reading
                    })),
                ));
                format!(
                    "changed reading {sequence} from {} to {value} hundredths",
                    reading.temperature_centi_c
                )
            }
            Action::Silence(count) => {
                self.silent_until = Some(sequence + count);
                format!("suppressed {count} readings from {sequence}")
            }
        }
    }
}

/// A value `distance` above the range, or below it when there is no room above.
fn outside((min, max): (i16, i16), distance: u16) -> i16 {
    max.checked_add_unsigned(distance)
        .or_else(|| min.checked_sub_unsigned(distance))
        .unwrap_or(if max < i16::MAX { i16::MAX } else { i16::MIN })
}

fn encode(message: &Message) -> Vec<u8> {
    let mut buffer = [0; MAX_UART_LINE_BYTES];
    encode_uart_line(message, &mut buffer)
        .expect("a telemetry line fits the largest field-link line")
        .to_vec()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_protocol::{NodeId, RecordId, ReportingConfig};

    use super::*;

    const DEVICE: &str = include_str!("../../../devices/stm32-bme280/device.yaml");
    const BENCH: &str = include_str!("../../../bench/faults.yaml");
    const NODE: NodeId = NodeId([2; 16]);
    const PREFIX: u64 = 1;
    const TEMPERATURE: i16 = 2250;

    /// Readings that left the injector, as (time in ms, sequence, value).
    type Received = Vec<(u64, u64, i16)>;

    fn device() -> Device {
        Device::parse(DEVICE).expect("reference device is valid")
    }

    fn one_fault(fault: &str) -> Scenario {
        let text = format!("{{schema_version: 0, seed: 1, faults: [{fault}]}}");
        Scenario::parse(&text).expect("test scenario is valid")
    }

    fn reading(sequence: u64) -> Vec<u8> {
        encode(&Message::Telemetry(Reading {
            node: NODE,
            record: RecordId::from(RecordNumber {
                prefix: PREFIX,
                sequence,
            }),
            temperature_centi_c: TEMPERATURE,
        }))
    }

    /// Send one reading a second through an injector, polled every 100 ms.
    fn run(scenario: Scenario, readings: u64) -> (Vec<Injected>, Received) {
        let mut injector = Injector::new(scenario, &device());
        let mut injected = Vec::new();
        let mut received = Vec::new();
        for ms in (0..=(readings + 5) * 1000).step_by(100) {
            let now = Duration::from_millis(ms);
            if ms > 0 && ms % 1000 == 0 && ms / 1000 <= readings {
                injected.extend(injector.push(now, &reading(ms / 1000)));
            }
            for line in injector.due(now).split_inclusive(|byte| *byte == b'\n') {
                let Ok(Message::Telemetry(reading)) = decode_uart_line(line) else {
                    panic!("injector sent something other than a reading");
                };
                let sequence = RecordNumber::from(reading.record).sequence;
                received.push((ms, sequence, reading.temperature_centi_c));
            }
        }
        (injected, received)
    }

    fn sequences(received: &Received) -> Vec<u64> {
        received.iter().map(|(_, sequence, _)| *sequence).collect()
    }

    fn assert_logged(injected: &[Injected], kind: FaultKind, sequence: u64) {
        let record = RecordNumber {
            prefix: PREFIX,
            sequence,
        };
        let ids: Vec<_> = injected.iter().map(|fault| &fault.fault_id).collect();
        assert_eq!(ids, [&fault_id(kind, NODE, record)]);
        assert_eq!(injected[0].kind, kind);
    }

    #[test]
    fn dropped_reading_never_leaves() {
        let (injected, received) = run(one_fault("{kind: dropped, readings: [3, 3]}"), 5);
        assert_logged(&injected, FaultKind::Dropped, 3);
        assert_eq!(sequences(&received), [1, 2, 4, 5]);
    }

    #[test]
    fn delayed_reading_leaves_late_and_in_order() {
        let fault = "{kind: delayed, readings: [3, 3], intervals: 1.2}";
        let (injected, received) = run(one_fault(fault), 5);
        assert_logged(&injected, FaultKind::Delayed, 3);
        assert_eq!(sequences(&received), [1, 2, 3, 4, 5]);
        let times: Vec<_> = received.iter().map(|(ms, ..)| *ms).collect();
        assert_eq!(times, [1000, 2000, 4200, 4200, 5000]);
    }

    #[test]
    fn out_of_range_reading_leaves_with_an_impossible_value() {
        let (injected, received) = run(one_fault("{kind: out_of_range, readings: [3, 3]}"), 5);
        assert_logged(&injected, FaultKind::OutOfRange, 3);
        assert_eq!(sequences(&received), [1, 2, 3, 4, 5]);
        let (min, max) = device().sensor.valid_range.centi();
        for (_, sequence, value) in received {
            assert_eq!((min..=max).contains(&value), sequence != 3, "{sequence}");
        }
    }

    #[test]
    fn silent_node_sends_no_readings() {
        let fault = "{kind: silent, readings: [3, 3], count: 4}";
        let (injected, received) = run(one_fault(fault), 8);
        assert_logged(&injected, FaultKind::Silent, 3);
        assert_eq!(sequences(&received), [1, 2, 7, 8]);
    }

    #[test]
    fn equal_scenarios_give_identical_logs() {
        let log = || {
            let scenario = Scenario::parse(BENCH).expect("bench scenario is valid");
            let (injected, _) = run(scenario, 20);
            serde_json::to_string(&injected).expect("log serializes")
        };
        let first = log();
        assert_eq!(first.matches("fault_id").count(), 4, "{first}");
        assert_eq!(first, log());
    }

    #[test]
    fn other_lines_and_split_input_pass_through() {
        let mut injector = Injector::new(
            one_fault("{kind: silent, readings: [2, 2], count: 3}"),
            &device(),
        );
        let applied = encode(&Message::AppliedConfig(ReportingConfig {
            node: NODE,
            revision: NonZeroU32::MIN,
            interval_ms: NonZeroU32::new(200).expect("interval is positive"),
        }));
        assert_eq!(injector.push(Duration::ZERO, &reading(2)).len(), 1);
        let (head, tail) = applied.split_at(5);
        injector.push(Duration::ZERO, head);
        assert!(injector.due(Duration::ZERO).is_empty());
        injector.push(Duration::ZERO, tail);
        assert_eq!(injector.due(Duration::ZERO), applied);
        assert_eq!(injector.interval, Duration::from_millis(200));
    }

    #[test]
    fn replacement_values_stay_outside_extreme_ranges() {
        assert_eq!(outside((-4000, 8500), 100), 8600);
        assert_eq!(outside((-4000, i16::MAX), 100), -4100);
        assert_eq!(outside((-32767, 32700), 100), i16::MAX);
        assert_eq!(outside((-32767, i16::MAX), 100), i16::MIN);
    }
}
