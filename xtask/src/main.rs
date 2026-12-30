//! Runs Nixy Edge checks that cross the two Cargo workspaces.

mod compare;
mod debug;
mod firmware;
mod mcp;
mod ota;
mod report;
mod run_log;
mod sim_config;
mod slice;
mod swap;
mod swap_part;

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const STEP_NS: u64 = 100_000;
const RC_TARGET: &str = "thumbv7em-none-eabi";
/// Device that firmware checks use when none is given.
const REFERENCE_DEVICE: &str = "devices/stm32-bme280/device.yaml";
const USAGE: &str = "usage: cargo xtask <circuit-check [output] | \
    firmware-check [--device <device.yaml>] [output] | circuit-web | validate-session | \
    device-check <device.yaml> | device-sim-config <device.yaml> --out <directory> | \
    device-build <device.yaml> --out <directory> | run-log-check <run.jsonl> | \
    slice [--clean] [--device <device.yaml>] [--run-id <id>] | \
    slice-report [run ID | --baseline <run directory>] | mcp | ota-package <args> | ota-image <args> | \
    model-package <args> | \
    swap-sensor --sensor <model> [--i2c-address <0x..>] [--device <device.yaml>] | \
    swap-part --part <name> --value <value> [--tolerance <volts>] | \
    debug [--break <file:line>] [--print <expression>] [--stops <n>] [--seconds <n>] \
    [--device <device.yaml>]>, where output is a new directory";

fn build_rc_firmware(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let target_dir = root.join("target/labwired-build");
    build(
        root,
        &root.join("third_party/labwired"),
        &target_dir,
        &[
            "-p",
            "rc-oscilloscope-lab",
            "--release",
            "--target",
            RC_TARGET,
        ],
    )?;
    Ok(target_dir
        .join(RC_TARGET)
        .join("release/rc-oscilloscope-lab"))
}

/// Build LabWired's command-line program and return its path.
fn build_labwired(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let target_dir = root.join("target/labwired-build");
    let labwired = root.join("third_party/labwired");
    build(root, &labwired, &target_dir, &["-p", "labwired-cli"])?;
    Ok(target_dir
        .join("debug")
        .join(format!("labwired{}", std::env::consts::EXE_SUFFIX)))
}

fn build_circuit_web(root: &Path) -> Result<(), Box<dyn Error>> {
    let firmware = build_rc_firmware(root)?;
    let dist = root.join("target/circuit-web");
    run(Command::new("trunk")
        .current_dir(root.join("apps/dashboard"))
        .env("NIXY_RC_FIRMWARE", firmware)
        .args([
            "build",
            "--release",
            "--locked",
            "--public-url",
            "./",
            "--dist",
        ])
        .arg(&dist)
        .arg("circuit-lab.html"))?;
    println!("Circuit Lab built at {}", dist.display());
    Ok(())
}

/// Read an analog trace: times in nanoseconds, evenly spaced, and voltages.
fn trace_samples(csv: &str) -> Result<Vec<(u64, f64)>, Box<dyn Error>> {
    let mut lines = csv.lines();
    if lines.next() != Some("time_ns,rc.v_out") {
        return Err("expected time_ns and rc.v_out columns in the analog trace".into());
    }

    let mut samples: Vec<(u64, f64)> = Vec::new();
    for (index, line) in lines.enumerate() {
        let (time, volts) = line
            .split_once(',')
            .ok_or_else(|| format!("missing voltage on CSV line {}", index + 2))?;
        let time: u64 = time.parse()?;
        let volts: f64 = volts.parse()?;
        let previous = samples.last().map(|(time, _)| *time);
        if previous.is_some_and(|last| last.checked_add(STEP_NS) != Some(time)) {
            return Err(
                format!("invalid sample timing at {time} ns: expected {STEP_NS} ns steps").into(),
            );
        }
        if !(-0.01..=3.31).contains(&volts) {
            return Err(format!("out-of-range RC voltage {volts} at {time} ns").into());
        }
        samples.push((time, volts));
    }
    Ok(samples)
}

