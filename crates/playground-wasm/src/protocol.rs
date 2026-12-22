//! Versioned JSON request/response envelope and structured error payloads.
//!
//! The envelope is deliberately small: every response carries `status`,
//! `schema_version`, and exactly one of `data` or `error`.

use circuit_core::Diagnostic;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Version of the JSON command/response contract implemented by this crate.
pub const SCHEMA_VERSION: &str = "1.0";

/// Crate version (`0.1.0`), mirroring the package manifest.
pub const PLAYGROUND_WASM_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) const INVALID_JSON: &str = "invalid_json";
pub(crate) const INVALID_REQUEST: &str = "invalid_request";
pub(crate) const UNSUPPORTED_SCHEMA_VERSION: &str = "unsupported_schema_version";
pub(crate) const UNKNOWN_COMMAND: &str = "unknown_command";
pub(crate) const INVALID_NETLIST: &str = "invalid_netlist";
pub(crate) const ERC_FAILED: &str = "erc_failed";
pub(crate) const NO_SESSION: &str = "no_session";
pub(crate) const SESSION_BUSY: &str = "session_busy";
pub(crate) const SERIALIZATION_FAILED: &str = "serialization_failed";

/// Parsed request envelope.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) schema_version: String,
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) params: Option<Value>,
}

/// Response envelope. Exactly one of `data` and `error` is populated.
#[derive(Debug, Serialize)]
pub(crate) struct Response {
    status: &'static str,
    schema_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorPayload>,
}

impl Response {
    /// Builds a success response carrying `data`.
    pub(crate) fn ok(data: Value) -> Self {
        Self {
            status: "ok",
            schema_version: SCHEMA_VERSION,
            data: Some(data),
            error: None,
        }
    }

    /// Builds an error response carrying `error`.
    pub(crate) fn error(error: ErrorPayload) -> Self {
        Self {
            status: "error",
            schema_version: SCHEMA_VERSION,
            data: None,
            error: Some(error),
        }
    }
}

/// Structured error payload returned with `status: "error"`.
#[derive(Debug, Serialize)]
pub(crate) struct ErrorPayload {
    /// Stable machine-readable error code.
    pub(crate) code: &'static str,
    /// Human-readable description.
    pub(crate) message: String,
    /// ERC diagnostics when the failure is an ERC error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diagnostics: Option<Vec<Diagnostic>>,
    /// Structured context such as the offending component, probe, or net.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) details: Option<Value>,
}

impl ErrorPayload {
    /// Creates an error with a code and message.
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            diagnostics: None,
            details: None,
        }
    }

    /// Attaches ERC diagnostics.
    pub(crate) fn with_diagnostics(mut self, diagnostics: Vec<Diagnostic>) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    /// Attaches structured context.
    pub(crate) fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}
