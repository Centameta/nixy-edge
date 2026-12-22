//! Session state and command dispatch for the JSON facade.
//!
//! This module is pure adapter glue: it parses the versioned request
//! envelope, delegates every circuit operation to `circuit-core` or
//! `sim-core`, and encodes the response envelope. It contains no solver
//! physics and no ERC rules.

use circuit_core::{Netlist, Severity};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sim_core::{DEFAULT_STEP_NS, DriveState, Engine, Input, SimError, Snapshot};

use crate::protocol::{
    ERC_FAILED, ErrorPayload, INVALID_JSON, INVALID_NETLIST, INVALID_REQUEST, NO_SESSION, Request,
    Response, SCHEMA_VERSION, SERIALIZATION_FAILED, SESSION_BUSY, UNKNOWN_COMMAND,
    UNSUPPORTED_SCHEMA_VERSION,
};

const FALLBACK_ERROR_JSON: &str = concat!(
    r#"{"status":"error","schema_version":"1.0","error":"#,
    r#"{"code":"serialization_failed","message":"failed to serialize response"}}"#
);

/// Stateful simulation session driven by versioned JSON commands.
///
/// A session holds at most one loaded `sim-core` engine. Commands that need a
/// loaded circuit return a `no_session` error before `load` succeeds. Failed
/// commands leave the session unchanged.
#[derive(Debug, Default)]
pub struct Session {
    engine: Option<Engine>,
}

impl Session {
    /// Creates an empty session with no loaded circuit.
    pub fn new() -> Self {
        Self { engine: None }
    }

    /// Returns whether a circuit is currently loaded.
    pub fn is_loaded(&self) -> bool {
        self.engine.is_some()
    }

    /// Handles one versioned JSON command and returns a compact JSON response.
    ///
    /// Never panics: malformed JSON, invalid requests, ERC failures, and
    /// invalid session state are returned as structured error responses.
    pub fn handle(&mut self, request_json: &str) -> String {
        let response = self.dispatch(request_json);
        encode(&response)
    }

    fn dispatch(&mut self, request_json: &str) -> Response {
        let value: Value = match serde_json::from_str(request_json) {
            Ok(value) => value,
            Err(error) => {
                return Response::error(ErrorPayload::new(
                    INVALID_JSON,
                    format!("invalid request JSON: {error}"),
                ));
            }
        };
        let request: Request = match serde_json::from_value(value) {
            Ok(request) => request,
            Err(error) => {
                return Response::error(ErrorPayload::new(
                    INVALID_REQUEST,
                    format!("invalid request envelope: {error}"),
                ));
            }
        };
        if request.schema_version != SCHEMA_VERSION {
            return Response::error(ErrorPayload::new(
                UNSUPPORTED_SCHEMA_VERSION,
                format!(
                    "unsupported schema_version {:?}; expected {:?}",
                    request.schema_version, SCHEMA_VERSION
                ),
            ));
        }
        match request.command.as_str() {
            "validate_circuit" => validate_circuit(request.params),
            "load" => self.load(request.params),
            "step" => self.step(request.params),
            "run" => self.run(request.params),
            "set_input" => self.set_input(request.params),
            "read_pin" => self.read_pin(request.params),
            "probe" => self.probe(request.params),
            "snapshot" => self.snapshot(request.params),
            "restore" => self.restore(request.params),
            other => Response::error(ErrorPayload::new(
                UNKNOWN_COMMAND,
                format!("unknown command {other:?}"),
            )),
        }
    }

