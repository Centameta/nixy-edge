//! Runs and verifies the headless Circuit Lab RC reference scenario.

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const REVISION: &str = "4b5288d0466054f46aeeaee12242a4014f073edb";
const STEP_NS: u64 = 100_000;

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

fn run(checkout: &Path, output: &Path) -> Result<(), Box<dyn Error>> {
    let revision = Command::new("git")
        .current_dir(checkout)
        .args(["rev-parse", "HEAD"])
        .output()?;
    if !revision.status.success() {
        return Err(format!(
            "could not read LabWired revision: {}",
            String::from_utf8_lossy(&revision.stderr)
        )
        .into());
    }
    let actual = str::from_utf8(&revision.stdout)?.trim();
    if actual != REVISION {
        return Err(format!("expected LabWired revision {REVISION}, found {actual}").into());
    }

    fs::create_dir(output)?;
    let trace = output.join("waveform.csv");
    let status = Command::new(checkout.join("target/debug/labwired"))
        .arg("test")
        .arg("--script")
        .arg(checkout.join("examples/rc-oscilloscope-lab/test.yaml"))
        .arg("--no-uart-stdout")
        .arg("--output-dir")
        .arg(output)
        .arg("--analog-trace")
        .arg(&trace)
        .status()?;
    if !status.success() {
        return Err(format!(
            "LabWired RC scenario failed ({status}); see {}",
            output.display()
        )
        .into());
    }
    check_trace(&fs::read_to_string(&trace)?)?;
    println!(
        "Circuit Lab reference passed; artifacts: {}",
        output.display()
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [checkout, output] = args.as_slice() else {
        return Err("usage: circuit-lab-check <labwired-checkout> <new-output-directory>".into());
    };
    run(&checkout.canonicalize()?, output)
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