fn check_trace(csv: &str) -> Result<(), Box<dyn Error>> {
    let mut saw_low = false;
    let mut saw_high = false;
    let mut saw_release = false;
    for (_, volts) in trace_samples(csv)? {
        saw_low |= volts <= 0.1;
        saw_release |= saw_high && volts <= 0.1;
        saw_high |= saw_low && volts >= 3.2;
    }

    if !saw_release {
        return Err("trace did not show an ordered low, charged, and discharged output".into());
    }
    Ok(())
}

fn run(command: &mut Command) -> Result<(), Box<dyn Error>> {
    let status = command
        .status()
        .map_err(|error| format!("{command:?}: {error}"))?;
    if !status.success() {
        return Err(format!("{command:?} failed ({status})").into());
    }
    Ok(())
}

fn build(
    root: &Path,
    workspace: &Path,
    target_dir: &Path,
    args: &[&str],
) -> Result<(), Box<dyn Error>> {
    run(Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["build", "--locked", "--manifest-path"])
        .arg(workspace.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target_dir)
        .args(args))
}

fn output_dir(
    root: &Path,
    check: &str,
    requested: Option<&Path>,
) -> Result<PathBuf, Box<dyn Error>> {
    let path = if let Some(path) = requested {
        std::path::absolute(path)?
    } else {
        let runs = root.join("target/simulation-runs");
        fs::create_dir_all(&runs)?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        runs.join(format!("{check}-{timestamp}-{}", std::process::id()))
    };
    fs::create_dir(&path)?;
    Ok(path)
}

fn check(
    root: &Path,
    name: &str,
    requested: Option<&Path>,
    device: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let generated = device.is_some();
    let device = device.map_or_else(|| root.join(REFERENCE_DEVICE), Path::to_path_buf);
    let labwired = root.join("third_party/labwired");
    let output = output_dir(root, name, requested)?;
    let program = build_labwired(root)?;

    let circuit = name == "circuit-check";
    let (script, firmware) = if circuit {
        (
            labwired.join("examples/rc-oscilloscope-lab/test.yaml"),
            build_rc_firmware(root)?,
        )
    } else {
        let device = firmware::load(root, &device)?;
        let firmware = firmware::build(root, &device, firmware::Profile::Release)?;
        let script = if generated {
            sim_config::write(root, &device, &output.join("sim-config"))?
        } else {
            root.join("bench/stm32-node.test.yaml")
        };
        (script, firmware)
    };

    let mut command = Command::new(program);
    command
        .current_dir(root)
        .args(["test", "--script"])
        .arg(script)
        .arg("--firmware")
        .arg(firmware)
        .args(["--no-uart-stdout", "--output-dir"])
        .arg(&output);
    let trace = output.join("waveform.csv");
    if circuit {
        command.arg("--analog-trace").arg(&trace);
    }
    run(&mut command)?;
    if circuit {
        check_trace(&fs::read_to_string(trace)?)?;
    }
    println!("{name} passed; artifacts: {}", output.display());
    Ok(())
}

#[derive(Debug)]
enum SessionKind {
    Terminal,
    File,
    Run,
    Trace,
    Fidelity,
}

impl SessionKind {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "terminal" => Some(Self::Terminal),
            "file" => Some(Self::File),
            "run" => Some(Self::Run),
            "trace" => Some(Self::Trace),
            "fidelity" => Some(Self::Fidelity),
            _ => None,
        }
    }
}

