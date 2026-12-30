//! End-to-end tests for `cargo xtask model-package` (§7 M5-5): the committed
//! model fixtures regenerate byte for byte, the default target is
//! `fleet-server`, and missing/failing/mismatched evaluation reports and
//! invalid inputs are refused without writing a package.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use ota::{Manifest, OtaError, Package, PackageKind, TrustStore};
use sha2::Digest;

const TEST_SEED: &[u8; 32] = b"nixy-edge-test-only-seed-0000001";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent directory")
        .to_path_buf()
}

fn analytics_dir() -> PathBuf {
    repo_root().join("bench/fixtures/analytics")
}

fn ota_dir() -> PathBuf {
    repo_root().join("bench/fixtures/ota")
}

fn tmp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[String]) -> Output {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root())
        .args(&args)
        .output()
        .expect("run xtask")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "xtask failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure(output: &Output, needle: &str) {
    assert!(
        !output.status.success(),
        "xtask unexpectedly succeeded: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "stderr {stderr:?} does not contain {needle:?}"
    );
}

fn replace_arg(args: &mut [String], flag: &str, value: String) {
    let index = args
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("missing {flag} in {args:?}"));
    args[index + 1] = value;
}

fn set_arg(args: &mut Vec<String>, flag: &str, value: String) {
    if let Some(index) = args.iter().position(|arg| arg == flag) {
        args[index + 1] = value;
    } else {
        let out_index = args.iter().position(|arg| arg == "--out").unwrap();
        args.splice(out_index..out_index, [flag.to_string(), value]);
    }
}

fn remove_flag(args: &mut Vec<String>, flag: &str) {
    let index = args
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("missing {flag} in {args:?}"));
    args.drain(index..index + 2);
}

/// Valid `model-package` arguments writing `out`, using the committed
/// `model-v1.json` + `model-eval-v1.json` and the test-only seed.
fn model_args(out: &Path) -> Vec<String> {
    vec![
        "model-package".into(),
        "--model".into(),
        analytics_dir().join("model-v1.json").display().to_string(),
        "--eval".into(),
        analytics_dir()
            .join("model-eval-v1.json")
            .display()
            .to_string(),
        "--version".into(),
        "1".into(),
        "--label".into(),
        "temp-ewma-baseline-v1".into(),
        "--key-file".into(),
        ota_dir().join("test-seed.txt").display().to_string(),
        "--key-id".into(),
        "1".into(),
        "--out".into(),
        out.display().to_string(),
    ]
}

fn tamper_last_payload_byte(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let manifest_len = u32::from_le_bytes(out[10..14].try_into().unwrap()) as usize;
    let payload_len = u32::from_le_bytes(out[14..18].try_into().unwrap()) as usize;
    let payload_end = 18 + manifest_len + payload_len;
    assert_eq!(out.len(), payload_end + 64);
    out[payload_end - 1] ^= 0x01;
    out
}

#[test]
fn committed_model_fixtures_regenerate_byte_for_byte() {
    let tmp = tmp_dir("model-regenerate");

    // The default target is fleet-server; the wrong-target fixture passes
    // --target pi-gateway explicitly.
    for (file, target) in [
        ("model-v1.nixyota", None),
        ("model-v1-wrong-target.nixyota", Some("pi-gateway")),
    ] {
        let committed = fs::read(analytics_dir().join(file)).unwrap();
        for attempt in ["first", "second"] {
            let out = tmp.join(format!("{file}-{attempt}"));
            let mut args = model_args(&out);
            if let Some(target) = target {
                let out_index = args.iter().position(|arg| arg == "--out").unwrap();
                args.splice(
                    out_index..out_index,
                    ["--target".to_string(), target.to_string()],
                );
            }
            assert_success(&run(&args));
            assert_eq!(
                fs::read(&out).unwrap(),
                committed,
                "{file} must regenerate byte for byte on the {attempt} run"
            );
        }
    }

    // The tampered fixture is the valid fixture with the last payload byte
    // flipped and the signature left untouched.
    let valid_bytes = fs::read(analytics_dir().join("model-v1.nixyota")).unwrap();
    let tampered_bytes = tamper_last_payload_byte(&valid_bytes);
    assert_eq!(
        tampered_bytes[tampered_bytes.len() - 64..],
        valid_bytes[valid_bytes.len() - 64..]
    );
    assert_eq!(
        tampered_bytes,
        fs::read(analytics_dir().join("model-v1-tampered.nixyota")).unwrap(),
        "model-v1-tampered.nixyota must be model-v1.nixyota with the last payload byte flipped"
    );

    // The bad-eval fixture is signed (its container signature verifies) but
    // carries the failing report; the CLI refuses to produce it.
    let bad_eval_bytes = fs::read(analytics_dir().join("model-v1-bad-eval.nixyota")).unwrap();
    let bad_eval = Package::parse(&bad_eval_bytes).unwrap();
    let store =
        TrustStore::from_json_bytes(&fs::read(ota_dir().join("test-trusted-keys.json")).unwrap())
            .unwrap();
    let error = bad_eval.verify(&store).unwrap_err();
    assert!(
        matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains("did not pass")),
        "unexpected error: {error}"
    );
    let (_, eval_slice) = bad_eval.model_files().unwrap();
    assert_eq!(
        eval_slice,
        fs::read(analytics_dir().join("model-eval-fail-v1.json"))
            .unwrap()
            .as_slice()
    );
}

