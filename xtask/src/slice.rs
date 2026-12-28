//! Runs the simulated slice from a device description to its checks, and
//! records what happened.

use std::{
    error::Error,
    fs::{self, File},
    io::Write as _,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Command,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

use crate::run_log::{self, Actor, Outcome, Step};

/// Zenoh router ports that `bench/*.json5` use; free when no chain is running.
const CHAIN_PORTS: [u16; 2] = [17447, 17448];
/// Actor for a run that names no agent. Check 8 needs a named one.
const DEFAULT_ACTOR: [&str; 2] = ["xtask-slice", "unassigned"];
/// Packages built from this repository that take part in the chain.
const HOST_PACKAGES: [&str; 8] = [
    "device-description",
    "edge-gateway",
    "fleet-server",
    "labwired-node",
    "node-faults",
    "node-sim",
    "storage",
    "wire-protocol",
];

/// What a slice run covers.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    /// Device description, relative to the working directory or absolute.
    pub device: PathBuf,
    /// Discard this repository's own build output first.
    pub clean: bool,
}

impl Options {
    /// Parse the arguments after `slice`.
    pub fn parse(args: &[&str], default_device: &str) -> Result<Self, String> {
        let mut options = Self {
            device: default_device.into(),
            clean: false,
        };
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            match arg {
                "--clean" => options.clean = true,
                "--device" => {
                    let device = args.next().ok_or("--device requires a path")?;
                    options.device = device.into();
                }
                _ => return Err(format!("unknown slice argument {arg:?}")),
            }
        }
        Ok(options)
    }
}

/// The steps that a milestone check rests on.
struct Check {
    name: &'static str,
    steps: &'static [&'static str],
}

/// Checks 1 to 6 of the milestone, in order. Checks 7 and 8 are about the run
/// itself.
const CHECKS: [Check; 6] = [
    Check {
        name: "A node is defined from a device description and its firmware builds",
        steps: &["device-check", "device-build"],
    },
    Check {
        name: "The node runs in simulation and produces readings",
        steps: &["check-sim-link"],
    },
    Check {
        name: "The gateway receives node data over the simulated link",
        steps: &["check-sim-link"],
    },
    Check {
        name: "The server receives data from the gateway and stores it",
        steps: &["check-sim-link"],
    },
    Check {
        name: "The dashboard shows live readings from the stored data",
        steps: &["check-dashboard", "check-faults"],
    },
    Check {
        name: "Each injected fault type appears on the dashboard as a detected fault",
        steps: &["check-faults"],
    },
];

/// Outcome of one milestone check in `result.json`.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct CheckResult {
    check: usize,
    name: &'static str,
    status: Status,
    evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pass,
    Fail,
    /// The run stopped before the check, or was not asked to do it.
    NotRun,
}

#[derive(Debug, Serialize)]
struct Report<'a> {
    run_id: &'a str,
    device: &'a str,
    commit: String,
    passed: bool,
    checks: Vec<CheckResult>,
}

/// A finished step, by the name the checks use.
struct Finished {
    name: &'static str,
    command: String,
    result: Outcome,
}

/// Runs steps and writes one run log line for each.
struct Runner<'a> {
    root: &'a Path,
    dir: PathBuf,
    run_id: String,
    actor: Actor,
    log: File,
    finished: Vec<Finished>,
}