fn validate_session(root: &Path) -> Result<(), Box<dyn Error>> {
    let fixture = root.join("examples/playground/rc-oscilloscope-lab/session.jsonl");
    let content = fs::read_to_string(&fixture)?;

    let mut prev_seq: Option<u64> = None;
    let mut run_ids = std::collections::HashSet::new();
    let mut file_paths = std::collections::HashSet::new();

    for (line_num, line) in content.lines().enumerate() {
        let line_num = line_num + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let record: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| format!("line {line_num}: invalid JSON: {e}"))?;

        // Check schema_version
        let schema_version = record
            .get("schema_version")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("line {line_num}: missing schema_version"))?;
        if schema_version != "1.0" {
            return Err(format!(
                "line {line_num}: schema_version must be \"1.0\", got \"{schema_version}\""
            )
            .into());
        }

        // Check seq
        let seq = record
            .get("seq")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| format!("line {line_num}: missing or invalid seq"))?;
        if let Some(prev) = prev_seq
            && seq <= prev
        {
            return Err(
                format!("line {line_num}: seq {seq} not greater than previous {prev}").into(),
            );
        }
        prev_seq = Some(seq);

        // Check kind
        let kind_str = record
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("line {line_num}: missing kind"))?;
        let kind = SessionKind::from_str(kind_str)
            .ok_or_else(|| format!("line {line_num}: unknown kind \"{kind_str}\""))?;

        // Validate fields per kind
        match kind {
            SessionKind::Terminal => {
                record
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: terminal missing text"))?;
            }
            SessionKind::File => {
                let path = record
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: file missing path"))?;
                record
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: file missing content"))?;
                file_paths.insert(path.to_string());
            }
            SessionKind::Run => {
                let run_id = record
                    .get("run_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: run missing run_id"))?;
                record
                    .get("system")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: run missing system"))?;
                record
                    .get("firmware")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: run missing firmware"))?;
                record
                    .get("status")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: run missing status"))?;
                record
                    .get("stop_reason")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: run missing stop_reason"))?;
                run_ids.insert(run_id.to_string());
            }
            SessionKind::Trace => {
                let run_id = record
                    .get("run_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: trace missing run_id"))?;
                if !run_ids.contains(run_id) {
                    return Err(format!(
                        "line {line_num}: trace references unknown run_id \"{run_id}\""
                    )
                    .into());
                }
                record
                    .get("format")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: trace missing format"))?;
                let columns = record
                    .get("columns")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| format!("line {line_num}: trace missing columns array"))?;
                if columns.is_empty() {
                    return Err(format!("line {line_num}: trace columns cannot be empty").into());
                }
                record
                    .get("data")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: trace missing data"))?;
            }
            SessionKind::Fidelity => {
                let run_id = record
                    .get("run_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("line {line_num}: fidelity missing run_id"))?;
                if !run_ids.contains(run_id) {
                    return Err(format!(
                        "line {line_num}: fidelity references unknown run_id \"{run_id}\""
                    )
                    .into());
                }
                let gaps = record
                    .get("gaps")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| format!("line {line_num}: fidelity missing gaps array"))?;
                for (gap_idx, gap) in gaps.iter().enumerate() {
                    gap.get("kind").and_then(|v| v.as_str()).ok_or_else(|| {
                        format!("line {line_num}: fidelity gap {gap_idx} missing kind")
                    })?;
                    gap.get("detail").and_then(|v| v.as_str()).ok_or_else(|| {
                        format!("line {line_num}: fidelity gap {gap_idx} missing detail")
                    })?;
                    // pc and address are optional
                }
            }
        }
    }

    // Must have at least one file record with chip and system
    if !file_paths.contains("board/chip.yaml") {
        return Err("fixture missing board/chip.yaml file record".into());
    }
    if !file_paths.contains("board/system.yaml") {
        return Err("fixture missing board/system.yaml file record".into());
    }

    // Must have at least one run record
    if run_ids.is_empty() {
        return Err("fixture missing run record".into());
    }

    println!(
        "session.jsonl validation passed ({} lines)",
        content.lines().count()
    );
    Ok(())
}

