//! Runs node firmware in LabWired at real-time speed and connects its UART to
//! the gateway's field link.
//!
//! The firmware, chip and sensor are modeled; the bytes on the field link are
//! the ones the firmware writes to its UART. Lines from the gateway go back
//! into the firmware's receiver.

mod simulation;

use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use device_description::Device;
use simulation::Simulation;

const USAGE: &str = "usage: labwired-node --build <directory> --field-link-out <path> \
    --field-link-in <path>, where build is the output of cargo xtask device-build";
/// Simulated time between exchanges with the field link.
const SLICE: Duration = Duration::from_millis(5);
/// Lag behind real time that is worth a warning.
const LAG_WARNING: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
struct Config {
    /// Directory written by `cargo xtask device-build`.
    build: PathBuf,
    /// Written with what the firmware transmits.
    link_out: PathBuf,
    /// Read for what the firmware receives.
    link_in: PathBuf,
}

fn parse_config(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
    const FLAGS: [&str; 3] = ["--build", "--field-link-out", "--field-link-in"];
    let mut values: [Option<PathBuf>; FLAGS.len()] = Default::default();
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let slot = FLAGS
            .iter()
            .position(|known| *known == flag)
            .ok_or_else(|| format!("unknown argument {flag:?}; {USAGE}"))?;
        let value = args
            .next()
            .ok_or_else(|| format!("{flag} requires a path"))?;
        if values[slot].replace(value.into()).is_some() {
            return Err(format!("{flag} is given twice"));
        }
    }
    let mut take = |slot: usize| {
        values[slot]
            .take()
            .ok_or_else(|| format!("missing {}; {USAGE}", FLAGS[slot]))
    };
    Ok(Config {
        build: take(0)?,
        link_out: take(1)?,
        link_in: take(2)?,
    })
}

/// Read `input` on its own thread, since a FIFO read blocks.
fn spawn_reader(mut input: File) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = [0; 1024];
        while let Ok(read @ 1..) = input.read(&mut buffer) {
            if sender.send(buffer[..read].to_vec()).is_err() {
                return;
            }
        }
    });
    receiver
}

fn open(options: &mut OpenOptions, path: &Path) -> Result<File, String> {
    options
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn run(config: &Config) -> Result<(), Box<dyn Error>> {
    let device = Device::read(&config.build.join("device.yaml"))?;
    let support = device.firmware_support(Path::new("."))?;
    let mut simulation = Simulation::new(
        &config.build.join("system.yaml"),
        &config.build.join("firmware.elf"),
        &device.field_link.peripheral,
        support.core_hz,
    )?;
    let temperature = device.sensor.valid_range.midpoint();
    simulation.set_temperature(temperature)?;

    // Opening a FIFO blocks until the gateway opens its end.
    let mut link_out = open(OpenOptions::new().write(true), &config.link_out)?;
    let link_in = spawn_reader(open(OpenOptions::new().read(true), &config.link_in)?);
    eprintln!(
        "Simulating {} (node {}) at {temperature} C, reporting every {} ms",
        device.name,
        device.node_id,
        device.interval_ms()
    );

    let started = Instant::now();
    let mut lagging = false;
    loop {
        for bytes in link_in.try_iter() {
            simulation.receive(&bytes)?;
        }
        let transmitted = simulation.advance(SLICE)?;
        if !transmitted.is_empty() {
            link_out.write_all(&transmitted)?;
        }
        let (simulated, real) = (simulation.elapsed(), started.elapsed());
        thread::sleep(simulated.saturating_sub(real));
        let lag = real.saturating_sub(simulated);
        if lag > LAG_WARNING && !lagging {
            eprintln!(
                "Simulation is {} ms behind real time; readings will arrive late",
                lag.as_millis()
            );
        }
        lagging = lag > LAG_WARNING;
    }
}

fn main() -> ExitCode {
    let result = parse_config(std::env::args().skip(1))
        .map_err(Into::into)
        .and_then(|config| run(&config));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("labwired-node: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Config, String> {
        parse_config(line.split_whitespace().map(str::to_owned))
    }

    const COMPLETE: &str = "--build b --field-link-out o --field-link-in i";

    #[test]
    fn every_path_is_required_once() {
        let config = parse(COMPLETE).expect("complete arguments parse");
        assert_eq!(config.link_out, Path::new("o"));
        assert_eq!(config.link_in, Path::new("i"));
        for (args, needle) in [
            ("--build b", "missing --field-link-out"),
            ("--build", "requires a path"),
            ("--build b --build c", "given twice"),
            ("--speed 2", "unknown argument"),
        ] {
            let error = parse(args).expect_err(args);
            assert!(error.contains(needle), "{args}: {error}");
        }
    }
}
