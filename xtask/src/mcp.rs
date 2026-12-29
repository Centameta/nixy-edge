//! A Model Context Protocol (MCP) server over stdio, so that coding agents can
//! run the slice and read its result and run log.
//!
//! Each message is one line of JSON-RPC 2.0. A slice runs as a child process
//! and takes minutes, so `run_slice` returns at once and `get_run` waits.

use std::{
    error::Error,
    fs::{self, File},
    io::{self, BufRead as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    debug, firmware,
    report::{self, SLICE_LOG},
    slice,
};

/// Protocol revisions this server speaks, newest first.
const PROTOCOLS: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];
/// Longest wait of one `get_run` call. Some clients give up after a minute.
const MAX_WAIT_SECONDS: u64 = 50;
/// Most log lines that one `read_log` call returns.
const MAX_LOG_LINES: usize = 1000;
const INSTRUCTIONS: &str = "Runs nixy-edge's simulated slice: device firmware in LabWired, \
    gateway, fleet server and dashboard, with injected faults and eight checks. Call run_slice, \
    then get_run until its status is no longer \"running\". Report success only from that \
    result, never from a build that compiled, and name checks that were not run. After a \
    failure, use read_log, and debug_firmware to see what the node firmware does. A pass covers the simulation, not physical hardware.";

type ToolResult = Result<Value, Box<dyn Error>>;

/// An error that ends a request, with its JSON-RPC code.
struct RpcError(i32, String);

