//! Runs one firmware file against two sensor setups and compares what it
//! reports.

use std::{
    error::Error,
    fmt, fs,
    path::{Path, PathBuf},
    process::Command,
};

use device_description::SensorModel;
use serde::{Deserialize, Serialize};

use crate::{firmware, sim_config, slice};

/// Largest difference between the setups, in hundredths of a degree, that
/// still counts as the same reading.
const MAX_DIFFERENCE: i32 = 5;

/// Which part to swap in.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub device: PathBuf,
    pub sensor: SensorModel,
    /// Address of the new part, or `None` for the old one's.
    pub i2c_address: Option<u8>,
}

impl Options {
    /// Parse the arguments after `swap-sensor`.
    pub fn parse(args: &[&str], default_device: &str) -> Result<Self, String> {
        let (mut device, mut sensor, mut i2c_address) = (default_device, None, None);
        for pair in args.chunks(2) {
            let [flag, value] = *pair else {
                return Err(format!("{} requires a value", pair[0]));
            };
            match flag {
                "--device" => device = value,
                "--sensor" => {
                    let model = serde_yaml::from_str(value)
                        .map_err(|error| format!("--sensor: {error}"))?;
                    sensor = Some(model);
                }
                "--i2c-address" => {
                    let digits = value
                        .strip_prefix("0x")
                        .ok_or("--i2c-address: expected 0x..")?;
                    let address = u8::from_str_radix(digits, 16)
                        .map_err(|error| format!("--i2c-address: {value:?}: {error}"))?;
                    i2c_address = Some(address);
                }
                _ => return Err(format!("unknown swap-sensor argument {flag:?}")),
            }
        }
        Ok(Self {
            device: device.into(),
            sensor: sensor.ok_or("missing --sensor")?,
            i2c_address,
        })
    }
}

/// One line that `labwired-node --sweep` wrote.
#[derive(Debug, Clone, Copy, Deserialize)]
struct Sample {
    set_centi_c: i32,
    reported_centi_c: Option<i32>,
    at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    /// The firmware reads the new part, and gets the same values.
    Same,
    /// It reads the new part but gets other values, or misses some.
    Different,
    /// It gets nothing from the new part.
    Unreadable,
}