#[test]
fn model_package_rejects_failing_missing_and_mismatched_eval() {
    let tmp = tmp_dir("model-eval-gate");
    let out = tmp.join("out.nixyota");

    // Missing --eval flag.
    let mut args = model_args(&out);
    remove_flag(&mut args, "--eval");
    assert_failure(&run(&args), "missing required --eval");

    // Missing eval file.
    let mut args = model_args(&out);
    replace_arg(
        &mut args,
        "--eval",
        tmp.join("no-such-eval.json").display().to_string(),
    );
    assert_failure(&run(&args), "cannot read eval");

    // Failing evaluation report.
    let mut args = model_args(&out);
    replace_arg(
        &mut args,
        "--eval",
        analytics_dir()
            .join("model-eval-fail-v1.json")
            .display()
            .to_string(),
    );
    assert_failure(&run(&args), "did not pass");

    // Missing model file and malformed JSON.
    let mut args = model_args(&out);
    replace_arg(
        &mut args,
        "--model",
        tmp.join("no-such-model.json").display().to_string(),
    );
    assert_failure(&run(&args), "cannot read model");

    let bad_json = tmp.join("bad.json");
    fs::write(&bad_json, b"{").unwrap();
    let mut args = model_args(&out);
    replace_arg(&mut args, "--model", bad_json.display().to_string());
    assert_failure(&run(&args), "model.json invalid");

    let mut args = model_args(&out);
    replace_arg(&mut args, "--eval", bad_json.display().to_string());
    assert_failure(&run(&args), "model-eval.json invalid");

    // --version must match model.json model_version.
    let mut args = model_args(&out);
    replace_arg(&mut args, "--version", "2".into());
    assert_failure(&run(&args), "model_version 1");

    // model-eval.json must reference the exact model bytes, id, and version.
    let base_model: serde_json::Value =
        serde_json::from_slice(&fs::read(analytics_dir().join("model-v1.json")).unwrap()).unwrap();

    let mut changed_parameters = base_model.clone();
    changed_parameters["parameters"]["mean_milli_c"] = serde_json::json!(21600);
    let changed_parameters_path = tmp.join("model-changed-params.json");
    fs::write(
        &changed_parameters_path,
        serde_json::to_vec(&changed_parameters).unwrap(),
    )
    .unwrap();
    let mut args = model_args(&out);
    replace_arg(
        &mut args,
        "--model",
        changed_parameters_path.display().to_string(),
    );
    assert_failure(&run(&args), "model_sha256");

    let mut changed_id = base_model.clone();
    changed_id["model_id"] = serde_json::json!("other-model");
    let changed_id_path = tmp.join("model-changed-id.json");
    fs::write(&changed_id_path, serde_json::to_vec(&changed_id).unwrap()).unwrap();
    let mut args = model_args(&out);
    replace_arg(&mut args, "--model", changed_id_path.display().to_string());
    assert_failure(&run(&args), "model_id");

    let mut changed_version = base_model.clone();
    changed_version["model_version"] = serde_json::json!(2);
    let changed_version_path = tmp.join("model-changed-version.json");
    fs::write(
        &changed_version_path,
        serde_json::to_vec(&changed_version).unwrap(),
    )
    .unwrap();
    let mut args = model_args(&out);
    replace_arg(
        &mut args,
        "--model",
        changed_version_path.display().to_string(),
    );
    replace_arg(&mut args, "--version", "2".into());
    assert_failure(&run(&args), "model_version");

    // An eval report for a different model_id is refused too.
    let base_eval: serde_json::Value =
        serde_json::from_slice(&fs::read(analytics_dir().join("model-eval-v1.json")).unwrap())
            .unwrap();
    let mut wrong_eval = base_eval.clone();
    wrong_eval["model_id"] = serde_json::json!("other-model");
    let wrong_eval_path = tmp.join("eval-changed-id.json");
    fs::write(&wrong_eval_path, serde_json::to_vec(&wrong_eval).unwrap()).unwrap();
    let mut args = model_args(&out);
    replace_arg(&mut args, "--eval", wrong_eval_path.display().to_string());
    assert_failure(&run(&args), "model_id");

    assert!(!out.exists(), "no rejected invocation may write a package");
}

