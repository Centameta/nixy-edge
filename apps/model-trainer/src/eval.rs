//! `model-trainer eval`: score an evaluation dataset through `crates/inference`.
//!
//! Rows are grouped by node preserving file order; each node gets fresh engine
//! state, matching live per-node scoring. Predicted positive means an advisory
//! was emitted (either `advisory` or `needs_human_inspection`).

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::Path;

use inference::{Engine, EvaluationReport, Metrics, ModelArtifact, Thresholds};

use crate::cli::EvalArgs;
use crate::dataset::{DatasetRow, Label, dataset_id_from_path, read_dataset, sha256_hex};

/// Per-reading confusion counts derived from labels and emitted advisories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ConfusionCounts {
    true_positives: u64,
    false_positives: u64,
    true_negatives: u64,
    false_negatives: u64,
}

/// Run `model-trainer eval`.
///
/// # Errors
///
/// Returns an error when the model or dataset is missing or invalid, the
/// report cannot be written, or `--gate` is set and the report fails.
pub fn run(args: &EvalArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let passed = evaluate(&args.model, &args.dataset, &args.out)?;
    if args.gate && !passed {
        return Err(format!(
            "evaluation gate failed: model {} on dataset {} (report written to {})",
            args.model.display(),
            args.dataset.display(),
            args.out.display()
        )
        .into());
    }
    Ok(())
}

/// Evaluate `model_path` on `dataset_path`, write the canonical report, and
/// return whether the report passed the §4.4 gate.
///
/// # Errors
///
/// Returns an actionable message when an input is missing or invalid, an
/// `unlabeled` row appears in the evaluation dataset, or the report cannot be
/// written.
pub fn evaluate(model_path: &Path, dataset_path: &Path, out: &Path) -> Result<bool, String> {
    let model_bytes = fs::read(model_path)
        .map_err(|error| format!("failed to read model {}: {error}", model_path.display()))?;
    let model = ModelArtifact::from_json_bytes(&model_bytes)
        .map_err(|error| format!("invalid model {}: {error}", model_path.display()))?;
    let model_sha256 = sha256_hex(&model_bytes);
    let model_id = model.model_id.clone();
    let model_version = model.model_version;
    let (dataset_bytes, rows) = read_dataset(dataset_path)?;
    let dataset_id = dataset_id_from_path(dataset_path)?;
    let dataset_sha256 = sha256_hex(&dataset_bytes);
    let grouped = group_rows(&rows)?;
    let mut engine = Engine::new(model).map_err(|error| format!("invalid model: {error}"))?;
    let counts = score_rows(&mut engine, &grouped)?;
    let normal_rows = counts.false_positives + counts.true_negatives;
    let anomaly_rows = counts.true_positives + counts.false_negatives;
    let metrics = Metrics::from_counts(
        counts.true_positives,
        counts.false_positives,
        counts.true_negatives,
        counts.false_negatives,
    );
    let thresholds = Thresholds::default();
    let passed = thresholds.is_satisfied_by(normal_rows, anomaly_rows, &metrics);
    let report = EvaluationReport {
        schema: inference::SCHEMA_VERSION,
        model_id,
        model_version,
        model_sha256,
        dataset_id,
        dataset_sha256,
        rows: normal_rows + anomaly_rows,
        normal_rows,
        anomaly_rows,
        metrics,
        thresholds,
        passed,
    };
    let canonical = report
        .to_canonical_bytes()
        .map_err(|error| format!("invalid evaluation report: {error}"))?;
    fs::write(out, canonical)
        .map_err(|error| format!("failed to write report {}: {error}", out.display()))?;
    Ok(passed)
}

/// Group rows by node preserving file order, rejecting `unlabeled` rows.
fn group_rows(rows: &[DatasetRow]) -> Result<BTreeMap<[u8; 16], Vec<&DatasetRow>>, String> {
    let mut grouped: BTreeMap<[u8; 16], Vec<&DatasetRow>> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        if row.label == Label::Unlabeled {
            return Err(format!(
                "dataset line {}: unlabeled rows are not allowed in eval",
                index + 1
            ));
        }
        let node = row
            .node_bytes()
            .map_err(|error| format!("dataset line {}: node {error}", index + 1))?;
        grouped.entry(node).or_default().push(row);
    }
    Ok(grouped)
}

