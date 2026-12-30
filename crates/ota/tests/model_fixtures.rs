//! Verifies the committed signed model fixtures in `bench/fixtures/analytics/`
//! (plan §5.1, §7 M5-5): the valid fixture parses and verifies for
//! `fleet-server` with the committed trust store, `model_files()` returns the
//! golden `model.json`/`model-eval.json` slices, tampered/bad-eval/wrong-target
//! fixtures are rejected for the documented reasons, and the fixture bytes are
//! deterministic (golden SHA-256 and byte-for-byte reconstruction).
//!
//! The seed in `bench/fixtures/ota/test-seed.txt`
//! (`nixy-edge-test-only-seed-0000001`) is explicitly test-only and never
//! valid for a field deployment.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use ed25519_dalek::{Signer, SigningKey};
use inference::{EvaluationReport, ModelArtifact};
use ota::{
    FORMAT_VERSION, HEADER_LEN, MAGIC, MODE_0644, MODEL_EVAL_FILE, MODEL_FILE, Manifest,
    ModelManifest, OtaError, Package, PackageFile, PackageKind, SCHEMA_VERSION, SIGNATURE_DOMAIN,
    SIGNATURE_LEN, TrustStore,
};
use sha2::{Digest, Sha256};

/// Explicit test-only 32-byte ASCII seed (`bench/fixtures/ota/test-seed.txt`).
const SEED: &[u8; 32] = b"nixy-edge-test-only-seed-0000001";

/// Golden SHA-256 of every committed model fixture package (determinism check).
const GOLDEN_SHA256: &[(&str, &str)] = &[
    (
        "model-v1.nixyota",
        "3b63bea03b97ffe6afcd6a7ddf8bafe0d3d29940461a785ae60da19564b07ec9",
    ),
    (
        "model-v1-tampered.nixyota",
        "60704bddc614d9de3ebb5bd524d271c1167b3369b3e28e1557ca061be321455f",
    ),
    (
        "model-v1-bad-eval.nixyota",
        "c00d20328d4116064e66965991fb94f6748d5ce810b7b6831375ae07e1f88dd2",
    ),
    (
        "model-v1-wrong-target.nixyota",
        "43172c4d7e5ccf9fcbb60a151742e02fd58b8b4979bbcf502968dacbf02aac78",
    ),
];

fn analytics_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/analytics")
}

fn ota_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/ota")
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = analytics_dir().join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn fixture_package(name: &str) -> Package {
    Package::parse(&fixture_bytes(name))
        .unwrap_or_else(|error| panic!("parse fixture {name}: {error}"))
}

fn trust_store() -> TrustStore {
    let bytes = fs::read(ota_dir().join("test-trusted-keys.json"))
        .expect("committed trusted-keys JSON must be readable");
    TrustStore::from_json_bytes(&bytes).expect("committed trusted-keys JSON must parse")
}

fn key1() -> SigningKey {
    SigningKey::from_bytes(SEED)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn raw_package_bytes(manifest: &Manifest, payload: &[u8], signing_key: &SigningKey) -> Vec<u8> {
    let manifest_bytes = manifest.to_json_bytes().unwrap();
    let mut message = Vec::new();
    message.extend_from_slice(SIGNATURE_DOMAIN);
    message.extend_from_slice(&manifest_bytes);
    let signature = signing_key.sign(&message).to_bytes();
    let mut out = Vec::with_capacity(HEADER_LEN + manifest_bytes.len() + payload.len() + 64);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&manifest_bytes);
    out.extend_from_slice(payload);
    out.extend_from_slice(&signature);
    assert_eq!(SIGNATURE_LEN, 64);
    out
}

#[test]
fn model_fixture_bytes_are_deterministic_golden_sha256() {
    let dir = analytics_dir();
    let committed: BTreeSet<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".nixyota"))
        .collect();
    let golden: BTreeSet<String> = GOLDEN_SHA256
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    assert_eq!(
        committed, golden,
        "golden table must cover every model fixture package"
    );

    for (name, expected) in GOLDEN_SHA256 {
        assert_eq!(
            sha256_hex(&fixture_bytes(name)),
            *expected,
            "fixture {name} bytes changed; regenerate and update the golden table only for an intentional fixture change"
        );
    }
}

