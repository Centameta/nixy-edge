//! Changes one resistor or capacitor in the RC reference circuit and compares
//! the voltage that the same firmware then sees.

use std::{
    error::Error,
    fmt, fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
};

use serde::Serialize;
use serde_yaml::Value;

use crate::{slice, trace_samples};

/// Largest voltage difference that passes when none is given. A part that is
/// 5 % off stays below it.
const DEFAULT_TOLERANCE_V: f64 = 0.1;
const EXAMPLE: &str = "examples/rc-oscilloscope-lab";

/// Which part to change.
#[derive(Debug, PartialEq)]
pub struct Options {
    /// Name in the netlist, such as `R1`.
    pub part: String,
    /// New value as the netlist writes it, such as `10.5k`.
    pub value: String,
    pub tolerance_v: f64,
}

impl Options {
    /// Parse the arguments after `swap-part`.
    pub fn parse(args: &[&str]) -> Result<Self, String> {
        let (mut part, mut new_value, mut tolerance_v) = (None, None, DEFAULT_TOLERANCE_V);
        for pair in args.chunks(2) {
            let [flag, value] = *pair else {
                return Err(format!("{} requires a value", pair[0]));
            };
            match flag {
                "--part" => part = Some(value.to_owned()),
                "--value" => {
                    quantity(value)?;
                    new_value = Some(value.to_owned());
                }
                "--tolerance" => {
                    tolerance_v = value
                        .parse()
                        .ok()
                        .filter(|volts: &f64| volts.is_finite() && *volts > 0.0)
                        .ok_or_else(|| {
                            format!("--tolerance: {value:?} is not a voltage above 0")
                        })?;
                }
                _ => return Err(format!("unknown swap-part argument {flag:?}")),
            }
        }
        Ok(Self {
            part: part.ok_or("missing --part")?,
            value: new_value.ok_or("missing --value")?,
            tolerance_v,
        })
    }
}

/// Read a value as SPICE writes it: a number and an optional scale.
fn quantity(text: &str) -> Result<f64, String> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let scale = match text[digits.len()..].to_ascii_lowercase().as_str() {
        "p" => 1e-12,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "" => 1.0,
        "k" => 1e3,
        "meg" => 1e6,
        _ => {
            return Err(format!(
                "{text:?}: expected p, n, u, m, k or meg after the number"
            ));
        }
    };
    digits
        .parse::<f64>()
        .ok()
        .map(|number| number * scale)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| format!("{text:?} is not a value above 0"))
}

/// Replace the value of `part` and return the new netlist and the old value.
fn replace(netlist: &str, part: &str, value: &str) -> Result<(String, String), String> {
    let mut old = None;
    let mut parts = Vec::new();
    let lines: Vec<String> = netlist
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [name, a, b, current] = fields[..] else {
                return line.to_owned();
            };
            if !name.starts_with(['R', 'C']) {
                return line.to_owned();
            }
            parts.push(name);
            if !name.eq_ignore_ascii_case(part) {
                return line.to_owned();
            }
            old = Some(current.to_owned());
            format!("{name} {a} {b} {value}")
        })
        .collect();
    let old = old.ok_or_else(|| {
        format!(
            "the circuit has no resistor or capacitor {part:?}; expected one of {}",
            parts.join(", ")
        )
    })?;
    Ok((lines.join("\n") + "\n", old))
}

/// What one circuit did.
struct Outcome {
    volts: Vec<(u64, f64)>,
    /// Time constants that the firmware measured, in microseconds.
    measured_us: Vec<u32>,
    /// Whether the firmware found every charge curve right.
    accepted: bool,
}

#[derive(Debug, Serialize)]
struct Comparison {
    part: String,
    original: String,
    replacement: String,
    tolerance_v: f64,
    largest_difference_v: f64,
    largest_difference_at_ns: u64,
    original_measured_us: Vec<u32>,
    replacement_measured_us: Vec<u32>,
    firmware_accepts: bool,
    passed: bool,
}

