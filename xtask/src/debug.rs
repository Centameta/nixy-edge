//! Stops the simulated node firmware at a source line and reads its variables,
//! with GDB connected to LabWired's debug server.

use std::{
    error::Error,
    fs,
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use serde_json::{Value, json};

use crate::{firmware, slice};

/// Longest that the firmware may run without reaching a breakpoint.
pub const MAX_SECONDS: u64 = 40;
/// Most stops that one report holds.
pub const MAX_STOPS: u64 = 20;
/// GDB builds to look for. A plain `gdb` often knows only the host's processor.
const DEBUGGERS: [&str; 3] = ["gdb-multiarch", "arm-none-eabi-gdb", "gdb"];
const SCRIPT: &str = include_str!("debug.py");

/// What to stop at and what to show there.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub device: PathBuf,
    /// Places as GDB writes them, such as `main.rs:224`.
    pub breakpoints: Vec<String>,
    /// Rust expressions to evaluate at every stop.
    pub expressions: Vec<String>,
    /// How many times to stop.
    pub stops: u64,
    /// How long to run before giving up.
    pub seconds: u64,
}

impl Options {
    /// Debug `device`, stopping once, with nothing to stop at yet.
    pub fn new(device: impl Into<PathBuf>) -> Self {
        Self {
            device: device.into(),
            breakpoints: Vec::new(),
            expressions: Vec::new(),
            stops: 1,
            seconds: 20,
        }
    }

    /// Parse the arguments after `debug`.
    pub fn parse(args: &[&str], default_device: &str) -> Result<Self, String> {
        let mut options = Self::new(default_device);
        for pair in args.chunks(2) {
            let [flag, value] = *pair else {
                return Err(format!("{} requires a value", pair[0]));
            };
            let number = || {
                value
                    .parse()
                    .map_err(|error| format!("{flag}: {value:?}: {error}"))
            };
            match flag {
                "--device" => options.device = value.into(),
                "--break" => options.breakpoints.push(value.into()),
                "--print" => options.expressions.push(value.into()),
                "--stops" => options.stops = number()?,
                "--seconds" => options.seconds = number()?,
                _ => return Err(format!("unknown debug argument {flag:?}")),
            }
        }
        options.check()?;
        Ok(options)
    }

    /// The arguments that [`Self::parse`] reads these options from.
    pub fn arguments(&self) -> Vec<String> {
        let mut arguments = vec!["--device".into(), self.device.display().to_string()];
        for (flag, values) in [
            ("--break", &self.breakpoints),
            ("--print", &self.expressions),
        ] {
            for value in values {
                arguments.extend([flag.into(), value.clone()]);
            }
        }
        arguments.extend(["--stops".into(), self.stops.to_string()]);
        arguments.extend(["--seconds".into(), self.seconds.to_string()]);
        arguments
    }

