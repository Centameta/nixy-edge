//! Verifies the committed OTA fixtures in `bench/fixtures/ota/` (plan §5.1,
//! §7 M4-2): every valid package parses and verifies with the committed
//! trusted keys, tampered packages fail, metadata and payload directories
//! agree, the health-check scripts behave as documented, and the fixture
//! bytes are deterministic (golden SHA-256).
//!
//! The seed in `test-seed.txt` (`nixy-edge-test-only-seed-0000001`) is
//! explicitly test-only and never valid for a field deployment.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use ed25519_dalek::SigningKey;
use ota::{
    MODE_0644, MODE_0755, Manifest, OtaError, Package, PackageKind, TrustStore, VersionDecision,
    VersionState, decide_version,
};
use sha2::{Digest, Sha256};

/// Explicit test-only 32-byte ASCII seed (`bench/fixtures/ota/test-seed.txt`).
const SEED: &[u8; 32] = b"nixy-edge-test-only-seed-0000001";

/// Golden SHA-256 of every committed fixture package (determinism check).
const GOLDEN_SHA256: &[(&str, &str)] = &[
    (
        "pi-os-v1.nixyota",
        "dd28d5d9f5c1969aea09836f928fdda9cbeb216874a95f88e58205deb5abe861",
    ),
    (
        "pi-os-v2.nixyota",
        "4f6b3095f5f33d9aad0d1511a51d0d6fc134ac137128c1956357c7df93a82829",
    ),
    (
        "pi-os-v2-tampered.nixyota",
        "8bd04849caa366c90cdd1561902cbff116892bc66fdf68157ae1eb6f13174d58",
    ),
    (
        "pi-os-v3-wrong-target.nixyota",
        "727daa233e006df160a78dffccde0a58a624af054ef610ba75c6cfe010153744",
    ),
    (
        "pi-os-v4-bad-health.nixyota",
        "211eb4bad6699d11af123027c3375cdaca35df1be35a838ded6f42773c888687",
    ),
    (
        "pi-os-v5.nixyota",
        "d664b05aafdae960bd35dfb0780e4b33cabae37a53f1ad0681c32dc4af0844a9",
    ),
    (
        "pi-os-v5-other.nixyota",
        "71f4534b8c3c4af97bf71136876e99a33fdc0d71e46ff1130cd57e88659d5605",
    ),
    (
        "pi-os-v6-slow-health.nixyota",
        "74a3d9149276f717e9b305c899609d90f53e4c1c472921c4fa0f171d1e5d5795",
    ),
    (
        "pi-os-v7.nixyota",
        "93cb548ebf05353d790610d4a4a2c5effb8f69876709c2e227dec311001a3932",
    ),
    (
        "mcu-v1.nixyota",
        "5f1017a8c0296bf8a95b37b1e66c54fbcbaa6c82b4de1092ccdc60fc7eda44c8",
    ),
    (
        "mcu-v1-tampered.nixyota",
        "8bb48759829d1b783f579c056cdf00d3632e9624e2883c57776e85132964abb8",
    ),
];

/// Expected manifest metadata for each valid fixture package.
struct FixtureSpec {
    file: &'static str,
    payload_dir: Option<&'static str>,
    kind: PackageKind,
    target: &'static str,
    version: u32,
    label: &'static str,
    key_id: u32,
    health_argv: Option<&'static [&'static str]>,
}

