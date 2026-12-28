//! End-to-end tests for `cargo xtask ota-package` and `cargo xtask ota-image`
//! (§7 M4-2): the committed fixtures regenerate byte for byte, `--key-file`
//! requires exactly 32 raw bytes, and invalid CLI inputs are rejected.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use ed25519_dalek::SigningKey;
use ota::{Manifest, Package, TrustStore};

const TEST_SEED: &[u8; 32] = b"nixy-edge-test-only-seed-0000001";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent directory")
        .to_path_buf()
}

fn fixtures_dir() -> PathBuf {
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

fn write_mode(path: &Path, bytes: &[u8], mode: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Valid `ota-package` arguments writing `out`, using `payload-v1` and the
/// committed test-only seed.
fn package_args(out: &Path) -> Vec<String> {
    vec![
        "ota-package".into(),
        "--kind".into(),
        "pi-os".into(),
        "--target".into(),
        "pi-gateway".into(),
        "--version".into(),
        "1".into(),
        "--label".into(),
        "0.1.0".into(),
        "--key-file".into(),
        fixtures_dir().join("test-seed.txt").display().to_string(),
        "--key-id".into(),
        "1".into(),
        "--payload-dir".into(),
        fixtures_dir().join("payload-v1").display().to_string(),
        "--health-check".into(),
        "bin/health-check".into(),
        "--out".into(),
        out.display().to_string(),
    ]
}

/// Valid `ota-image` arguments writing `out`.
fn image_args(out: &Path, image: &Path) -> Vec<String> {
    vec![
        "ota-image".into(),
        "--image".into(),
        image.display().to_string(),
        "--version".into(),
        "1".into(),
        "--label".into(),
        "0.3.0".into(),
        "--target".into(),
        "stm32f103rb".into(),
        "--key-file".into(),
        fixtures_dir().join("test-seed.txt").display().to_string(),
        "--key-id".into(),
        "2".into(),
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
fn committed_fixtures_regenerate_byte_for_byte() {
    let tmp = tmp_dir("regenerate");

    // Fixture metadata: file, payload dir, target, version, label, health argv.
    struct PiOsFixture {
        file: &'static str,
        payload_dir: &'static str,
        target: &'static str,
        version: &'static str,
        label: &'static str,
        health_argv: &'static [&'static str],
    }
    let pi_os_fixtures: &[PiOsFixture] = &[
        PiOsFixture {
            file: "pi-os-v1.nixyota",
            payload_dir: "payload-v1",
            target: "pi-gateway",
            version: "1",
            label: "0.1.0",
            health_argv: &["bin/health-check", "ok"],
        },
        PiOsFixture {
            file: "pi-os-v2.nixyota",
            payload_dir: "payload-v2",
            target: "pi-gateway",
            version: "2",
            label: "0.2.0",
            health_argv: &["bin/health-check"],
        },
        PiOsFixture {
            file: "pi-os-v3-wrong-target.nixyota",
            payload_dir: "payload-v3",
            target: "pi-gateway-02",
            version: "3",
            label: "0.3.0",
            health_argv: &["bin/health-check"],
        },
        PiOsFixture {
            file: "pi-os-v4-bad-health.nixyota",
            payload_dir: "payload-v4",
            target: "pi-gateway",
            version: "4",
            label: "0.4.0",
            health_argv: &["bin/health-check-fail"],
        },
        PiOsFixture {
            file: "pi-os-v5.nixyota",
            payload_dir: "payload-v5",
            target: "pi-gateway",
            version: "5",
            label: "0.5.0",
            health_argv: &["bin/health-check"],
        },
        PiOsFixture {
            file: "pi-os-v5-other.nixyota",
            payload_dir: "payload-v5-other",
            target: "pi-gateway",
            version: "5",
            label: "0.5.0-other",
            health_argv: &["bin/health-check"],
        },
        PiOsFixture {
            file: "pi-os-v6-slow-health.nixyota",
            payload_dir: "payload-v6",
            target: "pi-gateway",
            version: "6",
            label: "0.6.0",
            health_argv: &["bin/health-check-slow"],
        },
        PiOsFixture {
            file: "pi-os-v7.nixyota",
            payload_dir: "payload-v7",
            target: "pi-gateway",
            version: "7",
            label: "0.7.0",
            health_argv: &["bin/health-check"],
        },
    ];

    for fixture in pi_os_fixtures {
        let mut args = vec![
            "ota-package".to_string(),
            "--kind".into(),
            "pi-os".into(),
            "--target".into(),
            fixture.target.into(),
            "--version".into(),
            fixture.version.into(),
            "--label".into(),
            fixture.label.into(),
            "--key-file".into(),
            fixtures_dir().join("test-seed.txt").display().to_string(),
            "--key-id".into(),
            "1".into(),
            "--payload-dir".into(),
            fixtures_dir()
                .join(fixture.payload_dir)
                .display()
                .to_string(),
            "--health-check".into(),
            fixture.health_argv[0].into(),
        ];
        for arg in &fixture.health_argv[1..] {
            args.push("--health-arg".into());
            args.push((*arg).into());
        }
        let committed = fs::read(fixtures_dir().join(fixture.file)).unwrap();
        for attempt in ["first", "second"] {
            let out = tmp.join(format!("{}-{attempt}", fixture.file));
            args.push("--out".into());
            args.push(out.display().to_string());
            assert_success(&run(&args));
            args.truncate(args.len() - 2);
            assert_eq!(
                fs::read(&out).unwrap(),
                committed,
                "{} must regenerate byte for byte on the {attempt} run",
                fixture.file
            );
        }
    }

    // The stm32-node fixture uses key id 2, whose test-only seed is 32 bytes
    // of 0x22 (matching the crates/ota golden stm32 package).
    let seed_path = tmp.join("mcu-seed.bin");
    fs::write(&seed_path, [0x22u8; 32]).unwrap();
    let mcu_committed = fs::read(fixtures_dir().join("mcu-v1.nixyota")).unwrap();
    let mut args = image_args(
        &tmp.join("unused"),
        &fixtures_dir().join("mcu-image-v1.bin"),
    );
    replace_arg(&mut args, "--key-file", seed_path.display().to_string());
    for attempt in ["first", "second"] {
        let out = tmp.join(format!("mcu-v1-{attempt}.nixyota"));
        replace_arg(&mut args, "--out", out.display().to_string());
        assert_success(&run(&args));
        assert_eq!(
            fs::read(&out).unwrap(),
            mcu_committed,
            "mcu-v1 must regenerate byte for byte on the {attempt} run"
        );
    }

    // Tampered fixtures are the valid fixture with the last payload byte
    // flipped and the signature left untouched.
    for (valid, tampered) in [
        ("pi-os-v2.nixyota", "pi-os-v2-tampered.nixyota"),
        ("mcu-v1.nixyota", "mcu-v1-tampered.nixyota"),
    ] {
        let valid_bytes = fs::read(fixtures_dir().join(valid)).unwrap();
        let tampered_bytes = tamper_last_payload_byte(&valid_bytes);
        assert_eq!(
            tampered_bytes[tampered_bytes.len() - 64..],
            valid_bytes[valid_bytes.len() - 64..]
        );
        assert_eq!(
            tampered_bytes,
            fs::read(fixtures_dir().join(tampered)).unwrap(),
            "{tampered} must be {valid} with the last payload byte flipped"
        );
    }
}

#[test]
fn key_file_must_be_exactly_32_raw_bytes() {
    let tmp = tmp_dir("key-file");
    for len in [0usize, 31, 33, 64] {
        let seed = tmp.join(format!("seed-{len}.bin"));
        fs::write(&seed, vec![0x22; len]).unwrap();

        let out = tmp.join(format!("pi-os-{len}.nixyota"));
        let mut args = package_args(&out);
        replace_arg(&mut args, "--key-file", seed.display().to_string());
        assert_failure(&run(&args), "32 raw bytes");
        assert!(!out.exists(), "{len}-byte seed must not produce a package");

        let image_out = tmp.join(format!("mcu-{len}.nixyota"));
        let mut args = image_args(&image_out, &fixtures_dir().join("mcu-image-v1.bin"));
        replace_arg(&mut args, "--key-file", seed.display().to_string());
        assert_failure(&run(&args), "32 raw bytes");
        assert!(
            !image_out.exists(),
            "{len}-byte seed must not produce an MCU package"
        );
    }

    let missing = tmp.join("missing-seed.bin");
    let out = tmp.join("missing.nixyota");
    let mut args = package_args(&out);
    replace_arg(&mut args, "--key-file", missing.display().to_string());
    assert_failure(&run(&args), "cannot read key file");
    assert!(!out.exists());

    let good_seed = tmp.join("seed-32.bin");
    fs::write(&good_seed, [0x22u8; 32]).unwrap();
    let image_out = tmp.join("seed-32.nixyota");
    let mut args = image_args(&image_out, &fixtures_dir().join("mcu-image-v1.bin"));
    replace_arg(&mut args, "--key-file", good_seed.display().to_string());
    assert_success(&run(&args));
    assert_eq!(
        fs::read(&image_out).unwrap(),
        fs::read(fixtures_dir().join("mcu-v1.nixyota")).unwrap()
    );
}

#[test]
fn rejects_invalid_ota_package_inputs() {
    let tmp = tmp_dir("invalid-package");
    let out = tmp.join("out.nixyota");

    // Missing required flags and malformed options.
    let mut args = package_args(&out);
    args.truncate(args.len() - 2);
    assert_failure(&run(&args), "missing required --out");

    let mut args = package_args(&out);
    args.push("--bogus".into());
    assert_failure(&run(&args), "unknown ota-package argument");

    let mut args = package_args(&out);
    args.extend(["--version".into(), "2".into()]);
    assert_failure(&run(&args), "duplicate --version");

    let mut args = package_args(&out);
    args.push("--health-arg".into());
    assert_failure(&run(&args), "--health-arg requires a value");

    let mut args = package_args(&out);
    replace_arg(&mut args, "--kind", "stm32-node".into());
    assert_failure(&run(&args), "--kind must be pi-os");

    // Field validation delegated to crates/ota.
    for (flag, value, needle) in [
        ("--version", "0", "greater than 0"),
        ("--version", "abc", "positive integer"),
        ("--version", "-1", "positive integer"),
        ("--key-id", "0", "greater than 0"),
        ("--key-id", "five", "positive integer"),
        ("--target", "Pi-Gateway", "target"),
        ("--target", "pi gateway", "target"),
        ("--label", "", "label"),
        ("--label", "line\nbreak", "label"),
        (
            "--health-check",
            "bin/missing",
            "does not name a file in files",
        ),
        ("--health-check", "/bin/sh", "invalid argv entry"),
        (
            "--health-check",
            "../bin/health-check",
            "invalid argv entry",
        ),
    ] {
        let mut args = package_args(&out);
        replace_arg(&mut args, flag, value.into());
        let output = run(&args);
        assert_failure(&output, needle);
    }

    let mut args = package_args(&out);
    replace_arg(
        &mut args,
        "--payload-dir",
        tmp.join("no-such-dir").display().to_string(),
    );
    assert_failure(&run(&args), "cannot read payload directory");

    assert!(!out.exists(), "no invalid invocation may write a package");
}

#[test]
fn rejects_invalid_ota_image_inputs() {
    let tmp = tmp_dir("invalid-image");
    let image = fixtures_dir().join("mcu-image-v1.bin");
    let out = tmp.join("out.nixyota");

    let mut args = image_args(&out, &image);
    let index = args.iter().position(|arg| arg == "--image").unwrap();
    args.drain(index..index + 2);
    assert_failure(&run(&args), "missing required --image");

    let mut args = image_args(&out, &image);
    args.extend(["--kind".into(), "pi-os".into()]);
    assert_failure(&run(&args), "unknown ota-image argument");

    let mut args = image_args(&out, &image);
    replace_arg(&mut args, "--version", "0".into());
    assert_failure(&run(&args), "greater than 0");

    let mut args = image_args(&out, &image);
    replace_arg(&mut args, "--target", "STM32F103RB".into());
    assert_failure(&run(&args), "target");

    let mut args = image_args(&out, &image);
    replace_arg(&mut args, "--key-id", "0".into());
    assert_failure(&run(&args), "greater than 0");

    let args = image_args(&out, &tmp.join("missing.bin"));
    assert_failure(&run(&args), "cannot read image");

    let empty = tmp.join("empty.bin");
    fs::write(&empty, b"").unwrap();
    let args = image_args(&out, &empty);
    assert_failure(&run(&args), "is empty");

    assert!(!out.exists(), "no invalid invocation may write a package");
}

#[test]
fn rejects_bad_payload_directories() {
    let tmp = tmp_dir("bad-payload");
    let out = tmp.join("out.nixyota");

    let empty = tmp.join("empty-payload");
    fs::create_dir_all(&empty).unwrap();
    let mut args = package_args(&out);
    replace_arg(&mut args, "--payload-dir", empty.display().to_string());
    assert_failure(&run(&args), "contains no files");

    let bad_mode = tmp.join("bad-mode-payload");
    write_mode(&bad_mode.join("etc/nixy.conf"), b"x\n", 0o600);
    let mut args = package_args(&out);
    replace_arg(&mut args, "--payload-dir", bad_mode.display().to_string());
    assert_failure(&run(&args), "mode");

    let not_dir = tmp.join("not-a-dir");
    fs::write(&not_dir, b"x").unwrap();
    let mut args = package_args(&out);
    replace_arg(&mut args, "--payload-dir", not_dir.display().to_string());
    assert_failure(&run(&args), "not a directory");

    let symlinked = tmp.join("symlink-payload");
    fs::create_dir_all(&symlinked).unwrap();
    std::os::unix::fs::symlink(
        fixtures_dir().join("payload-v1/etc/nixy.conf"),
        symlinked.join("nixy.conf"),
    )
    .unwrap();
    let mut args = package_args(&out);
    replace_arg(&mut args, "--payload-dir", symlinked.display().to_string());
    assert_failure(&run(&args), "symlink");

    assert!(!out.exists(), "no invalid payload may write a package");
}

#[test]
fn health_args_and_sorted_payload_are_recorded_in_the_manifest() {
    let tmp = tmp_dir("health-args");
    let payload = tmp.join("payload");
    write_mode(
        &payload.join("etc/nixy.conf"),
        b"interval_ms = 1000\n",
        0o644,
    );
    write_mode(
        &payload.join("bin/health-check"),
        b"#!/bin/sh\nexit 0\n",
        0o755,
    );
    write_mode(&payload.join("bin/aaa"), b"a\n", 0o755);

    let out = tmp.join("pkg.nixyota");
    let mut args = package_args(&out);
    replace_arg(&mut args, "--payload-dir", payload.display().to_string());
    args.extend([
        "--health-arg".into(),
        "alpha".into(),
        "--health-arg".into(),
        "beta".into(),
    ]);
    assert_success(&run(&args));

    let package = Package::parse(&fs::read(&out).unwrap()).unwrap();
    let Manifest::PiOs(manifest) = package.manifest() else {
        panic!("expected a pi-os manifest");
    };
    let paths: Vec<&str> = manifest
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(paths, ["bin/aaa", "bin/health-check", "etc/nixy.conf"]);
    let modes: Vec<u32> = manifest.files.iter().map(|file| file.mode).collect();
    assert_eq!(modes, [493, 493, 420]);
    assert_eq!(
        manifest.health_check.argv,
        ["bin/health-check", "alpha", "beta"]
    );

    let mut store = TrustStore::new();
    store
        .add_key(
            1,
            SigningKey::from_bytes(TEST_SEED).verifying_key().to_bytes(),
        )
        .unwrap();
    assert_eq!(package.verify(&store).unwrap(), 1);
}