    fn load(&mut self, params: Option<Value>) -> Response {
        let params: LoadParams = match parse_params(params) {
            Ok(params) => params,
            Err(error) => return Response::error(error),
        };
        let netlist = match parse_netlist(&params.netlist) {
            Ok(netlist) => netlist,
            Err(error) => return Response::error(error),
        };
        let step_ns = params.step_ns.unwrap_or(DEFAULT_STEP_NS);
        match Engine::load_with_step(&netlist, step_ns) {
            Ok(engine) => {
                let data = json!({
                    "netlist_id": engine.netlist_id(),
                    "step_ns": engine.step_ns(),
                    "time_ns": engine.time_ns(),
                });
                self.engine = Some(engine);
                Response::ok(data)
            }
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }

    fn step(&mut self, params: Option<Value>) -> Response {
        if let Err(error) = parse_no_params(params) {
            return Response::error(error);
        }
        let Some(engine) = self.engine.as_mut() else {
            return Response::error(no_session_error());
        };
        match engine.step() {
            Ok(time_ns) => Response::ok(json!({ "time_ns": time_ns })),
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }

    fn run(&mut self, params: Option<Value>) -> Response {
        let params: RunParams = match parse_params(params) {
            Ok(params) => params,
            Err(error) => return Response::error(error),
        };
        let Some(engine) = self.engine.as_mut() else {
            return Response::error(no_session_error());
        };
        match engine.run(params.duration_ns) {
            Ok(time_ns) => Response::ok(json!({ "time_ns": time_ns })),
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }

    fn set_input(&mut self, params: Option<Value>) -> Response {
        let params: SetInputParams = match parse_params(params) {
            Ok(params) => params,
            Err(error) => return Response::error(error),
        };
        let input = match params.input {
            InputSpec::Switch { component, closed } => Input::Switch { component, closed },
            InputSpec::PinDrive { component, state } => Input::PinDrive { component, state },
        };
        let Some(engine) = self.engine.as_mut() else {
            return Response::error(no_session_error());
        };
        match engine.set_input(input) {
            Ok(()) => Response::ok(json!({ "time_ns": engine.time_ns() })),
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }

    fn read_pin(&mut self, params: Option<Value>) -> Response {
        let params: PinParams = match parse_params(params) {
            Ok(params) => params,
            Err(error) => return Response::error(error),
        };
        let Some(engine) = self.engine.as_ref() else {
            return Response::error(no_session_error());
        };
        match engine.read_pin(&params.component) {
            Ok(reading) => Response::ok(json!({
                "component": params.component,
                "logic": reading.logic.as_str(),
                "voltage_v": reading.voltage_v,
                "threshold_v": reading.threshold_v,
                "time_ns": engine.time_ns(),
            })),
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }

    fn probe(&mut self, params: Option<Value>) -> Response {
        let params: ProbeParams = match parse_params(params) {
            Ok(params) => params,
            Err(error) => return Response::error(error),
        };
        let Some(engine) = self.engine.as_ref() else {
            return Response::error(no_session_error());
        };
        match engine.probe(&params.probe) {
            Ok(sample) => match serde_json::to_value(sample) {
                Ok(value) => Response::ok(value),
                Err(error) => Response::error(ErrorPayload::new(
                    SERIALIZATION_FAILED,
                    format!("failed to encode probe sample: {error}"),
                )),
            },
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }

    fn snapshot(&mut self, params: Option<Value>) -> Response {
        if let Err(error) = parse_no_params(params) {
            return Response::error(error);
        }
        let Some(engine) = self.engine.as_ref() else {
            return Response::error(no_session_error());
        };
        let snapshot = engine.snapshot();
        match serde_json::to_value(&snapshot) {
            Ok(value) => Response::ok(value),
            Err(error) => Response::error(ErrorPayload::new(
                SERIALIZATION_FAILED,
                format!("failed to encode snapshot: {error}"),
            )),
        }
    }

    fn restore(&mut self, params: Option<Value>) -> Response {
        let params: RestoreParams = match parse_params(params) {
            Ok(params) => params,
            Err(error) => return Response::error(error),
        };
        let Some(engine) = self.engine.as_mut() else {
            return Response::error(no_session_error());
        };
        let snapshot: Snapshot = match serde_json::from_value(params.snapshot) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return Response::error(ErrorPayload::new(
                    "invalid_snapshot",
                    format!("invalid snapshot: {error}"),
                ));
            }
        };
        match engine.restore(&snapshot) {
            Ok(()) => Response::ok(json!({ "time_ns": engine.time_ns() })),
            Err(error) => Response::error(sim_error_payload(error)),
        }
    }
}

/// Returns the response used when the module's default session is re-entered.
pub(crate) fn session_busy_response() -> String {
    encode(&Response::error(ErrorPayload::new(
        SESSION_BUSY,
        "session is already borrowed by an active command",
    )))
}

fn encode(response: &Response) -> String {
    match serde_json::to_string(response) {
        Ok(json) => json,
        Err(_) => FALLBACK_ERROR_JSON.to_owned(),
    }
}

fn validate_circuit(params: Option<Value>) -> Response {
    let params: NetlistParams = match parse_params(params) {
        Ok(params) => params,
        Err(error) => return Response::error(error),
    };
    let netlist = match parse_netlist(&params.netlist) {
        Ok(netlist) => netlist,
        Err(error) => return Response::error(error),
    };
    let diagnostics = netlist.erc();
    let error_count = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .count();
    if error_count > 0 {
        return Response::error(
            ErrorPayload::new(
                ERC_FAILED,
                format!("netlist has {error_count} error diagnostic(s)"),
            )
            .with_diagnostics(diagnostics),
        );
    }
    Response::ok(json!({
        "valid": true,
        "netlist_id": netlist.id.as_str(),
        "diagnostics": diagnostics,
    }))
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, ErrorPayload> {
    let value = params.unwrap_or(Value::Null);
    serde_json::from_value(value)
        .map_err(|error| ErrorPayload::new(INVALID_REQUEST, format!("invalid params: {error}")))
}

fn parse_no_params(params: Option<Value>) -> Result<(), ErrorPayload> {
    match params {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(map)) if map.is_empty() => Ok(()),
        Some(_) => Err(ErrorPayload::new(
            INVALID_REQUEST,
            "this command takes no params",
        )),
    }
}

fn parse_netlist(value: &Value) -> Result<Netlist, ErrorPayload> {
    serde_json::from_value(value.clone()).map_err(|error| {
        ErrorPayload::new(
            INVALID_NETLIST,
            format!("invalid Circuit Netlist 1.0 JSON: {error}"),
        )
    })
}

fn no_session_error() -> ErrorPayload {
    ErrorPayload::new(
        NO_SESSION,
        "no circuit loaded; call load before this command",
    )
}

fn sim_error_payload(error: SimError) -> ErrorPayload {
    let message = error.to_string();
    match error {
        SimError::Json(_) => ErrorPayload::new(INVALID_NETLIST, message),
        SimError::InvalidNetlist { diagnostics } => {
            ErrorPayload::new(ERC_FAILED, message).with_diagnostics(diagnostics)
        }
        SimError::NoGround => ErrorPayload::new("no_ground", message),
        SimError::UnknownNet { net } => {
            ErrorPayload::new("unknown_net", message).with_details(json!({ "net": net }))
        }
        SimError::UnknownComponent { component } => ErrorPayload::new("unknown_component", message)
            .with_details(json!({ "component": component })),
        SimError::UnknownProbe { probe } => {
            ErrorPayload::new("unknown_probe", message).with_details(json!({ "probe": probe }))
        }
        SimError::InvalidInput { component, .. } => ErrorPayload::new("invalid_input", message)
            .with_details(json!({ "component": component })),
        SimError::InvalidStepSize { step_ns } => ErrorPayload::new("invalid_step_size", message)
            .with_details(json!({ "step_ns": step_ns })),
        SimError::InvalidDuration {
            duration_ns,
            step_ns,
        } => ErrorPayload::new("invalid_duration", message)
            .with_details(json!({ "duration_ns": duration_ns, "step_ns": step_ns })),
        SimError::TimeOverflow => ErrorPayload::new("time_overflow", message),
        SimError::Singular { time_ns, column } => ErrorPayload::new("singular_matrix", message)
            .with_details(json!({ "time_ns": time_ns, "column": column })),
        SimError::NonConvergent { component } => ErrorPayload::new("non_convergent", message)
            .with_details(json!({ "component": component })),
        SimError::NonFinite { .. } => ErrorPayload::new("non_finite", message),
        SimError::InvalidSnapshot { .. } => ErrorPayload::new("invalid_snapshot", message),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetlistParams {
    netlist: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadParams {
    netlist: Value,
    #[serde(default)]
    step_ns: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunParams {
    duration_ns: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetInputParams {
    input: InputSpec,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum InputSpec {
    Switch {
        component: String,
        closed: bool,
    },
    PinDrive {
        component: String,
        state: DriveState,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinParams {
    component: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeParams {
    probe: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreParams {
    snapshot: Value,
}
