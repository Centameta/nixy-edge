//! `ota-package`, `ota-image`, and `model-package`: build signed `NIXYOTA1`
//! packages.
//!
//! `ota-package` walks a `pi-os` payload directory, turns each file into a
//! manifest `files` entry in sorted path order, and signs the package with the
//! 32-byte Ed25519 seed from `--key-file` (§4.2, §7 M4-2). `ota-image` wraps a
//! raw STM32 image as an `stm32-node` package, adding `image_sha512` and
//! `image_signature`. `model-package` signs a `model` package from exact
//! `model.json` and `model-eval.json` bytes, refusing a missing, failing, or
//! mismatched evaluation report (§4.5, §7 M5-5). All commands are
//! deterministic: the same inputs produce the same bytes and signature.

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use ed25519_dalek::SigningKey;
use ota::{
    HealthCheck, MODE_0644, MODE_0755, MODEL_DEFAULT_TARGET, Package, PiOsFile,
    build_model_package, build_pi_os_package, build_stm32_node_package,
};

/// Length in bytes of the raw Ed25519 seed read from `--key-file` (§4.2.3).
pub const SEED_LEN: usize = 32;

/// Usage for `cargo xtask ota-package`.
pub const PACKAGE_USAGE: &str = "usage: cargo xtask ota-package --kind pi-os --target <target> \
    --version <n> --label <label> --key-file <32-byte seed> --key-id <k> \
    --payload-dir <dir> --health-check <relative argv0> [--health-arg <arg> ...] --out <file>";

/// Usage for `cargo xtask ota-image`.
pub const IMAGE_USAGE: &str = "usage: cargo xtask ota-image --image <bin> --version <n> \
    --label <label> --target <target> --key-file <32-byte seed> --key-id <k> --out <file>";

/// Usage for `cargo xtask model-package`.
pub const MODEL_PACKAGE_USAGE: &str = "usage: cargo xtask model-package --model <model.json> \
    --eval <model-eval.json> [--target fleet-server] --version <n> --label <label> \
    --key-file <32-byte seed> --key-id <k> --out <file>";

/// Options for `cargo xtask ota-package`.
#[derive(Debug, PartialEq, Eq)]
pub struct PackageOptions {
    /// Package kind; only `pi-os` is valid for `ota-package`.
    pub kind: String,
    /// Device target string (e.g. `pi-gateway`).
    pub target: String,
    /// Monotonic release number.
    pub version: u32,
    /// Printable ASCII label (e.g. `0.3.0`).
    pub label: String,
    /// File holding the raw 32-byte Ed25519 seed.
    pub key_file: PathBuf,
    /// Trusted key id selecting the verifying key.
    pub key_id: u32,
    /// Directory whose regular files become the payload.
    pub payload_dir: PathBuf,
    /// Relative `argv[0]` of the health check.
    pub health_check: String,
    /// Extra health-check arguments after `argv[0]`.
    pub health_args: Vec<String>,
    /// Output package path.
    pub out: PathBuf,
}

impl PackageOptions {
    /// Parse the arguments after `ota-package`.
    pub fn parse(args: &[&str]) -> Result<Self, String> {
        let mut kind = None;
        let mut target = None;
        let mut version = None;
        let mut label = None;
        let mut key_file = None;
        let mut key_id = None;
        let mut payload_dir = None;
        let mut health_check = None;
        let mut health_args = Vec::new();
        let mut out = None;
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            match arg {
                "--kind" => set_once(&mut kind, next_value(&mut args, arg)?, arg)?,
                "--target" => set_once(&mut target, next_value(&mut args, arg)?, arg)?,
                "--version" => {
                    let text = next_value(&mut args, arg)?;
                    set_once(&mut version, parse_positive_u32(text, arg)?, arg)?;
                }
                "--label" => set_once(&mut label, next_value(&mut args, arg)?, arg)?,
                "--key-file" => {
                    set_once(
                        &mut key_file,
                        PathBuf::from(next_value(&mut args, arg)?),
                        arg,
                    )?;
                }
                "--key-id" => {
                    let text = next_value(&mut args, arg)?;
                    set_once(&mut key_id, parse_positive_u32(text, arg)?, arg)?;
                }
                "--payload-dir" => {
                    set_once(
                        &mut payload_dir,
                        PathBuf::from(next_value(&mut args, arg)?),
                        arg,
                    )?;
                }
                "--health-check" => {
                    set_once(&mut health_check, next_value(&mut args, arg)?, arg)?;
                }
                "--health-arg" => health_args.push(next_value(&mut args, arg)?.to_string()),
                "--out" => {
                    set_once(&mut out, PathBuf::from(next_value(&mut args, arg)?), arg)?;
                }
                _ => return Err(format!("unknown ota-package argument {arg:?}")),
            }
        }
        let kind: &str = required(kind, "--kind")?;
        if kind != "pi-os" {
            return Err(format!(
                "--kind must be pi-os for ota-package (use ota-image for stm32-node), got {kind:?}"
            ));
        }
        Ok(Self {
            kind: kind.to_string(),
            target: required(target, "--target")?.to_string(),
            version: required(version, "--version")?,
            label: required(label, "--label")?.to_string(),
            key_file: required(key_file, "--key-file")?,
            key_id: required(key_id, "--key-id")?,
            payload_dir: required(payload_dir, "--payload-dir")?,
            health_check: required(health_check, "--health-check")?.to_string(),
            health_args,
            out: required(out, "--out")?,
        })
    }
}

