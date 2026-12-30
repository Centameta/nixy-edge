//! Process-level CLI checks for `model-trainer`: exit codes and file outputs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/analytics")
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_model-trainer")
}

#[test]
fn train_then_eval_gate_exit_codes_and_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model.json");
    let status = Command::new(binary())
        .args(["train", "--dataset"])
        .arg(fixtures_dir().join("dataset-normal-v1.jsonl"))
        .args([
            "--model-id",
            "temp-ewma-baseline",
            "--model-version",
            "1",
            "--out",
        ])
        .arg(&model)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read(&model).unwrap(),
        fs::read(fixtures_dir().join("model-v1.json")).unwrap()
    );

    let pass_report = dir.path().join("pass.json");
    let output = Command::new(binary())
        .args(["eval", "--model"])
        .arg(&model)
        .arg("--dataset")
        .arg(fixtures_dir().join("dataset-eval-v1.jsonl"))
        .arg("--out")
        .arg(&pass_report)
        .arg("--gate")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(&pass_report).unwrap(),
        fs::read(fixtures_dir().join("model-eval-v1.json")).unwrap()
    );

    let fail_report = dir.path().join("fail.json");
    let output = Command::new(binary())
        .args(["eval", "--model"])
        .arg(&model)
        .arg("--dataset")
        .arg(fixtures_dir().join("dataset-eval-fail-v1.jsonl"))
        .arg("--out")
        .arg(&fail_report)
        .arg("--gate")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("evaluation gate failed"));
    assert_eq!(
        fs::read(&fail_report).unwrap(),
        fs::read(fixtures_dir().join("model-eval-fail-v1.json")).unwrap()
    );

    let no_gate_report = dir.path().join("no-gate.json");
    let status = Command::new(binary())
        .args(["eval", "--model"])
        .arg(&model)
        .arg("--dataset")
        .arg(fixtures_dir().join("dataset-eval-fail-v1.jsonl"))
        .arg("--out")
        .arg(&no_gate_report)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read(&no_gate_report).unwrap(),
        fs::read(fixtures_dir().join("model-eval-fail-v1.json")).unwrap()
    );
}

#[test]
fn invalid_cli_inputs_exit_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.jsonl");

    let output = Command::new(binary()).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing subcommand"));

    let output = Command::new(binary())
        .args(["export", "--db"])
        .arg(dir.path().join("missing.db"))
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("model-trainer:"));
    assert!(!out.exists());

    let output = Command::new(binary())
        .args([
            "train",
            "--dataset",
            "dataset.jsonl",
            "--model-id",
            "Bad",
            "--model-version",
            "1",
            "--out",
        ])
        .arg(dir.path().join("model.json"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--model-id"));
}