/// Readings of both setups at one temperature, in hundredths of a degree.
#[derive(Debug, Serialize)]
struct Point {
    set_centi_c: i32,
    original_centi_c: i32,
    original_at_ms: u64,
    replacement_centi_c: Option<i32>,
    replacement_at_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct Comparison {
    device: String,
    original: String,
    replacement: String,
    verdict: Verdict,
    points: Vec<Point>,
}

/// Compare the setups and return whether the firmware works the same on both.
pub fn run(root: &Path, options: &Options) -> Result<bool, Box<dyn Error>> {
    let mut device = firmware::load(root, &options.device)?.device;
    let setup = |sensor: &device_description::Sensor| {
        format!(
            "{} at {:#04x}",
            sensor.model.labwired_type(),
            sensor.i2c_address
        )
    };
    let original = setup(&device.sensor);
    let address = options.i2c_address.unwrap_or(device.sensor.i2c_address);
    device.sensor.swap(options.sensor, address)?;
    let replacement = setup(&device.sensor);
    if original == replacement {
        return Err(format!("the device already has a {original}").into());
    }

    let dir = root.join("target/swap-runs").join(slice::new_run_id()?);
    let dirs = [dir.join("original"), dir.join("replacement")];
    crate::build_device(root, &options.device, &dirs[0], firmware::Profile::Release)?;
    // The replacement gets the very same firmware file. Its description stays
    // too, because that is what the firmware was built for.
    fs::create_dir_all(&dirs[1])?;
    for file in ["firmware.elf", "device.yaml"] {
        fs::copy(dirs[0].join(file), dirs[1].join(file))?;
    }
    let system = sim_config::system_manifest(root, &device, &dirs[1])?;
    fs::write(dirs[1].join("system.yaml"), system)?;

    let comparison = compare(
        device.name,
        original,
        replacement,
        &sweep(root, &dirs[0])?,
        &sweep(root, &dirs[1])?,
    )?;
    let result = dir.join("result.json");
    fs::write(&result, serde_json::to_string_pretty(&comparison)? + "\n")?;
    println!("{comparison}\nSwap result: {}", result.display());
    Ok(comparison.verdict == Verdict::Same)
}

/// Run the setup in `build` through the temperatures.
fn sweep(root: &Path, build: &Path) -> Result<Vec<Sample>, Box<dyn Error>> {
    let out = build.join("readings.jsonl");
    crate::run(
        Command::new(env!("CARGO"))
            .current_dir(root)
            .args([
                "run",
                "--locked",
                "--quiet",
                "-p",
                "labwired-node",
                "--",
                "--build",
            ])
            .arg(build)
            .arg("--sweep")
            .arg(&out),
    )?;
    fs::read_to_string(out)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn compare(
    device: String,
    original: String,
    replacement: String,
    before: &[Sample],
    after: &[Sample],
) -> Result<Comparison, String> {
    let points = before
        .iter()
        .enumerate()
        .map(|(index, old)| {
            // A sweep ends at the first missing reading.
            let new = after
                .get(index)
                .filter(|new| new.reported_centi_c.is_some());
            let original_centi_c = old.reported_centi_c.ok_or_else(|| {
                format!(
                    "{device} reports nothing at {}, before any swap",
                    celsius(old.set_centi_c)
                )
            })?;
            Ok(Point {
                set_centi_c: old.set_centi_c,
                original_centi_c,
                original_at_ms: old.at_ms,
                replacement_centi_c: new.and_then(|new| new.reported_centi_c),
                replacement_at_ms: new.map(|new| new.at_ms),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let same = |point: &Point| {
        point
            .replacement_centi_c
            .is_some_and(|new| (new - point.original_centi_c).abs() <= MAX_DIFFERENCE)
    };
    let verdict = if points
        .iter()
        .all(|point| point.replacement_centi_c.is_none())
    {
        Verdict::Unreadable
    } else if points.iter().all(same) {
        Verdict::Same
    } else {
        Verdict::Different
    };
    Ok(Comparison {
        device,
        original,
        replacement,
        verdict,
        points,
    })
}

fn celsius(centi: i32) -> String {
    format!("{:.2} °C", f64::from(centi) / 100.0)
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            device,
            original,
            replacement,
            ..
        } = self;
        writeln!(
            f,
            "{device}: the same firmware with {original} and with {replacement}\n"
        )?;
        writeln!(
            f,
            "| Sensor set to | {original} | {replacement} | Difference |"
        )?;
        writeln!(f, "| --- | --- | --- | --- |")?;
        for point in &self.points {
            let old = point.original_centi_c;
            let (new, difference) = match point.replacement_centi_c.zip(point.replacement_at_ms) {
                Some((new, at_ms)) => (
                    format!("{} after {at_ms} ms", celsius(new)),
                    celsius(new - old),
                ),
                None => ("no reading".into(), "-".into()),
            };
            writeln!(
                f,
                "| {} | {} after {} ms | {new} | {difference} |",
                celsius(point.set_centi_c),
                celsius(old),
                point.original_at_ms,
            )?;
        }
        writeln!(f)?;
        match self.verdict {
            Verdict::Same => write!(
                f,
                "Same: the firmware reads the {replacement} with no change."
            ),
            Verdict::Different => write!(
                f,
                "Different: readings are missing or more than {} apart.",
                celsius(MAX_DIFFERENCE)
            ),
            Verdict::Unreadable => {
                write!(
                    f,
                    "Unreadable: the firmware reports nothing with the {replacement}."
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(before: [Option<i32>; 2], after: [Option<i32>; 2]) -> Result<Verdict, String> {
        let samples = |values: [Option<i32>; 2]| {
            values.map(|reported_centi_c| Sample {
                set_centi_c: 2000,
                reported_centi_c,
                at_ms: 1000,
            })
        };
        compare(
            "d".into(),
            "bme280 at 0x77".into(),
            "bmp280 at 0x77".into(),
            &samples(before),
            &samples(after),
        )
        .map(|comparison| comparison.verdict)
    }

    #[test]
    fn verdict_tells_same_different_and_unreadable_apart() {
        let before = [Some(1000), Some(2000)];
        assert_eq!(verdict(before, [Some(1005), Some(1995)]), Ok(Verdict::Same));
        assert_eq!(
            verdict(before, [Some(1006), Some(2000)]),
            Ok(Verdict::Different)
        );
        assert_eq!(verdict(before, [Some(1000), None]), Ok(Verdict::Different));
        assert_eq!(verdict(before, [None, None]), Ok(Verdict::Unreadable));
        let sample = Sample {
            set_centi_c: 0,
            reported_centi_c: Some(0),
            at_ms: 1,
        };
        let short = compare(
            String::new(),
            String::new(),
            String::new(),
            &[sample; 2],
            &[sample],
        );
        assert_eq!(short.map(|c| c.verdict), Ok(Verdict::Different));
        assert!(verdict([None, Some(2000)], before).is_err());
    }

    #[test]
    fn arguments_name_the_new_part() {
        let parse =
            |line: &str| Options::parse(&line.split_whitespace().collect::<Vec<_>>(), "r.yaml");
        assert_eq!(
            parse("--sensor bmp280 --i2c-address 0x76"),
            Ok(Options {
                device: "r.yaml".into(),
                sensor: SensorModel::Bmp280,
                i2c_address: Some(0x76),
            })
        );
        for (line, wanted) in [
            ("", "missing --sensor"),
            ("--sensor", "requires a value"),
            ("--sensor sht31", "bmp280"),
            ("--sensor bmp280 --i2c-address 76", "0x"),
            ("--part bmp280", "unknown"),
        ] {
            let error = parse(line).expect_err(line);
            assert!(error.contains(wanted), "{line}: {error}");
        }
    }
}