const VALID_FIXTURES: &[FixtureSpec] = &[
    FixtureSpec {
        file: "pi-os-v1.nixyota",
        payload_dir: Some("payload-v1"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 1,
        label: "0.1.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check", "ok"]),
    },
    FixtureSpec {
        file: "pi-os-v2.nixyota",
        payload_dir: Some("payload-v2"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 2,
        label: "0.2.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check"]),
    },
    FixtureSpec {
        file: "pi-os-v3-wrong-target.nixyota",
        payload_dir: Some("payload-v3"),
        kind: PackageKind::PiOs,
        target: "pi-gateway-02",
        version: 3,
        label: "0.3.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check"]),
    },
    FixtureSpec {
        file: "pi-os-v4-bad-health.nixyota",
        payload_dir: Some("payload-v4"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 4,
        label: "0.4.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check-fail"]),
    },
    FixtureSpec {
        file: "pi-os-v5.nixyota",
        payload_dir: Some("payload-v5"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 5,
        label: "0.5.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check"]),
    },
    FixtureSpec {
        file: "pi-os-v5-other.nixyota",
        payload_dir: Some("payload-v5-other"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 5,
        label: "0.5.0-other",
        key_id: 1,
        health_argv: Some(&["bin/health-check"]),
    },
    FixtureSpec {
        file: "pi-os-v6-slow-health.nixyota",
        payload_dir: Some("payload-v6"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 6,
        label: "0.6.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check-slow"]),
    },
    FixtureSpec {
        file: "pi-os-v7.nixyota",
        payload_dir: Some("payload-v7"),
        kind: PackageKind::PiOs,
        target: "pi-gateway",
        version: 7,
        label: "0.7.0",
        key_id: 1,
        health_argv: Some(&["bin/health-check"]),
    },
    FixtureSpec {
        file: "mcu-v1.nixyota",
        payload_dir: None,
        kind: PackageKind::Stm32Node,
        target: "stm32f103rb",
        version: 1,
        label: "0.3.0",
        key_id: 2,
        health_argv: None,
    },
];

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/fixtures/ota")
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = fixtures_dir().join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn fixture_package(name: &str) -> Package {
    Package::parse(&fixture_bytes(name))
        .unwrap_or_else(|error| panic!("parse fixture {name}: {error}"))
}

fn trust_store() -> TrustStore {
    TrustStore::from_json_bytes(&fixture_bytes("test-trusted-keys.json"))
        .expect("committed trusted-keys JSON must parse")
}

fn key1() -> SigningKey {
    SigningKey::from_bytes(SEED)
}

fn key2() -> SigningKey {
    SigningKey::from_bytes(&[0x22; 32])
}

