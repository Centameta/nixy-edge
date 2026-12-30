//! Schema-1 fixed-point temperature features for the `ewma_control` baseline.
//!
//! This crate is the shared feature contract from
//! `docs/m5-scale-analytics.md` §4.3.1. Training (`apps/model-trainer`) and
//! live inference (`crates/inference`) apply the same [`EwmaState::update`] so
//! readings are interpreted identically; no wall clock or timestamps
//! participate.
//!
//! The crate is `#![no_std]` and `core`-only: no allocation, no serde, and no
//! floating point. A raw `temperature_centi_c` reading is scaled once to
//! milli-Celsius with [`centi_c_to_milli_c`], and all state and parameters are
//! integers.
#![no_std]

use core::fmt;

#[cfg(test)]
extern crate std;

/// Version of the shared fixed-point feature schema.
pub const FEATURE_SCHEMA_VERSION: u32 = 1;

/// Algorithm identifier that consumes this feature schema.
pub const ALGORITHM: &str = "ewma_control";

/// Telemetry input consumed as the feature value.
pub const INPUT: &str = "temperature_centi_c";

/// Physical quantity described by the feature.
pub const QUANTITY: &str = "temperature";

/// Unit of the scaled feature value.
pub const UNIT: &str = "celsius";

/// Scale factor from hundredths (`temperature_centi_c`) to thousandths of a
/// degree Celsius.
pub const MILLI_C_PER_CENTI_C: i64 = 10;

/// Default EWMA smoothing numerator (`alpha_num = 1`).
pub const DEFAULT_ALPHA_NUM: u32 = 1;

/// Default EWMA smoothing denominator (`alpha_den = 4`).
pub const DEFAULT_ALPHA_DEN: u32 = 4;

/// Default number of readings required to complete warmup
/// (`warmup_readings = 4`).
pub const DEFAULT_WARMUP_READINGS: u32 = 4;

/// Convert a raw `temperature_centi_c` reading to milli-Celsius.
///
/// `milli_c = temperature_centi_c * 10`, so `2150` becomes `21_500`.
#[must_use]
pub const fn centi_c_to_milli_c(temperature_centi_c: i16) -> i64 {
    temperature_centi_c as i64 * MILLI_C_PER_CENTI_C
}

/// Reason an [`EwmaConfig`] violates the schema-1 EWMA rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EwmaConfigError {
    /// `alpha_num` is zero; it must be at least 1.
    AlphaNumZero,
    /// `alpha_den` is zero; it must be at least 1.
    AlphaDenZero,
    /// `alpha_num` exceeds `alpha_den`; the smoothing factor must not exceed 1.
    AlphaNumExceedsDen {
        /// Rejected numerator.
        alpha_num: u32,
        /// Rejected denominator.
        alpha_den: u32,
    },
    /// `warmup_readings` is zero; it must be at least 1.
    WarmupReadingsZero,
}

impl fmt::Display for EwmaConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlphaNumZero => f.write_str("alpha_num must be >= 1"),
            Self::AlphaDenZero => f.write_str("alpha_den must be >= 1"),
            Self::AlphaNumExceedsDen {
                alpha_num,
                alpha_den,
            } => write!(
                f,
                "alpha_num ({alpha_num}) must be <= alpha_den ({alpha_den})"
            ),
            Self::WarmupReadingsZero => f.write_str("warmup_readings must be >= 1"),
        }
    }
}

impl core::error::Error for EwmaConfigError {}

/// Validated EWMA smoothing configuration for schema 1.
///
/// Build one with [`EwmaConfig::new`]; the constructor enforces
/// `alpha_num >= 1`, `alpha_den >= 1`, `alpha_num <= alpha_den`, and
/// `warmup_readings >= 1`. [`EwmaConfig::DEFAULT`] is `1/4` with warmup 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EwmaConfig {
    alpha_num: u32,
    alpha_den: u32,
    warmup_readings: u32,
}

impl EwmaConfig {
    /// Schema-1 defaults: `alpha_num = 1`, `alpha_den = 4`,
    /// `warmup_readings = 4`.
    pub const DEFAULT: Self = Self {
        alpha_num: DEFAULT_ALPHA_NUM,
        alpha_den: DEFAULT_ALPHA_DEN,
        warmup_readings: DEFAULT_WARMUP_READINGS,
    };