impl Runner<'_> {
    /// Run `action` as the next step, unless an earlier step failed.
    ///
    /// `command` is what the log says ran.
    fn step(
        &mut self,
        name: &'static str,
        command: String,
        action: impl FnOnce(&Path) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        if self.failed() {
            return Ok(());
        }
        let number = u32::try_from(self.finished.len())? + 1;
        eprintln!("[{number}] {command}");
        let output = self.dir.join(format!("{number}-{name}.log"));
        let started_at_ms = u64::try_from(unix_time()?.as_millis())?;
        let started = Instant::now();
        let result = match action(&output) {
            Ok(()) => Outcome::Pass,
            Err(error) => {
                eprintln!("    failed: {error}");
                Outcome::Fail
            }
        };
        let step = Step {
            run_id: self.run_id.clone(),
            step: number,
            started_at_ms,
            duration_ms: u64::try_from(started.elapsed().as_millis())?,
            actor: self.actor.clone(),
            command: command.clone(),
            result,
        };
        writeln!(self.log, "{}", serde_json::to_string(&step)?)?;
        self.finished.push(Finished {
            name,
            command,
            result,
        });
        Ok(())
    }

    /// Run a program from the repository root as the next step, with its
    /// output in the step's log file.
    fn program(
        &mut self,
        name: &'static str,
        directory: &str,
        program: &str,
        args: &[&str],
    ) -> Result<(), Box<dyn Error>> {
        let mut shown = [&[program], args].concat().join(" ");
        if directory != "." {
            shown = format!("cd {directory} && {shown}");
        }
        let root = self.root;
        self.step(name, shown, |output| {
            let log = File::create(output)?;
            let status = Command::new(program)
                .current_dir(root.join(directory))
                .args(args)
                .stdout(log.try_clone()?)
                .stderr(log)
                .status()
                .map_err(|error| format!("{program}: {error}"))?;
            if status.success() {
                return Ok(());
            }
            let text = fs::read(output)?;
            let text = String::from_utf8_lossy(&text);
            let lines: Vec<_> = text.lines().collect();
            let tail = lines[lines.len().saturating_sub(20)..].join("\n");
            Err(format!("{status}; see {}\n{tail}", output.display()).into())
        })
    }

    fn failed(&self) -> bool {
        self.finished
            .iter()
            .any(|step| step.result == Outcome::Fail)
    }
}

/// Run the slice and return whether every requested check passed.
pub fn run(root: &Path, options: &Options) -> Result<bool, Box<dyn Error>> {
    let device = options
        .device
        .canonicalize()
        .map_err(|error| format!("{}: {error}", options.device.display()))?;
    let device = device.strip_prefix(root).unwrap_or(&device);
    let device = device
        .to_str()
        .ok_or_else(|| format!("{}: not UTF-8", device.display()))?;
    check_ports().map_err(|error| format!("{error}; stop the running bench first"))?;

    let run_id = format!("{}-{}", unix_time()?.as_millis(), std::process::id());
    let dir = root.join("target/slice-runs").join(&run_id);
    fs::create_dir_all(&dir)?;
    let log_path = dir.join("run.jsonl");
    let mut runner = Runner {
        root,
        dir: dir.clone(),
        run_id,
        actor: Actor {
            agent: env_or("NIXY_AGENT", DEFAULT_ACTOR[0]),
            task: env_or("NIXY_TASK", DEFAULT_ACTOR[1]),
        },
        log: File::create(&log_path)?,
        finished: Vec::new(),
    };
    run_steps(&mut runner, options, device)?;

    let checks = evaluate(
        &runner.finished,
        options.clean,
        device,
        &run_log::check(&log_path),
        &runner.actor,
    );
    let report = Report {
        run_id: &runner.run_id,
        device,
        commit: commit(root),
        passed: !runner.failed() && checks.iter().all(|check| check.status != Status::Fail),
        checks,
    };
    let result = dir.join("result.json");
    fs::write(&result, serde_json::to_string_pretty(&report)? + "\n")?;
    for check in &report.checks {
        println!(
            "check {}: {:?} - {} ({})",
            check.check, check.status, check.name, check.evidence
        );
    }
    println!("Slice result: {}", result.display());
    Ok(report.passed)
}