fn key3() -> SigningKey {
    SigningKey::from_bytes(&[0x33; 32])
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Read every regular file under `dir` in sorted relative-path order.
fn payload_files(dir: &Path) -> BTreeMap<String, (u32, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (u32, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                walk(root, &path, out);
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
                out.insert(relative, (mode, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn seed_and_trusted_keys_are_the_documented_test_material() {
    let seed = fixture_bytes("test-seed.txt");
    assert_eq!(seed.len(), 32);
    assert_eq!(seed.as_slice(), SEED);
    assert_eq!(
        std::str::from_utf8(&seed).unwrap(),
        "nixy-edge-test-only-seed-0000001"
    );

    let store = trust_store();
    assert_eq!(store.len(), 3);
    assert!(store.contains(1));
    assert!(store.contains(2));
    assert!(store.contains(3));
    assert!(!store.contains(4));
    assert_eq!(
        store.get(1).unwrap().to_bytes(),
        key1().verifying_key().to_bytes()
    );
    assert_eq!(
        store.get(2).unwrap().to_bytes(),
        key2().verifying_key().to_bytes()
    );
    assert_eq!(
        store.get(3).unwrap().to_bytes(),
        key3().verifying_key().to_bytes()
    );

    let public_keys: BTreeSet<[u8; 32]> = [key1(), key2(), key3()]
        .into_iter()
        .map(|key| key.verifying_key().to_bytes())
        .collect();
    assert_eq!(
        public_keys.len(),
        3,
        "fixture key ids must use distinct keys"
    );
}

#[test]
fn fixture_bytes_are_deterministic_golden_sha256() {
    let dir = fixtures_dir();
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
        "golden table must cover every fixture package"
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
fn every_valid_fixture_verifies_with_committed_trust_store() {
    let store = trust_store();
    for spec in VALID_FIXTURES {
        let bytes = fixture_bytes(spec.file);
        let package =
            Package::parse(&bytes).unwrap_or_else(|error| panic!("parse {}: {error}", spec.file));
        assert_eq!(
            package
                .verify(&store)
                .unwrap_or_else(|error| panic!("verify {}: {error}", spec.file)),
            spec.key_id,
            "{}",
            spec.file
        );
        assert_eq!(package.manifest().kind(), spec.kind, "{}", spec.file);
        assert_eq!(package.manifest().target(), spec.target, "{}", spec.file);
        assert_eq!(package.manifest().version(), spec.version, "{}", spec.file);
        assert_eq!(package.manifest().label(), spec.label, "{}", spec.file);
        assert_eq!(package.manifest().key_id(), spec.key_id, "{}", spec.file);
        assert_eq!(
            package.to_bytes().unwrap(),
            bytes,
            "{} must round-trip byte for byte",
            spec.file
        );

        match (spec.payload_dir, package.manifest()) {
            (Some(payload_dir), Manifest::PiOs(manifest)) => {
                assert_eq!(
                    manifest.health_check.argv,
                    spec.health_argv
                        .expect("pi-os fixtures declare expected health argv")
                        .iter()
                        .map(|arg| (*arg).to_string())
                        .collect::<Vec<_>>(),
                    "{}",
                    spec.file
                );
                let files = payload_files(&fixtures_dir().join(payload_dir));
                let manifest_paths: Vec<&str> = manifest
                    .files
                    .iter()
                    .map(|file| file.path.as_str())
                    .collect();
                let payload_paths: Vec<&str> = files.keys().map(String::as_str).collect();
                assert_eq!(manifest_paths, payload_paths, "{}", spec.file);
                for entry in &manifest.files {
                    let (mode, data) = &files[&entry.path];
                    assert_eq!(entry.mode, *mode, "{} {}", spec.file, entry.path);
                    assert_eq!(
                        entry.size as usize,
                        data.len(),
                        "{} {}",
                        spec.file,
                        entry.path
                    );
                    assert_eq!(
                        entry.sha256,
                        sha256_hex(data),
                        "{} {}",
                        spec.file,
                        entry.path
                    );
                }
                let concatenated: Vec<u8> = files
                    .values()
                    .flat_map(|(_, data)| data.iter().copied())
                    .collect();
                assert_eq!(package.payload(), concatenated.as_slice(), "{}", spec.file);
            }
            (None, Manifest::Stm32Node(manifest)) => {
                assert_eq!(
                    package.payload(),
                    fixture_bytes("mcu-image-v1.bin").as_slice()
                );
                assert_eq!(
                    manifest.image_sha512,
                    hex::encode(sha2::Sha512::digest(package.payload())),
                    "{}",
                    spec.file
                );
            }
            _ => panic!(
                "{} payload directory does not match manifest kind",
                spec.file
            ),
        }
    }
}

#[test]
fn target_and_kind_gates_reject_wrong_device() {
    let store = trust_store();

    for spec in VALID_FIXTURES {
        let package = fixture_package(spec.file);
        if spec.file == "pi-os-v3-wrong-target.nixyota" {
            assert!(matches!(
                package.verify_for(&store, PackageKind::PiOs, "pi-gateway"),
                Err(OtaError::WrongTarget { ref expected, ref got })
                    if expected == "pi-gateway" && got == "pi-gateway-02"
            ));
            assert_eq!(
                package
                    .verify_for(&store, PackageKind::PiOs, "pi-gateway-02")
                    .unwrap(),
                1
            );
        } else if spec.kind == PackageKind::PiOs {
            assert_eq!(
                package
                    .verify_for(&store, PackageKind::PiOs, "pi-gateway")
                    .unwrap(),
                spec.key_id,
                "{}",
                spec.file
            );
        } else {
            assert_eq!(
                package
                    .verify_for(&store, PackageKind::Stm32Node, "stm32f103rb")
                    .unwrap(),
                2,
                "{}",
                spec.file
            );
            assert!(matches!(
                package.verify_for(&store, PackageKind::PiOs, "pi-gateway"),
                Err(OtaError::WrongKind {
                    expected: PackageKind::PiOs,
                    got: PackageKind::Stm32Node
                })
            ));
        }
    }
}

#[test]
fn tampered_fixtures_fail_verification_with_unchanged_signature() {
    let store = trust_store();
    for (tampered_name, original_name) in [
        ("pi-os-v2-tampered.nixyota", "pi-os-v2.nixyota"),
        ("mcu-v1-tampered.nixyota", "mcu-v1.nixyota"),
    ] {
        let tampered_bytes = fixture_bytes(tampered_name);
        let original_bytes = fixture_bytes(original_name);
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
            "{tampered_name} must flip exactly one payload byte"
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
            tampered.verify_for(
                &store,
                original.manifest().kind(),
                original.manifest().target()
            ),
            Err(OtaError::PayloadHashMismatch { .. })
        ));
    }
}

#[test]
fn version_fixtures_cover_the_conflict_and_downgrade_cases() {
    let v5 = fixture_package("pi-os-v5.nixyota")
        .version_record()
        .unwrap();
    let v5_other = fixture_package("pi-os-v5-other.nixyota")
        .version_record()
        .unwrap();
    let v4 = fixture_package("pi-os-v4-bad-health.nixyota")
        .version_record()
        .unwrap();
    let v6 = fixture_package("pi-os-v6-slow-health.nixyota")
        .version_record()
        .unwrap();

    assert_eq!(v5.version, 5);
    assert_eq!(v5_other.version, 5);
    assert_ne!(v5.payload_sha256, v5_other.payload_sha256);
    assert_ne!(
        fixture_package("pi-os-v5.nixyota").manifest().label(),
        fixture_package("pi-os-v5-other.nixyota").manifest().label()
    );

    let state = VersionState {
        active: Some(v5),
        previous: None,
        failed: None,
    };
    assert_eq!(
        decide_version(&state, v5),
        VersionDecision::AlreadyInstalled
    );
    assert_eq!(
        decide_version(&state, v5_other),
        VersionDecision::VersionConflict
    );
    assert_eq!(decide_version(&state, v4), VersionDecision::Downgrade);
    assert_eq!(decide_version(&state, v6), VersionDecision::Accept);
}

#[test]
fn payload_health_check_scripts_behave_as_documented() {
    let dir = fixtures_dir();
    let payload_dirs: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("payload-"))
        })
        .collect();
    assert_eq!(
        payload_dirs.len(),
        8,
        "expected payload-v1..v7 and payload-v5-other"
    );

    for payload in &payload_dirs {
        for script in [
            "bin/health-check",
            "bin/health-check-fail",
            "bin/health-check-slow",
        ] {
            let path = payload.join(script);
            let mode = fs::metadata(&path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, MODE_0755, "{} must be executable", path.display());
        }
        let conf_path = payload.join("etc/nixy.conf");
        let mode = fs::metadata(&conf_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, MODE_0644, "{} must be 0644", conf_path.display());
        let conf = fs::read_to_string(&conf_path).unwrap();
        assert!(
            conf.contains("interval_ms = 1000"),
            "{}",
            conf_path.display()
        );

        let ok = Command::new(payload.join("bin/health-check"))
            .current_dir(payload)
            .status()
            .unwrap();
        assert!(ok.success(), "{} must exit 0", payload.display());

        let fail = Command::new(payload.join("bin/health-check-fail"))
            .current_dir(payload)
            .status()
            .unwrap();
        assert_eq!(fail.code(), Some(1), "{} must exit 1", payload.display());

        let slow = fs::read_to_string(payload.join("bin/health-check-slow")).unwrap();
        assert!(
            slow.contains("sleep 30"),
            "{} must sleep 30 s",
            payload.display()
        );
    }
}
