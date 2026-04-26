//! `nixy-ota`: Over-the-air (OTA) update manager for nixy-edge vehicle ECUs.
//!
//! Provides full OTA capability comparable to **Sibros DCP** – the only
//! competitor that offers ECU-level firmware updates in addition to
//! telematics-device updates.
//!
//! # Update flow
//!
//! ```text
//! Idle ──► Checking ──► Downloading ──► Verifying ──► Applying
//!           │                                            │
//!           └── (no update) ──► Idle       Complete ◄──┘
//!                                             │
//!                                          Failed ──► Rollback ──► Idle
//! ```
//!
//! # Security
//!
//! * Package manifests are authenticated with a SHA-256 hash of the payload.
//! * In a production deployment the hash would be signed with an asymmetric
//!   key (e.g., Ed25519).  The signing infra is outside the scope of this
//!   reference implementation but the `manifest.signature` field is reserved.
//!
//! # Standards
//!
//! | Standard | Relevance |
//! |----------|-----------|
//! | ISO 26262-8 | Management of safety requirements for OTA |
//! | AUTOSAR AP R22-11 | Update and Configuration Management (UCM) |
//! | SAE J3061 | Cybersecurity guidebook for vehicle systems |

pub mod manager;
pub mod package;
pub mod state;

pub use manager::{OtaConfig, OtaManager};
pub use package::{OtaManifest, OtaTarget};
pub use state::UpdateState;
