//! OTA update manager – orchestrates the full update lifecycle.

use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::{error, info, warn};

use nixy_common::Result;

use crate::{
    package::{OtaManifest, OtaTarget},
    state::UpdateState,
};

/// Configuration for the OTA manager.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct OtaConfig {
    /// Base URL of the update server (e.g., `"https://update.nixy-edge.io"`).
    pub server_url: String,
    /// How often to check for updates, in seconds.
    #[serde(default = "OtaConfig::default_check_interval")]
    pub check_interval_secs: u64,
    /// Currently running version string.
    pub current_version: String,
}

impl OtaConfig {
    fn default_check_interval() -> u64 {
        3600
    }
}

/// Manages the complete OTA update lifecycle for one device.
///
/// The manager is `Clone`-able through its inner `Arc<Mutex<…>>` so it can be
/// shared between the periodic-check task and the MQTT command handler.
#[derive(Clone)]
pub struct OtaManager {
    config: OtaConfig,
    state: Arc<Mutex<UpdateState>>,
}

impl OtaManager {
    /// Create a new [`OtaManager`] starting in the [`UpdateState::Idle`] state.
    pub fn new(config: OtaConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(UpdateState::Idle)),
        }
    }

    /// Return a snapshot of the current update state.
    pub async fn state(&self) -> UpdateState {
        self.state.lock().await.clone()
    }

    /// Check the update server for a new manifest.
    ///
    /// In a full implementation this would issue an HTTP GET to
    /// `{server_url}/manifest/{target}`.  Here we demonstrate the state-machine
    /// transitions without an actual HTTP client dependency.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::Ota`] on state transition errors.
    pub async fn check_for_update(
        &self,
        target: &OtaTarget,
    ) -> Result<Option<OtaManifest>> {
        {
            let mut state = self.state.lock().await;
            state.transition(UpdateState::Checking)?;
        }

        info!(
            target = %target,
            server = %self.config.server_url,
            "Checking for OTA update"
        );

        // Simulate: in production, HTTP GET manifest from server here.
        // Return None (no update) for the reference implementation.
        {
            let mut state = self.state.lock().await;
            state.transition(UpdateState::Idle)?;
        }

        Ok(None)
    }

    /// Apply a pre-verified manifest.
    ///
    /// Drives the state machine through Downloading → Verifying → Applying →
    /// Complete, or transitions to Failed / RollingBack on error.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::Ota`] on failure.
    pub async fn apply(&self, manifest: OtaManifest, payload: Vec<u8>) -> Result<()> {
        // Verify integrity before touching state
        manifest.verify_payload(&payload)?;

        let version = manifest.version.clone();

        // Downloading (0/total bytes already fetched by the caller)
        {
            let mut s = self.state.lock().await;
            s.transition(UpdateState::Downloading {
                version: version.clone(),
                bytes_downloaded: manifest.size_bytes,
                total_bytes: manifest.size_bytes,
            })?;
        }

        // Verifying
        {
            let mut s = self.state.lock().await;
            s.transition(UpdateState::Verifying {
                version: version.clone(),
            })?;
        }

        info!(version = %version, "OTA package verified – applying");

        // Applying
        {
            let mut s = self.state.lock().await;
            s.transition(UpdateState::Applying {
                version: version.clone(),
            })?;
        }

        // In production: write firmware image, trigger NixOS switch, etc.
        // For now, log and complete.
        match self.perform_apply(&manifest).await {
            Ok(()) => {
                let mut s = self.state.lock().await;
                s.transition(UpdateState::Complete {
                    version: version.clone(),
                })?;
                info!(version = %version, "OTA update complete");
                Ok(())
            }
            Err(e) => {
                warn!(error = %e, "OTA apply failed – initiating rollback");
                let mut s = self.state.lock().await;
                s.transition(UpdateState::Failed {
                    reason: e.to_string(),
                })?;
                s.transition(UpdateState::RollingBack {
                    target_version: self.config.current_version.clone(),
                })?;
                s.transition(UpdateState::Idle)?;
                error!(version = %version, "OTA rolled back");
                Err(e)
            }
        }
    }

    /// Platform-specific apply logic.
    ///
    /// On NixOS this would run `nixos-rebuild switch --flake …`.
    /// Here we return `Ok(())` as a stub.
    async fn perform_apply(&self, manifest: &OtaManifest) -> Result<()> {
        info!(
            target = %manifest.target,
            version = %manifest.version,
            "Applying OTA package (stub)"
        );
        Ok(())
    }
}