fn run_steps(
    runner: &mut Runner<'_>,
    options: &Options,
    device: &str,
) -> Result<(), Box<dyn Error>> {
    if options.clean {
        clean(runner)?;
    }
    let build = runner.dir.join("device");
    let build = build
        .to_str()
        .ok_or_else(|| format!("{}: not UTF-8", build.display()))?
        .to_owned();
    runner.program(
        "device-check",
        ".",
        "cargo",
        &["xtask", "device-check", device],
    )?;
    runner.program(
        "device-build",
        ".",
        "cargo",
        &["xtask", "device-build", device, "--out", &build],
    )?;
    runner.program("build", ".", "cargo", &["build", "--locked", "--bins"])?;
    runner.program(
        "dashboard-build",
        "apps/dashboard",
        "trunk",
        &["build", "--locked"],
    )?;
    runner.program(
        "check-dashboard",
        ".",
        "bash",
        &["bench/check-dashboard.sh"],
    )?;
    runner.program(
        "check-sim-link",
        ".",
        "bash",
        &["bench/check-sim-link.sh", device],
    )?;
    runner.program(
        "check-faults",
        ".",
        "bash",
        &["bench/check-faults.sh", device],
    )?;
    let ports = CHAIN_PORTS.map(|port| port.to_string()).join(", ");
    runner.step(
        "teardown",
        format!("check that TCP ports {ports} are free"),
        |_| check_ports(),
    )
}

/// Discard the build output of this repository's own packages.
///
/// Third-party dependencies and LabWired keep theirs: `Cargo.lock` and the
/// vendored tree pin them, and rebuilding them takes several minutes.
fn clean(runner: &mut Runner<'_>) -> Result<(), Box<dyn Error>> {
    let mut host = vec!["clean", "--locked"];
    for package in HOST_PACKAGES {
        host.extend(["-p", package]);
    }
    runner.program("clean", ".", "cargo", &host)?;
    runner.program(
        "clean-firmware",
        ".",
        "cargo",
        &[
            "clean",
            "--locked",
            "--release",
            "--target",
            "thumbv7m-none-eabi",
            "-p",
            "stm32-node",
            "-p",
            "wire-protocol",
        ],
    )?;
    runner.program(
        "clean-dashboard",
        ".",
        "cargo",
        &[
            "clean",
            "--locked",
            "--target",
            "wasm32-unknown-unknown",
            "-p",
            "dashboard",
            "-p",
            "device-description",
            "-p",
            "node-faults",
            "-p",
            "wire-protocol",
        ],
    )?;
    let dist = runner.root.join("apps/dashboard/dist");
    runner.step(
        "clean-dist",
        "rm -rf apps/dashboard/dist".into(),
        |_| match fs::remove_dir_all(dist) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        },
    )
}

/// Judge the eight milestone checks from the finished steps and the run log.
fn evaluate(
    finished: &[Finished],
    clean: bool,
    device: &str,
    log: &Result<Vec<Step>, Box<dyn Error>>,
    actor: &Actor,
) -> Vec<CheckResult> {
    let mut results: Vec<_> = CHECKS
        .iter()
        .zip(1..)
        .map(|(check, number)| {
            let steps: Vec<_> = check
                .steps
                .iter()
                .filter_map(|name| finished.iter().find(|step| step.name == *name))
                .collect();
            let status = if steps.iter().any(|step| step.result == Outcome::Fail) {
                Status::Fail
            } else if steps.len() == check.steps.len() {
                Status::Pass
            } else {
                Status::NotRun
            };
            let commands: Vec<_> = steps.iter().map(|step| step.command.as_str()).collect();
            CheckResult {
                check: number,
                name: check.name,
                status,
                evidence: commands.join("; "),
            }
        })
        .collect();

    let steps_failed = finished.iter().any(|step| step.result == Outcome::Fail);
    let (status, evidence) = if steps_failed {
        (Status::Fail, "a step failed".into())
    } else if clean {
        let command = format!("cargo xtask slice --clean --device {device}");
        (Status::Pass, command)
    } else {
        (Status::NotRun, "needs --clean".into())
    };
    results.push(CheckResult {
        check: 7,
        name: "One command rebuilds the whole chain and the checks above pass",
        status,
        evidence,
    });

    let (status, evidence) = match log {
        Ok(_)
            if DEFAULT_ACTOR.contains(&actor.agent.as_str())
                || DEFAULT_ACTOR.contains(&actor.task.as_str()) =>
        {
            (Status::NotRun, "needs NIXY_AGENT and NIXY_TASK".into())
        }
        Ok(steps) => (
            Status::Pass,
            format!(
                "run.jsonl: {} steps by {} for {}",
                steps.len(),
                actor.agent,
                actor.task
            ),
        ),
        Err(error) => (Status::Fail, error.to_string()),
    };
    results.push(CheckResult {
        check: 8,
        name: "No human step was needed, and the run log names the agent of each step",
        status,
        evidence,
    });
    results
}

