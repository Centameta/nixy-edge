//! Runs the simulated slice from a device description to its checks, and
//! records what happened.

use std::{
    env,
    error::Error,
    fs::{self, File, TryLockError},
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
/// Where runs keep their files, one directory each.
const RUNS: &str = "target/slice-runs";
/// Locked while a slice runs; holds its run ID.
const LOCK: &str = "target/slice-runs/lock";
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
    /// ID for the run, or `None` to make one.
    pub run_id: Option<String>,
}

impl Options {
    /// Parse the arguments after `slice`.
    pub fn parse(args: &[&str], default_device: &str) -> Result<Self, String> {
        let mut options = Self {
            device: default_device.into(),
            clean: false,
            run_id: None,
        };
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            match arg {
                "--clean" => options.clean = true,
                "--device" => {
                    let device = args.next().ok_or("--device requires a path")?;
                    options.device = device.into();
                }
                "--run-id" => {
                    let run_id = args.next().ok_or("--run-id requires an ID")?;
                    options.run_id = Some((*run_id).into());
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

/// Directory in a run with what the firmware did on its buses.
pub const BUS_TRACE: &str = "bus-trace";

/// Checks 1 to 6 of the milestone, in order. Checks 7 and 8 are about the run
/// itself.
const CHECKS: [Check; 6] = [
    Check {
        name: "A node is defined from a device description and its firmware builds",
        steps: &["device-check", "device-build"],
    },
    Check {
        name: "The node runs in simulation and produces readings",
        steps: &[BUS_TRACE, "check-sim-link"],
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

/// A run ID that sorts by start time.
pub fn new_run_id() -> Result<String, Box<dyn Error>> {
    Ok(format!(
        "{}-{}",
        unix_time()?.as_millis(),
        std::process::id()
    ))
}

/// Directory of a run. The ID must not lead anywhere else.
pub fn run_dir(root: &Path, run_id: &str) -> Result<PathBuf, String> {
    if !is_run_id(run_id) {
        return Err(format!(
            "run ID {run_id:?}: expected digits and \"-\", starting with a digit"
        ));
    }
    Ok(root.join(RUNS).join(run_id))
}

/// Directory of a run that has started.
pub fn existing_run(root: &Path, run_id: &str) -> Result<PathBuf, Box<dyn Error>> {
    let dir = run_dir(root, run_id)?;
    if !dir.is_dir() {
        return Err(format!("there is no run {run_id:?}").into());
    }
    Ok(dir)
}

fn is_run_id(text: &str) -> bool {
    text.starts_with(|first: char| first.is_ascii_digit())
        && text.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// ID of the run that started last.
pub fn latest_run(root: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let entries = match fs::read_dir(root.join(RUNS)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        entries => entries?,
    };
    let mut latest = None;
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_run_id(&name) {
            latest = latest.max(Some(name));
        }
    }
    Ok(latest)
}

/// Make `run_id` the only slice on this checkout until the file is dropped.
/// The system releases the lock however the process ends.
fn lock(root: &Path, run_id: &str) -> Result<File, Box<dyn Error>> {
    let path = root.join(LOCK);
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let holder = fs::read_to_string(&path)?;
            return Err(format!("slice run {holder} is still going").into());
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    file.set_len(0)?;
    file.write_all(run_id.as_bytes())?;
    Ok(file)
}

/// Whether the run is going, in any process on this checkout.
pub fn holds_lock(root: &Path, run_id: &str) -> Result<bool, Box<dyn Error>> {
    let path = root.join(LOCK);
    // Only the lock of the run in question is probed: probing takes the lock
    // for a moment, which could turn away a run that is just starting.
    if fs::read_to_string(&path).is_ok_and(|holder| holder == run_id) {
        return match File::open(&path)?.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error.into()),
        };
    }
    Ok(false)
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
    let run_id = match &options.run_id {
        Some(run_id) => run_id.clone(),
        None => new_run_id()?,
    };
    let dir = run_dir(root, &run_id)?;
    fs::create_dir_all(&dir)?;
    let _lock = lock(root, &run_id)?;
    check_ports().map_err(|error| format!("{error}; stop the running bench first"))?;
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
    fs::write(dir.join("junit.xml"), junit(&report))?;
    for check in &report.checks {
        println!(
            "check {}: {:?} - {} ({})",
            check.check, check.status, check.name, check.evidence
        );
    }
    println!("Slice result: {}", result.display());
    Ok(report.passed)
}

/// Where `cargo build` puts a program of this workspace, seen from its root. The
/// run log shows it, so it holds no path of this machine unless one is set.
pub fn debug_binary(name: &str) -> PathBuf {
    let target = env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into());
    Path::new(&target).join("debug").join(name)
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
    let trace = format!("{}/{BUS_TRACE}", runner.dir.display());
    let node = debug_binary("labwired-node");
    let node = node
        .to_str()
        .ok_or_else(|| format!("{}: not UTF-8", node.display()))?;
    runner.program(
        BUS_TRACE,
        ".",
        node,
        &["--build", &build, "--trace", &trace],
    )?;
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

/// The checks in the JUnit format, which CI services and editors can show.
fn junit(report: &Report<'_>) -> String {
    let count = |status| report.checks.iter().filter(|c| c.status == status).count();
    let mut cases = String::new();
    for check in &report.checks {
        let evidence = xml(&check.evidence);
        let outcome = match check.status {
            Status::Pass => format!("<system-out>{evidence}</system-out>"),
            Status::Fail => format!("<failure message=\"{evidence}\"/>"),
            Status::NotRun => format!("<skipped message=\"{evidence}\"/>"),
        };
        cases += &format!(
            "    <testcase classname=\"slice\" name=\"{} {}\">{outcome}</testcase>\n",
            check.check,
            xml(check.name)
        );
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites>\n  \
         <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" skipped=\"{}\">\n\
         {cases}  </testsuite>\n</testsuites>\n",
        xml(report.device),
        report.checks.len(),
        count(Status::Fail),
        count(Status::NotRun)
    )
}

/// `text` as it may stand in an XML attribute.
fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace(|c: char| c.is_control(), " ")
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

    const ALL_STEPS: [&str; 6] = [
        "device-check",
        "device-build",
        BUS_TRACE,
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
            statuses(&ALL_STEPS[..5], "check-sim-link", true),
            [Pass, Fail, Fail, Fail, NotRun, NotRun, Fail, Pass]
        );
    }

    #[test]
    fn the_junit_file_has_every_outcome() {
        let check = |check, status, evidence: &str| CheckResult {
            check,
            name: "a < b",
            status,
            evidence: evidence.into(),
        };
        let text = junit(&Report {
            run_id: "1-1",
            device: "d.yaml",
            commit: "c".into(),
            passed: false,
            checks: vec![
                check(1, Status::Pass, "x && y"),
                check(2, Status::Fail, "a \"b\"\n"),
                check(3, Status::NotRun, ""),
            ],
        });
        for wanted in [
            "tests=\"3\" failures=\"1\" skipped=\"1\"",
            "name=\"1 a &lt; b\"><system-out>x &amp;&amp; y</system-out>",
            "<failure message=\"a &quot;b&quot; \"/>",
            "<skipped message=\"\"/>",
        ] {
            assert!(text.contains(wanted), "{wanted} is missing from:\n{text}");
        }
    }

    #[test]
    fn arguments_choose_device_and_clean() {
        let options = Options::parse(&["--clean", "--device", "d.yaml"], "r.yaml");
        assert_eq!(
            options,
            Ok(Options {
                device: "d.yaml".into(),
                clean: true,
                run_id: None,
            })
        );
        let default = Options::parse(&[], "r.yaml").expect("no arguments is valid");
        assert_eq!(default.device, Path::new("r.yaml"));
        assert!(!default.clean);
        let named = Options::parse(&["--run-id", "1-2"], "r.yaml").expect("a run ID is valid");
        assert_eq!(named.run_id.as_deref(), Some("1-2"));
        assert!(Options::parse(&["--device"], "r.yaml").is_err());
        assert!(Options::parse(&["--fast"], "r.yaml").is_err());
    }

    #[test]
    fn a_run_id_cannot_leave_the_runs_directory() {
        let root = Path::new("/repo");
        assert_eq!(
            run_dir(root, "17-4"),
            Ok(PathBuf::from("/repo/target/slice-runs/17-4"))
        );
        for bad in ["", "..", "-1", "1/2", "../1", "lock"] {
            assert!(run_dir(root, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn one_run_at_a_time_holds_the_lock() {
        let root = std::env::temp_dir().join(format!("nixy-slice-lock-{}", std::process::id()));
        fs::create_dir_all(root.join(RUNS).join("1-1")).expect("temporary directory");
        fs::create_dir(root.join(RUNS).join("2-1")).expect("temporary directory");
        assert_eq!(latest_run(&root).expect("runs"), Some("2-1".into()));

        let held = lock(&root, "1-1").expect("nothing runs yet");
        assert!(holds_lock(&root, "1-1").expect("lock is readable"));
        assert!(!holds_lock(&root, "2-1").expect("lock is readable"));
        let error = lock(&root, "2-1").expect_err("a run is going").to_string();
        assert!(error.contains("1-1"), "{error}");

        drop(held);
        assert!(!holds_lock(&root, "1-1").expect("lock is readable"));
        lock(&root, "2-1").expect("the first run ended");
        fs::remove_dir_all(root).expect("temporary directory");
    }
}
