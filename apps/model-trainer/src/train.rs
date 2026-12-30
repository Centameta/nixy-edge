//! `model-trainer train`: fit a schema-1 EWMA baseline from dataset JSONL.
//!
//! Baseline parameters are fitted with integer arithmetic only:
//! `mean = sum(value_milli_c) / n` (truncating toward zero),
//! `variance = sum((value - mean)^2) / n`,
//! `sigma = max(1, isqrt(variance))`, and `training_min/max` are the fitted
//! value extrema.

use std::error::Error;
use std::fs;
use std::path::Path;

use features::{ALGORITHM, centi_c_to_milli_c};
use inference::{FeatureSchema, ModelArtifact, ModelParameters, SCHEMA_VERSION, TrainingSummary};

use crate::cli::TrainArgs;
use crate::dataset::{Label, dataset_id_from_path, read_dataset, sha256_hex};

/// Default advisory threshold in milli-sigma (`docs/m5-scale-analytics.md` §4.3.2).
pub const ADVISORY_SIGMA_MILLI: i64 = 3000;
/// Default high-confidence threshold in milli-sigma.
pub const HIGH_SIGMA_MILLI: i64 = 5000;
/// Default novelty threshold in milli-sigma.
pub const NOVEL_SIGMA_MILLI: i64 = 8000;

/// Fitted integer baseline in milli-Celsius.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaselineFit {
    /// Truncated mean in milli-Celsius.
    pub mean_milli_c: i64,
    /// Floor integer standard deviation in milli-Celsius (at least 1).
    pub sigma_milli_c: i64,
    /// Minimum fitted value in milli-Celsius.
    pub min_milli_c: i64,
    /// Maximum fitted value in milli-Celsius.
    pub max_milli_c: i64,
}

/// Run `model-trainer train`.
///
/// # Errors
///
/// Returns an error when the dataset is missing or invalid, there are zero
/// normal rows, the model metadata is invalid, or the output cannot be
/// written.
pub fn run(args: &TrainArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    train(
        &args.dataset,
        &args.model_id,
        args.model_version,
        &args.out,
        args.allow_unlabeled,
    )?;
    Ok(())
}

/// Fit a canonical model artifact from `dataset_path` and write it to `out`.
///
/// `normal` rows always fit the baseline; `unlabeled` rows are included only
/// when `allow_unlabeled` is set and at least one is present; `anomaly` rows
/// are never used to fit.
///
/// # Errors
///
/// Returns an actionable message when the dataset is missing or invalid,
/// there are zero normal rows, the model metadata is invalid, or the output
/// cannot be written.
pub fn train(
    dataset_path: &Path,
    model_id: &str,
    model_version: u32,
    out: &Path,
    allow_unlabeled: bool,
) -> Result<(), String> {
    let (bytes, rows) = read_dataset(dataset_path)?;
    let dataset_id = dataset_id_from_path(dataset_path)?;
    let mut normal_rows = 0_u64;
    let mut anomaly_rows = 0_u64;
    let mut unlabeled_rows = 0_u64;
    let mut values_milli = Vec::new();
    for row in &rows {
        let value_milli = centi_c_to_milli_c(row.temperature_centi_c);
        match row.label {
            Label::Normal => {
                normal_rows += 1;
                values_milli.push(value_milli);
            }
            Label::Anomaly => anomaly_rows += 1,
            Label::Unlabeled => {
                unlabeled_rows += 1;
                if allow_unlabeled {
                    values_milli.push(value_milli);
                }
            }
        }
    }
    if normal_rows == 0 {
        return Err("training dataset has zero normal rows".to_string());
    }
    let used_unlabeled = allow_unlabeled && unlabeled_rows > 0;
    let fit = fit_baseline(&values_milli)?;
    let rows_total =
        u64::try_from(rows.len()).map_err(|_| "training dataset has too many rows".to_string())?;
    let model = ModelArtifact {
        schema: SCHEMA_VERSION,
        model_id: model_id.to_string(),
        model_version,
        algorithm: ALGORITHM.to_string(),
        feature_schema: FeatureSchema::schema_1_defaults(),
        parameters: ModelParameters {
            mean_milli_c: fit.mean_milli_c,
            sigma_milli_c: fit.sigma_milli_c,
            advisory_sigma_milli: ADVISORY_SIGMA_MILLI,
            high_sigma_milli: HIGH_SIGMA_MILLI,
            novel_sigma_milli: NOVEL_SIGMA_MILLI,
            training_min_milli_c: fit.min_milli_c,
            training_max_milli_c: fit.max_milli_c,
        },
        training: TrainingSummary {
            dataset_id,
            dataset_sha256: sha256_hex(&bytes),
            rows: rows_total,
            normal_rows,
            anomaly_rows,
            used_unlabeled,
        },
    };
    let canonical = model
        .to_canonical_bytes()
        .map_err(|error| format!("invalid model artifact: {error}"))?;
    fs::write(out, canonical)
        .map_err(|error| format!("failed to write model {}: {error}", out.display()))?;
    Ok(())
}

