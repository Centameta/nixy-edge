//! Fault scenario files.

use std::{error::Error, fs, ops::RangeInclusive, path::Path};

use serde::Deserialize;

use crate::{DELAYED_AFTER_INTERVALS, FaultKind, SILENT_AFTER_INTERVALS};

const SCHEMA_VERSION: u32 = 0;
/// Delays that a detector must classify as delayed: clearly past the threshold,
/// and short enough not to look like silence.
const DELAY_INTERVALS: RangeInclusive<f64> =
    DELAYED_AFTER_INTERVALS / 2.0..=SILENT_AFTER_INTERVALS / 2.0;
/// Fewest missing readings that last longer than the silence threshold.
const MIN_SILENT_READINGS: u64 = SILENT_AFTER_INTERVALS as u64;

/// A validated list of faults to inject, in reading order.
#[derive(Debug, Clone, PartialEq)]
pub struct Scenario {
    pub(crate) faults: Vec<PlannedFault>,
}

/// One fault with its position already chosen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PlannedFault {
    /// Sequence number of the first affected reading.
    pub sequence: u64,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Action {
    Drop,
    /// Hold the reading back for this many reporting intervals.
    Delay(f64),
    /// Replace the value with one this far outside the valid range, in
    /// hundredths of a degree.
    LeaveRange(u16),
    /// Suppress this many readings in a row.
    Silence(u64),
}

impl Action {
    pub fn kind(self) -> FaultKind {
        match self {
            Self::Drop => FaultKind::Dropped,
            Self::Delay(_) => FaultKind::Delayed,
            Self::LeaveRange(_) => FaultKind::OutOfRange,
            Self::Silence(_) => FaultKind::Silent,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScenarioFile {
    schema_version: u32,
    seed: u64,
    faults: Vec<FaultEntry>,
}

/// A fault that starts at one reading within `readings`, picked by the seed.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum FaultEntry {
    Dropped { readings: [u64; 2] },
    Delayed { readings: [u64; 2], intervals: f64 },
    OutOfRange { readings: [u64; 2] },
    Silent { readings: [u64; 2], count: u64 },
}

impl FaultEntry {
    fn readings(&self) -> [u64; 2] {
        match *self {
            Self::Dropped { readings }
            | Self::Delayed { readings, .. }
            | Self::OutOfRange { readings }
            | Self::Silent { readings, .. } => readings,
        }
    }

    /// Last reading that this fault can affect.
    fn end(&self) -> u64 {
        let [_, last] = self.readings();
        match *self {
            Self::Silent { count, .. } => last.saturating_add(count.saturating_sub(1)),
            _ => last,
        }
    }

    fn check(&self) -> Result<(), String> {
        let [first, last] = self.readings();
        if first > last {
            return Err(format!("readings: {first} is after {last}"));
        }
        match *self {
            Self::Delayed { intervals, .. } if !DELAY_INTERVALS.contains(&intervals) => {
                Err(format!(
                    "intervals: {intervals} is outside {} to {}",
                    DELAY_INTERVALS.start(),
                    DELAY_INTERVALS.end()
                ))
            }
            Self::Silent { count, .. } if count < MIN_SILENT_READINGS => Err(format!(
                "count: {count} is below {MIN_SILENT_READINGS}, too short to count as silence"
            )),
            _ => Ok(()),
        }
    }
}

impl Scenario {
    /// Read the scenario at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the file, and the faulty entry when it is
    /// invalid.
    pub fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let text =
            fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()).into())
    }

    /// Parse a scenario and choose each fault's position from its seed.
    ///
    /// # Errors
    ///
    /// Returns an error naming the invalid entry. Faults must be in reading
    /// order, start after the first reading, and leave at least one untouched
    /// reading between them, so that each has a single unambiguous symptom.
    pub fn parse(text: &str) -> Result<Self, Box<dyn Error>> {
        let file: ScenarioFile = serde_yaml::from_str(text)?;
        if file.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "schema_version: expected {SCHEMA_VERSION}, got {}",
                file.schema_version
            )
            .into());
        }
        let mut random = SplitMix64(file.seed);
        let mut faults = Vec::with_capacity(file.faults.len());
        // The first reading is the detector's baseline and stays untouched.
        let mut untouched = 1;
        for (index, entry) in file.faults.iter().enumerate() {
            entry
                .check()
                .map_err(|error| format!("faults[{index}].{error}"))?;
            let [first, last] = entry.readings();
            if first <= untouched {
                return Err(format!(
                    "faults[{index}].readings: must start after reading {untouched}, which stays \
                     untouched"
                )
                .into());
            }
            untouched = entry.end().saturating_add(1);
            let sequence = first + random.next() % (last - first + 1);
            let action = match *entry {
                FaultEntry::Dropped { .. } => Action::Drop,
                FaultEntry::Delayed { intervals, .. } => Action::Delay(intervals),
                FaultEntry::OutOfRange { .. } => {
                    Action::LeaveRange(100 + (random.next() % 900) as u16)
                }
                FaultEntry::Silent { count, .. } => Action::Silence(count),
            };
            faults.push(PlannedFault { sequence, action });
        }
        Ok(Self { faults })
    }

    /// Number of faults the scenario injects.
    pub fn len(&self) -> usize {
        self.faults.len()
    }

    /// Whether the scenario injects nothing.
    pub fn is_empty(&self) -> bool {
        self.faults.is_empty()
    }
}

