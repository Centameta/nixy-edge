//! Detects node faults from the telemetry that reaches the fleet server.
//!
//! The detector knows a node's reporting interval and valid range from its
//! device description. It compares each reading with the one before it, using
//! the time the gateway received them, so that a slow or interrupted uplink
//! does not make a reading look late.

use device_description::Device;
use node_faults::{
    DELAYED_AFTER_INTERVALS, Fault, FaultKind, RecordNumber, SILENT_AFTER_INTERVALS,
};
use wire_protocol::{NodeId, Reading, ReportingConfig};

use crate::settings::CONFIRMATION_LEAD_MS;

/// A node that sent nothing for this long since the server first looked for it
/// is reported as silent. A node may take a while to be switched on.
const NEVER_HEARD_AFTER_MS: i64 = 60_000;

/// What the detector knows about one node.
#[derive(Debug, Clone, PartialEq)]
pub struct Watch {
    node: NodeId,
    /// Lowest and highest valid reading, in hundredths of a degree.
    range: (i16, i16),
    interval_ms: f64,
    /// The interval in the node's firmware, used after each restart.
    boot_interval_ms: f64,
    /// When the node last confirmed an interval to this server.
    applied_at_ms: Option<i64>,
    /// When the server first looked for the node, while it never reported.
    expected_since_ms: Option<i64>,
    last: Option<Last>,
}

/// The newest reading of a node.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Last {
    record: RecordNumber,
    /// When the gateway received it, or when the interval last changed.
    received_at_ms: i64,
    /// When it reached this server.
    seen_at_ms: i64,
    /// Whether the silence after it is already reported.
    silent: bool,
}

impl Watch {
    /// Watch the node that `device` describes.
    pub fn new(device: &Device) -> Result<Self, String> {
        Ok(Self {
            node: device.node()?,
            range: device.sensor.valid_range.centi(),
            interval_ms: f64::from(device.interval_ms().get()),
            boot_interval_ms: f64::from(device.interval_ms().get()),
            applied_at_ms: None,
            expected_since_ms: None,
            last: None,
        })
    }

    /// The watched node.
    pub fn node(&self) -> NodeId {
        self.node
    }

    /// Continue with the interval that the node confirmed to an earlier run of
    /// the server.
    pub fn resume_interval(&mut self, interval_ms: u32) {
        self.interval_ms = f64::from(interval_ms);
    }

    /// Continue after a reading stored by an earlier run of the server.
    pub fn resume(&mut self, reading: Reading, received_at_ms: i64, now_ms: i64) {
        self.last = Some(Last {
            record: reading.record.into(),
            received_at_ms,
            seen_at_ms: now_ms,
            silent: false,
        });
    }

    /// Use the interval that the node confirmed at `now_ms`.
    ///
    /// The time since the last reading was spent partly at the old interval,
    /// so timing starts again from here.
    pub fn applied(&mut self, config: &ReportingConfig, now_ms: i64) {
        self.interval_ms = f64::from(config.interval_ms.get());
        self.applied_at_ms = Some(now_ms);
        if let Some(last) = &mut self.last {
            last.received_at_ms = last.received_at_ms.max(now_ms);
            last.seen_at_ms = last.seen_at_ms.max(now_ms);
        }
    }

    /// Check a reading that the gateway received at `received_at_ms`.
    ///
    /// Readings that are not newer than the last one are replays and are
    /// ignored.
    pub fn reading(&mut self, reading: &Reading, received_at_ms: i64, now_ms: i64) -> Vec<Fault> {
        let record = RecordNumber::from(reading.record);
        let mut faults = Vec::new();
        if let Some(last) = self.last {
            if (record.prefix, record.sequence) <= (last.record.prefix, last.record.sequence) {
                return faults;
            }
            // A new boot prefix restarts the sequence, and a silence is
            // reported when it is noticed.
            if record.prefix != last.record.prefix {
                let recent = |at_ms| now_ms.saturating_sub(at_ms) < CONFIRMATION_LEAD_MS;
                if !self.applied_at_ms.is_some_and(recent) {
                    self.interval_ms = self.boot_interval_ms;
                }
            } else if !last.silent {
                faults.extend(self.gap(last, record, received_at_ms, now_ms));
            }
        }
        let (min, max) = self.range;
        let value = reading.temperature_centi_c;
        if !(min..=max).contains(&value) {
            let [value, min, max] = [value, min, max].map(|centi| f64::from(centi) / 100.0);
            let detail = format!("{value:.2} °C is outside {min:.2} to {max:.2} °C");
            faults.push(self.fault(FaultKind::OutOfRange, record, now_ms, detail));
        }
        self.last = Some(Last {
            record,
            received_at_ms,
            seen_at_ms: now_ms,
            silent: false,
        });
        faults
    }

