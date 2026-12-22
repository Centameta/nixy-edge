//! Structured simulation errors.
//!
//! Every fallible engine operation returns [`SimError`] instead of panicking.
//! Errors carry the offending element, probe, net, or matrix column so callers
//! (CLI, WASM facade, tests) can render structured JSON diagnostics.

use std::fmt;

use circuit_core::Diagnostic;

/// Error returned by [`crate::Engine`] operations and snapshot decoding.
#[derive(Debug, Clone, PartialEq)]
pub enum SimError {
    /// Circuit Netlist JSON could not be parsed.
    Json(String),
    /// Netlist failed schema validation or ERC with error-severity diagnostics.
    InvalidNetlist {
        /// Error-severity diagnostics reported by `circuit-core`.
        diagnostics: Vec<Diagnostic>,
    },
    /// Netlist has no ground net to anchor node voltages.
    NoGround,
    /// A component pin references a net that is not declared in the netlist.
    UnknownNet {
        /// Undeclared net id.
        net: String,
    },
    /// Requested component does not exist or has the wrong kind.
    UnknownComponent {
        /// Component id from the caller.
        component: String,
    },
    /// Requested probe does not exist in the loaded netlist.
    UnknownProbe {
        /// Probe id from the caller.
        probe: String,
    },
    /// Input change or driver state was rejected.
    InvalidInput {
        /// Component id the input targeted.
        component: String,
        /// Human-readable reason.
        message: String,
    },
    /// Step size must be a positive integer number of nanoseconds.
    InvalidStepSize {
        /// Rejected step size in nanoseconds.
        step_ns: u64,
    },
    /// Requested duration is not an integer multiple of the engine step size.
    InvalidDuration {
        /// Rejected duration in nanoseconds.
        duration_ns: u64,
        /// Engine fixed step in nanoseconds.
        step_ns: u64,
    },
    /// Simulation time would overflow `u64` nanoseconds.
    TimeOverflow,
    /// Modified nodal analysis matrix was singular at a simulation time.
    Singular {
        /// Simulation time in nanoseconds when the solve failed.
        time_ns: u64,
        /// Matrix column where elimination found no usable pivot.
        column: usize,
    },
    /// Diode piecewise-linear iteration did not settle.
    NonConvergent {
        /// Component id of the first diode in the netlist.
        component: String,
    },
    /// A numerical solve produced a non-finite value.
    NonFinite {
        /// Human-readable context.
        message: String,
    },
    /// Snapshot is malformed or does not match the loaded netlist.
    InvalidSnapshot {
        /// Human-readable reason.
        message: String,
    },
}

impl fmt::Display for SimError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(message) => write!(formatter, "invalid netlist JSON: {message}"),
            Self::InvalidNetlist { diagnostics } => {
                let first = diagnostics.first().map_or_else(
                    || "unknown diagnostic".to_owned(),
                    |d| format!("{}: {}", d.code, d.message),
                );
                write!(
                    formatter,
                    "netlist has {} error diagnostic(s); first: {first}",
                    diagnostics.len()
                )
            }
            Self::NoGround => formatter.write_str("netlist has no ground net"),
            Self::UnknownNet { net } => write!(formatter, "unknown net `{net}`"),
            Self::UnknownComponent { component } => {
                write!(formatter, "unknown component `{component}`")
            }
            Self::UnknownProbe { probe } => write!(formatter, "unknown probe `{probe}`"),
            Self::InvalidInput { component, message } => {
                write!(formatter, "invalid input for `{component}`: {message}")
            }
            Self::InvalidStepSize { step_ns } => {
                write!(
                    formatter,
                    "step_ns must be greater than zero (got {step_ns})"
                )
            }
            Self::InvalidDuration {
                duration_ns,
                step_ns,
            } => write!(
                formatter,
                "duration_ns {duration_ns} is not a multiple of step_ns {step_ns}"
            ),
            Self::TimeOverflow => formatter.write_str("simulation time overflowed u64 nanoseconds"),
            Self::Singular { time_ns, column } => write!(
                formatter,
                "singular MNA matrix at {time_ns} ns (column {column})"
            ),
            Self::NonConvergent { component } => write!(
                formatter,
                "diode iteration did not converge (starting at `{component}`)"
            ),
            Self::NonFinite { message } => {
                write!(formatter, "non-finite numerical result: {message}")
            }
            Self::InvalidSnapshot { message } => write!(formatter, "invalid snapshot: {message}"),
        }
    }
}

impl std::error::Error for SimError {}