/// Serve requests from standard input until it closes.
///
/// A slice that is still running then finishes on its own.
pub fn serve(root: &Path) -> Result<(), Box<dyn Error>> {
    let mut server = Server {
        root: root.to_owned(),
        client: None,
        running: None,
    };
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.answer(&line) {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
    Ok(())
}

struct Server {
    root: PathBuf,
    /// Name that the client gave itself.
    client: Option<String>,
    /// The last slice this server started, by run ID.
    running: Option<(String, Child)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunSlice {
    task: String,
    agent: Option<String>,
    device: Option<String>,
    #[serde(default = "yes")]
    clean: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetRun {
    run_id: Option<String>,
    #[serde(default)]
    wait_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadLog {
    run_id: String,
    step: Option<u32>,
    lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DebugFirmware {
    breakpoints: Vec<String>,
    #[serde(default)]
    expressions: Vec<String>,
    device: Option<String>,
    stops: Option<u64>,
    seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArguments {}

const fn yes() -> bool {
    true
}

impl Server {
    /// Answer one message. Notifications get no answer.
    fn answer(&mut self, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(error) => return Some(failure(&Value::Null, -32700, &error.to_string())),
        };
        let Some(method) = message["method"].as_str() else {
            return Some(failure(&message["id"], -32600, "expected a request"));
        };
        let id = message.get("id")?;
        Some(match self.handle(method, &message["params"]) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(RpcError(code, error)) => failure(id, code, &error),
        })
    }

    fn handle(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => {
                self.client = params["clientInfo"]["name"].as_str().map(str::to_owned);
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOLS
                    .into_iter()
                    .find(|version| *version == asked)
                    .unwrap_or(PROTOCOLS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "nixy-edge", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let arguments = match &params["arguments"] {
                    Value::Null => json!({}),
                    arguments => arguments.clone(),
                };
                let result = self
                    .call(name, arguments)
                    .ok_or_else(|| RpcError(-32602, format!("unknown tool {name:?}")))?;
                let (text, failed) = match result {
                    Ok(value) => (format!("{value:#}"), false),
                    Err(error) => (error.to_string(), true),
                };
                Ok(json!({"content": [{"type": "text", "text": text}], "isError": failed}))
            }
            _ => Err(RpcError(-32601, format!("unknown method {method:?}"))),
        }
    }

    /// Run a tool, or return `None` when there is none of that name.
    fn call(&mut self, name: &str, arguments: Value) -> Option<ToolResult> {
        Some(match name {
            "list_devices" => parse(arguments).and_then(|NoArguments {}| self.list_devices()),
            "run_slice" => parse(arguments).and_then(|arguments| self.run_slice(arguments)),
            "get_run" => parse(arguments).and_then(|arguments| self.get_run(&arguments)),
            "read_log" => parse(arguments).and_then(|arguments| self.read_log(&arguments)),
            "debug_firmware" => {
                parse(arguments).and_then(|arguments| self.debug_firmware(arguments))
            }
            _ => return None,
        })
    }

    /// Run `cargo xtask debug` and return its report.
    fn debug_firmware(&self, arguments: DebugFirmware) -> ToolResult {
        if arguments.breakpoints.is_empty() {
            return Err("breakpoints must name at least one place".into());
        }
        let device = match &arguments.device {
            Some(name) => self.known_device(name)?,
            None => crate::REFERENCE_DEVICE.to_owned(),
        };
        let mut options = debug::Options::new(device);
        options.breakpoints = arguments.breakpoints;
        options.expressions = arguments.expressions;
        options.stops = arguments.stops.unwrap_or(options.stops);
        options.seconds = arguments.seconds.unwrap_or(options.seconds);
        options.check()?;
        // A child, because the build's output must stay out of this protocol.
        let output = Command::new(env!("CARGO"))
            .current_dir(&self.root)
            .args(["xtask", "debug"])
            .args(options.arguments())
            .stdin(Stdio::null())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let report = stdout.find("\n{").map(|start| &stdout[start..]);
        report
            .and_then(|report| serde_json::from_str(report).ok())
            .ok_or_else(|| String::from_utf8_lossy(&output.stderr).into())
    }

    /// Path of the device called `name`.
    fn known_device(&self, name: &str) -> Result<String, Box<dyn Error>> {
        let known = device_names(&self.root)?;
        if known.iter().any(|device| device == name) {
            return Ok(device_path(name));
        }
        Err(format!(
            "unknown device {name:?}; expected one of {}",
            known.join(", ")
        )
        .into())
    }

    fn list_devices(&self) -> ToolResult {
        let devices: Vec<_> = device_names(&self.root)?
            .into_iter()
            .map(|name| {
                let path = device_path(&name);
                match firmware::load(&self.root, &self.root.join(&path)) {
                    Ok(firmware) => json!({
                        "device": name, "path": path, "summary": firmware.device.to_string(),
                    }),
                    Err(error) => json!({
                        "device": name, "path": path, "error": error.to_string(),
                    }),
                }
            })
            .collect();
        Ok(json!({"devices": devices}))
    }

    fn run_slice(&mut self, arguments: RunSlice) -> ToolResult {
        if let Some((run_id, child)) = &mut self.running
            && child.try_wait()?.is_none()
        {
            return Err(format!("run {run_id} is still going; one slice runs at a time").into());
        }
        let agent = arguments
            .agent
            .or_else(|| self.client.clone())
            .unwrap_or_default();
        for (name, value) in [("agent", &agent), ("task", &arguments.task)] {
            if value.trim().is_empty() {
                return Err(format!("{name} must not be empty; the run log names it").into());
            }
        }
        let mut command = Command::new(env!("CARGO"));
        command.current_dir(&self.root).args(["xtask", "slice"]);
        if arguments.clean {
            command.arg("--clean");
        }
        if let Some(name) = &arguments.device {
            command.arg("--device").arg(self.known_device(name)?);
        }

        let run_id = slice::new_run_id()?;
        let dir = slice::run_dir(&self.root, &run_id)?;
        fs::create_dir_all(&dir)?;
        let log = File::create(dir.join(SLICE_LOG))?;
        let child = command
            .args(["--run-id", &run_id])
            .env("NIXY_AGENT", &agent)
            .env("NIXY_TASK", &arguments.task)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        self.running = Some((run_id.clone(), child));
        Ok(json!({
            "run_id": run_id,
            "status": "running",
            "agent": agent,
            "next": format!("call get_run with this run_id and wait_seconds {MAX_WAIT_SECONDS}"),
        }))
    }

    fn get_run(&mut self, arguments: &GetRun) -> ToolResult {
        let run_id = match &arguments.run_id {
            Some(run_id) => run_id.clone(),
            None => slice::latest_run(&self.root)?.ok_or("no slice has run yet")?,
        };
        let dir = slice::existing_run(&self.root, &run_id)?;
        let wait = Duration::from_secs(arguments.wait_seconds.min(MAX_WAIT_SECONDS));
        let started = Instant::now();
        while self.is_running(&run_id)? && started.elapsed() < wait {
            thread::sleep(Duration::from_millis(200));
        }
        // Ask before reading, so that a run ending in between is not reported
        // as stopped without a result.
        let running = self.is_running(&run_id)?;
        report::describe(&run_id, &dir, running)
    }

    fn is_running(&mut self, run_id: &str) -> Result<bool, Box<dyn Error>> {
        match &mut self.running {
            Some((own, child)) if own == run_id => Ok(child.try_wait()?.is_none()),
            _ => slice::holds_lock(&self.root, run_id),
        }
    }

    fn read_log(&self, arguments: &ReadLog) -> ToolResult {
        let dir = slice::existing_run(&self.root, &arguments.run_id)?;
        let path = match arguments.step {
            Some(step) => {
                report::step_log(&dir, step)?.ok_or_else(|| format!("step {step} has no log"))?
            }
            None => dir.join(SLICE_LOG),
        };
        let lines = arguments.lines.unwrap_or(100).min(MAX_LOG_LINES);
        Ok(json!({"path": path, "tail": report::tail(&path, lines)?}))
    }
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, Box<dyn Error>> {
    serde_json::from_value(arguments).map_err(|error| format!("invalid arguments: {error}").into())
}

/// Directories under `devices/` that hold a description, sorted.
fn device_names(root: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(root.join("devices"))? {
        let entry = entry?;
        if entry.path().join("device.yaml").is_file()
            && let Ok(name) = entry.file_name().into_string()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn device_path(name: &str) -> String {
    format!("devices/{name}/device.yaml")
}

fn tools() -> Value {
    let run_id = json!({"type": "string", "description": "Run ID from run_slice."});
    json!([
        {
            "name": "list_devices",
            "description": "List the device descriptions that the slice can run, and whether each is valid.",
            "inputSchema": {"type": "object", "additionalProperties": false},
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "run_slice",
            "description": "Start the simulated slice and return its run_id at once. It builds \
                firmware from the device description, runs the chain, injects every fault type and \
                checks the result, which takes one to several minutes. One slice runs at a time.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "Card or task you are working on, for the run log."},
                    "agent": {"type": "string", "description": "Your agent profile, for the run log. Default: this client's name."},
                    "device": {"type": "string", "description": "Device name from list_devices. Default: the reference device."},
                    "clean": {"type": "boolean", "default": true, "description": "Rebuild the chain from scratch. Check 7 needs it."},
                },
                "required": ["task"],
                "additionalProperties": false,
            },
        },
        {
            "name": "get_run",
            "description": "Get a run's status (running, pass, fail, or stopped without a result), \
                its eight checks with evidence, and its run log. After a failure it includes the \
                end of the output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "Run ID from run_slice. Default: the latest run."},
                    "wait_seconds": {
                        "type": "integer", "minimum": 0, "maximum": MAX_WAIT_SECONDS, "default": 0,
                        "description": "Wait up to this long for a running slice to end.",
                    },
                },
                "additionalProperties": false,
            },
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "read_log",
            "description": "Read the end of one step's output, or of the slice command's own output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": run_id,
                    "step": {"type": "integer", "minimum": 1, "description": "Step number from the run log. Default: the slice command."},
                    "lines": {"type": "integer", "minimum": 1, "maximum": MAX_LOG_LINES, "default": 100},
                },
                "required": ["run_id"],
                "additionalProperties": false,
            },
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "debug_firmware",
            "description": "Run the node firmware in simulation until it reaches a source line, \
                and read its variables, expressions, registers and backtrace there. If it does \
                not get there in time, the report says where it was. The first call builds the \
                firmware, which can take a minute.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "breakpoints": {
                        "type": "array", "items": {"type": "string"}, "minItems": 1,
                        "description": "Places to stop at, as GDB writes them: main.rs:224, or stm32_node::record_id.",
                    },
                    "expressions": {
                        "type": "array", "items": {"type": "string"},
                        "description": "Rust expressions to evaluate at each stop, such as link.interval_ms.",
                    },
                    "device": {"type": "string", "description": "Device name from list_devices. Default: the reference device."},
                    "stops": {"type": "integer", "minimum": 1, "maximum": debug::MAX_STOPS, "default": 1},
                    "seconds": {
                        "type": "integer", "minimum": 1, "maximum": debug::MAX_SECONDS, "default": 20,
                        "description": "How long the simulation may run before giving up.",
                    },
                },
                "required": ["breakpoints"],
                "additionalProperties": false,
            },
        },
    ])
}