    /// Check for silence at `now_ms`.
    pub fn silence(&mut self, now_ms: i64) -> Option<Fault> {
        let Some(last) = self.last else {
            return self.never_heard(now_ms);
        };
        if last.silent {
            return None;
        }
        let elapsed = now_ms.saturating_sub(last.seen_at_ms);
        if self.intervals(elapsed) <= SILENT_AFTER_INTERVALS {
            return None;
        }
        self.last = Some(Last {
            silent: true,
            ..last
        });
        Some(self.silent(last, elapsed, now_ms))
    }

    /// The fault for a node that never reported. Its record number is 0, which
    /// no reading has, so a node gets this fault once.
    fn never_heard(&mut self, now_ms: i64) -> Option<Fault> {
        let since = *self.expected_since_ms.get_or_insert(now_ms);
        let elapsed = now_ms.saturating_sub(since);
        if elapsed <= NEVER_HEARD_AFTER_MS || self.intervals(elapsed) <= SILENT_AFTER_INTERVALS {
            return None;
        }
        self.expected_since_ms = Some(i64::MAX);
        let record = RecordNumber {
            prefix: 0,
            sequence: 0,
        };
        let detail = format!("no reading in the first {elapsed} ms");
        Some(self.fault(FaultKind::Silent, record, now_ms, detail))
    }

    /// The fault, if any, between the last reading and `record`.
    fn gap(
        &self,
        last: Last,
        record: RecordNumber,
        received_at_ms: i64,
        now_ms: i64,
    ) -> Option<Fault> {
        let elapsed = received_at_ms.saturating_sub(last.received_at_ms);
        let intervals = self.intervals(elapsed);
        let missing = record.sequence - last.record.sequence - 1;
        if intervals > SILENT_AFTER_INTERVALS {
            Some(self.silent(last, elapsed, now_ms))
        } else if missing > 0 {
            let detail = format!("missing {missing} before reading {}", record.sequence);
            Some(self.fault(FaultKind::Dropped, last.record.next(), now_ms, detail))
        } else if intervals > DELAYED_AFTER_INTERVALS {
            let detail = format!("arrived {elapsed} ms after the reading before it");
            Some(self.fault(FaultKind::Delayed, record, now_ms, detail))
        } else {
            None
        }
    }

    fn silent(&self, last: Last, elapsed_ms: i64, now_ms: i64) -> Fault {
        let detail = format!(
            "nothing for {elapsed_ms} ms after reading {}",
            last.record.sequence
        );
        self.fault(FaultKind::Silent, last.record.next(), now_ms, detail)
    }

    fn intervals(&self, elapsed_ms: i64) -> f64 {
        elapsed_ms as f64 / self.interval_ms
    }

