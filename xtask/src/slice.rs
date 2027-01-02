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
        let _serial = process_spawn_guard();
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

    use std::sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    };

    /// Serializes tests that start child processes with the lock test.
    ///
    /// `fork` copies the lock test's open lock file into the child, which keeps
    /// the `flock` alive until `exec` closes the inherited descriptor. A spawn
    /// running beside the lock test can therefore make a released lock look
    /// held for a moment.
    static PROCESS_SPAWN: Mutex<()> = Mutex::new(());

    fn process_spawn_guard() -> MutexGuard<'static, ()> {
        PROCESS_SPAWN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A unique temporary directory that is removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "nixy-slice-{name}-{}-{nanos}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temporary directory");
            Self(path.canonicalize().unwrap_or(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_runner<'a>(root: &'a Path, dir: &Path) -> Runner<'a> {
        fs::create_dir_all(dir).expect("run directory");
        Runner {
            root,
            dir: dir.to_path_buf(),
            run_id: "1-1".into(),
            actor: Actor {
                agent: "hermes-dev".into(),
                task: "t".into(),
            },
            log: File::create(dir.join("run.jsonl")).expect("run log"),
            finished: Vec::new(),
        }
    }

    #[test]
    fn runner_records_steps_and_skips_the_rest_after_a_failure() {
        let temp = TempDir::new("runner-step");
        let dir = temp.path().join("run");
        let mut runner = test_runner(temp.path(), &dir);

        runner
            .step("one", "echo one".into(), |output| {
                fs::write(output, "ok")?;
                Ok(())
            })
            .expect("a passing step is recorded");
        assert_eq!(runner.finished.len(), 1);
        assert_eq!(runner.finished[0].name, "one");
        assert_eq!(runner.finished[0].command, "echo one");
        assert_eq!(runner.finished[0].result, Outcome::Pass);
        assert!(!runner.failed());
        assert_eq!(
            fs::read_to_string(dir.join("1-one.log")).expect("step output"),
            "ok"
        );

        runner
            .step("two", "false".into(), |_| Err("boom".into()))
            .expect("a failing step is recorded");
        assert_eq!(runner.finished.len(), 2);
        assert_eq!(runner.finished[1].result, Outcome::Fail);
        assert!(runner.failed());

        runner
            .step("three", "never".into(), |_| {
                panic!("a step after a failure must not run")
            })
            .expect("a step after a failure is skipped");
        assert_eq!(runner.finished.len(), 2);

        let log = fs::read_to_string(dir.join("run.jsonl")).expect("run log");
        let steps: Vec<Step> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("run log line"))
            .collect();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].step, 1);
        assert_eq!(steps[0].run_id, "1-1");
        assert_eq!(steps[0].actor.agent, "hermes-dev");
        assert_eq!(steps[0].result, Outcome::Pass);
        assert_eq!(steps[1].step, 2);
        assert_eq!(steps[1].result, Outcome::Fail);
    }

    #[test]
    fn runner_runs_programs_and_writes_their_output_to_step_logs() {
        let _serial = process_spawn_guard();
        let temp = TempDir::new("runner-program");
        fs::create_dir_all(temp.path().join("apps/demo")).expect("program directory");
        let dir = temp.path().join("run");
        let mut runner = test_runner(temp.path(), &dir);

        runner
            .program("hello", ".", "sh", &["-c", "echo hello"])
            .expect("program runs");
        assert_eq!(runner.finished[0].command, "sh -c echo hello");
        assert_eq!(runner.finished[0].result, Outcome::Pass);
        assert_eq!(
            fs::read_to_string(dir.join("1-hello.log")).expect("step log"),
            "hello\n"
        );

        runner
            .program("where", "apps/demo", "sh", &["-c", "pwd"])
            .expect("program runs in its directory");
        assert_eq!(runner.finished[1].command, "cd apps/demo && sh -c pwd");
        let where_log = fs::read_to_string(dir.join("2-where.log")).expect("step log");
        assert!(where_log.trim_end().ends_with("apps/demo"), "{where_log}");

        runner
            .program("bad", ".", "sh", &["-c", "echo out; exit 3"])
            .expect("a failing program is recorded");
        assert_eq!(runner.finished[2].result, Outcome::Fail);
        assert!(runner.failed());
        assert_eq!(
            fs::read_to_string(dir.join("3-bad.log")).expect("step log"),
            "out\n"
        );

        runner
            .program("skipped", ".", "sh", &["-c", "touch should-not-exist"])
            .expect("a program after a failure is skipped");
        assert_eq!(runner.finished.len(), 3);
        assert!(!dir.join("4-skipped.log").exists());
        assert!(!temp.path().join("should-not-exist").exists());
    }

    #[test]
    fn runner_records_a_missing_program_as_a_failed_step() {
        let _serial = process_spawn_guard();
        let temp = TempDir::new("runner-missing");
        let dir = temp.path().join("run");
        let mut runner = test_runner(temp.path(), &dir);

        runner
            .program("missing", ".", "nixy-slice-no-such-program", &[])
            .expect("a missing program is recorded");
        assert_eq!(runner.finished.len(), 1);
        assert_eq!(runner.finished[0].name, "missing");
        assert_eq!(runner.finished[0].result, Outcome::Fail);
        assert!(runner.failed());
        assert!(dir.join("1-missing.log").exists());
    }

    #[test]
    fn run_steps_stops_at_the_first_failing_command() {
        let _serial = process_spawn_guard();
        let temp = TempDir::new("run-steps");
        let dir = temp.path().join("run");
        let mut runner = test_runner(temp.path(), &dir);
        let options = Options {
            device: "d.yaml".into(),
            clean: false,
            run_id: Some("1-1".into()),
        };

        run_steps(&mut runner, &options, "d.yaml").expect("step failures are recorded");
        assert_eq!(runner.finished.len(), 1);
        assert_eq!(runner.finished[0].name, "device-check");
        assert_eq!(
            runner.finished[0].command,
            "cargo xtask device-check d.yaml"
        );
        assert_eq!(runner.finished[0].result, Outcome::Fail);
        assert!(runner.failed());
        assert!(dir.join("1-device-check.log").exists());
    }

    #[test]
    fn a_clean_run_cleans_host_firmware_and_dashboard_packages_first() {
        let _serial = process_spawn_guard();
        let temp = TempDir::new("run-steps-clean");
        let dir = temp.path().join("run");
        let mut runner = test_runner(temp.path(), &dir);
        let options = Options {
            device: "d.yaml".into(),
            clean: true,
            run_id: Some("1-1".into()),
        };

        run_steps(&mut runner, &options, "d.yaml").expect("step failures are recorded");
        assert_eq!(runner.finished.len(), 1);
        assert_eq!(runner.finished[0].name, "clean");
        assert_eq!(runner.finished[0].result, Outcome::Fail);
        let command = &runner.finished[0].command;
        assert!(command.starts_with("cargo clean --locked"), "{command}");
        for package in HOST_PACKAGES {
            assert!(command.contains(&format!("-p {package}")), "{command}");
        }
        assert!(dir.join("1-clean.log").exists());
    }

    #[test]
    fn new_run_ids_are_digits_with_the_process_id() {
        let first = new_run_id().expect("run id");
        let second = new_run_id().expect("run id");
        for id in [&first, &second] {
            assert!(is_run_id(id), "{id}");
            assert!(id.ends_with(&format!("-{}", std::process::id())), "{id}");
        }
        assert!(second >= first, "{first} then {second}");
    }

    #[test]
    fn run_ids_are_ascii_digits_and_dashes_only() {
        for good in ["0", "17-4", "1-2-3", "999"] {
            assert!(is_run_id(good), "{good}");
        }
        for bad in [
            "", "-", "-1", "1/2", "../1", "lock", "1a", "1 2", " 1", "1_2", "١-٢",
        ] {
            assert!(!is_run_id(bad), "{bad}");
        }
    }

    #[test]
    fn existing_run_requires_a_started_run() {
        let temp = TempDir::new("existing");
        let dir = temp.path().join(RUNS).join("3-4");
        assert!(existing_run(temp.path(), "3-4").is_err());
        fs::create_dir_all(&dir).expect("run directory");
        assert_eq!(existing_run(temp.path(), "3-4").expect("run exists"), dir);
        let error = existing_run(temp.path(), "5-6")
            .expect_err("missing run")
            .to_string();
        assert!(error.contains("no run") && error.contains("5-6"), "{error}");
        assert!(existing_run(temp.path(), "../3-4").is_err());
    }

    #[test]
    fn latest_run_ignores_other_entries_and_missing_directories() {
        let temp = TempDir::new("latest");
        assert_eq!(latest_run(temp.path()).expect("no runs directory"), None);
        let runs = temp.path().join(RUNS);
        fs::create_dir_all(&runs).expect("runs directory");
        assert_eq!(latest_run(temp.path()).expect("empty runs"), None);
        fs::write(runs.join("lock"), "1-1").expect("lock file");
        fs::create_dir(runs.join("not-a-run")).expect("other directory");
        fs::create_dir(runs.join("7-1")).expect("run directory");
        fs::create_dir(runs.join("10-1")).expect("run directory");
        assert_eq!(latest_run(temp.path()).expect("runs"), Some("7-1".into()));
    }

    #[test]
    fn evaluate_reports_evidence_and_a_broken_run_log() {
        let finished = vec![
            Finished {
                name: "device-check",
                command: "cargo xtask device-check d.yaml".into(),
                result: Outcome::Pass,
            },
            Finished {
                name: "device-build",
                command: "cargo xtask device-build d.yaml --out run/device".into(),
                result: Outcome::Pass,
            },
        ];
        let actor = Actor {
            agent: "hermes-dev".into(),
            task: "t".into(),
        };
        let checks = evaluate(
            &finished,
            true,
            "d.yaml",
            &Err("run.jsonl: line 1: bad".into()),
            &actor,
        );
        assert_eq!(checks.len(), 8);
        assert_eq!(checks[0].check, 1);
        assert_eq!(checks[0].status, Status::Pass);
        assert_eq!(
            checks[0].evidence,
            "cargo xtask device-check d.yaml; cargo xtask device-build d.yaml --out run/device"
        );
        assert!(
            checks[1..6]
                .iter()
                .all(|check| check.status == Status::NotRun)
        );
        assert_eq!(checks[6].status, Status::Pass);
        assert_eq!(
            checks[6].evidence,
            "cargo xtask slice --clean --device d.yaml"
        );
        assert_eq!(checks[7].status, Status::Fail);
        assert_eq!(checks[7].evidence, "run.jsonl: line 1: bad");

        let failed = vec![Finished {
            name: "device-check",
            command: "cargo xtask device-check d.yaml".into(),
            result: Outcome::Fail,
        }];
        let checks = evaluate(&failed, false, "d.yaml", &Ok(Vec::new()), &actor);
        assert_eq!(checks[0].status, Status::Fail);
        assert_eq!(checks[6].status, Status::Fail);
        assert_eq!(checks[6].evidence, "a step failed");
        assert_eq!(checks[7].status, Status::Pass);
        assert_eq!(checks[7].evidence, "run.jsonl: 0 steps by hermes-dev for t");

        let unnamed_task = Actor {
            agent: "hermes-dev".into(),
            task: DEFAULT_ACTOR[1].into(),
        };
        let checks = evaluate(&[], false, "d.yaml", &Ok(Vec::new()), &unnamed_task);
        assert_eq!(checks[7].status, Status::NotRun);
        assert_eq!(checks[7].evidence, "needs NIXY_AGENT and NIXY_TASK");
    }

    #[test]
    fn xml_escapes_markup_and_control_characters() {
        assert_eq!(
            xml("a & b < c > d \"e\" 'f'"),
            "a &amp; b &lt; c &gt; d &quot;e&quot; 'f'"
        );
        assert_eq!(xml("line\nbreak\ttab\u{1}"), "line break tab ");
        assert_eq!(xml("&lt;"), "&amp;lt;");
    }

    #[test]
    fn junit_escapes_the_device_and_counts_every_status() {
        let checks = vec![
            CheckResult {
                check: 1,
                name: "A & B",
                status: Status::Pass,
                evidence: "ok <1>".into(),
            },
            CheckResult {
                check: 2,
                name: "C",
                status: Status::Fail,
                evidence: "bad \"2\" & <x>".into(),
            },
            CheckResult {
                check: 3,
                name: "D",
                status: Status::Fail,
                evidence: "bad".into(),
            },
            CheckResult {
                check: 4,
                name: "E",
                status: Status::NotRun,
                evidence: "skipped > 0".into(),
            },
        ];
        let text = junit(&Report {
            run_id: "1-1",
            device: "dev & <x>.yaml",
            commit: "c".into(),
            passed: false,
            checks,
        });
        assert!(text.starts_with(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites>\n  \
             <testsuite name=\"dev &amp; &lt;x&gt;.yaml\" tests=\"4\" failures=\"2\" skipped=\"1\">\n"
        ));
        assert!(text.ends_with("  </testsuite>\n</testsuites>\n"));
        for wanted in [
            "    <testcase classname=\"slice\" name=\"1 A &amp; B\"><system-out>ok &lt;1&gt;</system-out></testcase>\n",
            "    <testcase classname=\"slice\" name=\"2 C\"><failure message=\"bad &quot;2&quot; &amp; &lt;x&gt;\"/></testcase>\n",
            "    <testcase classname=\"slice\" name=\"4 E\"><skipped message=\"skipped &gt; 0\"/></testcase>\n",
        ] {
            assert!(text.contains(wanted), "{wanted} is missing from:\n{text}");
        }
    }

    #[test]
    fn slice_arguments_reject_missing_values_and_keep_the_last_value() {
        assert_eq!(
            Options::parse(&["--device"], "r.yaml"),
            Err("--device requires a path".to_string())
        );
        assert_eq!(
            Options::parse(&["--run-id"], "r.yaml"),
            Err("--run-id requires an ID".to_string())
        );
        let error = Options::parse(&["--clean=1"], "r.yaml").expect_err("unknown argument");
        assert_eq!(error, "unknown slice argument \"--clean=1\"");

        let repeated = Options::parse(
            &[
                "--device", "a.yaml", "--clean", "--device", "b.yaml", "--run-id", "1-2",
                "--run-id", "3-4", "--clean",
            ],
            "r.yaml",
        )
        .expect("repeated flags are valid");
        assert_eq!(
            repeated,
            Options {
                device: "b.yaml".into(),
                clean: true,
                run_id: Some("3-4".into()),
            }
        );

        let empty = Options::parse(&["--run-id", ""], "r.yaml").expect("empty ID parses");
        assert_eq!(empty.run_id.as_deref(), Some(""));
    }

    #[test]
    fn run_rejects_a_missing_device_or_a_bad_run_id_before_starting_anything() {
        let temp = TempDir::new("run-errors");
        let missing = temp.path().join("missing.yaml");
        let options = Options {
            device: missing,
            clean: false,
            run_id: Some("1-1".into()),
        };
        let error = run(temp.path(), &options)
            .expect_err("missing device")
            .to_string();
        assert!(error.contains("missing.yaml"), "{error}");
        assert!(!temp.path().join(RUNS).exists());

        let device = temp.path().join("device.yaml");
        fs::write(&device, "name: test\n").expect("device file");
        let options = Options {
            device: device.clone(),
            clean: false,
            run_id: Some("bad".into()),
        };
        let error = run(temp.path(), &options)
            .expect_err("bad run id")
            .to_string();
        assert!(error.contains("run ID") && error.contains("bad"), "{error}");
        assert!(!temp.path().join(RUNS).exists());

        let blocker = temp.path().join("not-a-directory");
        fs::write(&blocker, "x").expect("blocker file");
        let options = Options {
            device,
            clean: false,
            run_id: None,
        };
        assert!(run(&blocker, &options).is_err());
    }

    #[test]
    fn debug_binary_follows_the_target_directory() {
        let expected = match env::var_os("CARGO_TARGET_DIR") {
            Some(target) => Path::new(&target).join("debug").join("labwired-node"),
            None => PathBuf::from("target/debug/labwired-node"),
        };
        assert_eq!(debug_binary("labwired-node"), expected);
    }

    #[test]
    fn commit_is_unknown_outside_git_and_marks_a_dirty_tree() {
        let _serial = process_spawn_guard();
        let plain = TempDir::new("commit-plain");
        assert_eq!(commit(plain.path()), "unknown");

        let repo = TempDir::new("commit-repo");
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(repo.path())
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("git runs");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        fs::write(repo.path().join("file.txt"), "one\n").expect("file");
        git(&["add", "file.txt"]);
        git(&["commit", "-q", "-m", "init"]);
        let clean = commit(repo.path());
        assert_eq!(clean.len(), 40, "{clean}");
        assert!(clean.chars().all(|c| c.is_ascii_hexdigit()), "{clean}");
        fs::write(repo.path().join("file.txt"), "two\n").expect("file");
        assert_eq!(commit(repo.path()), format!("{clean}-dirty"));
    }

    #[test]
    fn env_or_falls_back_when_a_variable_is_missing() {
        let missing = "NIXY_SLICE_TEST_VARIABLE_THAT_IS_NOT_SET";
        assert_eq!(env_or(missing, "fallback"), "fallback");
        let path = env::var("PATH").expect("PATH is set");
        assert_eq!(env_or("PATH", "fallback"), path);
    }

    #[test]
    fn unix_time_is_after_2026() {
        let now = unix_time().expect("the system clock is after the Unix epoch");
        assert!(now.as_secs() > 1_767_225_600, "{now:?}");
    }
}