/// Compare the circuits and return whether the new part is close enough.
pub fn run(root: &Path, options: &Options) -> Result<bool, Box<dyn Error>> {
    let labwired = root.join("third_party/labwired");
    let example = labwired.join(EXAMPLE);
    let system: Value = serde_yaml::from_str(&fs::read_to_string(example.join("system.yaml"))?)?;
    let netlist = system["cosim_models"][0]["config"]["netlist_text"]
        .as_str()
        .ok_or("the RC example has no netlist")?;
    let (changed, original) = replace(netlist, &options.part, &options.value)?;
    if quantity(&original)? == quantity(&options.value)? {
        return Err(format!("{} already is {original}", options.part).into());
    }

    let firmware = crate::build_rc_firmware(root)?;
    let program = crate::build_labwired(root)?;
    let dir = root.join("target/swap-runs").join(slice::new_run_id()?);
    let chip = example.join(
        system["chip"]
            .as_str()
            .ok_or("the RC example has no chip")?,
    );
    let prepare = |name: &str, netlist: &str| -> Result<PathBuf, Box<dyn Error>> {
        let dir = dir.join(name);
        fs::create_dir_all(&dir)?;
        let mut system = system.clone();
        system["chip"] = chip.to_string_lossy().into();
        system["cosim_models"][0]["config"]["netlist_text"] = netlist.into();
        fs::write(dir.join("system.yaml"), serde_yaml::to_string(&system)?)?;
        // The example's own script requires the original time constant.
        let script = serde_json::json!({
            "schema_version": "1.2",
            "inputs": {"firmware": firmware, "system": "./system.yaml"},
            "limits": {"max_steps": 4_000_000},
            "assertions": [
                {"uart_contains": "rc_shape="},
                {"expected_stop_reason": "max_steps"},
            ],
        });
        fs::write(dir.join("test.yaml"), serde_yaml::to_string(&script)?)?;
        Ok(dir)
    };
    let dirs = [
        prepare("original", netlist)?,
        prepare("replacement", &changed)?,
    ];
    let [first, second] = thread::scope(|scope| {
        dirs.each_ref()
            .map(|dir| scope.spawn(|| simulate(&program, dir).map_err(|error| error.to_string())))
            .map(|run| run.join().unwrap_or_else(|_| Err("the run stopped".into())))
    });
    let comparison = compare(options, original, &first?, &second?)?;
    let result = dir.join("result.json");
    fs::write(&result, serde_json::to_string_pretty(&comparison)? + "\n")?;
    println!("{comparison}\nSwap result: {}", result.display());
    Ok(comparison.passed)
}

/// Run the firmware with the circuit in `dir`.
fn simulate(program: &Path, dir: &Path) -> Result<Outcome, Box<dyn Error>> {
    let waveform = dir.join("waveform.csv");
    let output = Command::new(program)
        .args(["test", "--script"])
        .arg(dir.join("test.yaml"))
        .args(["--no-uart-stdout", "--output-dir"])
        .arg(dir.join("run"))
        .arg("--analog-trace")
        .arg(&waveform)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "{} failed:\n{}{}",
            dir.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let uart = fs::read(dir.join("run/uart.log"))?;
    let uart = String::from_utf8_lossy(&uart);
    let after = |label| {
        uart.lines()
            .filter_map(move |line| line.trim().split_once(label))
    };
    Ok(Outcome {
        volts: trace_samples(&fs::read_to_string(waveform)?)?,
        measured_us: after("tau_us=")
            .filter_map(|(_, value)| value.parse().ok())
            .collect(),
        accepted: after("rc_shape=").all(|(_, value)| value == "ok"),
    })
}