/// Fail when a process still listens on one of the chain's ports.
fn check_ports() -> Result<(), Box<dyn Error>> {
    for port in CHAIN_PORTS {
        TcpListener::bind(("127.0.0.1", port))
            .map_err(|error| format!("TCP port {port} is in use: {error}"))?;
    }
    Ok(())
}

/// Commit being run, marked when the working tree differs from it.
fn commit(root: &Path) -> String {
    Command::new("git")
        .current_dir(root)
        .args([
            "describe",
            "--always",
            "--abbrev=40",
            "--exclude=*",
            "--dirty",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map_or_else(
            || "unknown".into(),
            |output| String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default.into())
}

fn unix_time() -> Result<std::time::Duration, Box<dyn Error>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_STEPS: [&str; 5] = [
        "device-check",
        "device-build",
        "check-dashboard",
        "check-sim-link",
        "check-faults",
    ];

    /// Statuses when `names` ran and all passed, except for `failed`.
    fn statuses(names: &[&'static str], failed: &str, clean: bool) -> Vec<Status> {
        statuses_for("hermes-dev", names, failed, clean)
    }

    fn statuses_for(agent: &str, names: &[&'static str], failed: &str, clean: bool) -> Vec<Status> {
        let finished: Vec<_> = names
            .iter()
            .map(|&name| Finished {
                name,
                command: name.into(),
                result: if name == failed {
                    Outcome::Fail
                } else {
                    Outcome::Pass
                },
            })
            .collect();
        let actor = Actor {
            agent: agent.into(),
            task: "t".into(),
        };
        evaluate(&finished, clean, "d.yaml", &Ok(Vec::new()), &actor)
            .iter()
            .map(|check| check.status)
            .collect()
    }

    #[test]
    fn a_complete_clean_run_passes_all_eight_checks() {
        assert_eq!(statuses(&ALL_STEPS, "", true), [Status::Pass; 8]);
        let without_clean = statuses(&ALL_STEPS, "", false);
        assert_eq!(without_clean[6], Status::NotRun);
        let unnamed = statuses_for(DEFAULT_ACTOR[0], &ALL_STEPS, "", true);
        assert_eq!(unnamed[7], Status::NotRun);
    }

    #[test]
    fn a_failed_step_fails_its_checks_and_leaves_later_ones_unrun() {
        use Status::{Fail, NotRun, Pass};
        assert_eq!(
            statuses(&ALL_STEPS[..4], "check-sim-link", true),
            [Pass, Fail, Fail, Fail, NotRun, NotRun, Fail, Pass]
        );
    }

    #[test]
    fn arguments_choose_device_and_clean() {
        let options = Options::parse(&["--clean", "--device", "d.yaml"], "r.yaml");
        assert_eq!(
            options,
            Ok(Options {
                device: "d.yaml".into(),
                clean: true
            })
        );
        let default = Options::parse(&[], "r.yaml").expect("no arguments is valid");
        assert_eq!(default.device, Path::new("r.yaml"));
        assert!(!default.clean);
        assert!(Options::parse(&["--device"], "r.yaml").is_err());
        assert!(Options::parse(&["--fast"], "r.yaml").is_err());
    }
}