/// Score every row per node and count predicted positives against labels.
fn score_rows(
    engine: &mut Engine,
    grouped: &BTreeMap<[u8; 16], Vec<&DatasetRow>>,
) -> Result<ConfusionCounts, String> {
    let mut counts = ConfusionCounts::default();
    for (node, node_rows) in grouped {
        for row in node_rows {
            let record = row
                .record_bytes()
                .map_err(|error| format!("record {error}"))?;
            let predicted = engine
                .score(*node, record, row.temperature_centi_c)
                .is_some();
            match (row.label, predicted) {
                (Label::Anomaly, true) => counts.true_positives += 1,
                (Label::Anomaly, false) => counts.false_negatives += 1,
                (Label::Normal, true) => counts.false_positives += 1,
                (Label::Normal, false) => counts.true_negatives += 1,
                (Label::Unlabeled, _) => {
                    return Err("unlabeled rows are not allowed in eval".to_string());
                }
            }
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use inference::{Confidence, InferenceError, Routing};

    use crate::run;

    const DATASET_EVAL_SHA256: &str =
        "67106a3ef7f1dc20efa2be85ca21018cc6093b8baf89aca958fb406d40cbf86e";
    const DATASET_EVAL_FAIL_SHA256: &str =
        "81ec0f0ed4a280374c45541e5235e3a915af6b9a9b18a25fd85853e38aa9696a";
    const MODEL_V1_SHA256: &str =
        "c7cd5eba4ece52547dc8172419ff56a72dc6a207641476498af168a121f0317d";
    const EVAL_V1_SHA256: &str = "a77a246eeb681c0e4a203d51afaaaa7ab372b91b088909f2eb4676901c9e5bbd";
    const EVAL_FAIL_SHA256: &str =
        "cf4b5763fd24ba83bc0993794718625fbb2217eb872819b37e822ee1aea59135";

    fn fixtures_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/analytics")
    }

    #[test]
    fn golden_eval_matches_model_eval_v1_byte_for_byte() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("model-eval.json");
        let passed = evaluate(
            &fixtures.join("model-v1.json"),
            &fixtures.join("dataset-eval-v1.jsonl"),
            &out,
        )
        .unwrap();
        assert!(passed);
        let produced = fs::read(&out).unwrap();
        let golden = fs::read(fixtures.join("model-eval-v1.json")).unwrap();
        assert_eq!(produced, golden);
        assert_eq!(sha256_hex(&produced), EVAL_V1_SHA256);

        let report = EvaluationReport::from_json_bytes(&golden).unwrap();
        assert_eq!(report.model_id, "temp-ewma-baseline");
        assert_eq!(report.model_version, 1);
        assert_eq!(report.model_sha256, MODEL_V1_SHA256);
        assert_eq!(report.dataset_id, "dataset-eval-v1");
        assert_eq!(report.dataset_sha256, DATASET_EVAL_SHA256);
        assert_eq!(report.rows, 160);
        assert_eq!(report.normal_rows, 120);
        assert_eq!(report.anomaly_rows, 40);
        assert_eq!(
            report.metrics,
            Metrics {
                true_positives: 36,
                false_positives: 2,
                true_negatives: 118,
                false_negatives: 4,
                precision_milli: 947,
                recall_milli: 900,
                f1_milli: 923,
                false_positive_rate_milli: 16,
            }
        );
        assert_eq!(report.thresholds, Thresholds::DEFAULT);
        assert!(report.passed);
        let model =
            ModelArtifact::from_json_bytes(&fs::read(fixtures.join("model-v1.json")).unwrap())
                .unwrap();
        report.validate_for_model(&model, MODEL_V1_SHA256).unwrap();
        assert_eq!(
            sha256_hex(&fs::read(fixtures.join("dataset-eval-v1.jsonl")).unwrap()),
            DATASET_EVAL_SHA256
        );
    }

    #[test]
    fn golden_eval_fail_matches_model_eval_fail_v1() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("model-eval-fail.json");
        let passed = evaluate(
            &fixtures.join("model-v1.json"),
            &fixtures.join("dataset-eval-fail-v1.jsonl"),
            &out,
        )
        .unwrap();
        assert!(!passed);
        let produced = fs::read(&out).unwrap();
        let golden = fs::read(fixtures.join("model-eval-fail-v1.json")).unwrap();
        assert_eq!(produced, golden);
        assert_eq!(sha256_hex(&produced), EVAL_FAIL_SHA256);

        let report = EvaluationReport::from_json_bytes(&golden).unwrap();
        assert_eq!(report.model_sha256, MODEL_V1_SHA256);
        assert_eq!(report.dataset_id, "dataset-eval-fail-v1");
        assert_eq!(report.dataset_sha256, DATASET_EVAL_FAIL_SHA256);
        assert_eq!(report.rows, 80);
        assert_eq!(report.normal_rows, 60);
        assert_eq!(report.anomaly_rows, 20);
        assert_eq!(
            report.metrics,
            Metrics {
                true_positives: 0,
                false_positives: 0,
                true_negatives: 60,
                false_negatives: 20,
                precision_milli: 0,
                recall_milli: 0,
                f1_milli: 0,
                false_positive_rate_milli: 0,
            }
        );
        assert!(!report.passed);
        let model =
            ModelArtifact::from_json_bytes(&fs::read(fixtures.join("model-v1.json")).unwrap())
                .unwrap();
        assert_eq!(
            report
                .validate_for_model(&model, MODEL_V1_SHA256)
                .unwrap_err(),
            InferenceError::EvaluationNotPassed
        );
    }

    #[test]
    fn gate_flag_passes_on_eval_fixture_and_fails_on_fail_fixture() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let pass_out = dir.path().join("pass.json");
        let pass_args = vec![
            "eval".to_string(),
            "--model".to_string(),
            fixtures.join("model-v1.json").display().to_string(),
            "--dataset".to_string(),
            fixtures.join("dataset-eval-v1.jsonl").display().to_string(),
            "--out".to_string(),
            pass_out.display().to_string(),
            "--gate".to_string(),
        ];
        run(pass_args.into_iter()).unwrap();
        assert_eq!(
            fs::read(&pass_out).unwrap(),
            fs::read(fixtures.join("model-eval-v1.json")).unwrap()
        );

        let fail_out = dir.path().join("fail.json");
        let fail_args = vec![
            "eval".to_string(),
            "--model".to_string(),
            fixtures.join("model-v1.json").display().to_string(),
            "--dataset".to_string(),
            fixtures
                .join("dataset-eval-fail-v1.jsonl")
                .display()
                .to_string(),
            "--out".to_string(),
            fail_out.display().to_string(),
            "--gate".to_string(),
        ];
        let error = run(fail_args.into_iter()).unwrap_err().to_string();
        assert!(error.contains("evaluation gate failed"));
        assert_eq!(
            fs::read(&fail_out).unwrap(),
            fs::read(fixtures.join("model-eval-fail-v1.json")).unwrap()
        );

        let no_gate_out = dir.path().join("no-gate.json");
        let no_gate_args = vec![
            "eval".to_string(),
            "--model".to_string(),
            fixtures.join("model-v1.json").display().to_string(),
            "--dataset".to_string(),
            fixtures
                .join("dataset-eval-fail-v1.jsonl")
                .display()
                .to_string(),
            "--out".to_string(),
            no_gate_out.display().to_string(),
        ];
        run(no_gate_args.into_iter()).unwrap();
        assert_eq!(
            fs::read(&no_gate_out).unwrap(),
            fs::read(fixtures.join("model-eval-fail-v1.json")).unwrap()
        );
    }

    #[test]
    fn model_sha256_is_exact_input_bytes() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let pretty_model = dir.path().join("pretty-model.json");
        let canonical = fs::read_to_string(fixtures.join("model-v1.json")).unwrap();
        let pretty = serde_json::to_string_pretty(
            &serde_json::from_str::<serde_json::Value>(&canonical).unwrap(),
        )
        .unwrap()
            + "\n";
        fs::write(&pretty_model, &pretty).unwrap();
        let out = dir.path().join("report.json");
        evaluate(&pretty_model, &fixtures.join("dataset-eval-v1.jsonl"), &out).unwrap();
        let report = EvaluationReport::from_json_bytes(&fs::read(&out).unwrap()).unwrap();
        assert_eq!(report.model_sha256, sha256_hex(pretty.as_bytes()));
        assert_ne!(report.model_sha256, MODEL_V1_SHA256);
    }

    #[test]
    fn eval_fixture_exercises_medium_high_and_low_bands() {
        let fixtures = fixtures_dir();
        let model =
            ModelArtifact::from_json_bytes(&fs::read(fixtures.join("model-v1.json")).unwrap())
                .unwrap();
        let rows = crate::dataset::parse_dataset(
            &fs::read(fixtures.join("dataset-eval-v1.jsonl")).unwrap(),
        )
        .unwrap();
        let grouped = group_rows(&rows).unwrap();
        assert_eq!(grouped.len(), 2);
        let mut engine = Engine::new(model).unwrap();
        let mut medium = 0;
        let mut high = 0;
        let mut low = 0;
        for (node, node_rows) in &grouped {
            for row in node_rows {
                let record = row.record_bytes().unwrap();
                if let Some(advisory) = engine.score(*node, record, row.temperature_centi_c) {
                    match (advisory.confidence, advisory.routing) {
                        (Confidence::Medium, Routing::Advisory) => medium += 1,
                        (Confidence::High, Routing::Advisory) => high += 1,
                        (Confidence::Low, Routing::NeedsHumanInspection) => low += 1,
                        other => panic!("unexpected confidence/routing {other:?}"),
                    }
                }
            }
        }
        assert_eq!(medium, 11);
        assert_eq!(high, 17);
        assert_eq!(low, 10);
    }

    #[test]
    fn replay_fixture_parses_and_produces_medium_high_low_with_clean_prefix() {
        let fixtures = fixtures_dir();
        let model =
            ModelArtifact::from_json_bytes(&fs::read(fixtures.join("model-v1.json")).unwrap())
                .unwrap();
        let rows = crate::dataset::parse_dataset(
            &fs::read(fixtures.join("advisory-replay-v1.jsonl")).unwrap(),
        )
        .unwrap();
        assert_eq!(rows.len(), 44);
        let grouped = group_rows(&rows).unwrap();
        assert_eq!(grouped.len(), 2);
        assert!(grouped.contains_key(&[2_u8; 16]));
        assert!(grouped.contains_key(&[3_u8; 16]));
        let mut engine = Engine::new(model).unwrap();
        let mut medium = 0;
        let mut high = 0;
        let mut low = 0;
        for (node, node_rows) in &grouped {
            for (index, row) in node_rows.iter().enumerate() {
                let record = row.record_bytes().unwrap();
                let advisory = engine.score(*node, record, row.temperature_centi_c);
                if index < 8 {
                    assert!(
                        advisory.is_none(),
                        "normal prefix emitted an advisory for node {} row {}",
                        hex::encode(node),
                        index + 1
                    );
                }
                if let Some(advisory) = advisory {
                    match (advisory.confidence, advisory.routing) {
                        (Confidence::Medium, Routing::Advisory) => medium += 1,
                        (Confidence::High, Routing::Advisory) => high += 1,
                        (Confidence::Low, Routing::NeedsHumanInspection) => low += 1,
                        other => panic!("unexpected confidence/routing {other:?}"),
                    }
                }
            }
        }
        assert!(medium >= 1);
        assert!(high >= 1);
        assert!(low >= 1);
    }

    #[test]
    fn rejects_unlabeled_rows_and_invalid_inputs() {
        let fixtures = fixtures_dir();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("report.json");

        let unlabeled = dir.path().join("unlabeled.jsonl");
        let row = r#"{"node":"02020202020202020202020202020202","record":"00000000000000000000000000000001","received_at_ms":1000,"temperature_centi_c":2150,"label":"unlabeled","source":"synthetic"}"#;
        fs::write(&unlabeled, format!("{row}\n")).unwrap();
        let error = evaluate(&fixtures.join("model-v1.json"), &unlabeled, &out).unwrap_err();
        assert!(error.contains("unlabeled rows are not allowed in eval"));

        let missing_model = dir.path().join("missing-model.json");
        let error = evaluate(
            &missing_model,
            &fixtures.join("dataset-eval-v1.jsonl"),
            &out,
        )
        .unwrap_err();
        assert!(error.contains("failed to read model"));

        let bad_model = dir.path().join("bad-model.json");
        fs::write(&bad_model, "{}").unwrap();
        let error =
            evaluate(&bad_model, &fixtures.join("dataset-eval-v1.jsonl"), &out).unwrap_err();
        assert!(error.contains("invalid model"));

        let mismatch_model = dir.path().join("mismatch-model.json");
        let model_text = fs::read_to_string(fixtures.join("model-v1.json")).unwrap();
        fs::write(
            &mismatch_model,
            model_text.replace("\"alpha_den\":4", "\"alpha_den\":0"),
        )
        .unwrap();
        let error = evaluate(
            &mismatch_model,
            &fixtures.join("dataset-eval-v1.jsonl"),
            &out,
        )
        .unwrap_err();
        assert!(error.contains("invalid feature EWMA config"));

        let bad_dataset = dir.path().join("bad.jsonl");
        fs::write(&bad_dataset, "{}\n").unwrap();
        let error = evaluate(&fixtures.join("model-v1.json"), &bad_dataset, &out).unwrap_err();
        assert!(error.contains("dataset line 1"));

        let error = evaluate(
            &fixtures.join("model-v1.json"),
            &dir.path().join("missing.jsonl"),
            &out,
        )
        .unwrap_err();
        assert!(error.contains("failed to read dataset"));

        let error = evaluate(
            &fixtures.join("model-v1.json"),
            &fixtures.join("dataset-eval-v1.jsonl"),
            &dir.path().join("missing-dir").join("report.json"),
        )
        .unwrap_err();
        assert!(error.contains("failed to write report"));
    }
}