#[test]
fn model_v1_fixture_verifies_with_committed_trust_store() {
    let store = trust_store();
    let bytes = fixture_bytes("model-v1.nixyota");
    let package = Package::parse(&bytes).unwrap();
    let model_bytes = fixture_bytes("model-v1.json");
    let eval_bytes = fixture_bytes("model-eval-v1.json");

    assert_eq!(package.verify(&store).unwrap(), 1);
    assert_eq!(
        package
            .verify_for(&store, PackageKind::Model, "fleet-server")
            .unwrap(),
        1
    );
    assert_eq!(package.manifest().kind(), PackageKind::Model);
    assert_eq!(package.manifest().target(), "fleet-server");
    assert_eq!(package.manifest().version(), 1);
    assert_eq!(package.manifest().label(), "temp-ewma-baseline-v1");
    assert_eq!(package.manifest().key_id(), 1);
    assert_eq!(package.to_bytes().unwrap(), bytes);

    let Manifest::Model(manifest) = package.manifest() else {
        panic!("expected a model manifest");
    };
    let model = ModelArtifact::from_json_bytes(&model_bytes).unwrap();
    let report = EvaluationReport::from_json_bytes(&eval_bytes).unwrap();
    assert_eq!(manifest.model_id, "temp-ewma-baseline");
    assert_eq!(manifest.algorithm, "ewma_control");
    assert_eq!(manifest.feature_schema, model.feature_schema);
    assert_eq!(manifest.version, model.model_version);
    report
        .validate_for_model(&model, &sha256_hex(&model_bytes))
        .unwrap();
    assert!(report.passed);

    let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, [MODEL_FILE, MODEL_EVAL_FILE]);
    assert_eq!(manifest.files[0].mode, MODE_0644);
    assert_eq!(manifest.files[1].mode, MODE_0644);
    assert_eq!(manifest.files[0].size as usize, model_bytes.len());
    assert_eq!(manifest.files[1].size as usize, eval_bytes.len());
    assert_eq!(manifest.files[0].sha256, sha256_hex(&model_bytes));
    assert_eq!(manifest.files[1].sha256, sha256_hex(&eval_bytes));
    assert_eq!(
        manifest.payload_size as usize,
        model_bytes.len() + eval_bytes.len()
    );

    let payload: Vec<u8> = [model_bytes.as_slice(), eval_bytes.as_slice()].concat();
    assert_eq!(package.payload(), payload.as_slice());
    let (model_slice, eval_slice) = package.model_files().unwrap();
    assert_eq!(model_slice, model_bytes.as_slice());
    assert_eq!(eval_slice, eval_bytes.as_slice());
}

#[test]
fn model_v1_tampered_fixture_flips_one_payload_byte() {
    let store = trust_store();
    let tampered_bytes = fixture_bytes("model-v1-tampered.nixyota");
    let original_bytes = fixture_bytes("model-v1.nixyota");
    let tampered = Package::parse(&tampered_bytes).unwrap();
    let original = Package::parse(&original_bytes).unwrap();

    assert_eq!(tampered.manifest(), original.manifest());
    assert_eq!(tampered.manifest_bytes(), original.manifest_bytes());
    assert_eq!(tampered.signature(), original.signature());

    let diffs: Vec<usize> = tampered
        .payload()
        .iter()
        .zip(original.payload())
        .enumerate()
        .filter(|(_, (left, right))| left != right)
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        diffs.len(),
        1,
        "model-v1-tampered.nixyota must flip exactly one payload byte"
    );
    assert_eq!(diffs[0], original.payload().len() - 1);
    assert_eq!(
        tampered.payload()[diffs[0]],
        original.payload()[diffs[0]] ^ 0x01
    );

    let mut flipped = original_bytes.clone();
    let payload_end = 18 + original.manifest_bytes().len() + original.payload().len();
    assert_eq!(flipped.len(), payload_end + 64);
    flipped[payload_end - 1] ^= 0x01;
    assert_eq!(tampered_bytes, flipped);

    assert!(matches!(
        tampered.verify(&store),
        Err(OtaError::PayloadHashMismatch { .. })
    ));
    assert!(matches!(
        tampered.verify_for(&store, PackageKind::Model, "fleet-server"),
        Err(OtaError::PayloadHashMismatch { .. })
    ));
}