/// Options for `cargo xtask ota-image`.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageOptions {
    /// Raw MCU image file.
    pub image: PathBuf,
    /// Monotonic release number.
    pub version: u32,
    /// Printable ASCII label (e.g. `0.3.0`).
    pub label: String,
    /// Device target string (e.g. `stm32f103rb`).
    pub target: String,
    /// File holding the raw 32-byte Ed25519 seed.
    pub key_file: PathBuf,
    /// Trusted key id selecting the verifying key.
    pub key_id: u32,
    /// Output package path.
    pub out: PathBuf,
}

impl ImageOptions {
    /// Parse the arguments after `ota-image`.
    pub fn parse(args: &[&str]) -> Result<Self, String> {
        let mut image = None;
        let mut version = None;
        let mut label = None;
        let mut target = None;
        let mut key_file = None;
        let mut key_id = None;
        let mut out = None;
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            match arg {
                "--image" => {
                    set_once(&mut image, PathBuf::from(next_value(&mut args, arg)?), arg)?;
                }
                "--version" => {
                    let text = next_value(&mut args, arg)?;
                    set_once(&mut version, parse_positive_u32(text, arg)?, arg)?;
                }
                "--label" => set_once(&mut label, next_value(&mut args, arg)?, arg)?,
                "--target" => set_once(&mut target, next_value(&mut args, arg)?, arg)?,
                "--key-file" => {
                    set_once(
                        &mut key_file,
                        PathBuf::from(next_value(&mut args, arg)?),
                        arg,
                    )?;
                }
                "--key-id" => {
                    let text = next_value(&mut args, arg)?;
                    set_once(&mut key_id, parse_positive_u32(text, arg)?, arg)?;
                }
                "--out" => {
                    set_once(&mut out, PathBuf::from(next_value(&mut args, arg)?), arg)?;
                }
                _ => return Err(format!("unknown ota-image argument {arg:?}")),
            }
        }
        Ok(Self {
            image: required(image, "--image")?,
            version: required(version, "--version")?,
            label: required(label, "--label")?.to_string(),
            target: required(target, "--target")?.to_string(),
            key_file: required(key_file, "--key-file")?,
            key_id: required(key_id, "--key-id")?,
            out: required(out, "--out")?,
        })
    }
}

/// Options for `cargo xtask model-package`.
#[derive(Debug, PartialEq, Eq)]
pub struct ModelOptions {
    /// Exact `model.json` artifact file.
    pub model: PathBuf,
    /// Exact `model-eval.json` evaluation report file.
    pub eval: PathBuf,
    /// Device target string (`fleet-server` by default).
    pub target: String,
    /// Monotonic release number; must equal `model_version`.
    pub version: u32,
    /// Printable ASCII label.
    pub label: String,
    /// File holding the raw 32-byte Ed25519 seed.
    pub key_file: PathBuf,
    /// Trusted key id selecting the verifying key.
    pub key_id: u32,
    /// Output package path.
    pub out: PathBuf,
}