    /// Validate and construct an EWMA configuration.
    ///
    /// # Errors
    ///
    /// Returns [`EwmaConfigError`] when `alpha_num` or `alpha_den` is zero,
    /// `alpha_num > alpha_den`, or `warmup_readings` is zero.
    pub const fn new(
        alpha_num: u32,
        alpha_den: u32,
        warmup_readings: u32,
    ) -> Result<Self, EwmaConfigError> {
        if alpha_num == 0 {
            return Err(EwmaConfigError::AlphaNumZero);
        }
        if alpha_den == 0 {
            return Err(EwmaConfigError::AlphaDenZero);
        }
        if alpha_num > alpha_den {
            return Err(EwmaConfigError::AlphaNumExceedsDen {
                alpha_num,
                alpha_den,
            });
        }
        if warmup_readings == 0 {
            return Err(EwmaConfigError::WarmupReadingsZero);
        }
        Ok(Self {
            alpha_num,
            alpha_den,
            warmup_readings,
        })
    }

    /// Smoothing numerator; at least 1 and at most [`Self::alpha_den`].
    #[must_use]
    pub const fn alpha_num(&self) -> u32 {
        self.alpha_num
    }

    /// Smoothing denominator; at least 1.
    #[must_use]
    pub const fn alpha_den(&self) -> u32 {
        self.alpha_den
    }

    /// Readings required before the state counts as warm; at least 1.
    #[must_use]
    pub const fn warmup_readings(&self) -> u32 {
        self.warmup_readings
    }
}

impl Default for EwmaConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-node fixed-point EWMA state in milli-Celsius.
///
/// `history == 0` marks a node that has not produced a reading yet. The first
/// [`Self::update`] sets `ewma_milli_c` to the reading and `history` to 1;
/// later updates move the EWMA by `alpha_num / alpha_den` of the delta and
/// cap `history` at the configured `warmup_readings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EwmaState {
    /// Current EWMA temperature in thousandths of a degree Celsius.
    pub ewma_milli_c: i64,
    /// Readings applied so far, capped at `EwmaConfig::warmup_readings()`.
    pub history: u32,
}

