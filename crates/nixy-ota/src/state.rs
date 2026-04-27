//! OTA update state machine.
//!
//! The state machine enforces safe sequencing of update steps and makes it
//! impossible to skip the verification phase, in accordance with
//! ISO 26262-8 requirements for OTA.

use serde::{Deserialize, Serialize};

/// States of the OTA update state machine.
///
/// Transitions are enforced by [`UpdateState::transition`] and follow the
/// directed-acyclic graph documented in the crate-level rustdoc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    /// No update in progress.  The system is idle.
    Idle,
    /// Checking the update server for a new manifest.
    Checking,
    /// A new update was found; the package is being downloaded.
    Downloading {
        /// Version string from the manifest.
        version: String,
        /// Bytes downloaded so far.
        bytes_downloaded: u64,
        /// Total bytes expected.
        total_bytes: u64,
    },
    /// Download complete; verifying SHA-256 integrity.
    Verifying {
        /// Version being verified.
        version: String,
    },
    /// Integrity confirmed; applying the update.
    Applying {
        /// Version being applied.
        version: String,
    },
    /// Update applied successfully.  System may need reboot.
    Complete {
        /// The new version now running (or pending reboot).
        version: String,
    },
    /// Update failed at `failed_at` step.
    Failed {
        /// Human-readable reason for failure.
        reason: String,
    },
    /// Rolling back to the previous known-good version.
    RollingBack {
        /// Version to roll back to.
        target_version: String,
    },
}

impl UpdateState {
    /// Attempt to transition to `next`.
    ///
    /// Only valid transitions are permitted.  Invalid transitions leave the
    /// state unchanged and return an error, preventing the update pipeline
    /// from reaching an inconsistent state.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::Ota`] for invalid transitions.
    pub fn transition(&mut self, next: UpdateState) -> nixy_common::Result<()> {
        let valid = match (&*self, &next) {
            (UpdateState::Idle, UpdateState::Checking) => true,
            (UpdateState::Checking, UpdateState::Downloading { .. }) => true,
            (UpdateState::Checking, UpdateState::Idle) => true, // no update found
            (UpdateState::Downloading { .. }, UpdateState::Verifying { .. }) => true,
            (UpdateState::Downloading { .. }, UpdateState::Failed { .. }) => true,
            (UpdateState::Verifying { .. }, UpdateState::Applying { .. }) => true,
            (UpdateState::Verifying { .. }, UpdateState::Failed { .. }) => true,
            (UpdateState::Applying { .. }, UpdateState::Complete { .. }) => true,
            (UpdateState::Applying { .. }, UpdateState::Failed { .. }) => true,
            (UpdateState::Failed { .. }, UpdateState::RollingBack { .. }) => true,
            (UpdateState::Failed { .. }, UpdateState::Idle) => true,
            (UpdateState::RollingBack { .. }, UpdateState::Idle) => true,
            (UpdateState::Complete { .. }, UpdateState::Idle) => true,
            _ => false,
        };

        if valid {
            *self = next;
            Ok(())
        } else {
            Err(nixy_common::EdgeError::Ota(format!(
                "invalid OTA state transition: {self:?} → {next:?}"
            )))
        }
    }

    /// Returns `true` when the state machine is in a terminal non-idle state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self, UpdateState::Complete { .. } | UpdateState::Failed { .. })
    }

    /// Returns the current version being processed, if any.
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        match self {
            UpdateState::Downloading { version, .. }
            | UpdateState::Verifying { version }
            | UpdateState::Applying { version }
            | UpdateState::Complete { version } => Some(version),
            UpdateState::RollingBack { target_version } => Some(target_version),
            _ => None,
        }
    }
}

impl std::fmt::Display for UpdateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => write!(f, "Idle"),
            Self::Checking => write!(f, "Checking for updates"),
            Self::Downloading { version, bytes_downloaded, total_bytes } => {
                let pct = if *total_bytes > 0 {
                    *bytes_downloaded * 100 / total_bytes
                } else {
                    0
                };
                write!(f, "Downloading v{version} ({pct}%)")
            }
            Self::Verifying { version } => write!(f, "Verifying v{version}"),
            Self::Applying { version } => write!(f, "Applying v{version}"),
            Self::Complete { version } => write!(f, "Complete (v{version})"),
            Self::Failed { reason } => write!(f, "Failed: {reason}"),
            Self::RollingBack { target_version } => {
                write!(f, "Rolling back to v{target_version}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_happy_path() {
        let mut s = UpdateState::Idle;
        s.transition(UpdateState::Checking).expect("idle→checking");
        s.transition(UpdateState::Downloading {
            version: "1.1.0".into(),
            bytes_downloaded: 0,
            total_bytes: 1024,
        })
        .expect("checking→downloading");
        s.transition(UpdateState::Verifying {
            version: "1.1.0".into(),
        })
        .expect("downloading→verifying");
        s.transition(UpdateState::Applying {
            version: "1.1.0".into(),
        })
        .expect("verifying→applying");
        s.transition(UpdateState::Complete {
            version: "1.1.0".into(),
        })
        .expect("applying→complete");
        assert!(s.is_terminal());
        assert_eq!(s.version(), Some("1.1.0"));
    }

    #[test]
    fn invalid_transition_rejected() {
        let mut s = UpdateState::Idle;
        let result = s.transition(UpdateState::Applying {
            version: "1.0.0".into(),
        });
        assert!(result.is_err());
        // State must remain unchanged
        assert_eq!(s, UpdateState::Idle);
    }

    #[test]
    fn failure_then_rollback() {
        let mut s = UpdateState::Failed {
            reason: "hash mismatch".into(),
        };
        s.transition(UpdateState::RollingBack {
            target_version: "1.0.0".into(),
        })
        .expect("failed→rolling_back");
        s.transition(UpdateState::Idle).expect("rolling_back→idle");
        assert_eq!(s, UpdateState::Idle);
    }

    #[test]
    fn display_downloading_progress() {
        let s = UpdateState::Downloading {
            version: "2.0.0".into(),
            bytes_downloaded: 512,
            total_bytes: 1024,
        };
        let disp = s.to_string();
        assert!(disp.contains("50%"));
    }
}