impl ModelOptions {
    /// Parse the arguments after `model-package`.
    pub fn parse(args: &[&str]) -> Result<Self, String> {
        let mut model = None;
        let mut eval = None;
        let mut target = None;
        let mut version = None;
        let mut label = None;
        let mut key_file = None;
        let mut key_id = None;
        let mut out = None;
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            match arg {
                "--model" => {
                    set_once(&mut model, PathBuf::from(next_value(&mut args, arg)?), arg)?;
                }
                "--eval" => {
                    set_once(&mut eval, PathBuf::from(next_value(&mut args, arg)?), arg)?;
                }
                "--target" => set_once(&mut target, next_value(&mut args, arg)?, arg)?,
                "--version" => {
                    let text = next_value(&mut args, arg)?;
                    set_once(&mut version, parse_positive_u32(text, arg)?, arg)?;
                }
                "--label" => set_once(&mut label, next_value(&mut args, arg)?, arg)?,
                "--key-file" => {
                    set_once(
                        &mut key_file,
                        PathBuf::from(next_value(&mut args, arg)?),
                        arg,
                    )?;
                }
                "--key-id" => {
                    let text = next_value(&mut args, arg)?;
                    set_once(&mut key_id, parse_positive_u32(text, arg)?, arg)?;
                }
                "--out" => {
                    set_once(&mut out, PathBuf::from(next_value(&mut args, arg)?), arg)?;
                }
                _ => return Err(format!("unknown model-package argument {arg:?}")),
            }
        }
        Ok(Self {
            model: required(model, "--model")?,
            eval: required(eval, "--eval")?,
            target: target.unwrap_or(MODEL_DEFAULT_TARGET).to_string(),
            version: required(version, "--version")?,
            label: required(label, "--label")?.to_string(),
            key_file: required(key_file, "--key-file")?,
            key_id: required(key_id, "--key-id")?,
            out: required(out, "--out")?,
        })
    }
}

/// Build a signed `pi-os` package from a payload directory.
pub fn package(args: &[&str]) -> Result<(), Box<dyn Error>> {
    let options =
        PackageOptions::parse(args).map_err(|error| format!("{error}\n{PACKAGE_USAGE}"))?;
    let signing_key = read_seed(&options.key_file)?;
    let files = collect_payload(&options.payload_dir)?;
    let mut argv = Vec::with_capacity(1 + options.health_args.len());
    argv.push(options.health_check.clone());
    argv.extend(options.health_args.iter().cloned());
    let health_check = HealthCheck { argv };
    let package = build_pi_os_package(
        &options.target,
        options.version,
        &options.label,
        options.key_id,
        &files,
        &health_check,
        &signing_key,
    )?;
    write_package("ota-package", &options.out, &package)
}

/// Build a signed `stm32-node` package from a raw MCU image.
pub fn image(args: &[&str]) -> Result<(), Box<dyn Error>> {
    let options = ImageOptions::parse(args).map_err(|error| format!("{error}\n{IMAGE_USAGE}"))?;
    let signing_key = read_seed(&options.key_file)?;
    let bytes = fs::read(&options.image)
        .map_err(|error| format!("cannot read image {}: {error}", options.image.display()))?;
    if bytes.is_empty() {
        return Err(format!("image {} is empty", options.image.display()).into());
    }
    let package = build_stm32_node_package(
        &options.target,
        options.version,
        &options.label,
        options.key_id,
        &bytes,
        &signing_key,
    )?;
    write_package("ota-image", &options.out, &package)
}

/// Build a signed `model` package from exact `model.json` and `model-eval.json`
/// bytes, refusing a missing, failing, or mismatched evaluation report.
pub fn model_package(args: &[&str]) -> Result<(), Box<dyn Error>> {
    let options =
        ModelOptions::parse(args).map_err(|error| format!("{error}\n{MODEL_PACKAGE_USAGE}"))?;
    let signing_key = read_seed(&options.key_file)?;
    let model_json = fs::read(&options.model)
        .map_err(|error| format!("cannot read model {}: {error}", options.model.display()))?;
    let eval_json = fs::read(&options.eval)
        .map_err(|error| format!("cannot read eval {}: {error}", options.eval.display()))?;
    let package = build_model_package(
        &options.target,
        options.version,
        &options.label,
        options.key_id,
        &model_json,
        &eval_json,
        &signing_key,
    )?;
    write_package("model-package", &options.out, &package)
}

fn next_value<'a>(args: &mut std::slice::Iter<'_, &'a str>, flag: &str) -> Result<&'a str, String> {
    args.next()
        .copied()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate {flag}"));
    }
    *slot = Some(value);
    Ok(())
}

