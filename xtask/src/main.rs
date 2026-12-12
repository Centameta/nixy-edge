//! Runs Nixy Edge checks that cross the two Cargo workspaces.

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const STEP_NS: u64 = 100_000;
const RC_TARGET: &str = "thumbv7em-none-eabi";
const STM32_TARGET: &str = "thumbv7m-none-eabi";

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

fn check_trace(csv: &str) -> Result<(), Box<dyn Error>> {
    let mut lines = csv.lines();
    if lines.next() != Some("time_ns,rc.v_out") {
        return Err("expected time_ns and rc.v_out columns in the analog trace".into());
    }

    let mut previous = None;
    let mut saw_low = false;
    let mut saw_high = false;
    let mut saw_release = false;
    for (index, line) in lines.enumerate() {
        let (time, volts) = line
            .split_once(',')
            .ok_or_else(|| format!("missing voltage on CSV line {}", index + 2))?;
        let time: u64 = time.parse()?;
        let volts: f64 = volts.parse()?;
        if previous.is_some_and(|last: u64| last.checked_add(STEP_NS) != Some(time)) {
            return Err(
                format!("invalid sample timing at {time} ns: expected {STEP_NS} ns steps").into(),
            );
        }
        if !(-0.01..=3.31).contains(&volts) {
            return Err(format!("out-of-range RC voltage {volts} at {time} ns").into());
        }
        saw_low |= volts <= 0.1;
        saw_release |= saw_high && volts <= 0.1;
        saw_high |= saw_low && volts >= 3.2;
        previous = Some(time);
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

fn check(root: &Path, name: &str, requested: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let labwired = root.join("third_party/labwired");
    let labwired_target = root.join("target/labwired-build");
    let output = output_dir(root, name, requested)?;
    build(root, &labwired, &labwired_target, &["-p", "labwired-cli"])?;

    let circuit = name == "circuit-check";
    let (script, firmware) = if circuit {
        (
            labwired.join("examples/rc-oscilloscope-lab/test.yaml"),
            build_rc_firmware(root)?,
        )
    } else {
        let firmware_target = root.join("target");
        build(
            root,
            root,
            &firmware_target,
            &[
                "-p",
                "stm32-node",
                "--features",
                "firmware",
                "--release",
                "--target",
                STM32_TARGET,
            ],
        )?;
        (
            root.join("bench/stm32-node.test.yaml"),
            firmware_target
                .join(STM32_TARGET)
                .join("release/stm32-node"),
        )
    };

    let mut command = Command::new(
        labwired_target
            .join("debug")
            .join(format!("labwired{}", std::env::consts::EXE_SUFFIX)),
    );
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

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()?;
    match (args.first().and_then(|name| name.to_str()), args.get(1), args.len()) {
        (Some("circuit-web"), None, 1) => build_circuit_web(&root),
        (Some(name @ ("circuit-check" | "firmware-check")), output, 1..=2) => {
            check(&root, name, output.map(PathBuf::as_path))
        }
        _ => Err("usage: cargo xtask <circuit-check|firmware-check> [new-output-directory] or cargo xtask circuit-web".into()),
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