/// Fit the integer mean, sigma, and envelope from milli-Celsius values.
///
/// # Errors
///
/// Returns a message when there are no values or the fit overflows `i64`.
pub fn fit_baseline(values_milli: &[i64]) -> Result<BaselineFit, String> {
    if values_milli.is_empty() {
        return Err("cannot fit baseline from zero rows".to_string());
    }
    let count = values_milli.len() as i128;
    let sum: i128 = values_milli.iter().map(|value| i128::from(*value)).sum();
    let mean = sum / count;
    let variance_sum: i128 = values_milli
        .iter()
        .map(|value| {
            let delta = i128::from(*value) - mean;
            delta * delta
        })
        .sum();
    let variance = variance_sum / count;
    let sigma = i64::try_from(isqrt(variance as u128))
        .map_err(|_| "baseline sigma overflowed i64".to_string())?
        .max(1);
    let mean_milli_c =
        i64::try_from(mean).map_err(|_| "baseline mean overflowed i64".to_string())?;
    let mut min_milli_c = i64::MAX;
    let mut max_milli_c = i64::MIN;
    for &value in values_milli {
        min_milli_c = min_milli_c.min(value);
        max_milli_c = max_milli_c.max(value);
    }
    Ok(BaselineFit {
        mean_milli_c,
        sigma_milli_c: sigma,
        min_milli_c,
        max_milli_c,
    })
}