fn required<T>(slot: Option<T>, flag: &str) -> Result<T, String> {
    slot.ok_or_else(|| format!("missing required {flag}"))
}

fn parse_positive_u32(text: &str, flag: &str) -> Result<u32, String> {
    let value: u32 = text
        .parse()
        .map_err(|_| format!("{flag} must be a positive integer, got {text:?}"))?;
    if value == 0 {
        return Err(format!("{flag} must be greater than 0"));
    }
    Ok(value)
}

/// Read exactly 32 raw seed bytes and build the Ed25519 signing key.
fn read_seed(path: &Path) -> Result<SigningKey, Box<dyn Error>> {
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read key file {}: {error}", path.display()))?;
    let seed: [u8; SEED_LEN] = bytes.as_slice().try_into().map_err(|_| {
        format!(
            "key file {} must be exactly {SEED_LEN} raw bytes, got {}",
            path.display(),
            bytes.len()
        )
    })?;
    Ok(SigningKey::from_bytes(&seed))
}

/// Read every regular file under `dir` in sorted path order.
fn collect_payload(dir: &Path) -> Result<Vec<PiOsFile>, Box<dyn Error>> {
    let metadata = fs::metadata(dir)
        .map_err(|error| format!("cannot read payload directory {}: {error}", dir.display()))?;
    if !metadata.is_dir() {
        return Err(format!("payload path {} is not a directory", dir.display()).into());
    }
    let mut files = BTreeMap::new();
    walk_payload(dir, dir, &mut files)?;
    if files.is_empty() {
        return Err(format!("payload directory {} contains no files", dir.display()).into());
    }
    Ok(files
        .into_iter()
        .map(|(path, (mode, data))| PiOsFile { path, mode, data })
        .collect())
}

fn walk_payload(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, (u32, Vec<u8>)>,
) -> Result<(), Box<dyn Error>> {
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("cannot read payload directory {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("cannot read payload directory {}: {error}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        if file_type.is_symlink() {
            return Err(format!(
                "payload path {} is a symlink; only regular files are allowed",
                path.display()
            )
            .into());
        }
        if file_type.is_dir() {
            walk_payload(root, &path, files)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(format!("payload path {} is not a regular file", path.display()).into());
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|error| format!("cannot relativize {}: {error}", path.display()))?;
        let relative = relative
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("payload path {} is not valid UTF-8", path.display()))?
            .join("/");
        let mode = entry
            .metadata()
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if mode != MODE_0644 && mode != MODE_0755 {
            return Err(format!(
                "payload file {relative} has mode {mode:#o}; only 0644 (420) or 0755 (493) are allowed"
            )
            .into());
        }
        let data = fs::read(&path)
            .map_err(|error| format!("cannot read payload file {}: {error}", path.display()))?;
        files.insert(relative, (mode, data));
    }
    Ok(())
}