/// The SplitMix64 generator: small, seedable, and stable across releases.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = include_str!("../../../bench/faults.yaml");

    #[test]
    fn bench_scenario_covers_every_kind() {
        let scenario = Scenario::parse(VALID).expect("bench scenario is valid");
        let mut kinds: Vec<_> = scenario.faults.iter().map(|f| f.action.kind()).collect();
        kinds.sort();
        assert_eq!(
            kinds,
            [
                FaultKind::Dropped,
                FaultKind::Delayed,
                FaultKind::OutOfRange,
                FaultKind::Silent
            ]
        );
    }

    #[test]
    fn seed_chooses_positions_inside_the_window() {
        let at = |seed: u64| {
            let text = format!(
                "{{schema_version: 0, seed: {seed}, faults: [{{kind: dropped, readings: [2, 9]}}]}}"
            );
            Scenario::parse(&text).expect("valid").faults[0].sequence
        };
        let positions: std::collections::BTreeSet<_> = (0..200).map(at).collect();
        assert_eq!(positions, (2..=9).collect());
        assert_eq!(at(5), at(5));
    }

    #[test]
    fn invalid_entries_are_named() {
        for (faults, needle) in [
            ("{kind: dropped, readings: [1, 2]}", "faults[0].readings"),
            ("{kind: dropped, readings: [5, 4]}", "faults[0].readings"),
            (
                "{kind: dropped, readings: [2, 3]}, {kind: dropped, readings: [4, 4]}",
                "faults[1].readings",
            ),
            (
                "{kind: silent, readings: [2, 2], count: 3}, {kind: dropped, readings: [5, 5]}",
                "faults[1].readings",
            ),
            (
                "{kind: silent, readings: [2, 2], count: 2}",
                "faults[0].count",
            ),
            (
                "{kind: delayed, readings: [2, 2], intervals: 0.1}",
                "faults[0].intervals",
            ),
            (
                "{kind: delayed, readings: [2, 2], intervals: 2.0}",
                "faults[0].intervals",
            ),
            ("{kind: jitter, readings: [2, 2]}", "jitter"),
            ("{kind: dropped, readings: [2, 2], count: 1}", "count"),
        ] {
            let text = format!("{{schema_version: 0, seed: 1, faults: [{faults}]}}");
            let error = Scenario::parse(&text).expect_err(faults).to_string();
            assert!(error.contains(needle), "{faults}: {error}");
        }
    }
}