#[test]
fn model_package_rejects_invalid_inputs() {
    let tmp = tmp_dir("model-invalid");
    let out = tmp.join("out.nixyota");

    // Missing required flags and malformed options.
    let mut args = model_args(&out);
    args.truncate(args.len() - 2);
    assert_failure(&run(&args), "missing required --out");

    let mut args = model_args(&out);
    remove_flag(&mut args, "--model");
    assert_failure(&run(&args), "missing required --model");

    let mut args = model_args(&out);
    args.push("--bogus".into());
    assert_failure(&run(&args), "unknown model-package argument");

    let mut args = model_args(&out);
    args.extend(["--version".into(), "2".into()]);
    assert_failure(&run(&args), "duplicate --version");

    // Field validation delegated to crates/ota.
    for (flag, value, needle) in [
        ("--version", "0", "greater than 0"),
        ("--version", "abc", "positive integer"),
        ("--version", "-1", "positive integer"),
        ("--key-id", "0", "greater than 0"),
        ("--key-id", "five", "positive integer"),
        ("--target", "Fleet-Server", "target"),
        ("--target", "fleet server", "target"),
        ("--label", "", "label"),
        ("--label", "line\nbreak", "label"),
    ] {
        let mut args = model_args(&out);
        set_arg(&mut args, flag, value.into());
        assert_failure(&run(&args), needle);
    }

    // Key file must be exactly 32 raw bytes.
    let short_seed = tmp.join("short-seed.bin");
    fs::write(&short_seed, [0x22u8; 31]).unwrap();
    let mut args = model_args(&out);
    replace_arg(&mut args, "--key-file", short_seed.display().to_string());
    assert_failure(&run(&args), "32 raw bytes");

    let missing_seed = tmp.join("missing-seed.bin");
    let mut args = model_args(&out);
    replace_arg(&mut args, "--key-file", missing_seed.display().to_string());
    assert_failure(&run(&args), "cannot read key file");

    assert!(!out.exists(), "no invalid invocation may write a package");
}

#[test]
fn model_package_accepts_custom_target_and_version_and_verifies() {
    let tmp = tmp_dir("model-custom");
    let out = tmp.join("model-v2.nixyota");
    let model: serde_json::Value =
        serde_json::from_slice(&fs::read(analytics_dir().join("model-v1.json")).unwrap()).unwrap();
    let mut v2 = model.clone();
    v2["model_version"] = serde_json::json!(2);
    let model_path = tmp.join("model-v2.json");
    let model_bytes = serde_json::to_vec(&v2).unwrap();
    fs::write(&model_path, &model_bytes).unwrap();

    // Re-evaluate the report against the exact v2 model bytes so the eval
    // gate stays consistent.
    let mut eval: serde_json::Value =
        serde_json::from_slice(&fs::read(analytics_dir().join("model-eval-v1.json")).unwrap())
            .unwrap();
    let sha = hex::encode(sha2::Sha256::digest(&model_bytes));
    eval["model_version"] = serde_json::json!(2);
    eval["model_sha256"] = serde_json::json!(sha);
    let eval_path = tmp.join("model-eval-v2.json");
    fs::write(&eval_path, serde_json::to_vec(&eval).unwrap()).unwrap();

    let mut args = model_args(&out);
    replace_arg(&mut args, "--model", model_path.display().to_string());
    replace_arg(&mut args, "--eval", eval_path.display().to_string());
    replace_arg(&mut args, "--version", "2".into());
    replace_arg(&mut args, "--label", "temp-ewma-baseline-v2".into());
    let out_index = args.iter().position(|arg| arg == "--out").unwrap();
    args.splice(
        out_index..out_index,
        ["--target".to_string(), "pi-gateway".to_string()],
    );
    assert_success(&run(&args));

    let bytes = fs::read(&out).unwrap();
    let package = Package::parse(&bytes).unwrap();
    assert_eq!(package.manifest().kind(), PackageKind::Model);
    assert_eq!(package.manifest().target(), "pi-gateway");
    assert_eq!(package.manifest().version(), 2);
    assert_eq!(package.manifest().label(), "temp-ewma-baseline-v2");
    let Manifest::Model(manifest) = package.manifest() else {
        panic!("expected a model manifest");
    };
    assert_eq!(manifest.model_id, "temp-ewma-baseline");
    assert_eq!(manifest.files.len(), 2);
    let (model_slice, _) = package.model_files().unwrap();
    assert_eq!(model_slice, model_bytes.as_slice());

    let mut store = TrustStore::new();
    store
        .add_key(
            1,
            ed25519_dalek::SigningKey::from_bytes(TEST_SEED)
                .verifying_key()
                .to_bytes(),
        )
        .unwrap();
    assert_eq!(
        package
            .verify_for(&store, PackageKind::Model, "pi-gateway")
            .unwrap(),
        1
    );
    assert!(matches!(
        package.verify_for(&store, PackageKind::Model, "fleet-server"),
        Err(OtaError::WrongTarget { .. })
    ));
}
