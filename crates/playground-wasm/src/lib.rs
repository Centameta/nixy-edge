//! Thin, versioned JSON/WASM facade over `circuit-core` and `sim-core`.
//!
//! `playground-wasm` contains only adapter glue: it parses a versioned JSON
//! request envelope, delegates circuit validation to `circuit-core` and
//! simulation to `sim-core`, and encodes a versioned JSON response envelope.
//! It adds no solver physics, no ERC logic, and no UI/DOM code.
//!
//! The crate builds as both an `rlib` (for host-side tests and native
//! embedders) and a `cdylib` (for the browser via `wasm-bindgen`). The same
//! command handler runs natively and under WASM, so responses are byte-for-byte
//! deterministic across targets.
//!
//! # Example
//!
//! ```
//! use playground_wasm::Session;
//!
//! let netlist = r#"{
//!   "schema_version": "1.0",
//!   "id": "divider",
//!   "components": [
//!     {"id": "V1", "kind": "voltage_source", "voltage": {"value": 10, "unit": "V"},
//!      "pins": {"pos": "in", "neg": "gnd"}},
//!     {"id": "R1", "kind": "resistor", "resistance": {"value": 1000, "unit": "ohm"},
//!      "pins": {"a": "in", "b": "mid"}},
//!     {"id": "R2", "kind": "resistor", "resistance": {"value": 3000, "unit": "ohm"},
//!      "pins": {"a": "mid", "b": "gnd"}}
//!   ],
//!   "nets": [
//!     {"id": "gnd", "kind": "ground"},
//!     {"id": "in", "kind": "signal"},
//!     {"id": "mid", "kind": "signal"}
//!   ],
//!   "probes": [
//!     {"id": "v_mid", "kind": "net_voltage", "net": "mid", "unit": "V"}
//!   ]
//! }"#;
//!
//! let mut session = Session::new();
//! let request = format!(
//!     r#"{{"schema_version":"1.0","command":"load","params":{{"netlist":{netlist}}}}}"#
//! );
//! let response = session.handle(&request);
//! assert!(response.contains(r#""status":"ok""#));
//! let probe = session.handle(
//!     r#"{"schema_version":"1.0","command":"probe","params":{"probe":"v_mid"}}"#,
//! );
//! assert!(probe.contains(r#""status":"ok""#));
//! assert!(probe.contains(r#""probe":"v_mid""#));
//! ```

mod protocol;
mod session;

use std::cell::RefCell;

pub use protocol::{PLAYGROUND_WASM_VERSION, SCHEMA_VERSION};
pub use session::Session;

thread_local! {
    static DEFAULT_SESSION: RefCell<Session> = RefCell::new(Session::new());
}

/// Handles one versioned JSON command against the module's default session.
///
/// This is the entry point used by the WASM export. It never panics:
/// malformed JSON, invalid requests, ERC failures, and invalid session state
/// are returned as structured error responses.
pub fn dispatch(request_json: &str) -> String {
    DEFAULT_SESSION.with(|cell| match cell.try_borrow_mut() {
        Ok(mut session) => session.handle(request_json),
        Err(_) => session::session_busy_response(),
    })
}

/// WASM export: handles one versioned JSON command and returns JSON.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn playground_command(request_json: &str) -> String {
    dispatch(request_json)
}