/// Floor integer square root of a non-negative integer.
#[must_use]
pub fn isqrt(value: u128) -> u128 {
    if value < 2 {
        return value;
    }
    let bits = 128 - value.leading_zeros();
    let mut estimate = 1_u128 << bits.div_ceil(2);
    loop {
        let next = (estimate + value / estimate) / 2;
        if next >= estimate {
            return estimate;
        }
        estimate = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::dataset::parse_dataset;
    use crate::run;

    const DATASET_NORMAL_SHA256: &str =
        "bbc657773741600aab1b33b8d191432a45018893f89d56132722aad038ea76b3";
    const MODEL_V1_SHA256: &str =
        "c7cd5eba4ece52547dc8172419ff56a72dc6a207641476498af168a121f0317d";

    fn fixtures_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/analytics")
    }

    fn write_dataset(path: &Path, rows: &[&str]) {
        fs::write(path, format!("{}\n", rows.join("\n"))).unwrap();
    }

    fn row(label: &str, temperature_centi_c: i16, sequence: u64) -> String {
        format!(
            r#"{{"node":"02020202020202020202020202020202","record":"000000000000000000000000000000{sequence:02x}","received_at_ms":{},"temperature_centi_c":{temperature_centi_c},"label":"{label}","source":"synthetic"}}"#,
            1_000 + sequence
        )
    }

    #[test]
    fn isqrt_matches_floor_square_root() {
        for value in 0_u128..2_000 {
            let root = isqrt(value);
            assert!(root * root <= value);
            assert!((root + 1) * (root + 1) > value);
        }
        assert_eq!(isqrt(22_500), 150);
        assert_eq!(isqrt(655_350_u128 * 655_350), 655_350);
        assert_eq!(isqrt(u128::MAX - 1), u64::MAX as u128);
    }

    #[test]
    fn default_thresholds_are_ordered_and_valid() {
        assert_eq!(
            (ADVISORY_SIGMA_MILLI, HIGH_SIGMA_MILLI, NOVEL_SIGMA_MILLI),
            (3000, 5000, 8000)
        );
        let parameters = ModelParameters {
            mean_milli_c: 0,
            sigma_milli_c: 1,
            advisory_sigma_milli: ADVISORY_SIGMA_MILLI,
            high_sigma_milli: HIGH_SIGMA_MILLI,
            novel_sigma_milli: NOVEL_SIGMA_MILLI,
            training_min_milli_c: 0,
            training_max_milli_c: 0,
        };
        parameters.validate().unwrap();
    }

    #[test]
    fn fit_baseline_uses_truncating_mean_and_floor_sigma() {
        let fit = fit_baseline(&[1000, 2000, 3000]).unwrap();
        assert_eq!(
            fit,
            BaselineFit {
                mean_milli_c: 2000,
                sigma_milli_c: 816,
                min_milli_c: 1000,
                max_milli_c: 3000,
            }
        );
        let negative = fit_baseline(&[-10, -20, -20]).unwrap();
        assert_eq!(negative.mean_milli_c, -16);
        assert_eq!(negative.sigma_milli_c, 4);
        assert_eq!(negative.min_milli_c, -20);
        assert_eq!(negative.max_milli_c, -10);
        let constant = fit_baseline(&[500, 500]).unwrap();
        assert_eq!(constant.mean_milli_c, 500);
        assert_eq!(constant.sigma_milli_c, 1);
        assert!(fit_baseline(&[]).unwrap_err().contains("zero rows"));
    }

    #[test]
    fn golden_train_matches_model_v1_byte_for_byte() {
        let fixtures = fixtures_dir();
        let dataset_path = fixtures.join("dataset-normal-v1.jsonl");
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("model.json");
        train(&dataset_path, "temp-ewma-baseline", 1, &out, false).unwrap();
        let produced = fs::read(&out).unwrap();
        let golden = fs::read(fixtures.join("model-v1.json")).unwrap();
        assert_eq!(produced, golden);
        assert_eq!(sha256_hex(&produced), MODEL_V1_SHA256);

        let model = ModelArtifact::from_json_bytes(&golden).unwrap();
        assert_eq!(model.model_id, "temp-ewma-baseline");
        assert_eq!(model.model_version, 1);
        assert_eq!(model.feature_schema, FeatureSchema::schema_1_defaults());
        assert_eq!(
            model.parameters,
            ModelParameters {
                mean_milli_c: 21_500,
                sigma_milli_c: 150,
                advisory_sigma_milli: 3000,
                high_sigma_milli: 5000,
                novel_sigma_milli: 8000,
                training_min_milli_c: 20_500,
                training_max_milli_c: 22_500,
            }
        );
        assert_eq!(model.training.dataset_id, "dataset-normal-v1");
        assert_eq!(model.training.dataset_sha256, DATASET_NORMAL_SHA256);
        assert_eq!(model.training.rows, 240);
        assert_eq!(model.training.normal_rows, 240);
        assert_eq!(model.training.anomaly_rows, 0);
        assert!(!model.training.used_unlabeled);

        let rows = parse_dataset(&fs::read(&dataset_path).unwrap()).unwrap();
        assert_eq!(rows.len(), 240);
        assert!(rows.iter().all(|row| row.label == Label::Normal));
        assert!(
            rows.iter()
                .all(|row| row.source == crate::dataset::Source::Synthetic)
        );
        let mut nodes = std::collections::BTreeSet::new();
        let mut last_timestamp = std::collections::BTreeMap::new();
        for row in &rows {
            nodes.insert(row.node.clone());
            assert!((2050..=2250).contains(&row.temperature_centi_c));
            if let Some(previous) = last_timestamp.insert(row.node.clone(), row.received_at_ms) {
                assert_eq!(row.received_at_ms - previous, 1_000);
            }
        }
        assert_eq!(nodes.len(), 2);
        assert_eq!(
            rows.iter()
                .filter(|row| row.temperature_centi_c == 2050)
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.temperature_centi_c == 2250)
                .count(),
            1
        );
        assert_eq!(
            sha256_hex(&fs::read(&dataset_path).unwrap()),
            DATASET_NORMAL_SHA256
        );
    }

    #[test]
    fn unlabeled_rows_are_ignored_unless_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let dataset_path = dir.path().join("mixed.jsonl");
        let rows = [
            row("normal", 2150, 1),
            row("normal", 2150, 2),
            row("unlabeled", 2200, 3),
            row("anomaly", 2050, 4),
        ];
        write_dataset(
            &dataset_path,
            &rows.iter().map(String::as_str).collect::<Vec<_>>(),
        );

        let without = dir.path().join("without.json");
        train(&dataset_path, "temp-ewma-baseline", 1, &without, false).unwrap();
        let model = ModelArtifact::from_json_bytes(&fs::read(&without).unwrap()).unwrap();
        assert_eq!(model.parameters.mean_milli_c, 21_500);
        assert_eq!(model.parameters.sigma_milli_c, 1);
        assert_eq!(model.parameters.training_min_milli_c, 21_500);
        assert_eq!(model.parameters.training_max_milli_c, 21_500);
        assert_eq!(model.training.rows, 4);
        assert_eq!(model.training.normal_rows, 2);
        assert_eq!(model.training.anomaly_rows, 1);
        assert!(!model.training.used_unlabeled);
        assert_eq!(model.training.dataset_id, "mixed");

        let with = dir.path().join("with.json");
        train(&dataset_path, "temp-ewma-baseline", 1, &with, true).unwrap();
        let model = ModelArtifact::from_json_bytes(&fs::read(&with).unwrap()).unwrap();
        assert_eq!(model.parameters.mean_milli_c, 21_666);
        assert_eq!(model.parameters.sigma_milli_c, 235);
        assert_eq!(model.parameters.training_min_milli_c, 21_500);
        assert_eq!(model.parameters.training_max_milli_c, 22_000);
        assert_eq!(model.training.rows, 4);
        assert_eq!(model.training.normal_rows, 2);
        assert_eq!(model.training.anomaly_rows, 1);
        assert!(model.training.used_unlabeled);
    }

    #[test]
    fn allow_unlabeled_with_no_unlabeled_rows_is_not_marked_used() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("model.json");
        train(
            &fixtures.join("dataset-normal-v1.jsonl"),
            "temp-ewma-baseline",
            1,
            &out,
            true,
        )
        .unwrap();
        let model = ModelArtifact::from_json_bytes(&fs::read(&out).unwrap()).unwrap();
        assert!(!model.training.used_unlabeled);
        assert_eq!(model.training.normal_rows, 240);
    }

    #[test]
    fn rejects_zero_normal_rows_unknown_labels_and_invalid_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("model.json");

        let anomaly_only = dir.path().join("anomaly.jsonl");
        write_dataset(&anomaly_only, &[&row("anomaly", 2150, 1)]);
        assert!(
            train(&anomaly_only, "temp-ewma-baseline", 1, &out, false)
                .unwrap_err()
                .contains("zero normal rows")
        );

        let unlabeled_only = dir.path().join("unlabeled.jsonl");
        write_dataset(&unlabeled_only, &[&row("unlabeled", 2150, 1)]);
        assert!(
            train(&unlabeled_only, "temp-ewma-baseline", 1, &out, true)
                .unwrap_err()
                .contains("zero normal rows")
        );

        let unknown_label = dir.path().join("unknown-label.jsonl");
        write_dataset(&unknown_label, &[&row("weird", 2150, 1)]);
        let error = train(&unknown_label, "temp-ewma-baseline", 1, &out, false).unwrap_err();
        assert!(error.contains("dataset line 1"));
        assert!(error.contains("unknown variant"));

        let valid = dir.path().join("valid.jsonl");
        write_dataset(&valid, &[&row("normal", 2150, 1)]);
        let error = train(&valid, "Bad_ID", 1, &out, false).unwrap_err();
        assert!(error.contains("invalid model_id"));
        let error = train(&valid, "temp-ewma-baseline", 0, &out, false).unwrap_err();
        assert!(error.contains("model_version must be >= 1"));
        let error = train(
            &dir.path().join("missing.jsonl"),
            "temp-ewma-baseline",
            1,
            &out,
            false,
        )
        .unwrap_err();
        assert!(error.contains("failed to read dataset"));
    }

    #[test]
    fn cli_run_trains_golden_fixture() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("model.json");
        let args = vec![
            "train".to_string(),
            "--dataset".to_string(),
            fixtures
                .join("dataset-normal-v1.jsonl")
                .display()
                .to_string(),
            "--model-id".to_string(),
            "temp-ewma-baseline".to_string(),
            "--model-version".to_string(),
            "1".to_string(),
            "--out".to_string(),
            out.display().to_string(),
        ];
        run(args.into_iter()).unwrap();
        assert_eq!(
            fs::read(&out).unwrap(),
            fs::read(fixtures.join("model-v1.json")).unwrap()
        );
    }
}