fn write_package(command: &str, out: &Path, package: &Package) -> Result<(), Box<dyn Error>> {
    let bytes = package.to_bytes()?;
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create output directory {}: {error}",
                parent.display()
            )
        })?;
    }
    fs::write(out, &bytes).map_err(|error| format!("cannot write {}: {error}", out.display()))?;
    println!("{command} wrote {} ({} bytes)", out.display(), bytes.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU32, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);

    /// Scratch directory removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "xtask-ota-{name}-{}-{nanos}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, bytes: &[u8], mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn parses_package_options_and_repeated_health_args() {
        let options = PackageOptions::parse(&[
            "--kind",
            "pi-os",
            "--target",
            "pi-gateway",
            "--version",
            "3",
            "--label",
            "0.3.0",
            "--key-file",
            "seed.txt",
            "--key-id",
            "1",
            "--payload-dir",
            "payload",
            "--health-check",
            "bin/health-check",
            "--health-arg",
            "one",
            "--health-arg",
            "two",
            "--out",
            "out.nixyota",
        ])
        .unwrap();
        assert_eq!(options.kind, "pi-os");
        assert_eq!(options.target, "pi-gateway");
        assert_eq!(options.version, 3);
        assert_eq!(options.label, "0.3.0");
        assert_eq!(options.key_file, PathBuf::from("seed.txt"));
        assert_eq!(options.key_id, 1);
        assert_eq!(options.payload_dir, PathBuf::from("payload"));
        assert_eq!(options.health_check, "bin/health-check");
        assert_eq!(
            options.health_args,
            vec!["one".to_string(), "two".to_string()]
        );
        assert_eq!(options.out, PathBuf::from("out.nixyota"));
    }

    #[test]
    fn rejects_bad_package_options() {
        let base = [
            "--kind",
            "pi-os",
            "--target",
            "pi-gateway",
            "--version",
            "1",
            "--label",
            "0.1.0",
            "--key-file",
            "seed.txt",
            "--key-id",
            "1",
            "--payload-dir",
            "payload",
            "--health-check",
            "bin/health-check",
            "--out",
            "out.nixyota",
        ];

        assert!(PackageOptions::parse(&base[..base.len() - 2]).is_err());
        assert!(PackageOptions::parse(&base[..1]).is_err());
        let mut unknown = base.to_vec();
        unknown.push("--bogus");
        assert!(PackageOptions::parse(&unknown).is_err());

        let mut duplicate = base.to_vec();
        duplicate.extend(["--version", "2"]);
        assert!(PackageOptions::parse(&duplicate).is_err());

        for (flag, value) in [
            ("--version", "0"),
            ("--version", "abc"),
            ("--version", "-1"),
            ("--key-id", "0"),
            ("--key-id", "x"),
            ("--kind", "stm32-node"),
        ] {
            let mut args = base.to_vec();
            let index = args.iter().position(|arg| *arg == flag).unwrap();
            args[index + 1] = value;
            assert!(
                PackageOptions::parse(&args).is_err(),
                "expected {flag} {value} to be rejected"
            );
        }
    }

    #[test]
    fn parses_image_options() {
        let options = ImageOptions::parse(&[
            "--image",
            "image.bin",
            "--version",
            "2",
            "--label",
            "0.4.0",
            "--target",
            "stm32f103rb",
            "--key-file",
            "seed.bin",
            "--key-id",
            "2",
            "--out",
            "mcu.nixyota",
        ])
        .unwrap();
        assert_eq!(options.image, PathBuf::from("image.bin"));
        assert_eq!(options.version, 2);
        assert_eq!(options.label, "0.4.0");
        assert_eq!(options.target, "stm32f103rb");
        assert_eq!(options.key_file, PathBuf::from("seed.bin"));
        assert_eq!(options.key_id, 2);
        assert_eq!(options.out, PathBuf::from("mcu.nixyota"));

        assert!(ImageOptions::parse(&["--image", "image.bin"]).is_err());
        assert!(
            ImageOptions::parse(&[
                "--image",
                "image.bin",
                "--version",
                "0",
                "--label",
                "0.4.0",
                "--target",
                "stm32f103rb",
                "--key-file",
                "seed.bin",
                "--key-id",
                "2",
                "--out",
                "mcu.nixyota",
            ])
            .is_err()
        );
    }

    #[test]
    fn key_file_must_be_exactly_32_bytes() {
        let temp = TempDir::new("seed");
        for len in [0usize, 31, 33, 64] {
            let path = temp.0.join(format!("seed-{len}.bin"));
            write_file(&path, &vec![0x22; len], 0o600);
            let error = read_seed(&path).unwrap_err().to_string();
            assert!(
                error.contains("exactly 32 raw bytes") && error.contains(&len.to_string()),
                "unexpected error for {len} bytes: {error}"
            );
        }
        let good = temp.0.join("seed.bin");
        write_file(&good, &[0x22; 32], 0o600);
        assert_eq!(
            read_seed(&good).unwrap().verifying_key().to_bytes(),
            SigningKey::from_bytes(&[0x22; 32])
                .verifying_key()
                .to_bytes()
        );
    }

    #[test]
    fn collects_payload_files_in_sorted_order_with_modes() {
        let temp = TempDir::new("payload");
        let payload = temp.0.join("payload");
        write_file(
            &payload.join("etc/nixy.conf"),
            b"interval_ms = 1000\n",
            0o644,
        );
        write_file(
            &payload.join("bin/health-check"),
            b"#!/bin/sh\nexit 0\n",
            0o755,
        );
        write_file(
            &payload.join("bin/health-check-fail"),
            b"#!/bin/sh\nexit 1\n",
            0o755,
        );
        let files = collect_payload(&payload).unwrap();
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["bin/health-check", "bin/health-check-fail", "etc/nixy.conf"]
        );
        assert_eq!(files[0].mode, MODE_0755);
        assert_eq!(files[2].mode, MODE_0644);
        assert_eq!(files[0].data, b"#!/bin/sh\nexit 0\n");
    }

    #[test]
    fn rejects_bad_payload_directories() {
        let temp = TempDir::new("payload-errors");
        let empty = temp.0.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(
            collect_payload(&empty)
                .unwrap_err()
                .to_string()
                .contains("no files")
        );

        let not_dir = temp.0.join("file");
        write_file(&not_dir, b"x", 0o644);
        assert!(
            collect_payload(&not_dir)
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );

        let bad_mode = temp.0.join("bad-mode");
        write_file(&bad_mode.join("etc/nixy.conf"), b"x", 0o600);
        assert!(
            collect_payload(&bad_mode)
                .unwrap_err()
                .to_string()
                .contains("mode")
        );

        let link_dir = temp.0.join("link");
        fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(not_dir, link_dir.join("link")).unwrap();
        assert!(
            collect_payload(&link_dir)
                .unwrap_err()
                .to_string()
                .contains("symlink")
        );
    }

    #[test]
    fn parses_model_options_with_default_target() {
        let options = ModelOptions::parse(&[
            "--model",
            "model.json",
            "--eval",
            "model-eval.json",
            "--version",
            "1",
            "--label",
            "temp-ewma-baseline-v1",
            "--key-file",
            "seed.txt",
            "--key-id",
            "1",
            "--out",
            "out.nixyota",
        ])
        .unwrap();
        assert_eq!(options.model, PathBuf::from("model.json"));
        assert_eq!(options.eval, PathBuf::from("model-eval.json"));
        assert_eq!(options.target, "fleet-server");
        assert_eq!(options.version, 1);
        assert_eq!(options.label, "temp-ewma-baseline-v1");
        assert_eq!(options.key_file, PathBuf::from("seed.txt"));
        assert_eq!(options.key_id, 1);
        assert_eq!(options.out, PathBuf::from("out.nixyota"));

        let options = ModelOptions::parse(&[
            "--model",
            "model.json",
            "--eval",
            "model-eval.json",
            "--target",
            "pi-gateway",
            "--version",
            "2",
            "--label",
            "temp-ewma-baseline-v2",
            "--key-file",
            "seed.txt",
            "--key-id",
            "2",
            "--out",
            "out.nixyota",
        ])
        .unwrap();
        assert_eq!(options.target, "pi-gateway");
        assert_eq!(options.version, 2);
        assert_eq!(options.key_id, 2);
    }

    #[test]
    fn rejects_bad_model_options() {
        let base = [
            "--model",
            "model.json",
            "--eval",
            "model-eval.json",
            "--version",
            "1",
            "--label",
            "temp-ewma-baseline-v1",
            "--key-file",
            "seed.txt",
            "--key-id",
            "1",
            "--out",
            "out.nixyota",
        ];

        assert!(ModelOptions::parse(&base[..base.len() - 2]).is_err());
        let eval_index = base.iter().position(|arg| *arg == "--eval").unwrap();
        let mut missing_eval = base.to_vec();
        missing_eval.drain(eval_index..eval_index + 2);
        assert!(
            ModelOptions::parse(&missing_eval)
                .unwrap_err()
                .contains("missing required --eval")
        );
        let model_index = base.iter().position(|arg| *arg == "--model").unwrap();
        let mut missing_model = base.to_vec();
        missing_model.drain(model_index..model_index + 2);
        assert!(
            ModelOptions::parse(&missing_model)
                .unwrap_err()
                .contains("missing required --model")
        );

        let mut unknown = base.to_vec();
        unknown.push("--bogus");
        assert!(
            ModelOptions::parse(&unknown)
                .unwrap_err()
                .contains("unknown model-package argument")
        );

        let mut duplicate = base.to_vec();
        duplicate.extend(["--version", "2"]);
        assert!(
            ModelOptions::parse(&duplicate)
                .unwrap_err()
                .contains("duplicate --version")
        );

        for (flag, value) in [
            ("--version", "0"),
            ("--version", "abc"),
            ("--version", "-1"),
            ("--key-id", "0"),
            ("--key-id", "x"),
        ] {
            let mut args = base.to_vec();
            let index = args.iter().position(|arg| *arg == flag).unwrap();
            args[index + 1] = value;
            assert!(
                ModelOptions::parse(&args).is_err(),
                "expected {flag} {value} to be rejected"
            );
        }
    }
}