    fn fault(&self, kind: FaultKind, record: RecordNumber, now_ms: i64, detail: String) -> Fault {
        Fault::new(kind, self.node, record, now_ms, detail)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_protocol::RecordId;

    use super::*;

    const DEVICE: &str = include_str!("../../../devices/stm32-bme280/device.yaml");

    fn watch() -> Watch {
        Watch::new(&Device::parse(DEVICE).expect("reference device is valid"))
            .expect("reference device has a node ID")
    }

    fn reading_in(prefix: u64, sequence: u64, value: i16) -> Reading {
        Reading {
            node: NodeId([2; 16]),
            record: RecordId::from(RecordNumber { prefix, sequence }),
            temperature_centi_c: value,
        }
    }

    fn reading(sequence: u64) -> Reading {
        reading_in(0, sequence, 2250)
    }

    /// Feed readings at their arrival times, checking for silence every 100 ms
    /// as the server does, until `end_ms`.
    fn run(watch: &mut Watch, readings: &[(i64, Reading)], end_ms: i64) -> Vec<String> {
        let mut faults = Vec::new();
        for now in (0..=end_ms).step_by(100) {
            for (_, reading) in readings.iter().filter(|(at, _)| *at == now) {
                faults.extend(watch.reading(reading, now, now));
            }
            faults.extend(watch.silence(now));
        }
        faults
            .into_iter()
            .map(|fault| {
                let record = RecordNumber::from(fault.record);
                format!("{}-{}", fault.kind, record.sequence)
            })
            .collect()
    }

    /// Readings 1 to `count`, one a second.
    fn steady(count: u64) -> Vec<(i64, Reading)> {
        (1..=count)
            .map(|sequence| (sequence as i64 * 1000, reading(sequence)))
            .collect()
    }

    #[test]
    fn steady_readings_have_no_faults() {
        assert!(run(&mut watch(), &steady(20), 22_000).is_empty());
    }

    #[test]
    fn missing_reading_is_one_dropped_fault() {
        let mut readings = steady(10);
        readings.remove(3);
        assert_eq!(run(&mut watch(), &readings, 12_000), ["dropped-4"]);
    }

    #[test]
    fn late_reading_is_one_delayed_fault() {
        for late_by in [1000, 1500, 2000] {
            let mut readings = steady(10);
            readings[3].0 += late_by;
            // The link keeps order, so a held reading holds back the next one.
            readings[4].0 = readings[4].0.max(readings[3].0);
            assert_eq!(
                run(&mut watch(), &readings, 12_000),
                ["delayed-4"],
                "{late_by}"
            );
        }
    }

    #[test]
    fn impossible_value_is_one_out_of_range_fault() {
        for value in [-4001, 8501] {
            let mut readings = steady(10);
            readings[3].1.temperature_centi_c = value;
            assert_eq!(run(&mut watch(), &readings, 12_000), ["out_of_range-4"]);
        }
        let mut limits = steady(2);
        limits[0].1.temperature_centi_c = -4000;
        limits[1].1.temperature_centi_c = 8500;
        assert!(run(&mut watch(), &limits, 3000).is_empty());
    }

    #[test]
    fn silence_is_one_fault_whether_or_not_the_node_returns() {
        assert_eq!(run(&mut watch(), &steady(3), 60_000), ["silent-4"]);
        let mut readings = steady(12);
        readings.drain(3..7);
        assert_eq!(run(&mut watch(), &readings, 14_000), ["silent-4"]);
    }

    #[test]
    fn silence_is_found_from_gateway_times_after_a_restart() {
        let mut watch = watch();
        watch.resume(reading(3), 3000, 9000);
        let faults = watch.reading(&reading(8), 8000, 9001);
        let kinds: Vec<_> = faults.iter().map(|fault| fault.kind).collect();
        assert_eq!(kinds, [FaultKind::Silent]);
        assert_eq!(RecordNumber::from(faults[0].record).sequence, 4);
    }

    #[test]
    fn replays_and_reboots_are_not_faults() {
        let mut readings = steady(6);
        readings.push((6500, reading(2)));
        readings.push((7000, reading_in(1, 1, 2250)));
        readings.push((8000, reading_in(1, 2, 2250)));
        assert!(run(&mut watch(), &readings, 9000).is_empty());
    }

    #[test]
    fn backlog_after_an_uplink_outage_is_judged_by_gateway_times() {
        let mut watch = watch();
        for sequence in 1..=5 {
            let faults = watch.reading(&reading(sequence), sequence as i64 * 1000, 9000);
            assert!(faults.is_empty(), "{faults:?}");
        }
    }

    #[test]
    fn a_node_that_never_reports_is_one_silent_fault() {
        assert!(run(&mut watch(), &[], 60_000).is_empty());
        let mut absent = watch();
        assert_eq!(run(&mut absent, &[], 200_000), ["silent-0"]);
        // It can still be switched on later.
        assert!(run(&mut absent, &steady(20), 22_000).is_empty());
        assert!(run(&mut watch(), &steady(20), 22_000).is_empty());
    }

    #[test]
    fn a_restarted_node_is_judged_by_its_firmware_interval() {
        let confirmed = ReportingConfig {
            node: NodeId([2; 16]),
            revision: NonZeroU32::MIN,
            interval_ms: NonZeroU32::new(200).expect("interval is positive"),
        };
        let mut watch = watch();
        watch.resume_interval(200);
        watch.reading(&reading_in(1, 1, 2250), 1000, 1000);
        assert!(watch.silence(1700).is_some());

        watch.reading(&reading_in(2, 1, 2250), 20_000, 20_000);
        assert!(watch.silence(21_000).is_none());
        assert!(
            watch
                .reading(&reading_in(2, 2, 2250), 21_000, 21_000)
                .is_empty()
        );

        // The node confirmed its interval before its first reading arrived.
        watch.applied(&confirmed, 40_000);
        watch.reading(&reading_in(3, 1, 2250), 40_200, 40_200);
        assert!(watch.silence(40_900).is_some());
    }

    #[test]
    fn a_new_interval_moves_every_threshold() {
        let config = |interval_ms| ReportingConfig {
            node: NodeId([2; 16]),
            revision: NonZeroU32::MIN,
            interval_ms: NonZeroU32::new(interval_ms).expect("interval is positive"),
        };
        let mut watch = watch();
        watch.reading(&reading(1), 1000, 1000);
        watch.applied(&config(200), 1950);
        assert!(watch.silence(2000).is_none());
        // Sent before the change, but processed after it.
        assert!(watch.reading(&reading(2), 1940, 2001).is_empty());
        assert!(watch.reading(&reading(3), 2150, 2150).is_empty());
        // Gap from reading 3 (2150) to reading 4 (2600) is 450 ms > 1.95 * 200 = 390 ms.
        assert_eq!(watch.reading(&reading(4), 2600, 2600).len(), 1);
        // Silence threshold at 200 ms interval is 3.0 * 200 = 600 ms.
        // Reading 4 at 2600, so silence detected after 3200 ms.
        assert!(watch.silence(3300).is_some());

        watch.applied(&config(5000), 3200);
        assert!(watch.reading(&reading(5), 8200, 8200).is_empty());
        assert!(watch.silence(20_000).is_none());
    }
}