impl EwmaState {
    /// Fresh state before the first reading (`ewma_milli_c = 0`,
    /// `history = 0`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ewma_milli_c: 0,
            history: 0,
        }
    }

    /// Apply one reading in milli-Celsius and return the new
    /// [`Self::ewma_milli_c`].
    ///
    /// The first reading initializes `ewma_milli_c = value_milli_c` with
    /// `history = 1`. Each later reading computes
    /// `((value_milli_c - ewma_milli_c) * alpha_num) / alpha_den` with integer
    /// division truncating toward zero (Rust `/`), adds it to `ewma_milli_c`,
    /// and sets `history = min(history + 1, warmup_readings)`.
    ///
    /// `value_milli_c` is expected to come from [`centi_c_to_milli_c`], so the
    /// `i64` arithmetic stays well inside its range.
    pub fn update(&mut self, value_milli_c: i64, config: &EwmaConfig) -> i64 {
        if self.history == 0 {
            self.ewma_milli_c = value_milli_c;
            self.history = 1;
            return self.ewma_milli_c;
        }
        let delta = value_milli_c - self.ewma_milli_c;
        self.ewma_milli_c +=
            (delta * i64::from(config.alpha_num())) / i64::from(config.alpha_den());
        self.history = self.history.saturating_add(1).min(config.warmup_readings());
        self.ewma_milli_c
    }

    /// Whether `history` has reached `config.warmup_readings()`.
    #[must_use]
    pub const fn is_warm(&self, config: &EwmaConfig) -> bool {
        self.history >= config.warmup_readings()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    #[test]
    fn schema_constants_match_contract() {
        assert_eq!(FEATURE_SCHEMA_VERSION, 1);
        assert_eq!(ALGORITHM, "ewma_control");
        assert_eq!(INPUT, "temperature_centi_c");
        assert_eq!(QUANTITY, "temperature");
        assert_eq!(UNIT, "celsius");
        assert_eq!(MILLI_C_PER_CENTI_C, 10);
        assert_eq!(DEFAULT_ALPHA_NUM, 1);
        assert_eq!(DEFAULT_ALPHA_DEN, 4);
        assert_eq!(DEFAULT_WARMUP_READINGS, 4);
    }

    #[test]
    fn centi_c_converts_to_milli_c() {
        assert_eq!(centi_c_to_milli_c(0), 0);
        assert_eq!(centi_c_to_milli_c(2150), 21_500);
        assert_eq!(centi_c_to_milli_c(-400), -4_000);
        assert_eq!(centi_c_to_milli_c(i16::MAX), 327_670);
        assert_eq!(centi_c_to_milli_c(i16::MIN), -327_680);
    }

    #[test]
    fn default_config_matches_contract() {
        let config = EwmaConfig::default();
        assert_eq!(config, EwmaConfig::DEFAULT);
        assert_eq!(config, EwmaConfig::new(1, 4, 4).unwrap());
        assert_eq!(config.alpha_num(), 1);
        assert_eq!(config.alpha_den(), 4);
        assert_eq!(config.warmup_readings(), 4);
    }

    #[test]
    fn config_accepts_valid_boundaries() {
        let unit = EwmaConfig::new(1, 1, 1).unwrap();
        assert_eq!(unit.alpha_num(), 1);
        assert_eq!(unit.alpha_den(), 1);
        assert_eq!(unit.warmup_readings(), 1);

        let full = EwmaConfig::new(4, 4, u32::MAX).unwrap();
        assert_eq!(full.alpha_num(), 4);
        assert_eq!(full.alpha_den(), 4);
        assert_eq!(full.warmup_readings(), u32::MAX);
    }

    #[test]
    fn config_rejects_invalid_values() {
        assert_eq!(EwmaConfig::new(0, 4, 4), Err(EwmaConfigError::AlphaNumZero));
        assert_eq!(EwmaConfig::new(1, 0, 4), Err(EwmaConfigError::AlphaDenZero));
        assert_eq!(
            EwmaConfig::new(3, 2, 4),
            Err(EwmaConfigError::AlphaNumExceedsDen {
                alpha_num: 3,
                alpha_den: 2,
            })
        );
        assert_eq!(
            EwmaConfig::new(1, 4, 0),
            Err(EwmaConfigError::WarmupReadingsZero)
        );
        assert_eq!(EwmaConfig::new(0, 0, 0), Err(EwmaConfigError::AlphaNumZero));
    }

    #[test]
    fn config_error_display_is_actionable() {
        assert_eq!(
            format!("{}", EwmaConfigError::AlphaNumZero),
            "alpha_num must be >= 1"
        );
        assert_eq!(
            format!("{}", EwmaConfigError::AlphaDenZero),
            "alpha_den must be >= 1"
        );
        assert_eq!(
            format!(
                "{}",
                EwmaConfigError::AlphaNumExceedsDen {
                    alpha_num: 3,
                    alpha_den: 2,
                }
            ),
            "alpha_num (3) must be <= alpha_den (2)"
        );
        assert_eq!(
            format!("{}", EwmaConfigError::WarmupReadingsZero),
            "warmup_readings must be >= 1"
        );
    }

    #[test]
    fn first_reading_initializes_state() {
        let config = EwmaConfig::default();
        let mut state = EwmaState::new();
        assert_eq!(state, EwmaState::default());
        assert_eq!(state.ewma_milli_c, 0);
        assert_eq!(state.history, 0);
        assert!(!state.is_warm(&config));

        assert_eq!(state.update(21_500, &config), 21_500);
        assert_eq!(state.ewma_milli_c, 21_500);
        assert_eq!(state.history, 1);
        assert!(!state.is_warm(&config));

        let mut zero = EwmaState::default();
        assert_eq!(zero.update(0, &config), 0);
        assert_eq!(zero.history, 1);

        let mut negative = EwmaState::default();
        assert_eq!(negative.update(-12_345, &config), -12_345);
        assert_eq!(negative.ewma_milli_c, -12_345);
        assert_eq!(negative.history, 1);
    }

    #[test]
    fn positive_delta_moves_ewma_toward_reading() {
        let config = EwmaConfig::default();
        let mut state = EwmaState::default();
        state.update(21_500, &config);
        assert_eq!(state.update(22_000, &config), 21_625);
        assert_eq!(state.ewma_milli_c, 21_625);
        assert_eq!(state.history, 2);
    }

    #[test]
    fn negative_delta_moves_ewma_toward_reading() {
        let config = EwmaConfig::default();
        let mut state = EwmaState::default();
        state.update(21_500, &config);
        assert_eq!(state.update(21_000, &config), 21_375);
        assert_eq!(state.ewma_milli_c, 21_375);
        assert_eq!(state.history, 2);
    }

    #[test]
    fn division_truncates_toward_zero() {
        let config = EwmaConfig::default();

        let mut state = EwmaState::default();
        state.update(21_500, &config);
        // +3/4 and +7/4 truncate down toward zero.
        assert_eq!(state.update(21_503, &config), 21_500);
        assert_eq!(state.update(21_507, &config), 21_501);

        // -3/4 truncates up to 0 and -7/4 to -1 (floor division would give -1
        // and -2).
        let mut state = EwmaState::default();
        state.update(21_500, &config);
        assert_eq!(state.update(21_497, &config), 21_500);
        assert_eq!(state.update(21_493, &config), 21_499);

        // -625/4 = -156.25 truncates to -156.
        let mut state = EwmaState::default();
        state.update(21_500, &config);
        assert_eq!(state.update(20_875, &config), 21_344);
    }

    #[test]
    fn custom_alpha_scales_delta_before_dividing() {
        let config = EwmaConfig::new(3, 4, 4).unwrap();
        let mut state = EwmaState::default();
        state.update(21_500, &config);
        // (10 * 3) / 4 = 7; dividing first would give (10 / 4) * 3 = 6.
        assert_eq!(state.update(21_510, &config), 21_507);

        let two_thirds = EwmaConfig::new(2, 3, 4).unwrap();
        let mut state = EwmaState::default();
        state.update(0, &two_thirds);
        assert_eq!(state.update(10, &two_thirds), 6);
        assert_eq!(state.update(-10, &two_thirds), -4);
    }

    #[test]
    fn warmup_history_caps_at_warmup_readings() {
        let config = EwmaConfig::default();
        let mut state = EwmaState::default();
        for reading in 0..4 {
            state.update(21_500, &config);
            assert_eq!(state.history, reading + 1);
            assert_eq!(state.is_warm(&config), reading == 3);
        }
        for _ in 0..10 {
            state.update(21_500, &config);
            assert_eq!(state.history, 4);
            assert!(state.is_warm(&config));
        }

        let short = EwmaConfig::new(1, 4, 2).unwrap();
        let mut state = EwmaState::default();
        state.update(21_500, &short);
        assert_eq!(state.history, 1);
        assert!(!state.is_warm(&short));
        state.update(21_500, &short);
        assert_eq!(state.history, 2);
        assert!(state.is_warm(&short));
        state.update(21_500, &short);
        assert_eq!(state.history, 2);

        let immediate = EwmaConfig::new(1, 1, 1).unwrap();
        let mut state = EwmaState::default();
        state.update(21_500, &immediate);
        assert_eq!(state.history, 1);
        assert!(state.is_warm(&immediate));
        state.update(22_000, &immediate);
        assert_eq!(state.ewma_milli_c, 22_000);
        assert_eq!(state.history, 1);
    }

    #[test]
    fn golden_sequence_matches_contract() {
        let config = EwmaConfig::default();
        let readings_centi_c = [2150_i16, 2200, 2100, 2160, 2220, 2220, 2050, 2400];
        let expected = [
            (21_500_i64, 1_u32),
            (21_625, 2),
            (21_469, 3),
            (21_501, 4),
            (21_675, 4),
            (21_806, 4),
            (21_480, 4),
            (22_110, 4),
        ];

        let mut state = EwmaState::default();
        for (index, (reading, (ewma_milli_c, history))) in
            readings_centi_c.iter().zip(expected.iter()).enumerate()
        {
            let value_milli_c = centi_c_to_milli_c(*reading);
            assert_eq!(
                state.update(value_milli_c, &config),
                *ewma_milli_c,
                "reading {index}"
            );
            assert_eq!(state.ewma_milli_c, *ewma_milli_c, "reading {index}");
            assert_eq!(state.history, *history, "reading {index}");
            assert_eq!(
                state.is_warm(&config),
                *history >= config.warmup_readings(),
                "reading {index}"
            );
        }
    }
}