#[test]
fn model_v1_bad_eval_fixture_is_signed_but_rejected() {
    let store = trust_store();
    let bytes = fixture_bytes("model-v1-bad-eval.nixyota");
    let package = Package::parse(&bytes).unwrap();
    let model_bytes = fixture_bytes("model-v1.json");
    let fail_eval_bytes = fixture_bytes("model-eval-fail-v1.json");
    let payload: Vec<u8> = [model_bytes.as_slice(), fail_eval_bytes.as_slice()].concat();

    assert_eq!(package.payload(), payload.as_slice());
    let (model_slice, eval_slice) = package.model_files().unwrap();
    assert_eq!(model_slice, model_bytes.as_slice());
    assert_eq!(eval_slice, fail_eval_bytes.as_slice());

    // The failing report is consistent with its own gate result but did not
    // pass, so verification rejects it after the signature/manifest checks.
    let report = EvaluationReport::from_json_bytes(&fail_eval_bytes).unwrap();
    assert!(!report.passed);
    let error = package.verify(&store).unwrap_err();
    assert!(
        matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains("did not pass")),
        "unexpected error: {error}"
    );
    let error = package
        .verify_for(&store, PackageKind::Model, "fleet-server")
        .unwrap_err();
    assert!(
        matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains("did not pass")),
        "unexpected error: {error}"
    );

    // The fixture is a deterministic signed package built from the golden
    // model.json + failing model-eval-fail-v1.json bytes (the `xtask
    // model-package` gate refuses to build it).
    let model = ModelArtifact::from_json_bytes(&model_bytes).unwrap();
    let manifest = Manifest::Model(ModelManifest {
        schema: SCHEMA_VERSION,
        kind: PackageKind::Model,
        target: "fleet-server".to_string(),
        version: 1,
        label: "temp-ewma-baseline-v1".to_string(),
        key_id: 1,
        payload_sha256: sha256_hex(&payload),
        payload_size: payload.len() as u32,
        model_id: model.model_id.clone(),
        algorithm: model.algorithm.clone(),
        feature_schema: model.feature_schema.clone(),
        files: vec![
            PackageFile {
                path: MODEL_FILE.to_string(),
                size: model_bytes.len() as u32,
                sha256: sha256_hex(&model_bytes),
                mode: MODE_0644,
            },
            PackageFile {
                path: MODEL_EVAL_FILE.to_string(),
                size: fail_eval_bytes.len() as u32,
                sha256: sha256_hex(&fail_eval_bytes),
                mode: MODE_0644,
            },
        ],
    });
    let rebuilt = raw_package_bytes(&manifest, &payload, &key1());
    assert_eq!(
        bytes, rebuilt,
        "model-v1-bad-eval.nixyota must rebuild byte for byte"
    );
}

#[test]
fn model_v1_wrong_target_fixture_rejected_for_fleet_server() {
    let store = trust_store();
    let package = fixture_package("model-v1-wrong-target.nixyota");
    let valid = fixture_package("model-v1.nixyota");

    assert_eq!(package.verify(&store).unwrap(), 1);
    assert_eq!(package.manifest().target(), "pi-gateway");
    assert_eq!(package.manifest().version(), 1);
    assert_eq!(package.payload(), valid.payload());
    assert!(matches!(
        package.verify_for(&store, PackageKind::Model, "fleet-server"),
        Err(OtaError::WrongTarget { ref expected, ref got })
            if expected == "fleet-server" && got == "pi-gateway"
    ));
    assert_eq!(
        package
            .verify_for(&store, PackageKind::Model, "pi-gateway")
            .unwrap(),
        1
    );
    assert!(matches!(
        package.verify_for(&store, PackageKind::PiOs, "pi-gateway"),
        Err(OtaError::WrongKind {
            expected: PackageKind::PiOs,
            got: PackageKind::Model
        })
    ));
}

#[test]
fn model_fixtures_reject_unknown_key_and_non_model_kinds() {
    let valid = fixture_package("model-v1.nixyota");
    let empty = TrustStore::new();
    assert!(matches!(
        valid.verify(&empty),
        Err(OtaError::UnknownKeyId(1))
    ));

    // A trust list with keys 2..=4 but no key 1 rejects the key-1 fixture.
    let mut store_without_key1 = TrustStore::new();
    store_without_key1
        .add_key(
            2,
            SigningKey::from_bytes(&[0x22; 32])
                .verifying_key()
                .to_bytes(),
        )
        .unwrap();
    store_without_key1
        .add_key(
            3,
            SigningKey::from_bytes(&[0x33; 32])
                .verifying_key()
                .to_bytes(),
        )
        .unwrap();
    store_without_key1
        .add_key(4, key1().verifying_key().to_bytes())
        .unwrap();
    assert!(matches!(
        valid.verify(&store_without_key1),
        Err(OtaError::UnknownKeyId(1))
    ));

    assert!(matches!(
        valid.model_files(),
        Ok((model, eval))
            if model == fixture_bytes("model-v1.json").as_slice()
                && eval == fixture_bytes("model-eval-v1.json").as_slice()
    ));
}