    /// Reject what the report cannot hold and what would reach beyond the
    /// firmware.
    pub fn check(&self) -> Result<(), String> {
        for (name, value, most) in [
            ("stops", self.stops, MAX_STOPS),
            ("seconds", self.seconds, MAX_SECONDS),
        ] {
            if !(1..=most).contains(&value) {
                return Err(format!("{name} must be from 1 to {most}"));
            }
        }
        for text in self.breakpoints.iter().chain(&self.expressions) {
            // GDB's own functions, such as $_shell, act on this computer.
            if text.trim().is_empty() || text.contains("$_") || text.contains(char::is_control) {
                return Err(format!(
                    "not a place or expression in the firmware: {text:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Ends the simulation when the debugger is done with it.
struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        // It has usually ended by itself, when GDB disconnected.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Build the firmware with debug information and let GDB run it.
///
/// Returns GDB's report, or `None` without breakpoints: then this prints how to
/// connect and waits for that session to end.
pub fn run(root: &Path, options: &Options) -> Result<Option<Value>, Box<dyn Error>> {
    let dir = root.join("target/debug-runs").join(slice::new_run_id()?);
    let build = dir.join("device");
    crate::build_device(root, &options.device, &build, firmware::Profile::Debuggable)?;
    crate::run(Command::new(env!("CARGO")).current_dir(root).args([
        "build",
        "--locked",
        "-p",
        "labwired-node",
    ]))?;
    let elf = build.join("firmware.elf");
    let debugger = if options.breakpoints.is_empty() {
        None
    } else {
        Some(debugger()?)
    };

    let mut node = Node(
        Command::new(root.join(slice::debug_binary("labwired-node")))
            .arg("--build")
            .arg(&build)
            .args(["--gdb", "0"])
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut address = String::new();
    let output = node.0.stdout.take().ok_or("no output from labwired-node")?;
    BufReader::new(output).read_line(&mut address)?;
    let address = address.trim();
    if address.is_empty() {
        return Err("the simulation ended before GDB could connect".into());
    }

    let Some(debugger) = debugger else {
        println!(
            "The firmware waits at reset. Connect with:\n  \
             gdb-multiarch {} -ex 'target remote {address}'",
            elf.display()
        );
        node.0.wait()?;
        return Ok(None);
    };

    let script = dir.join("debug.py");
    fs::write(&script, SCRIPT)?;
    let report = dir.join("report.json");
    let request = json!({
        "root": root,
        "breakpoints": options.breakpoints,
        "expressions": options.expressions,
        "stops": options.stops,
        "seconds": options.seconds,
    });
    let output = Command::new(debugger)
        .args(["-nx", "-batch", "-ex", "set pagination off", "-ex"])
        .arg(format!("target remote {address}"))
        .arg("-x")
        .arg(&script)
        .arg(&elf)
        .env("NIXY_DEBUG_REQUEST", request.to_string())
        .env("NIXY_DEBUG_REPORT", &report)
        .stdin(Stdio::null())
        .output()?;
    let written = fs::read_to_string(&report).unwrap_or_default();
    let mut result: Value = serde_json::from_str(&written).map_err(|_| {
        format!(
            "GDB gave no report: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })?;
    result["report"] = json!(report);
    fs::write(&report, format!("{result:#}\n"))?;
    Ok(Some(result))
}

/// Find a GDB that knows ARM processors and can run scripts.
fn debugger() -> Result<&'static str, String> {
    DEBUGGERS
        .into_iter()
        .find(|name| {
            Command::new(name)
                .args(["-nx", "-batch", "-ex", "set architecture armv7"])
                .args(["-ex", "python print('ready')"])
                .output()
                .is_ok_and(|output| {
                    String::from_utf8_lossy(&output.stdout).contains("ready")
                        && !String::from_utf8_lossy(&output.stderr).contains("Undefined item")
                })
        })
        .ok_or_else(|| {
            format!(
                "no GDB for ARM with Python found (tried {}); on Ubuntu, install gdb-multiarch",
                DEBUGGERS.join(", ")
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_choose_places_and_expressions() {
        let options = Options::parse(
            &[
                "--break",
                "main.rs:1",
                "--print",
                "a",
                "--print",
                "b.c",
                "--stops",
                "2",
            ],
            "default.yaml",
        )
        .expect("valid arguments");
        assert_eq!(options.device, Path::new("default.yaml"));
        assert_eq!(options.breakpoints, ["main.rs:1"]);
        assert_eq!(options.expressions, ["a", "b.c"]);
        assert_eq!((options.stops, options.seconds), (2, 20));

        let arguments = options.arguments();
        let arguments: Vec<_> = arguments.iter().map(String::as_str).collect();
        assert_eq!(Options::parse(&arguments, "other.yaml"), Ok(options));
    }

    #[test]
    fn bad_arguments_are_rejected() {
        for args in [
            &["--break"][..],
            &["--stops", "0"],
            &["--stops", "21"],
            &["--seconds", "41"],
            &["--speed", "1"],
            &["--print", ""],
            &["--print", "$_shell(\"id\")"],
            &["--break", "main.rs:1 if $_shell(\"id\")"],
            &["--break", "main.rs:1\nshell id"],
        ] {
            assert!(Options::parse(args, "device.yaml").is_err(), "{args:?}");
        }
    }
}