fn compare(
    options: &Options,
    original: String,
    first: &Outcome,
    second: &Outcome,
) -> Result<Comparison, String> {
    let times = |outcome: &Outcome| outcome.volts.iter().map(|(at, _)| *at).collect::<Vec<_>>();
    if times(first) != times(second) {
        return Err("the two waveforms were not sampled at the same times".into());
    }
    let (at, largest) = first
        .volts
        .iter()
        .zip(&second.volts)
        .map(|((at, old), (_, new))| (*at, (old - new).abs()))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .ok_or("the waveforms are empty")?;
    Ok(Comparison {
        part: options.part.clone(),
        original,
        replacement: options.value.clone(),
        tolerance_v: options.tolerance_v,
        largest_difference_v: largest,
        largest_difference_at_ns: at,
        original_measured_us: first.measured_us.clone(),
        replacement_measured_us: second.measured_us.clone(),
        firmware_accepts: second.accepted,
        passed: largest <= options.tolerance_v && second.accepted,
    })
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{}: {} -> {}",
            self.part, self.original, self.replacement
        )?;
        #[expect(clippy::cast_precision_loss, reason = "a run lasts milliseconds")]
        let at_ms = self.largest_difference_at_ns as f64 / 1e6;
        writeln!(
            f,
            "Largest difference: {:.3} V at {at_ms:.1} ms, tolerance {} V",
            self.largest_difference_v, self.tolerance_v
        )?;
        writeln!(
            f,
            "Time constant that the firmware measured, in us: {:?} -> {:?}",
            self.original_measured_us, self.replacement_measured_us
        )?;
        let verdict = match (self.passed, self.firmware_accepts) {
            (true, _) => "Close enough: within the tolerance, and the firmware accepts the curve",
            (false, true) => "Too different: beyond the tolerance",
            (false, false) => "Too different: the firmware rejects the curve",
        };
        f.write_str(verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NETLIST: &str = "Vgpio in 0 dc 0\nR1 in out 10k\nC1 out 0 100n\n";

    fn options() -> Options {
        Options::parse(&["--part", "R1", "--value", "22k"]).expect("valid arguments")
    }

    fn outcome(volts: &[f64], accepted: bool) -> Outcome {
        Outcome {
            volts: (0..).zip(volts.iter().copied()).collect(),
            measured_us: vec![998],
            accepted,
        }
    }

    #[test]
    fn values_read_as_spice_writes_them() {
        for (text, value) in [
            ("10k", 1e4),
            ("4.7meg", 4.7e6),
            ("100N", 1e-7),
            ("33", 33.0),
        ] {
            let read = quantity(text).expect(text);
            assert!((read / value - 1.0).abs() < 1e-12, "{text}: {read}");
        }
        for text in ["", "k", "-1k", "0", "10kohm", "1e999", "10 k", "nan"] {
            assert!(quantity(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn one_part_changes_and_unknown_ones_are_named() {
        let (changed, old) = replace(NETLIST, "c1", "220n").expect("C1 exists");
        assert_eq!(changed, "Vgpio in 0 dc 0\nR1 in out 10k\nC1 out 0 220n\n");
        assert_eq!(old, "100n");
        for part in ["R2", "Vgpio"] {
            let error = replace(NETLIST, part, "1k").expect_err(part);
            assert!(error.contains("R1, C1"), "{error}");
        }
    }

    #[test]
    fn the_largest_difference_and_the_firmware_decide() {
        let first = outcome(&[0.0, 1.0, 2.0], true);
        let compared = |second: &Outcome| compare(&options(), "10k".into(), &first, second);
        let near = compared(&outcome(&[0.0, 1.05, 2.0], true)).expect("same times");
        assert!(near.passed);
        assert_eq!(near.largest_difference_at_ns, 1);
        assert!(
            !compared(&outcome(&[0.0, 1.0, 2.2], true))
                .expect("same times")
                .passed
        );
        assert!(
            !compared(&outcome(&[0.0, 1.0, 2.0], false))
                .expect("same times")
                .passed
        );
        assert!(compared(&outcome(&[0.0], true)).is_err());
    }

    #[test]
    fn bad_arguments_are_rejected() {
        for args in [
            &["--part", "R1"][..],
            &["--value", "1k"],
            &["--part", "R1", "--value"],
            &["--part", "R1", "--value", "big"],
            &["--part", "R1", "--value", "1k", "--tolerance", "0"],
            &["--part", "R1", "--value", "1k", "--speed", "1"],
        ] {
            assert!(Options::parse(args).is_err(), "{args:?}");
        }
    }
}
