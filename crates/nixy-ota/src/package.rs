//! OTA package manifest and target ECU definition.

use serde::{Deserialize, Serialize};

use nixy_common::Timestamp;

/// Target ECU or software component for an OTA update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OtaTarget {
    /// The main nixy-edge daemon itself.
    NixyEdgeDaemon,
    /// NixOS operating-system configuration.
    NixosConfiguration,
    /// A named ECU identified by its J1939 source address.
    Ecu {
        /// Human-readable ECU name (e.g., `"engine_ecu"`).
        name: String,
        /// J1939 source address (0x00–0xFE).
        source_address: u8,
    },
}

impl std::fmt::Display for OtaTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NixyEdgeDaemon => write!(f, "nixy-edge-daemon"),
            Self::NixosConfiguration => write!(f, "nixos-configuration"),
            Self::Ecu { name, source_address } => {
                write!(f, "ecu:{name}@0x{source_address:02X}")
            }
        }
    }
}

/// Manifest for a single OTA update package.
///
/// The manifest is fetched from the update server, verified, and then used to
/// guide the download and application of the update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtaManifest {
    /// Semantic version of the update (e.g., `"1.2.3"`).
    pub version: String,
    /// Target component to update.
    pub target: OtaTarget,
    /// SHA-256 hex digest of the package payload.
    pub sha256: String,
    /// Download URL for the package archive.
    pub download_url: String,
    /// Uncompressed package size in bytes (for progress reporting).
    pub size_bytes: u64,
    /// Whether this update is mandatory (vehicle cannot operate without it).
    pub mandatory: bool,
    /// Human-readable change summary.
    pub changes: Vec<String>,
    /// ISO 8601 release timestamp.
    pub released_at: Timestamp,
    /// Optional Ed25519 signature over `sha256` (hex-encoded).
    #[serde(default)]
    pub signature: Option<String>,
}

impl OtaManifest {
    /// Verify that `payload` matches the manifest SHA-256 hash.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::Integrity`] if the hash does not match.
    pub fn verify_payload(&self, payload: &[u8]) -> nixy_common::Result<()> {
        use sha2::{Digest, Sha256};

        let digest = Sha256::digest(payload);
        let actual = hex::encode(digest);

        if actual != self.sha256 {
            return Err(nixy_common::EdgeError::Integrity(format!(
                "SHA-256 mismatch: expected {}, got {actual}",
                self.sha256
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_manifest(sha256: &str) -> OtaManifest {
        OtaManifest {
            version: "1.0.1".into(),
            target: OtaTarget::NixyEdgeDaemon,
            sha256: sha256.into(),
            download_url: "https://update.example.com/pkg.tar.gz".into(),
            size_bytes: 1024,
            mandatory: false,
            changes: vec!["Fix watchdog timeout".into()],
            released_at: Utc::now(),
            signature: None,
        }
    }

    #[test]
    fn hash_match() {
        use sha2::{Digest, Sha256};
        let payload = b"hello nixy-edge";
        let sha256 = hex::encode(Sha256::digest(payload));
        let manifest = sample_manifest(&sha256);
        assert!(manifest.verify_payload(payload).is_ok());
    }

    #[test]
    fn hash_mismatch() {
        let manifest = sample_manifest("deadbeef");
        let result = manifest.verify_payload(b"wrong data");
        assert!(result.is_err());
    }

    #[test]
    fn ecu_target_display() {
        let t = OtaTarget::Ecu {
            name: "engine_ecu".into(),
            source_address: 0x00,
        };
        assert_eq!(t.to_string(), "ecu:engine_ecu@0x00");
    }
}