/// Write everything `labwired-node` needs to run a device into `out`.
fn build_device(
    root: &Path,
    description: &Path,
    out: &Path,
    profile: firmware::Profile,
) -> Result<(), Box<dyn Error>> {
    let firmware = firmware::load(root, description)?;
    fs::create_dir_all(out)?;
    let out = out.canonicalize()?;
    fs::copy(
        firmware::build(root, &firmware, profile)?,
        out.join("firmware.elf"),
    )?;
    let system = sim_config::system_manifest(root, &firmware.device, &out)?;
    fs::write(out.join("system.yaml"), system)?;
    fs::copy(description, out.join("device.yaml"))?;
    println!("device-build passed: {}", out.display());
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()?;
    match args.as_slice() {
        ["circuit-web"] => build_circuit_web(&root),
        ["firmware-check", "--device", device] => {
            check(&root, "firmware-check", None, Some(Path::new(device)))
        }
        ["firmware-check", "--device", device, output] => check(
            &root,
            "firmware-check",
            Some(Path::new(output)),
            Some(Path::new(device)),
        ),
        [name @ ("circuit-check" | "firmware-check")] => check(&root, name, None, None),
        [name @ ("circuit-check" | "firmware-check"), output] if !output.starts_with("--") => {
            check(&root, name, Some(Path::new(output)), None)
        }
        ["validate-session"] => validate_session(&root),
        ["device-check", path] => {
            let device = firmware::load(&root, Path::new(path))?;
            println!("device-check passed: {}", device.device);
            Ok(())
        }
        ["device-sim-config", path, "--out", out] => {
            let device = firmware::load(&root, Path::new(path))?;
            let script = sim_config::write(&root, &device, Path::new(out))?;
            println!("LabWired test script: {}", script.display());
            Ok(())
        }
        ["device-build", path, "--out", out] => build_device(
            &root,
            Path::new(path),
            Path::new(out),
            firmware::Profile::Release,
        ),
        ["run-log-check", path] => {
            let steps = run_log::check(Path::new(path))?;
            println!("run-log-check passed: {} steps", steps.len());
            Ok(())
        }
        ["slice-report"] => {
            let run_id = slice::latest_run(&root)?.ok_or("no slice has run yet")?;
            report::print(&root, &run_id, None)
        }
        ["slice-report", "--baseline", baseline] => {
            let run_id = slice::latest_run(&root)?.ok_or("no slice has run yet")?;
            report::print(&root, &run_id, Some(Path::new(baseline)))
        }
        ["slice-report", run_id] => report::print(&root, run_id, None),
        ["swap-sensor", args @ ..] => {
            let reference = root.join(REFERENCE_DEVICE);
            let options = swap::Options::parse(args, &reference.to_string_lossy())
                .map_err(|error| format!("{error}; {USAGE}"))?;
            if !swap::run(&root, &options)? {
                return Err("the firmware does not work the same with the new sensor".into());
            }
            Ok(())
        }
        ["debug", args @ ..] => {
            let reference = root.join(REFERENCE_DEVICE);
            let options = debug::Options::parse(args, &reference.to_string_lossy())
                .map_err(|error| format!("{error}; {USAGE}"))?;
            let Some(report) = debug::run(&root, &options)? else {
                return Ok(());
            };
            println!("{report:#}");
            if report["status"] != "stopped" {
                return Err("the firmware did not stop where asked".into());
            }
            Ok(())
        }
        ["swap-part", args @ ..] => {
            let options =
                swap_part::Options::parse(args).map_err(|error| format!("{error}; {USAGE}"))?;
            if !swap_part::run(&root, &options)? {
                return Err("the new part changes the circuit too much".into());
            }
            Ok(())
        }
        ["mcp"] => mcp::serve(&root),
        ["ota-package", args @ ..] => ota::package(args),
        ["ota-image", args @ ..] => ota::image(args),
        ["model-package", args @ ..] => ota::model_package(args),
        ["slice", args @ ..] => {
            let reference = root.join(REFERENCE_DEVICE);
            let options = slice::Options::parse(args, &reference.to_string_lossy())
                .map_err(|error| format!("{error}; {USAGE}"))?;
            if !slice::run(&root, &options)? {
                return Err("slice failed".into());
            }
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_trace_is_not_a_charge_and_discharge() {
        assert!(check_trace("time_ns,rc.v_out\n0,0\n100000,0\n200000,0\n").is_err());
    }

    #[test]
    fn rejects_a_trace_with_missing_simulation_steps() {
        assert!(check_trace("time_ns,rc.v_out\n0,0\n200000,3.3\n300000,0\n").is_err());
    }
}
