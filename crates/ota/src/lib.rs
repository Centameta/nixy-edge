//! `crates/ota` — signed `NIXYOTA1` OTA package format, manifest schema 1,
//! and Ed25519 verification.
//!
//! Implements milestone M4-1 of the signed OTA plan (`docs/m4-signed-ota.md`
//! §4.2 and §7): the `NIXYOTA1` container (build/parse/verify), the schema-1
//! JSON manifest for `pi-os` and `stm32-node` packages, trusted-key lookup by
//! `key_id`, payload/file hash and path/mode validation, the §4.2.4 version
//! decision, and the Embassy Boot 0.7 MCU image signature convention.
//!
//! M5-5 (`docs/m5-scale-analytics.md` §4.5) adds the `model` package kind:
//! [`ModelManifest`] schema 1, [`build_model_package`], verification of the
//! `model.json` + `model-eval.json` payload consistency rules, and
//! [`Package::model_files`] returning the verified payload slices.
//!
//! # Container layout (§4.2.1)
//!
//! All integers are little-endian:
//!
//! ```text
//! offset  size          field
//! 0       8             magic ASCII "NIXYOTA1"
//! 8       2             format version u16 = 1
//! 10      4             manifest_len u32 (1..=65,536)
//! 14      4             payload_len u32 (1..=max package bytes)
//! 18      manifest_len  manifest JSON (UTF-8)
//! ...     payload_len   payload bytes
//! ...     64            Ed25519 signature
//! ```
//!
//! The total file length must equal `18 + manifest_len + payload_len + 64`.
//! The signature is Ed25519 over `b"nixy-edge-ota-package-v1\0" ||
//! manifest_bytes`; `key_id` in the manifest selects the trusted public key.
//!
//! # MCU image signature
//!
//! An `stm32-node` manifest carries `image_signature`: an Ed25519 signature
//! over the 64-byte SHA-512 digest of the raw image bytes, matching Embassy
//! Boot 0.7's `ed25519-dalek` `verify_and_mark_updated` convention.

#![deny(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fmt;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};

/// Container magic: ASCII `NIXYOTA1` (8 bytes) at offset 0.
pub const MAGIC: &[u8; 8] = b"NIXYOTA1";
/// Container format version (`u16`, little-endian at offset 8).
pub const FORMAT_VERSION: u16 = 1;
/// Fixed header size in bytes: magic (8) + version (2) + manifest_len (4) + payload_len (4).
pub const HEADER_LEN: usize = 18;
/// Ed25519 signature size in bytes.
pub const SIGNATURE_LEN: usize = 64;
/// Domain prefix signed together with the manifest bytes.
pub const SIGNATURE_DOMAIN: &[u8] = b"nixy-edge-ota-package-v1\0";
/// Maximum manifest JSON length in bytes (inclusive).
pub const MAX_MANIFEST_BYTES: usize = 65_536;
/// Default maximum payload length in bytes (64 MiB package cap, §4.2.1).
pub const DEFAULT_MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;
/// Manifest schema version supported by this crate.
pub const SCHEMA_VERSION: u32 = 1;
/// Minimum accepted `key_id` and trusted-key entry id.
pub const MIN_KEY_ID: u32 = 1;
/// Maximum accepted `key_id` and trusted-key entry id (the trust list holds 1..=4 keys).
pub const MAX_KEY_ID: u32 = 4;
/// Maximum number of `pi-os` files.
pub const MAX_PI_OS_FILES: usize = 256;
/// Maximum number of `health_check.argv` entries.
pub const MAX_HEALTH_CHECK_ARGV: usize = 16;
/// File mode `0644` (420) allowed for `pi-os` files.
pub const MODE_0644: u32 = 0o644;
/// File mode `0755` (493) allowed for `pi-os` files.
pub const MODE_0755: u32 = 0o755;
/// Fixed `model` payload path of the model artifact (§4.5).
pub const MODEL_FILE: &str = "model.json";
/// Fixed `model` payload path of the evaluation report (§4.5).
pub const MODEL_EVAL_FILE: &str = "model-eval.json";
/// Fixed `model` payload file order: `model.json`, then `model-eval.json`.
pub const MODEL_FILES: [&str; 2] = [MODEL_FILE, MODEL_EVAL_FILE];
/// Default target for `model` packages (M5 server inference).
pub const MODEL_DEFAULT_TARGET: &str = "fleet-server";

/// Result alias for OTA operations.
pub type OtaResult<T> = Result<T, OtaError>;

/// Error type for all OTA container operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OtaError {
    /// Input is shorter than the fixed header.
    #[error("truncated container: got {got} bytes, need at least {need}")]
    Truncated {
        /// Number of bytes required.
        need: usize,
        /// Number of bytes present.
        got: usize,
    },
    /// Container does not start with the `NIXYOTA1` magic.
    #[error("bad container magic: expected NIXYOTA1")]
    BadMagic,
    /// Container format version is not supported.
    #[error("unsupported container format version {0}")]
    UnsupportedFormatVersion(u16),
    /// `manifest_len` is zero or above [`MAX_MANIFEST_BYTES`].
    #[error("invalid manifest_len {len}: must be 1..=65536")]
    ManifestLengthInvalid {
        /// Declared manifest length.
        len: u32,
    },
    /// `payload_len` is zero.
    #[error("invalid payload_len 0: payload must not be empty")]
    PayloadEmpty,
    /// `payload_len` exceeds the configured package cap.
    #[error("payload length {len} exceeds maximum {max}")]
    PayloadOversize {
        /// Declared payload length.
        len: u32,
        /// Configured maximum in bytes.
        max: usize,
    },
    /// Total file length does not match the header lengths.
    #[error("container length mismatch: header declares {expected} bytes, got {got}")]
    LengthMismatch {
        /// Length computed from the header.
        expected: u64,
        /// Actual input length.
        got: u64,
    },
    /// Manifest bytes are not valid JSON.
    #[error("manifest JSON is invalid: {0}")]
    InvalidManifestJson(String),
    /// Manifest JSON does not match the schema-1 field set or field types.
    #[error("manifest shape is invalid: {0}")]
    InvalidManifestShape(String),
    /// Manifest `schema` is not [`SCHEMA_VERSION`].
    #[error("unsupported manifest schema {0}: expected 1")]
    UnsupportedSchema(u32),
    /// Manifest `kind` is not `pi-os`, `stm32-node`, or `model`.
    #[error("unsupported package kind '{0}'")]
    UnsupportedKind(String),
    /// A manifest field violates the schema-1 rules.
    #[error("invalid manifest field '{0}': {1}")]
    InvalidField(&'static str, String),
    /// Manifest `key_id` does not select a key in the trust store.
    #[error("unknown trusted key_id {0}")]
    UnknownKeyId(u32),
    /// Container Ed25519 signature verification failed.
    #[error("container Ed25519 signature verification failed")]
    SignatureInvalid,
    /// Payload length differs from `payload_size`.
    #[error("payload size mismatch: manifest declares {expected}, payload is {got} bytes")]
    PayloadSizeMismatch {
        /// Manifest `payload_size`.
        expected: u32,
        /// Actual payload length.
        got: usize,
    },
    /// Payload SHA-256 differs from `payload_sha256`.
    #[error("payload SHA-256 mismatch: manifest declares {expected}, payload hashes to {got}")]
    PayloadHashMismatch {
        /// Manifest `payload_sha256`.
        expected: String,
        /// Actual lowercase hex SHA-256.
        got: String,
    },
    /// A `pi-os` file slice length does not match its manifest entry.
    #[error("file '{path}' size mismatch: manifest declares {expected}, payload has {got} bytes")]
    FileSizeMismatch {
        /// File path.
        path: String,
        /// Declared file size.
        expected: u32,
        /// Available bytes.
        got: usize,
    },
    /// A `pi-os` file slice hash differs from its manifest entry.
    #[error(
        "file '{path}' SHA-256 mismatch: manifest declares {expected}, payload slice hashes to {got}"
    )]
    FileHashMismatch {
        /// File path.
        path: String,
        /// Declared lowercase hex SHA-256.
        expected: String,
        /// Actual lowercase hex SHA-256.
        got: String,
    },
    /// MCU image SHA-512 differs from `image_sha512`.
    #[error("MCU image SHA-512 mismatch: manifest declares {expected}, payload hashes to {got}")]
    ImageHashMismatch {
        /// Manifest `image_sha512`.
        expected: String,
        /// Actual lowercase hex SHA-512.
        got: String,
    },
    /// MCU `image_signature` did not verify over the SHA-512 digest.
    #[error("MCU image signature verification failed")]
    ImageSignatureInvalid,
    /// A path failed the relative/no-traversal rules.
    #[error("path rejected: {0}")]
    PathRejected(String),
    /// A `pi-os` file mode is not 0644 (420) or 0755 (493).
    #[error("bad mode {mode:#o} for '{path}': expected 0644 (420) or 0755 (493)")]
    BadMode {
        /// File path.
        path: String,
        /// Rejected mode.
        mode: u32,
    },
    /// The package kind does not match the device kind.
    #[error("wrong package kind: expected {expected}, got {got}")]
    WrongKind {
        /// Expected kind.
        expected: PackageKind,
        /// Package kind.
        got: PackageKind,
    },
    /// The package target does not match the device target.
    #[error("wrong target: expected '{expected}', got '{got}'")]
    WrongTarget {
        /// Expected target string.
        expected: String,
        /// Package target string.
        got: String,
    },
    /// The trusted-key JSON or key material is invalid.
    #[error("invalid trusted key: {0}")]
    InvalidTrustedKey(String),
    /// A `model` payload or its `model.json`/`model-eval.json` consistency
    /// rules (§4.5) failed.
    #[error("invalid model payload: {0}")]
    InvalidModelPayload(String),
}

/// Package kind (`kind` manifest field and target family).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PackageKind {
    /// `pi-os` host/Pi release bundle.
    #[serde(rename = "pi-os")]
    PiOs,
    /// `stm32-node` MCU firmware image.
    #[serde(rename = "stm32-node")]
    Stm32Node,
    /// `model` inference model package (`model.json` + `model-eval.json`).
    #[serde(rename = "model")]
    Model,
}

impl PackageKind {
    /// Manifest/wire string for this kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PiOs => "pi-os",
            Self::Stm32Node => "stm32-node",
            Self::Model => "model",
        }
    }

    /// Default device target string for this kind (§4.2.2, §4.5).
    pub const fn default_target(self) -> &'static str {
        match self {
            Self::PiOs => "pi-gateway",
            Self::Stm32Node => "stm32f103rb",
            Self::Model => MODEL_DEFAULT_TARGET,
        }
    }

    /// Parse a manifest `kind` string.
    pub fn parse(value: &str) -> OtaResult<Self> {
        match value {
            "pi-os" => Ok(Self::PiOs),
            "stm32-node" => Ok(Self::Stm32Node),
            "model" => Ok(Self::Model),
            other => Err(OtaError::UnsupportedKind(other.to_string())),
        }
    }
}

impl fmt::Display for PackageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A `pi-os` file entry in payload order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageFile {
    /// Relative path inside the release directory.
    pub path: String,
    /// File size in bytes.
    pub size: u32,
    /// Lowercase hex SHA-256 of the file bytes.
    pub sha256: String,
    /// File mode: 420 (0644) or 493 (0755).
    pub mode: u32,
}

/// `pi-os` health-check command; executed directly (no shell).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    /// argv executed with `cwd = releases/<version>`; `argv[0]` must name a file in `files`.
    pub argv: Vec<String>,
}

/// Schema-1 manifest for `pi-os` packages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PiOsManifest {
    /// Manifest schema version; must be `1`.
    pub schema: u32,
    /// Package kind; must be `PackageKind::PiOs`.
    pub kind: PackageKind,
    /// Device target string (`pi-gateway` by default).
    pub target: String,
    /// Monotonic release number, `> 0`.
    pub version: u32,
    /// Printable ASCII label, 1..=64 chars (e.g. `"0.3.0"`).
    pub label: String,
    /// Trusted key id selecting the verifying key.
    pub key_id: u32,
    /// Lowercase hex SHA-256 of the payload.
    pub payload_sha256: String,
    /// Payload length in bytes; equals the sum of `files[].size`.
    pub payload_size: u32,
    /// Payload files in payload order (1..=256 entries).
    pub files: Vec<PackageFile>,
    /// Signed health check executed after activation.
    pub health_check: HealthCheck,
}

impl PiOsManifest {
    /// Validate schema, common fields, file entries, and health check.
    pub fn validate(&self) -> OtaResult<()> {
        validate_pi_os_manifest(self)
    }
}

/// Schema-1 manifest for `stm32-node` packages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stm32NodeManifest {
    /// Manifest schema version; must be `1`.
    pub schema: u32,
    /// Package kind; must be `PackageKind::Stm32Node`.
    pub kind: PackageKind,
    /// Device target string (`stm32f103rb` by default).
    pub target: String,
    /// Monotonic release number, `> 0`.
    pub version: u32,
    /// Printable ASCII label, 1..=64 chars (e.g. `"0.3.0"`).
    pub label: String,
    /// Trusted key id selecting the verifying key.
    pub key_id: u32,
    /// Lowercase hex SHA-256 of the payload.
    pub payload_sha256: String,
    /// Payload length in bytes.
    pub payload_size: u32,
    /// Lowercase hex SHA-512 of the raw MCU image payload.
    pub image_sha512: String,
    /// Lowercase hex Ed25519 signature over the 64-byte SHA-512 image digest.
    pub image_signature: String,
}

impl Stm32NodeManifest {
    /// Validate schema, common fields, and MCU image fields.
    pub fn validate(&self) -> OtaResult<()> {
        validate_stm32_manifest(self)
    }
}

/// Schema-1 manifest for `model` packages (`docs/m5-scale-analytics.md` §4.5).
///
/// Field order is the canonical manifest JSON order: `schema`, `kind`,
/// `target`, `version`, `label`, `key_id`, `payload_sha256`, `payload_size`,
/// `model_id`, `algorithm`, `feature_schema`, `files`. The payload is the
/// concatenation of exactly two files in fixed order: `model.json`, then
/// `model-eval.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelManifest {
    /// Manifest schema version; must be `1`.
    pub schema: u32,
    /// Package kind; must be `PackageKind::Model`.
    pub kind: PackageKind,
    /// Device target string (`fleet-server` by default).
    pub target: String,
    /// Monotonic release number, `> 0`; must equal `model_version`.
    pub version: u32,
    /// Printable ASCII label, 1..=64 chars.
    pub label: String,
    /// Trusted key id selecting the verifying key.
    pub key_id: u32,
    /// Lowercase hex SHA-256 of the payload (`model.json` + `model-eval.json`).
    pub payload_sha256: String,
    /// Payload length in bytes; equals the sum of `files[].size`.
    pub payload_size: u32,
    /// Model identifier; must equal `model.json`'s `model_id`.
    pub model_id: String,
    /// Algorithm identifier; must equal `model.json`'s `algorithm`.
    pub algorithm: String,
    /// Feature schema; must equal `model.json`'s `feature_schema`.
    pub feature_schema: inference::FeatureSchema,
    /// Fixed two-entry payload file list: `model.json`, `model-eval.json`.
    pub files: Vec<PackageFile>,
}

impl ModelManifest {
    /// Validate schema, common fields, model metadata, and the fixed file set.
    pub fn validate(&self) -> OtaResult<()> {
        validate_model_manifest(self)
    }
}

/// Parsed schema-1 manifest, tagged by package kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Manifest {
    /// `pi-os` manifest.
    PiOs(PiOsManifest),
    /// `stm32-node` manifest.
    Stm32Node(Stm32NodeManifest),
    /// `model` manifest.
    Model(ModelManifest),
}

impl Manifest {
    /// Parse manifest JSON bytes, dispatching on the required `kind` field.
    pub fn from_json_bytes(bytes: &[u8]) -> OtaResult<Self> {
        if bytes.is_empty() || bytes.len() > MAX_MANIFEST_BYTES {
            return Err(OtaError::ManifestLengthInvalid {
                len: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            });
        }
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| OtaError::InvalidManifestJson(error.to_string()))?;
        let kind_value = value.get("kind").ok_or_else(|| {
            OtaError::InvalidManifestShape("missing required field 'kind'".to_string())
        })?;
        let kind_str = kind_value.as_str().ok_or_else(|| {
            OtaError::InvalidManifestShape("field 'kind' must be a string".to_string())
        })?;
        let kind = PackageKind::parse(kind_str)?;
        match kind {
            PackageKind::PiOs => serde_json::from_value::<PiOsManifest>(value)
                .map(Manifest::PiOs)
                .map_err(|error| OtaError::InvalidManifestShape(error.to_string())),
            PackageKind::Stm32Node => serde_json::from_value::<Stm32NodeManifest>(value)
                .map(Manifest::Stm32Node)
                .map_err(|error| OtaError::InvalidManifestShape(error.to_string())),
            PackageKind::Model => serde_json::from_value::<ModelManifest>(value)
                .map(Manifest::Model)
                .map_err(|error| OtaError::InvalidManifestShape(error.to_string())),
        }
    }

    /// Serialize to compact JSON in the schema-1 field order.
    pub fn to_json_bytes(&self) -> OtaResult<Vec<u8>> {
        let bytes = match self {
            Self::PiOs(manifest) => serde_json::to_vec(manifest),
            Self::Stm32Node(manifest) => serde_json::to_vec(manifest),
            Self::Model(manifest) => serde_json::to_vec(manifest),
        }
        .map_err(|error| OtaError::InvalidManifestJson(error.to_string()))?;
        if bytes.is_empty() || bytes.len() > MAX_MANIFEST_BYTES {
            return Err(OtaError::ManifestLengthInvalid {
                len: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            });
        }
        Ok(bytes)
    }

    /// Package kind of this manifest variant.
    pub fn kind(&self) -> PackageKind {
        match self {
            Self::PiOs(_) => PackageKind::PiOs,
            Self::Stm32Node(_) => PackageKind::Stm32Node,
            Self::Model(_) => PackageKind::Model,
        }
    }

    /// Manifest `target` string.
    pub fn target(&self) -> &str {
        match self {
            Self::PiOs(manifest) => &manifest.target,
            Self::Stm32Node(manifest) => &manifest.target,
            Self::Model(manifest) => &manifest.target,
        }
    }

    /// Manifest `version`.
    pub fn version(&self) -> u32 {
        match self {
            Self::PiOs(manifest) => manifest.version,
            Self::Stm32Node(manifest) => manifest.version,
            Self::Model(manifest) => manifest.version,
        }
    }

    /// Manifest `label`.
    pub fn label(&self) -> &str {
        match self {
            Self::PiOs(manifest) => &manifest.label,
            Self::Stm32Node(manifest) => &manifest.label,
            Self::Model(manifest) => &manifest.label,
        }
    }

    /// Manifest `key_id`.
    pub fn key_id(&self) -> u32 {
        match self {
            Self::PiOs(manifest) => manifest.key_id,
            Self::Stm32Node(manifest) => manifest.key_id,
            Self::Model(manifest) => manifest.key_id,
        }
    }

    /// Manifest `payload_sha256` (lowercase hex).
    pub fn payload_sha256(&self) -> &str {
        match self {
            Self::PiOs(manifest) => &manifest.payload_sha256,
            Self::Stm32Node(manifest) => &manifest.payload_sha256,
            Self::Model(manifest) => &manifest.payload_sha256,
        }
    }

    /// Manifest `payload_size`.
    pub fn payload_size(&self) -> u32 {
        match self {
            Self::PiOs(manifest) => manifest.payload_size,
            Self::Stm32Node(manifest) => manifest.payload_size,
            Self::Model(manifest) => manifest.payload_size,
        }
    }

    /// Validate schema, common fields, and kind-specific fields.
    pub fn validate(&self) -> OtaResult<()> {
        match self {
            Self::PiOs(manifest) => validate_pi_os_manifest(manifest),
            Self::Stm32Node(manifest) => validate_stm32_manifest(manifest),
            Self::Model(manifest) => validate_model_manifest(manifest),
        }
    }

    /// Version and payload-hash record for [`decide_version`].
    pub fn version_record(&self) -> OtaResult<VersionRecord> {
        let bytes = hex::decode(self.payload_sha256())
            .map_err(|_| OtaError::InvalidField("payload_sha256", "not valid hex".to_string()))?;
        let payload_sha256: [u8; 32] = bytes.try_into().map_err(|_| {
            OtaError::InvalidField("payload_sha256", "expected 32 bytes".to_string())
        })?;
        Ok(VersionRecord {
            version: self.version(),
            payload_sha256,
        })
    }
}

/// One trusted signing key entry from the `--trusted-keys` JSON file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedKey {
    /// Key id in `1..=4`; selected by the manifest `key_id`.
    pub key_id: u32,
    /// Ed25519 public key, 64 hex chars.
    pub public_key: String,
}

/// Trusted Ed25519 public keys keyed by `key_id` (`1..=4`).
#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    keys: BTreeMap<u32, VerifyingKey>,
}

impl TrustStore {
    /// Create an empty trust store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a trust store from the `--trusted-keys` JSON array (1..=4 entries).
    pub fn from_json_bytes(bytes: &[u8]) -> OtaResult<Self> {
        let entries: Vec<TrustedKey> = serde_json::from_slice(bytes)
            .map_err(|error| OtaError::InvalidTrustedKey(format!("invalid JSON: {error}")))?;
        Self::from_entries(&entries)
    }

    /// Build a trust store from parsed trusted-key entries (1..=4 entries).
    pub fn from_entries(entries: &[TrustedKey]) -> OtaResult<Self> {
        if entries.is_empty() || entries.len() > MAX_KEY_ID as usize {
            return Err(OtaError::InvalidTrustedKey(format!(
                "expected 1..=4 keys, got {}",
                entries.len()
            )));
        }
        let mut store = Self::new();
        for entry in entries {
            store.add_key_hex(entry.key_id, &entry.public_key)?;
        }
        Ok(store)
    }

    /// Add a trusted key from a 32-byte Ed25519 public key.
    pub fn add_key(&mut self, key_id: u32, public_key: [u8; 32]) -> OtaResult<()> {
        validate_key_id(key_id)?;
        let verifying_key = VerifyingKey::from_bytes(&public_key).map_err(|_| {
            OtaError::InvalidTrustedKey(format!("key_id {key_id}: not a valid Ed25519 public key"))
        })?;
        if self.keys.contains_key(&key_id) {
            return Err(OtaError::InvalidTrustedKey(format!(
                "duplicate key_id {key_id}"
            )));
        }
        self.keys.insert(key_id, verifying_key);
        Ok(())
    }

    /// Add a trusted key from a 64-hex-char Ed25519 public key.
    pub fn add_key_hex(&mut self, key_id: u32, public_key: &str) -> OtaResult<()> {
        validate_key_id(key_id)?;
        if public_key.len() != 64 {
            return Err(OtaError::InvalidTrustedKey(format!(
                "key_id {key_id}: public_key must be 64 hex chars, got {}",
                public_key.len()
            )));
        }
        let bytes = hex::decode(public_key).map_err(|_| {
            OtaError::InvalidTrustedKey(format!("key_id {key_id}: public_key is not valid hex"))
        })?;
        let key: [u8; 32] = bytes.try_into().map_err(|_| {
            OtaError::InvalidTrustedKey(format!("key_id {key_id}: public_key must be 32 bytes"))
        })?;
        self.add_key(key_id, key)
    }

    /// Look up a trusted verifying key by `key_id`.
    pub fn get(&self, key_id: u32) -> Option<VerifyingKey> {
        self.keys.get(&key_id).copied()
    }

    /// Whether `key_id` is present in the trust store.
    pub fn contains(&self, key_id: u32) -> bool {
        self.keys.contains_key(&key_id)
    }

    /// Number of trusted keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the trust store has no keys.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// A parsed or built `NIXYOTA1` package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    manifest: Manifest,
    manifest_bytes: Vec<u8>,
    payload: Vec<u8>,
    signature: [u8; SIGNATURE_LEN],
}

impl Package {
    /// Parsed manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Exact manifest JSON bytes covered by the signature.
    pub fn manifest_bytes(&self) -> &[u8] {
        &self.manifest_bytes
    }

    /// Raw payload bytes.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Verified `model.json` and `model-eval.json` payload slices.
    ///
    /// Returns `(model.json bytes, model-eval.json bytes)` for a `model`
    /// package. Both slices are checked against the signed manifest `files`
    /// sizes and SHA-256 hashes before they are returned; call
    /// [`Package::verify_for`] with [`PackageKind::Model`] first so the
    /// manifest and container signature are authenticated.
    pub fn model_files(&self) -> OtaResult<(&[u8], &[u8])> {
        let Manifest::Model(manifest) = &self.manifest else {
            return Err(OtaError::WrongKind {
                expected: PackageKind::Model,
                got: self.manifest.kind(),
            });
        };
        validate_model_manifest(manifest)?;
        model_file_slices(manifest, &self.payload)
    }

    /// Container signature bytes.
    pub fn signature(&self) -> &[u8; SIGNATURE_LEN] {
        &self.signature
    }

    /// Version and payload-hash record for [`decide_version`].
    pub fn version_record(&self) -> OtaResult<VersionRecord> {
        self.manifest.version_record()
    }

    /// Parse a `NIXYOTA1` container using the default 64 MiB package cap.
    pub fn parse(bytes: &[u8]) -> OtaResult<Self> {
        Self::parse_with_limit(bytes, DEFAULT_MAX_PACKAGE_BYTES)
    }

    /// Parse a `NIXYOTA1` container with a caller-supplied maximum payload size.
    pub fn parse_with_limit(bytes: &[u8], max_package_bytes: usize) -> OtaResult<Self> {
        if bytes.len() < MAGIC.len() {
            return Err(OtaError::Truncated {
                need: HEADER_LEN,
                got: bytes.len(),
            });
        }
        if !bytes.starts_with(MAGIC) {
            return Err(OtaError::BadMagic);
        }
        if bytes.len() < HEADER_LEN {
            return Err(OtaError::Truncated {
                need: HEADER_LEN,
                got: bytes.len(),
            });
        }
        let format_version = read_u16_le(bytes, 8)?;
        if format_version != FORMAT_VERSION {
            return Err(OtaError::UnsupportedFormatVersion(format_version));
        }
        let manifest_len = read_u32_le(bytes, 10)?;
        if manifest_len == 0 || manifest_len as usize > MAX_MANIFEST_BYTES {
            return Err(OtaError::ManifestLengthInvalid { len: manifest_len });
        }
        let payload_len = read_u32_le(bytes, 14)?;
        if payload_len == 0 {
            return Err(OtaError::PayloadEmpty);
        }
        if payload_len as usize > max_package_bytes {
            return Err(OtaError::PayloadOversize {
                len: payload_len,
                max: max_package_bytes,
            });
        }
        let expected = HEADER_LEN as u64
            + u64::from(manifest_len)
            + u64::from(payload_len)
            + SIGNATURE_LEN as u64;
        if bytes.len() as u64 != expected {
            return Err(OtaError::LengthMismatch {
                expected,
                got: bytes.len() as u64,
            });
        }
        let manifest_end = HEADER_LEN + manifest_len as usize;
        let payload_end = manifest_end + payload_len as usize;
        let manifest_slice = bytes
            .get(HEADER_LEN..manifest_end)
            .ok_or(OtaError::Truncated {
                need: manifest_end,
                got: bytes.len(),
            })?;
        let payload_slice = bytes
            .get(manifest_end..payload_end)
            .ok_or(OtaError::Truncated {
                need: payload_end,
                got: bytes.len(),
            })?;
        let signature_slice = bytes.get(payload_end..).ok_or(OtaError::Truncated {
            need: payload_end + SIGNATURE_LEN,
            got: bytes.len(),
        })?;
        let manifest = Manifest::from_json_bytes(manifest_slice)?;
        let signature: [u8; SIGNATURE_LEN] =
            signature_slice
                .try_into()
                .map_err(|_| OtaError::LengthMismatch {
                    expected,
                    got: bytes.len() as u64,
                })?;
        Ok(Self {
            manifest,
            manifest_bytes: manifest_slice.to_vec(),
            payload: payload_slice.to_vec(),
            signature,
        })
    }

    /// Serialize to the exact `NIXYOTA1` byte form.
    pub fn to_bytes(&self) -> OtaResult<Vec<u8>> {
        if self.manifest_bytes.is_empty() || self.manifest_bytes.len() > MAX_MANIFEST_BYTES {
            return Err(OtaError::ManifestLengthInvalid {
                len: u32::try_from(self.manifest_bytes.len()).unwrap_or(u32::MAX),
            });
        }
        if self.payload.is_empty() {
            return Err(OtaError::PayloadEmpty);
        }
        if self.payload.len() > DEFAULT_MAX_PACKAGE_BYTES {
            return Err(OtaError::PayloadOversize {
                len: u32::try_from(self.payload.len()).unwrap_or(u32::MAX),
                max: DEFAULT_MAX_PACKAGE_BYTES,
            });
        }
        let manifest_len = self.manifest_bytes.len() as u32;
        let payload_len = self.payload.len() as u32;
        let mut out = Vec::with_capacity(
            HEADER_LEN + self.manifest_bytes.len() + self.payload.len() + SIGNATURE_LEN,
        );
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&manifest_len.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        out.extend_from_slice(&self.manifest_bytes);
        out.extend_from_slice(&self.payload);
        out.extend_from_slice(&self.signature);
        Ok(out)
    }

    /// Fully verify the container against `store`.
    ///
    /// Checks the manifest schema and fields, selects the trusted key by the
    /// manifest `key_id`, verifies the container Ed25519 signature over
    /// `b"nixy-edge-ota-package-v1\0" || manifest_bytes`, then checks the
    /// payload size/SHA-256 and the kind-specific rules (`pi-os` file
    /// sizes/hashes and `health_check.argv`; `stm32-node` `image_sha512` and
    /// `image_signature`; `model` file sizes/hashes and the
    /// `model.json`/`model-eval.json` consistency rules). Returns the trusted
    /// `key_id` that verified.
    pub fn verify(&self, store: &TrustStore) -> OtaResult<u32> {
        self.manifest.validate()?;
        let key_id = self.manifest.key_id();
        let verifying_key = store.get(key_id).ok_or(OtaError::UnknownKeyId(key_id))?;

        let message = signature_input(&self.manifest_bytes);
        let signature = Signature::from_bytes(&self.signature);
        verifying_key
            .verify(&message, &signature)
            .map_err(|_| OtaError::SignatureInvalid)?;

        validate_payload(&self.manifest, &self.payload, &verifying_key)?;
        Ok(key_id)
    }

    /// Verify the package and require the device's exact kind and target.
    ///
    /// This is the device/fleet target gate from §4.2.2 (`pi-os` devices
    /// compare `pi-gateway`, `stm32-node` devices compare `stm32f103rb`).
    pub fn verify_for(
        &self,
        store: &TrustStore,
        expected_kind: PackageKind,
        expected_target: &str,
    ) -> OtaResult<u32> {
        let key_id = self.verify(store)?;
        if self.manifest.kind() != expected_kind {
            return Err(OtaError::WrongKind {
                expected: expected_kind,
                got: self.manifest.kind(),
            });
        }
        if self.manifest.target() != expected_target {
            return Err(OtaError::WrongTarget {
                expected: expected_target.to_string(),
                got: self.manifest.target().to_string(),
            });
        }
        Ok(key_id)
    }
}

/// Input file for [`build_pi_os_package`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiOsFile {
    /// Relative path inside the release directory.
    pub path: String,
    /// File mode: 420 (0644) or 493 (0755).
    pub mode: u32,
    /// File bytes, concatenated in payload order.
    pub data: Vec<u8>,
}

/// Build and sign a `pi-os` package from files, health check argv, and metadata.
///
/// File hashes/sizes, `payload_sha256`, and `payload_size` are computed from
/// the file bytes; the manifest is validated and the payload checked before
/// the container signature is created.
pub fn build_pi_os_package(
    target: &str,
    version: u32,
    label: &str,
    key_id: u32,
    files: &[PiOsFile],
    health_check: &HealthCheck,
    signing_key: &SigningKey,
) -> OtaResult<Package> {
    if files.is_empty() || files.len() > MAX_PI_OS_FILES {
        return Err(OtaError::InvalidField(
            "files",
            format!("must contain 1..=256 entries, got {}", files.len()),
        ));
    }
    let mut payload = Vec::new();
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        let new_len = payload.len().saturating_add(file.data.len());
        if file.data.len() > DEFAULT_MAX_PACKAGE_BYTES || new_len > DEFAULT_MAX_PACKAGE_BYTES {
            return Err(OtaError::PayloadOversize {
                len: u32::try_from(new_len).unwrap_or(u32::MAX),
                max: DEFAULT_MAX_PACKAGE_BYTES,
            });
        }
        entries.push(PackageFile {
            path: file.path.clone(),
            size: file.data.len() as u32,
            sha256: hex::encode(Sha256::digest(&file.data)),
            mode: file.mode,
        });
        payload.extend_from_slice(&file.data);
    }
    if payload.is_empty() {
        return Err(OtaError::PayloadEmpty);
    }
    let manifest = Manifest::PiOs(PiOsManifest {
        schema: SCHEMA_VERSION,
        kind: PackageKind::PiOs,
        target: target.to_string(),
        version,
        label: label.to_string(),
        key_id,
        payload_sha256: hex::encode(Sha256::digest(&payload)),
        payload_size: payload.len() as u32,
        files: entries,
        health_check: health_check.clone(),
    });
    finish_build(manifest, payload, signing_key)
}

/// Build and sign an `stm32-node` package from a raw firmware image.
///
/// `image_sha512` is the SHA-512 of the raw image bytes and `image_signature`
/// is the Ed25519 signature over that 64-byte digest (Embassy Boot 0.7
/// convention).
pub fn build_stm32_node_package(
    target: &str,
    version: u32,
    label: &str,
    key_id: u32,
    image: &[u8],
    signing_key: &SigningKey,
) -> OtaResult<Package> {
    if image.is_empty() {
        return Err(OtaError::PayloadEmpty);
    }
    if image.len() > DEFAULT_MAX_PACKAGE_BYTES {
        return Err(OtaError::PayloadOversize {
            len: u32::try_from(image.len()).unwrap_or(u32::MAX),
            max: DEFAULT_MAX_PACKAGE_BYTES,
        });
    }
    let payload = image.to_vec();
    let manifest = Manifest::Stm32Node(Stm32NodeManifest {
        schema: SCHEMA_VERSION,
        kind: PackageKind::Stm32Node,
        target: target.to_string(),
        version,
        label: label.to_string(),
        key_id,
        payload_sha256: hex::encode(Sha256::digest(&payload)),
        payload_size: payload.len() as u32,
        image_sha512: hex::encode(Sha512::digest(&payload)),
        image_signature: hex::encode(sign_mcu_image(&payload, signing_key)),
    });
    finish_build(manifest, payload, signing_key)
}

/// Build and sign a `model` package from exact `model.json` and
/// `model-eval.json` bytes.
///
/// The payload is `model.json` followed by `model-eval.json` (both mode
/// `0644`). The model artifact and evaluation report are parsed and validated
/// with `crates/inference`; the report must pass and reference the same
/// `model_id`, `model_version` (which must equal `version`), and
/// `model_sha256` (SHA-256 of the exact `model.json` bytes). `model_id`,
/// `algorithm`, and `feature_schema` are copied from the parsed model into
/// the manifest.
pub fn build_model_package(
    target: &str,
    version: u32,
    label: &str,
    key_id: u32,
    model_json: &[u8],
    eval_json: &[u8],
    signing_key: &SigningKey,
) -> OtaResult<Package> {
    if model_json.is_empty() {
        return Err(OtaError::InvalidModelPayload(
            "model.json is empty".to_string(),
        ));
    }
    if eval_json.is_empty() {
        return Err(OtaError::InvalidModelPayload(
            "model-eval.json is empty".to_string(),
        ));
    }
    let model = parse_model_artifact(model_json)?;
    if model.model_version != version {
        return Err(OtaError::InvalidField(
            "version",
            format!(
                "must match model.json model_version {}, got {version}",
                model.model_version
            ),
        ));
    }
    let model_sha256 = hex::encode(Sha256::digest(model_json));
    validate_eval_report(eval_json, &model, &model_sha256)?;
    let payload_len = model_json.len().saturating_add(eval_json.len());
    if model_json.len() > DEFAULT_MAX_PACKAGE_BYTES || payload_len > DEFAULT_MAX_PACKAGE_BYTES {
        return Err(OtaError::PayloadOversize {
            len: u32::try_from(payload_len).unwrap_or(u32::MAX),
            max: DEFAULT_MAX_PACKAGE_BYTES,
        });
    }
    let mut payload = Vec::with_capacity(payload_len);
    payload.extend_from_slice(model_json);
    payload.extend_from_slice(eval_json);
    let manifest = Manifest::Model(ModelManifest {
        schema: SCHEMA_VERSION,
        kind: PackageKind::Model,
        target: target.to_string(),
        version,
        label: label.to_string(),
        key_id,
        payload_sha256: hex::encode(Sha256::digest(&payload)),
        payload_size: payload.len() as u32,
        model_id: model.model_id.clone(),
        algorithm: model.algorithm.clone(),
        feature_schema: model.feature_schema.clone(),
        files: vec![
            PackageFile {
                path: MODEL_FILE.to_string(),
                size: model_json.len() as u32,
                sha256: hex::encode(Sha256::digest(model_json)),
                mode: MODE_0644,
            },
            PackageFile {
                path: MODEL_EVAL_FILE.to_string(),
                size: eval_json.len() as u32,
                sha256: hex::encode(Sha256::digest(eval_json)),
                mode: MODE_0644,
            },
        ],
    });
    finish_build(manifest, payload, signing_key)
}

/// 64-byte SHA-512 digest of raw MCU image bytes (Embassy Boot convention).
pub fn mcu_image_digest(image: &[u8]) -> [u8; 64] {
    let digest = Sha512::digest(image);
    let mut out = [0u8; 64];
    out.copy_from_slice(digest.as_slice());
    out
}

/// Sign raw MCU image bytes the Embassy Boot way: Ed25519 over SHA-512(image).
pub fn sign_mcu_image(image: &[u8], signing_key: &SigningKey) -> [u8; SIGNATURE_LEN] {
    let digest = mcu_image_digest(image);
    signing_key.sign(&digest).to_bytes()
}

/// Verify an MCU image signature over the 64-byte SHA-512 digest.
pub fn verify_mcu_image_signature(
    image: &[u8],
    signature: &[u8; SIGNATURE_LEN],
    verifying_key: &VerifyingKey,
) -> OtaResult<()> {
    let digest = mcu_image_digest(image);
    let signature = Signature::from_bytes(signature);
    verifying_key
        .verify(&digest, &signature)
        .map_err(|_| OtaError::ImageSignatureInvalid)
}

/// Recorded package version and payload hash (from the ota-agent state store).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRecord {
    /// Release version.
    pub version: u32,
    /// SHA-256 of the package payload.
    pub payload_sha256: [u8; 32],
}

/// Active/previous/failed version records for the §4.2.4 decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VersionState {
    /// Currently active release.
    pub active: Option<VersionRecord>,
    /// Previous release (rollback target).
    pub previous: Option<VersionRecord>,
    /// Last failed release.
    pub failed: Option<VersionRecord>,
}

/// Ordered §4.2.4 version decision for an incoming package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionDecision {
    /// Same version and payload hash as the active release.
    AlreadyInstalled,
    /// Same version and payload hash as the failed release.
    FailedUnchanged,
    /// Version below the device floor.
    Downgrade,
    /// Same version as the floor with a different payload hash.
    VersionConflict,
    /// Otherwise accept (subject to the remaining checks).
    Accept,
}

/// Apply the §4.2.4 ordered version rules.
///
/// 1. `version == active.version` and same hash → [`VersionDecision::AlreadyInstalled`].
/// 2. `version == failed.version` and same hash → [`VersionDecision::FailedUnchanged`].
/// 3. `version < max(active, previous, failed)` → [`VersionDecision::Downgrade`].
/// 4. `version == max(active, previous, failed)` with a different hash →
///    [`VersionDecision::VersionConflict`].
/// 5. Otherwise [`VersionDecision::Accept`].
pub fn decide_version(state: &VersionState, candidate: VersionRecord) -> VersionDecision {
    if state.active == Some(candidate) {
        return VersionDecision::AlreadyInstalled;
    }
    if state.failed == Some(candidate) {
        return VersionDecision::FailedUnchanged;
    }
    let floor = [state.active, state.previous, state.failed]
        .into_iter()
        .flatten()
        .map(|record| record.version)
        .max()
        .unwrap_or(0);
    if candidate.version < floor {
        return VersionDecision::Downgrade;
    }
    if candidate.version == floor {
        let matches_floor = [state.active, state.previous, state.failed]
            .into_iter()
            .flatten()
            .any(|record| {
                record.version == floor && record.payload_sha256 == candidate.payload_sha256
            });
        if !matches_floor {
            return VersionDecision::VersionConflict;
        }
    }
    VersionDecision::Accept
}

fn finish_build(
    manifest: Manifest,
    payload: Vec<u8>,
    signing_key: &SigningKey,
) -> OtaResult<Package> {
    manifest.validate()?;
    let verifying_key = signing_key.verifying_key();
    validate_payload(&manifest, &payload, &verifying_key)?;
    let manifest_bytes = manifest.to_json_bytes()?;
    let signature = signing_key
        .sign(&signature_input(&manifest_bytes))
        .to_bytes();
    Ok(Package {
        manifest,
        manifest_bytes,
        payload,
        signature,
    })
}

fn signature_input(manifest_bytes: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIGNATURE_DOMAIN.len() + manifest_bytes.len());
    message.extend_from_slice(SIGNATURE_DOMAIN);
    message.extend_from_slice(manifest_bytes);
    message
}

fn read_u16_le(bytes: &[u8], offset: usize) -> OtaResult<u16> {
    let end = offset + 2;
    let slice = bytes.get(offset..end).ok_or(OtaError::Truncated {
        need: end,
        got: bytes.len(),
    })?;
    let mut buf = [0u8; 2];
    buf.copy_from_slice(slice);
    Ok(u16::from_le_bytes(buf))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> OtaResult<u32> {
    let end = offset + 4;
    let slice = bytes.get(offset..end).ok_or(OtaError::Truncated {
        need: end,
        got: bytes.len(),
    })?;
    let mut buf = [0u8; 4];
    buf.copy_from_slice(slice);
    Ok(u32::from_le_bytes(buf))
}

fn validate_key_id(key_id: u32) -> OtaResult<()> {
    if (MIN_KEY_ID..=MAX_KEY_ID).contains(&key_id) {
        Ok(())
    } else {
        Err(OtaError::InvalidTrustedKey(format!(
            "key_id {key_id} must be in 1..=4"
        )))
    }
}

struct CommonFields<'a> {
    schema: u32,
    kind: PackageKind,
    target: &'a str,
    version: u32,
    label: &'a str,
    key_id: u32,
    payload_sha256: &'a str,
    payload_size: u32,
}

fn validate_common(fields: &CommonFields<'_>, expected_kind: PackageKind) -> OtaResult<()> {
    if fields.schema != SCHEMA_VERSION {
        return Err(OtaError::UnsupportedSchema(fields.schema));
    }
    if fields.kind != expected_kind {
        return Err(OtaError::InvalidField(
            "kind",
            format!(
                "expected '{}', got '{}'",
                expected_kind.as_str(),
                fields.kind.as_str()
            ),
        ));
    }
    validate_target(fields.target)?;
    if fields.version == 0 {
        return Err(OtaError::InvalidField("version", "must be > 0".to_string()));
    }
    validate_label(fields.label)?;
    if fields.key_id == 0 {
        return Err(OtaError::InvalidField("key_id", "must be > 0".to_string()));
    }
    validate_lower_hex(fields.payload_sha256, 64, "payload_sha256")?;
    if fields.payload_size == 0 {
        return Err(OtaError::InvalidField(
            "payload_size",
            "must be > 0".to_string(),
        ));
    }
    Ok(())
}

fn validate_target(target: &str) -> OtaResult<()> {
    let valid = !target.is_empty()
        && target.len() <= 64
        && target
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(OtaError::InvalidField(
            "target",
            format!("expected 1..=64 chars of [a-z0-9-], got '{target}'"),
        ))
    }
}

fn validate_label(label: &str) -> OtaResult<()> {
    let valid =
        !label.is_empty() && label.len() <= 64 && label.bytes().all(|b| (0x20..=0x7e).contains(&b));
    if valid {
        Ok(())
    } else {
        Err(OtaError::InvalidField(
            "label",
            "expected 1..=64 printable ASCII chars".to_string(),
        ))
    }
}

fn validate_lower_hex(value: &str, len: usize, field: &'static str) -> OtaResult<()> {
    let valid = value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if valid {
        Ok(())
    } else {
        Err(OtaError::InvalidField(
            field,
            format!("expected {len} lowercase hex chars, got '{}'", value),
        ))
    }
}

fn validate_pi_os_manifest(manifest: &PiOsManifest) -> OtaResult<()> {
    validate_common(
        &CommonFields {
            schema: manifest.schema,
            kind: manifest.kind,
            target: &manifest.target,
            version: manifest.version,
            label: &manifest.label,
            key_id: manifest.key_id,
            payload_sha256: &manifest.payload_sha256,
            payload_size: manifest.payload_size,
        },
        PackageKind::PiOs,
    )?;
    if manifest.files.is_empty() || manifest.files.len() > MAX_PI_OS_FILES {
        return Err(OtaError::InvalidField(
            "files",
            format!("must contain 1..=256 entries, got {}", manifest.files.len()),
        ));
    }
    let mut total: u64 = 0;
    for file in &manifest.files {
        validate_file_path(&file.path)?;
        if file.mode != MODE_0644 && file.mode != MODE_0755 {
            return Err(OtaError::BadMode {
                path: file.path.clone(),
                mode: file.mode,
            });
        }
        validate_lower_hex(&file.sha256, 64, "files.sha256")?;
        total += u64::from(file.size);
    }
    if total != u64::from(manifest.payload_size) {
        return Err(OtaError::InvalidField(
            "files",
            format!(
                "file sizes sum to {total}, payload_size is {}",
                manifest.payload_size
            ),
        ));
    }
    validate_health_check(&manifest.health_check, &manifest.files)?;
    Ok(())
}

fn validate_stm32_manifest(manifest: &Stm32NodeManifest) -> OtaResult<()> {
    validate_common(
        &CommonFields {
            schema: manifest.schema,
            kind: manifest.kind,
            target: &manifest.target,
            version: manifest.version,
            label: &manifest.label,
            key_id: manifest.key_id,
            payload_sha256: &manifest.payload_sha256,
            payload_size: manifest.payload_size,
        },
        PackageKind::Stm32Node,
    )?;
    validate_lower_hex(&manifest.image_sha512, 128, "image_sha512")?;
    validate_lower_hex(&manifest.image_signature, 128, "image_signature")?;
    Ok(())
}

fn validate_model_manifest(manifest: &ModelManifest) -> OtaResult<()> {
    validate_common(
        &CommonFields {
            schema: manifest.schema,
            kind: manifest.kind,
            target: &manifest.target,
            version: manifest.version,
            label: &manifest.label,
            key_id: manifest.key_id,
            payload_sha256: &manifest.payload_sha256,
            payload_size: manifest.payload_size,
        },
        PackageKind::Model,
    )?;
    validate_model_id(&manifest.model_id)?;
    validate_algorithm(&manifest.algorithm)?;
    manifest
        .feature_schema
        .validate()
        .map_err(|error| OtaError::InvalidField("feature_schema", error.to_string()))?;
    validate_model_files(&manifest.files, manifest.payload_size)?;
    Ok(())
}

fn validate_model_id(model_id: &str) -> OtaResult<()> {
    let valid = !model_id.is_empty()
        && model_id.len() <= 64
        && model_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(OtaError::InvalidField(
            "model_id",
            format!("expected 1..=64 chars of [a-z0-9-], got '{model_id}'"),
        ))
    }
}

fn validate_algorithm(algorithm: &str) -> OtaResult<()> {
    let valid = !algorithm.is_empty()
        && algorithm.len() <= 64
        && algorithm
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(OtaError::InvalidField(
            "algorithm",
            format!("expected 1..=64 chars of [a-z0-9_-], got '{algorithm}'"),
        ))
    }
}

/// Validate the fixed two-file `model` payload list: `model.json` then
/// `model-eval.json`, both mode `0644`, non-empty, summing to `payload_size`.
fn validate_model_files(files: &[PackageFile], payload_size: u32) -> OtaResult<()> {
    if files.len() != MODEL_FILES.len() {
        return Err(OtaError::InvalidField(
            "files",
            format!(
                "model packages require exactly 2 files ({}), got {}",
                MODEL_FILES.join(", "),
                files.len()
            ),
        ));
    }
    let mut total: u64 = 0;
    for (file, expected_path) in files.iter().zip(MODEL_FILES) {
        if file.path != expected_path {
            return Err(OtaError::InvalidField(
                "files",
                format!(
                    "expected file '{expected_path}' at this position, got '{}'",
                    file.path
                ),
            ));
        }
        if file.mode != MODE_0644 {
            return Err(OtaError::InvalidField(
                "files",
                format!(
                    "file '{}' mode {:#o} must be 0644 (420)",
                    file.path, file.mode
                ),
            ));
        }
        validate_lower_hex(&file.sha256, 64, "files.sha256")?;
        if file.size == 0 {
            return Err(OtaError::InvalidField(
                "files",
                format!("file '{}' must not be empty", file.path),
            ));
        }
        total += u64::from(file.size);
    }
    if total != u64::from(payload_size) {
        return Err(OtaError::InvalidField(
            "files",
            format!(
                "file sizes sum to {total}, payload_size is {}",
                payload_size
            ),
        ));
    }
    Ok(())
}

/// Slice and hash-check the two fixed `model` files from `payload`.
fn model_file_slices<'a>(
    manifest: &ModelManifest,
    payload: &'a [u8],
) -> OtaResult<(&'a [u8], &'a [u8])> {
    validate_model_files(&manifest.files, manifest.payload_size)?;
    let first = &manifest.files[0];
    let second = &manifest.files[1];
    let first_size = first.size as usize;
    let second_size = second.size as usize;
    let end = first_size
        .checked_add(second_size)
        .ok_or_else(|| OtaError::FileSizeMismatch {
            path: MODEL_EVAL_FILE.to_string(),
            expected: second.size,
            got: payload.len().saturating_sub(first_size),
        })?;
    let model_json = payload
        .get(..first_size)
        .ok_or_else(|| OtaError::FileSizeMismatch {
            path: MODEL_FILE.to_string(),
            expected: first.size,
            got: payload.len(),
        })?;
    let eval_json = payload
        .get(first_size..end)
        .ok_or_else(|| OtaError::FileSizeMismatch {
            path: MODEL_EVAL_FILE.to_string(),
            expected: second.size,
            got: payload.len().saturating_sub(first_size),
        })?;
    if end != payload.len() {
        return Err(OtaError::InvalidField(
            "files",
            format!(
                "file sizes cover {end} bytes, payload is {} bytes",
                payload.len()
            ),
        ));
    }
    verify_model_file_hash(first, model_json)?;
    verify_model_file_hash(second, eval_json)?;
    Ok((model_json, eval_json))
}

fn verify_model_file_hash(file: &PackageFile, slice: &[u8]) -> OtaResult<()> {
    let actual = hex::encode(Sha256::digest(slice));
    if actual != file.sha256 {
        return Err(OtaError::FileHashMismatch {
            path: file.path.clone(),
            expected: file.sha256.clone(),
            got: actual,
        });
    }
    Ok(())
}

fn parse_model_artifact(bytes: &[u8]) -> OtaResult<inference::ModelArtifact> {
    inference::ModelArtifact::from_json_bytes(bytes)
        .map_err(|error| OtaError::InvalidModelPayload(format!("model.json invalid: {error}")))
}

fn validate_eval_report(
    bytes: &[u8],
    model: &inference::ModelArtifact,
    model_sha256: &str,
) -> OtaResult<()> {
    let report = inference::EvaluationReport::from_json_bytes(bytes).map_err(|error| {
        OtaError::InvalidModelPayload(format!("model-eval.json invalid: {error}"))
    })?;
    report
        .validate_for_model(model, model_sha256)
        .map_err(|error| {
            OtaError::InvalidModelPayload(format!("model-eval.json rejected: {error}"))
        })
}

fn validate_file_path(path: &str) -> OtaResult<()> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return Err(OtaError::PathRejected(path.to_string()));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(OtaError::PathRejected(path.to_string()));
        }
    }
    Ok(())
}

fn validate_health_check(health_check: &HealthCheck, files: &[PackageFile]) -> OtaResult<()> {
    if health_check.argv.is_empty() || health_check.argv.len() > MAX_HEALTH_CHECK_ARGV {
        return Err(OtaError::InvalidField(
            "health_check.argv",
            format!(
                "must contain 1..=16 entries, got {}",
                health_check.argv.len()
            ),
        ));
    }
    for arg in &health_check.argv {
        validate_argv_entry(arg)?;
    }
    let program = &health_check.argv[0];
    if !files.iter().any(|file| file.path == *program) {
        return Err(OtaError::InvalidField(
            "health_check.argv",
            format!("argv[0] '{program}' does not name a file in files"),
        ));
    }
    Ok(())
}

fn validate_argv_entry(arg: &str) -> OtaResult<()> {
    let rejected = arg.is_empty()
        || arg.starts_with('/')
        || arg.contains('\\')
        || arg.contains('\0')
        || arg.split('/').any(|component| component == "..");
    if rejected {
        return Err(OtaError::InvalidField(
            "health_check.argv",
            format!("invalid argv entry '{arg}'"),
        ));
    }
    Ok(())
}

fn validate_payload(
    manifest: &Manifest,
    payload: &[u8],
    verifying_key: &VerifyingKey,
) -> OtaResult<()> {
    let expected_size = manifest.payload_size();
    if payload.len() != expected_size as usize {
        return Err(OtaError::PayloadSizeMismatch {
            expected: expected_size,
            got: payload.len(),
        });
    }
    let actual_sha256 = hex::encode(Sha256::digest(payload));
    if actual_sha256 != manifest.payload_sha256() {
        return Err(OtaError::PayloadHashMismatch {
            expected: manifest.payload_sha256().to_string(),
            got: actual_sha256,
        });
    }
    match manifest {
        Manifest::PiOs(pi_os) => validate_pi_os_payload(pi_os, payload),
        Manifest::Stm32Node(stm32) => validate_stm32_payload(stm32, payload, verifying_key),
        Manifest::Model(model) => validate_model_payload(model, payload),
    }
}

fn validate_pi_os_payload(manifest: &PiOsManifest, payload: &[u8]) -> OtaResult<()> {
    let mut cursor = 0usize;
    for file in &manifest.files {
        let size = file.size as usize;
        let end = cursor
            .checked_add(size)
            .ok_or_else(|| OtaError::FileSizeMismatch {
                path: file.path.clone(),
                expected: file.size,
                got: 0,
            })?;
        let slice = payload
            .get(cursor..end)
            .ok_or_else(|| OtaError::FileSizeMismatch {
                path: file.path.clone(),
                expected: file.size,
                got: payload.len().saturating_sub(cursor),
            })?;
        let actual = hex::encode(Sha256::digest(slice));
        if actual != file.sha256 {
            return Err(OtaError::FileHashMismatch {
                path: file.path.clone(),
                expected: file.sha256.clone(),
                got: actual,
            });
        }
        cursor = end;
    }
    if cursor != payload.len() {
        return Err(OtaError::InvalidField(
            "files",
            format!(
                "file sizes cover {cursor} bytes, payload is {} bytes",
                payload.len()
            ),
        ));
    }
    Ok(())
}

fn validate_stm32_payload(
    manifest: &Stm32NodeManifest,
    payload: &[u8],
    verifying_key: &VerifyingKey,
) -> OtaResult<()> {
    let digest = mcu_image_digest(payload);
    let actual_sha512 = hex::encode(digest);
    if actual_sha512 != manifest.image_sha512 {
        return Err(OtaError::ImageHashMismatch {
            expected: manifest.image_sha512.clone(),
            got: actual_sha512,
        });
    }
    let signature_bytes = hex::decode(&manifest.image_signature)
        .map_err(|_| OtaError::InvalidField("image_signature", "not valid hex".to_string()))?;
    let signature: [u8; SIGNATURE_LEN] = signature_bytes
        .try_into()
        .map_err(|_| OtaError::InvalidField("image_signature", "expected 64 bytes".to_string()))?;
    verify_mcu_image_signature(payload, &signature, verifying_key)
}

fn validate_model_payload(manifest: &ModelManifest, payload: &[u8]) -> OtaResult<()> {
    let (model_json, eval_json) = model_file_slices(manifest, payload)?;
    let model = parse_model_artifact(model_json)?;
    if model.model_id != manifest.model_id {
        return Err(OtaError::InvalidModelPayload(format!(
            "model.json model_id '{}' does not match manifest model_id '{}'",
            model.model_id, manifest.model_id
        )));
    }
    if model.algorithm != manifest.algorithm {
        return Err(OtaError::InvalidModelPayload(format!(
            "model.json algorithm '{}' does not match manifest algorithm '{}'",
            model.algorithm, manifest.algorithm
        )));
    }
    if model.feature_schema != manifest.feature_schema {
        return Err(OtaError::InvalidModelPayload(
            "model.json feature_schema does not match manifest feature_schema".to_string(),
        ));
    }
    if model.model_version != manifest.version {
        return Err(OtaError::InvalidModelPayload(format!(
            "model.json model_version {} does not match manifest version {}",
            model.model_version, manifest.version
        )));
    }
    let model_sha256 = hex::encode(Sha256::digest(model_json));
    validate_eval_report(eval_json, &model, &model_sha256)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )]

    use super::*;

    const GOLDEN_PI_OS_HEX: &str = concat!(
        "4e4958594f5441310100ec010000240000007b22736368656d61223a312c226b696e64223a2270692d6f73222c227461",
        "72676574223a2270692d67617465776179222c2276657273696f6e223a312c226c6162656c223a22302e332e30222c22",
        "6b65795f6964223a312c227061796c6f61645f736861323536223a223263393834363332356139366165633132316634",
        "6166623832663230396633373964656635633739306436353963343661663461333037656637323535656463222c2270",
        "61796c6f61645f73697a65223a33362c2266696c6573223a5b7b2270617468223a2262696e2f6865616c74682d636865",
        "636b222c2273697a65223a31372c22736861323536223a22333036633663613734303735363033343037393738363665",
        "30373765303533363237616434303932373764316239646135383130366663653463663731376362222c226d6f646522",
        "3a3439337d2c7b2270617468223a226574632f6e6978792e636f6e66222c2273697a65223a31392c2273686132353622",
        "3a2265636563623536666338613365336433363938616366343235343838363839316363323931643536336137346134",
        "396239303636663566396465303139373761222c226d6f6465223a3432307d5d2c226865616c74685f636865636b223a",
        "7b2261726776223a5b2262696e2f6865616c74682d636865636b225d7d7d23212f62696e2f73680a6578697420300a69",
        "6e74657276616c5f6d73203d20313030300a168841a0658ee564404635d4696c87298f534995dbbb1690093b87108fb0",
        "0f4cfef3de2668a68232d7aa279469a46bb972e85413d1c66f368a0f884929d5b700",
    );
    const GOLDEN_STM32_HEX: &str = concat!(
        "4e4958594f5441310100eb0100001d0000007b22736368656d61223a312c226b696e64223a2273746d33322d6e6f6465",
        "222c22746172676574223a2273746d3332663130337262222c2276657273696f6e223a312c226c6162656c223a22302e",
        "332e30222c226b65795f6964223a322c227061796c6f61645f736861323536223a223361373866356336396230633037",
        "323432303733636161623364663062323336353530656464656365306431653665613733366463346163663839343533",
        "3265222c227061796c6f61645f73697a65223a32392c22696d6167655f736861353132223a2261613530303961343630",
        "393165353039316435666264636337383938306337306161393631626162613834626136656330376138393239633139",
        "663561653330363866363461663866313564306663376534383533383737326130316631326464323835333662633766",
        "30613665616663373966333531363739633464373030222c22696d6167655f7369676e6174757265223a226463363332",
        "623266333534336530643538623138633230343537363234373662386431396634393736313363373537613537356134",
        "336366643161653436363166376237623436353965386131613636646231383135663730333137643137663731353831",
        "376435353263363039316335336532626133393261623834333030227d6e6978792d656467652d73746d33322d746573",
        "742d696d6167652d76314539aa864ffcb48225c54d1b9b8943d7ddd53b8f13a2aaee45261646620d50e998bd2854420c",
        "4a2ee3686e0c5aa5c9af4de3dd918eb0be642d7049e0a1f56d0e",
    );

    fn key1() -> SigningKey {
        SigningKey::from_bytes(b"nixy-edge-test-only-seed-0000001")
    }

    fn key2() -> SigningKey {
        SigningKey::from_bytes(&[0x22; 32])
    }

    fn key3() -> SigningKey {
        SigningKey::from_bytes(&[0x33; 32])
    }

    fn trust_store() -> TrustStore {
        let mut store = TrustStore::new();
        store.add_key(1, key1().verifying_key().to_bytes()).unwrap();
        store.add_key(2, key2().verifying_key().to_bytes()).unwrap();
        store.add_key(3, key3().verifying_key().to_bytes()).unwrap();
        store
    }

    fn sample_files() -> Vec<PiOsFile> {
        vec![
            PiOsFile {
                path: "bin/health-check".to_string(),
                mode: MODE_0755,
                data: b"#!/bin/sh\nexit 0\n".to_vec(),
            },
            PiOsFile {
                path: "etc/nixy.conf".to_string(),
                mode: MODE_0644,
                data: b"interval_ms = 1000\n".to_vec(),
            },
        ]
    }

    fn sample_health_check() -> HealthCheck {
        HealthCheck {
            argv: vec!["bin/health-check".to_string()],
        }
    }

    fn sample_pi_os_package() -> Package {
        build_pi_os_package(
            "pi-gateway",
            1,
            "0.3.0",
            1,
            &sample_files(),
            &sample_health_check(),
            &key1(),
        )
        .unwrap()
    }

    fn sample_image() -> Vec<u8> {
        b"nixy-edge-stm32-test-image-v1".to_vec()
    }

    fn sample_stm32_package() -> Package {
        build_stm32_node_package("stm32f103rb", 1, "0.3.0", 2, &sample_image(), &key2()).unwrap()
    }

    fn sample_pi_os_manifest() -> PiOsManifest {
        match sample_pi_os_package().manifest().clone() {
            Manifest::PiOs(manifest) => manifest,
            Manifest::Stm32Node(_) | Manifest::Model(_) => panic!("expected pi-os manifest"),
        }
    }

    fn sample_stm32_manifest() -> Stm32NodeManifest {
        match sample_stm32_package().manifest().clone() {
            Manifest::Stm32Node(manifest) => manifest,
            Manifest::PiOs(_) | Manifest::Model(_) => panic!("expected stm32-node manifest"),
        }
    }

    fn encode_raw(manifest: &Manifest, payload: &[u8], signing_key: &SigningKey) -> Vec<u8> {
        let manifest_bytes = manifest.to_json_bytes().unwrap();
        let signature = signing_key
            .sign(&signature_input(&manifest_bytes))
            .to_bytes();
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&manifest_bytes);
        out.extend_from_slice(payload);
        out.extend_from_slice(&signature);
        out
    }

    fn header(magic: &[u8; 8], version: u16, manifest_len: u32, payload_len: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(magic);
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&manifest_len.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        out
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn rec(version: u32, sha_byte: u8) -> VersionRecord {
        VersionRecord {
            version,
            payload_sha256: [sha_byte; 32],
        }
    }

    #[test]
    fn round_trip_pi_os_header_and_fields() {
        let package = sample_pi_os_package();
        let bytes = package.to_bytes().unwrap();

        assert_eq!(&bytes[..8], b"NIXYOTA1");
        assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 1);
        let manifest_len = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
        let payload_len = u32::from_le_bytes(bytes[14..18].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), 18 + manifest_len + payload_len + 64);
        assert_eq!(&bytes[18..18 + manifest_len], package.manifest_bytes());
        assert_eq!(
            &bytes[18 + manifest_len..18 + manifest_len + payload_len],
            package.payload()
        );
        assert_eq!(
            &bytes[18 + manifest_len + payload_len..],
            package.signature()
        );

        let parsed = Package::parse(&bytes).unwrap();
        assert_eq!(parsed, package);
        assert_eq!(parsed.manifest_bytes(), package.manifest_bytes());
        assert_eq!(parsed.verify(&trust_store()).unwrap(), 1);
        assert_eq!(
            parsed
                .verify_for(&trust_store(), PackageKind::PiOs, "pi-gateway")
                .unwrap(),
            1
        );
        assert_eq!(parsed.manifest().kind(), PackageKind::PiOs);
        assert_eq!(parsed.manifest().target(), "pi-gateway");
        assert_eq!(parsed.manifest().version(), 1);
        assert_eq!(parsed.manifest().label(), "0.3.0");
        assert_eq!(parsed.manifest().key_id(), 1);
        assert_eq!(parsed.payload(), package.payload());
    }

    #[test]
    fn round_trip_stm32_node() {
        let package = sample_stm32_package();
        let bytes = package.to_bytes().unwrap();
        let parsed = Package::parse(&bytes).unwrap();
        assert_eq!(parsed, package);
        assert_eq!(parsed.verify(&trust_store()).unwrap(), 2);
        assert_eq!(
            parsed
                .verify_for(&trust_store(), PackageKind::Stm32Node, "stm32f103rb")
                .unwrap(),
            2
        );
        let manifest = sample_stm32_manifest();
        assert_eq!(manifest.image_sha512.len(), 128);
        assert_eq!(manifest.image_signature.len(), 128);
        assert_eq!(
            manifest.image_signature,
            hex::encode(sign_mcu_image(&sample_image(), &key2()))
        );
        assert_eq!(
            manifest.image_sha512,
            hex::encode(Sha512::digest(sample_image()))
        );
    }

    #[test]
    fn manifest_json_has_schema_1_fields() {
        let text = String::from_utf8(sample_pi_os_package().manifest_bytes().to_vec()).unwrap();
        assert!(text.starts_with("{\"schema\":1,\"kind\":\"pi-os\",\"target\":\"pi-gateway\","));
        assert!(text.contains("\"version\":1"));
        assert!(text.contains("\"label\":\"0.3.0\""));
        assert!(text.contains("\"key_id\":1"));
        assert!(text.contains("\"payload_sha256\":\""));
        assert!(text.contains("\"payload_size\":"));
        assert!(text.contains("\"files\":[{\"path\":\"bin/health-check\",\"size\":"));
        assert!(text.contains("\"mode\":493"));
        assert!(text.contains("\"mode\":420"));
        assert!(text.contains("\"health_check\":{\"argv\":[\"bin/health-check\"]}"));
        assert!(!text.contains("image_sha512"));

        let stm32_text =
            String::from_utf8(sample_stm32_package().manifest_bytes().to_vec()).unwrap();
        assert!(
            stm32_text
                .starts_with("{\"schema\":1,\"kind\":\"stm32-node\",\"target\":\"stm32f103rb\",")
        );
        assert!(stm32_text.contains("\"image_sha512\":\""));
        assert!(stm32_text.contains("\"image_signature\":\""));
        assert!(!stm32_text.contains("\"files\""));
    }

    #[test]
    fn signature_covers_domain_and_manifest_bytes() {
        let package = sample_pi_os_package();
        let message = [SIGNATURE_DOMAIN, package.manifest_bytes()].concat();
        let expected = key1().sign(&message).to_bytes();
        assert_eq!(&expected, package.signature());

        let mut raw = package.to_bytes().unwrap();
        let sig_start = raw.len() - SIGNATURE_LEN;

        let no_domain = key1().sign(package.manifest_bytes()).to_bytes();
        raw[sig_start..].copy_from_slice(&no_domain);
        let parsed = Package::parse(&raw).unwrap();
        assert_eq!(
            parsed.verify(&trust_store()),
            Err(OtaError::SignatureInvalid)
        );

        let other_domain = key1()
            .sign(&[b"other-domain\0".as_slice(), package.manifest_bytes()].concat())
            .to_bytes();
        raw[sig_start..].copy_from_slice(&other_domain);
        let parsed = Package::parse(&raw).unwrap();
        assert_eq!(
            parsed.verify(&trust_store()),
            Err(OtaError::SignatureInvalid)
        );
    }

    #[test]
    fn tampered_manifest_with_valid_json_rejected() {
        let package = sample_pi_os_package();
        let mut raw = package.to_bytes().unwrap();
        let needle = b"\"label\":\"0.3.0\"";
        let position = find_subslice(&raw, needle).unwrap();
        raw[position + needle.len() - 2] = b'1';
        let parsed = Package::parse(&raw).unwrap();
        assert_eq!(parsed.manifest().label(), "0.3.1");
        assert_eq!(
            parsed.verify(&trust_store()),
            Err(OtaError::SignatureInvalid)
        );
    }

    #[test]
    fn tampered_manifest_invalid_json_rejected() {
        let package = sample_pi_os_package();
        let mut raw = package.to_bytes().unwrap();
        raw[18] = 0xff;
        assert!(matches!(
            Package::parse(&raw),
            Err(OtaError::InvalidManifestJson(_) | OtaError::InvalidManifestShape(_))
        ));
    }

    #[test]
    fn tampered_signature_rejected() {
        let package = sample_pi_os_package();
        let mut raw = package.to_bytes().unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        let parsed = Package::parse(&raw).unwrap();
        assert_eq!(
            parsed.verify(&trust_store()),
            Err(OtaError::SignatureInvalid)
        );
    }

    #[test]
    fn tampered_pi_os_payload_rejected() {
        let package = sample_pi_os_package();
        let mut raw = package.to_bytes().unwrap();
        let manifest_len = u32::from_le_bytes(raw[10..14].try_into().unwrap()) as usize;
        let payload_start = 18 + manifest_len;
        raw[payload_start] ^= 0xff;
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&trust_store()),
            Err(OtaError::PayloadHashMismatch { .. })
        ));
    }

    #[test]
    fn unknown_key_id_rejected() {
        let store = trust_store();

        let pkg_missing = build_pi_os_package(
            "pi-gateway",
            1,
            "0.3.0",
            4,
            &sample_files(),
            &sample_health_check(),
            &key1(),
        )
        .unwrap();
        assert_eq!(pkg_missing.verify(&store), Err(OtaError::UnknownKeyId(4)));

        let pkg_out_of_range = build_pi_os_package(
            "pi-gateway",
            1,
            "0.3.0",
            5,
            &sample_files(),
            &sample_health_check(),
            &key1(),
        )
        .unwrap();
        assert_eq!(
            pkg_out_of_range.verify(&store),
            Err(OtaError::UnknownKeyId(5))
        );

        let mut manifest = sample_pi_os_manifest();
        manifest.key_id = 0;
        let raw = encode_raw(
            &Manifest::PiOs(manifest),
            sample_pi_os_package().payload(),
            &key1(),
        );
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::InvalidField("key_id", _))
        ));

        let pkg_wrong_key = build_pi_os_package(
            "pi-gateway",
            1,
            "0.3.0",
            2,
            &sample_files(),
            &sample_health_check(),
            &key1(),
        )
        .unwrap();
        assert_eq!(
            pkg_wrong_key.verify(&store),
            Err(OtaError::SignatureInvalid)
        );
    }

    #[test]
    fn wrong_kind_and_target_rejected() {
        let store = trust_store();
        let pi_os = sample_pi_os_package();
        assert_eq!(pi_os.verify(&store).unwrap(), 1);
        assert_eq!(
            pi_os
                .verify_for(&store, PackageKind::PiOs, "pi-gateway")
                .unwrap(),
            1
        );
        assert_eq!(
            pi_os.verify_for(&store, PackageKind::Stm32Node, "stm32f103rb"),
            Err(OtaError::WrongKind {
                expected: PackageKind::Stm32Node,
                got: PackageKind::PiOs,
            })
        );
        assert_eq!(
            pi_os.verify_for(&store, PackageKind::PiOs, "pi-gateway-02"),
            Err(OtaError::WrongTarget {
                expected: "pi-gateway-02".to_string(),
                got: "pi-gateway".to_string(),
            })
        );

        let mcu = sample_stm32_package();
        assert_eq!(
            mcu.verify_for(&store, PackageKind::Stm32Node, "stm32f103rb")
                .unwrap(),
            2
        );
        assert!(matches!(
            mcu.verify_for(&store, PackageKind::PiOs, "pi-gateway"),
            Err(OtaError::WrongKind { .. })
        ));
        assert!(matches!(
            mcu.verify_for(&store, PackageKind::Stm32Node, "pi-gateway"),
            Err(OtaError::WrongTarget { .. })
        ));

        // A validly signed package for another pi-os target still parses and
        // verifies generically, but is rejected by the device target gate.
        let other_target = build_pi_os_package(
            "pi-gateway-02",
            3,
            "0.3.0",
            1,
            &sample_files(),
            &sample_health_check(),
            &key1(),
        )
        .unwrap();
        assert_eq!(other_target.verify(&store).unwrap(), 1);
        assert!(matches!(
            other_target.verify_for(&store, PackageKind::PiOs, "pi-gateway"),
            Err(OtaError::WrongTarget { .. })
        ));
        assert_eq!(
            other_target
                .verify_for(&store, PackageKind::PiOs, "pi-gateway-02")
                .unwrap(),
            1
        );

        assert_eq!(PackageKind::PiOs.default_target(), "pi-gateway");
        assert_eq!(PackageKind::Stm32Node.default_target(), "stm32f103rb");
        assert_eq!(PackageKind::parse("pi-os").unwrap(), PackageKind::PiOs);
        assert_eq!(
            PackageKind::parse("stm32-node").unwrap(),
            PackageKind::Stm32Node
        );
        assert!(matches!(
            PackageKind::parse("pi-osx"),
            Err(OtaError::UnsupportedKind(_))
        ));
    }

    #[test]
    fn path_validation_rejects_traversal_absolute_dot_backslash_nul() {
        let bad_paths = [
            "",
            "/etc/passwd",
            "../escape",
            "a/../b",
            "..",
            ".",
            "a/./b",
            "./a",
            "a/",
            "a//b",
            "a\\b",
            "a\0b",
        ];
        for bad in bad_paths {
            let mut manifest = sample_pi_os_manifest();
            manifest.files[0].path = bad.to_string();
            assert_eq!(
                manifest.validate(),
                Err(OtaError::PathRejected(bad.to_string())),
                "path {bad:?} should be rejected"
            );

            let raw = encode_raw(
                &Manifest::PiOs(manifest),
                sample_pi_os_package().payload(),
                &key1(),
            );
            let parsed = Package::parse(&raw).unwrap();
            assert_eq!(
                parsed.verify(&trust_store()),
                Err(OtaError::PathRejected(bad.to_string())),
                "verify should reject path {bad:?}"
            );
        }

        // Valid nested relative paths are accepted.
        let mut manifest = sample_pi_os_manifest();
        manifest.files[0].path = "usr/lib/nixy/health-check".to_string();
        manifest.health_check.argv[0] = "usr/lib/nixy/health-check".to_string();
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn bad_mode_rejected() {
        for bad in [0o600, 0o640, 0o777, 0o4755, 0o2755, 0o1755, 0o000, 0o444] {
            let mut manifest = sample_pi_os_manifest();
            manifest.files[0].mode = bad;
            assert_eq!(
                manifest.validate(),
                Err(OtaError::BadMode {
                    path: "bin/health-check".to_string(),
                    mode: bad,
                }),
                "mode {bad:#o} should be rejected"
            );
            let raw = encode_raw(
                &Manifest::PiOs(manifest),
                sample_pi_os_package().payload(),
                &key1(),
            );
            let parsed = Package::parse(&raw).unwrap();
            assert!(matches!(
                parsed.verify(&trust_store()),
                Err(OtaError::BadMode { .. })
            ));
        }
        assert_eq!(MODE_0644, 420);
        assert_eq!(MODE_0755, 493);
        assert!(sample_pi_os_manifest().validate().is_ok());
    }

    #[test]
    fn pi_os_file_hashes_and_sizes_validated() {
        let store = trust_store();
        let package = sample_pi_os_package();
        let payload = package.payload().to_vec();
        assert_eq!(package.verify(&store).unwrap(), 1);

        // Wrong file hash while payload_sha256/payload_size still match.
        let mut manifest = sample_pi_os_manifest();
        manifest.files[0].sha256 = "00".repeat(32);
        let raw = encode_raw(&Manifest::PiOs(manifest), &payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::FileHashMismatch { .. })
        ));

        // File size sum no longer equals payload_size.
        let mut manifest = sample_pi_os_manifest();
        manifest.files[0].size -= 1;
        let raw = encode_raw(&Manifest::PiOs(manifest), &payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::InvalidField("files", _))
        ));

        // Sizes still sum to payload_size but shift the boundary between files.
        let mut manifest = sample_pi_os_manifest();
        manifest.files[0].size += 1;
        manifest.files[1].size -= 1;
        let raw = encode_raw(&Manifest::PiOs(manifest), &payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::FileHashMismatch { .. })
        ));

        // 0 files and 257 files are rejected.
        let mut manifest = sample_pi_os_manifest();
        manifest.files.clear();
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("files", _))
        ));
        let mut manifest = sample_pi_os_manifest();
        let template = manifest.files[0].clone();
        manifest.files = vec![template; 257];
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("files", _))
        ));

        // payload_size must match the actual payload length.
        let mut manifest = sample_pi_os_manifest();
        manifest.files[0].size += 1;
        manifest.payload_size += 1;
        let raw = encode_raw(&Manifest::PiOs(manifest), &payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::PayloadSizeMismatch { .. })
        ));
    }

    #[test]
    fn health_check_argv_validated() {
        let files = sample_files();
        let store = trust_store();
        let payload = sample_pi_os_package().payload().to_vec();

        let too_many: Vec<String> =
            std::iter::repeat_n("bin/health-check".to_string(), 17).collect();
        let bad_cases: Vec<Vec<String>> = vec![
            vec![],
            vec!["bin/missing".to_string()],
            vec!["/bin/sh".to_string()],
            vec!["bin/health-check".to_string(), "../escape".to_string()],
            vec!["bin/health-check".to_string(), "a/../b".to_string()],
            vec!["bin/health-check".to_string(), "/abs".to_string()],
            vec!["bin/health-check".to_string(), "a\\b".to_string()],
            vec!["bin/health-check".to_string(), "a\0b".to_string()],
            vec!["bin/health-check".to_string(), String::new()],
            too_many,
        ];
        for argv in bad_cases {
            let mut manifest = sample_pi_os_manifest();
            manifest.health_check = HealthCheck { argv: argv.clone() };
            assert!(
                manifest.validate().is_err(),
                "argv {argv:?} should be rejected"
            );
            let raw = encode_raw(&Manifest::PiOs(manifest), &payload, &key1());
            let parsed = Package::parse(&raw).unwrap();
            assert!(
                parsed.verify(&store).is_err(),
                "verify should reject {argv:?}"
            );
        }

        // 16 entries with relative args are accepted.
        let mut manifest = sample_pi_os_manifest();
        let mut argv = vec!["bin/health-check".to_string()];
        for _ in 1..16 {
            argv.push("--check".to_string());
        }
        manifest.health_check = HealthCheck { argv };
        assert!(manifest.validate().is_ok());

        // Builder rejects invalid argv as well.
        let bad_health = HealthCheck {
            argv: vec!["bin/health-check".to_string(), "..".to_string()],
        };
        assert!(matches!(
            build_pi_os_package("pi-gateway", 1, "0.3.0", 1, &files, &bad_health, &key1()),
            Err(OtaError::InvalidField("health_check.argv", _))
        ));
    }

    #[test]
    fn stm32_image_hash_and_signature_validated() {
        let store = trust_store();
        let package = sample_stm32_package();
        let payload = package.payload().to_vec();
        assert_eq!(package.verify(&store).unwrap(), 2);

        // One-byte payload tamper (manifest untouched).
        let mut raw = package.to_bytes().unwrap();
        let manifest_len = u32::from_le_bytes(raw[10..14].try_into().unwrap()) as usize;
        raw[18 + manifest_len] ^= 0x01;
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::PayloadHashMismatch { .. })
        ));

        // Re-signed outer container with stale image_sha512.
        let mut manifest = sample_stm32_manifest();
        manifest.image_sha512 = "00".repeat(64);
        let raw = encode_raw(&Manifest::Stm32Node(manifest), &payload, &key2());
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::ImageHashMismatch { .. })
        ));

        // Re-signed outer container with valid image_sha512 but signature by
        // another key.
        let mut manifest = sample_stm32_manifest();
        manifest.image_signature = hex::encode(sign_mcu_image(&payload, &key1()));
        let raw = encode_raw(&Manifest::Stm32Node(manifest), &payload, &key2());
        let parsed = Package::parse(&raw).unwrap();
        assert_eq!(parsed.verify(&store), Err(OtaError::ImageSignatureInvalid));

        // Re-signed outer container whose image_sha512 matches a tampered
        // payload but whose image_signature is stale.
        let mut tampered_payload = payload.clone();
        tampered_payload[0] ^= 0x01;
        let mut manifest = sample_stm32_manifest();
        manifest.payload_sha256 = hex::encode(Sha256::digest(&tampered_payload));
        manifest.image_sha512 = hex::encode(Sha512::digest(&tampered_payload));
        let raw = encode_raw(&Manifest::Stm32Node(manifest), &tampered_payload, &key2());
        let parsed = Package::parse(&raw).unwrap();
        assert_eq!(parsed.verify(&store), Err(OtaError::ImageSignatureInvalid));

        // Uppercase / malformed hex fields are rejected.
        let mut manifest = sample_stm32_manifest();
        manifest.image_signature = manifest.image_signature.to_uppercase();
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("image_signature", _))
        ));
        let mut manifest = sample_stm32_manifest();
        manifest.image_sha512 = "zz".repeat(64);
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("image_sha512", _))
        ));
        let mut manifest = sample_stm32_manifest();
        manifest.image_signature = "ab".repeat(63);
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("image_signature", _))
        ));
    }

    #[test]
    fn mcu_image_helpers_match_embassy_boot_convention() {
        let image = sample_image();
        let digest = mcu_image_digest(&image);
        assert_eq!(
            digest,
            <[u8; 64]>::try_from(Sha512::digest(&image).as_slice()).unwrap()
        );
        assert_eq!(digest.len(), 64);
        let signature = sign_mcu_image(&image, &key2());
        let verifying_key = key2().verifying_key();
        assert!(verify_mcu_image_signature(&image, &signature, &verifying_key).is_ok());
        assert_eq!(
            verify_mcu_image_signature(&image, &signature, &key1().verifying_key()),
            Err(OtaError::ImageSignatureInvalid)
        );
        let mut tampered = image.clone();
        tampered[0] ^= 0xff;
        assert_eq!(
            verify_mcu_image_signature(&tampered, &signature, &verifying_key),
            Err(OtaError::ImageSignatureInvalid)
        );
    }

    #[test]
    fn oversize_manifest_and_payload_rejected() {
        let package_bytes = sample_pi_os_package().to_bytes().unwrap();

        let too_long_manifest = header(MAGIC, 1, 65_537, 1);
        assert_eq!(
            Package::parse(&too_long_manifest),
            Err(OtaError::ManifestLengthInvalid { len: 65_537 })
        );

        let zero_manifest = header(MAGIC, 1, 0, 1);
        assert_eq!(
            Package::parse(&zero_manifest),
            Err(OtaError::ManifestLengthInvalid { len: 0 })
        );

        let zero_payload = header(MAGIC, 1, 1, 0);
        assert_eq!(Package::parse(&zero_payload), Err(OtaError::PayloadEmpty));

        let oversize_payload = header(MAGIC, 1, 1, DEFAULT_MAX_PACKAGE_BYTES as u32 + 1);
        assert_eq!(
            Package::parse(&oversize_payload),
            Err(OtaError::PayloadOversize {
                len: DEFAULT_MAX_PACKAGE_BYTES as u32 + 1,
                max: DEFAULT_MAX_PACKAGE_BYTES,
            })
        );

        let payload_len = sample_pi_os_package().payload().len();
        assert_eq!(
            Package::parse_with_limit(&package_bytes, payload_len - 1),
            Err(OtaError::PayloadOversize {
                len: payload_len as u32,
                max: payload_len - 1,
            })
        );
        assert!(Package::parse_with_limit(&package_bytes, payload_len).is_ok());

        assert_eq!(
            Manifest::from_json_bytes(&vec![b' '; MAX_MANIFEST_BYTES + 1]),
            Err(OtaError::ManifestLengthInvalid { len: 65_537 })
        );
        assert_eq!(
            Manifest::from_json_bytes(&[]),
            Err(OtaError::ManifestLengthInvalid { len: 0 })
        );
    }

    #[test]
    fn header_length_and_version_checks() {
        let bytes = sample_pi_os_package().to_bytes().unwrap();

        assert!(matches!(
            Package::parse(&bytes[..4]),
            Err(OtaError::Truncated { .. })
        ));
        let mut short_header = bytes.clone();
        short_header.truncate(12);
        assert!(matches!(
            Package::parse(&short_header),
            Err(OtaError::Truncated { .. })
        ));

        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert_eq!(Package::parse(&bad_magic), Err(OtaError::BadMagic));

        let mut bad_version = bytes.clone();
        bad_version[8..10].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            Package::parse(&bad_version),
            Err(OtaError::UnsupportedFormatVersion(2))
        );

        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(matches!(
            Package::parse(&truncated),
            Err(OtaError::LengthMismatch { .. })
        ));

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(matches!(
            Package::parse(&trailing),
            Err(OtaError::LengthMismatch { .. })
        ));

        let mut wrong_manifest_len = bytes.clone();
        let manifest_len = u32::from_le_bytes(wrong_manifest_len[10..14].try_into().unwrap());
        wrong_manifest_len[10..14].copy_from_slice(&(manifest_len + 1).to_le_bytes());
        assert!(matches!(
            Package::parse(&wrong_manifest_len),
            Err(OtaError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn manifest_schema_and_shape_checks() {
        let package = sample_pi_os_package();
        let value: serde_json::Value = serde_json::from_slice(package.manifest_bytes()).unwrap();

        // Missing required common fields.
        for field in [
            "schema",
            "kind",
            "target",
            "version",
            "label",
            "key_id",
            "payload_sha256",
            "payload_size",
            "files",
            "health_check",
        ] {
            let mut mutated = value.clone();
            mutated.as_object_mut().unwrap().remove(field);
            let bytes = serde_json::to_vec(&mutated).unwrap();
            assert!(
                matches!(
                    Manifest::from_json_bytes(&bytes),
                    Err(OtaError::InvalidManifestShape(_))
                ),
                "missing field {field} should fail shape decode"
            );
        }

        // Unknown field rejected.
        let mut mutated = value.clone();
        mutated
            .as_object_mut()
            .unwrap()
            .insert("extra".to_string(), serde_json::json!(1));
        assert!(matches!(
            Manifest::from_json_bytes(&serde_json::to_vec(&mutated).unwrap()),
            Err(OtaError::InvalidManifestShape(_))
        ));

        // Kind-specific fields do not leak across kinds.
        let mut mutated = value.clone();
        mutated.as_object_mut().unwrap().insert(
            "image_sha512".to_string(),
            serde_json::json!("00".repeat(64)),
        );
        assert!(matches!(
            Manifest::from_json_bytes(&serde_json::to_vec(&mutated).unwrap()),
            Err(OtaError::InvalidManifestShape(_))
        ));

        let stm32_value: serde_json::Value =
            serde_json::from_slice(sample_stm32_package().manifest_bytes()).unwrap();
        let mut mutated = stm32_value.clone();
        mutated
            .as_object_mut()
            .unwrap()
            .insert("files".to_string(), serde_json::json!([]));
        assert!(matches!(
            Manifest::from_json_bytes(&serde_json::to_vec(&mutated).unwrap()),
            Err(OtaError::InvalidManifestShape(_))
        ));

        // Unknown kind string.
        let mut mutated = value.clone();
        mutated
            .as_object_mut()
            .unwrap()
            .insert("kind".to_string(), serde_json::json!("pi-osx"));
        assert!(matches!(
            Manifest::from_json_bytes(&serde_json::to_vec(&mutated).unwrap()),
            Err(OtaError::UnsupportedKind(_))
        ));

        // Invalid JSON and non-object JSON.
        assert!(matches!(
            Manifest::from_json_bytes(b"{"),
            Err(OtaError::InvalidManifestJson(_))
        ));
        assert!(matches!(
            Manifest::from_json_bytes(b"[]"),
            Err(OtaError::InvalidManifestShape(_))
        ));

        // Schema 2 is rejected by validation.
        let mut manifest = sample_pi_os_manifest();
        manifest.schema = 2;
        assert_eq!(manifest.validate(), Err(OtaError::UnsupportedSchema(2)));

        // Kind field that does not match the variant is rejected.
        let mut manifest = sample_pi_os_manifest();
        manifest.kind = PackageKind::Stm32Node;
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("kind", _))
        ));

        // Version 0 and payload_size 0 are rejected.
        let mut manifest = sample_pi_os_manifest();
        manifest.version = 0;
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("version", _))
        ));
        let mut manifest = sample_pi_os_manifest();
        manifest.payload_size = 0;
        assert!(manifest.validate().is_err());

        // Label rules.
        for bad_label in ["", "bad\nlabel", "bad\tlabel", &"x".repeat(65)] {
            let mut manifest = sample_pi_os_manifest();
            manifest.label = bad_label.to_string();
            assert!(
                matches!(manifest.validate(), Err(OtaError::InvalidField("label", _))),
                "label {bad_label:?} should be rejected"
            );
        }

        // Target rules.
        for bad_target in [
            "",
            "Pi-Gateway",
            "pi_gateway",
            "pi gateway",
            &"x".repeat(65),
        ] {
            let mut manifest = sample_pi_os_manifest();
            manifest.target = bad_target.to_string();
            assert!(
                matches!(
                    manifest.validate(),
                    Err(OtaError::InvalidField("target", _))
                ),
                "target {bad_target:?} should be rejected"
            );
        }

        // Hash field format: lowercase hex only.
        let mut manifest = sample_pi_os_manifest();
        manifest.payload_sha256 = manifest.payload_sha256.to_uppercase();
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("payload_sha256", _))
        ));
        let mut manifest = sample_pi_os_manifest();
        manifest.payload_sha256 = "ab".repeat(31);
        assert!(matches!(
            manifest.validate(),
            Err(OtaError::InvalidField("payload_sha256", _))
        ));
    }

    #[test]
    fn trust_store_tests() {
        let entries = vec![
            TrustedKey {
                key_id: 1,
                public_key: hex::encode(key1().verifying_key().to_bytes()),
            },
            TrustedKey {
                key_id: 2,
                public_key: hex::encode(key2().verifying_key().to_bytes()),
            },
            TrustedKey {
                key_id: 3,
                public_key: hex::encode(key3().verifying_key().to_bytes()),
            },
        ];
        let json = serde_json::to_vec(&entries).unwrap();
        let store = TrustStore::from_json_bytes(&json).unwrap();
        assert_eq!(store.len(), 3);
        assert!(!store.is_empty());
        assert!(store.contains(1));
        assert!(store.contains(2));
        assert!(store.contains(3));
        assert!(!store.contains(4));
        assert_eq!(
            store.get(1).unwrap().to_bytes(),
            key1().verifying_key().to_bytes()
        );
        assert!(store.get(4).is_none());

        assert!(TrustStore::from_json_bytes(b"[]").is_err());
        assert!(TrustStore::from_json_bytes(b"{}").is_err());
        let five: Vec<TrustedKey> = (1..=5)
            .map(|key_id| TrustedKey {
                key_id,
                public_key: hex::encode(key1().verifying_key().to_bytes()),
            })
            .collect();
        assert!(TrustStore::from_entries(&five).is_err());

        let mut bad = TrustStore::new();
        assert!(bad.add_key(0, [1u8; 32]).is_err());
        assert!(bad.add_key(5, [1u8; 32]).is_err());
        assert!(bad.add_key_hex(1, "00").is_err());
        assert!(bad.add_key_hex(1, &"zz".repeat(32)).is_err());
        assert!(bad.add_key(1, key1().verifying_key().to_bytes()).is_ok());
        assert!(bad.add_key(1, key1().verifying_key().to_bytes()).is_err());
        let mut found_invalid_point = false;
        for byte in 1u8..=255 {
            if VerifyingKey::from_bytes(&[byte; 32]).is_err() {
                let candidate = hex::encode([byte; 32]);
                assert!(bad.add_key_hex(2, &candidate).is_err());
                found_invalid_point = true;
                break;
            }
        }
        assert!(found_invalid_point, "expected an invalid compressed point");
        assert!(
            bad.add_key_hex(2, &hex::encode(key2().verifying_key().to_bytes()))
                .is_ok()
        );
    }

    #[test]
    fn version_rules_in_order() {
        let state = VersionState {
            active: Some(rec(2, 0xaa)),
            previous: Some(rec(1, 0xbb)),
            failed: Some(rec(1, 0xcc)),
        };
        assert_eq!(
            decide_version(&state, rec(2, 0xaa)),
            VersionDecision::AlreadyInstalled
        );
        assert_eq!(
            decide_version(&state, rec(2, 0xdd)),
            VersionDecision::VersionConflict
        );
        assert_eq!(
            decide_version(&state, rec(1, 0xbb)),
            VersionDecision::Downgrade
        );
        assert_eq!(
            decide_version(&state, rec(1, 0xdd)),
            VersionDecision::Downgrade
        );
        assert_eq!(
            decide_version(&state, rec(3, 0xee)),
            VersionDecision::Accept
        );

        let failed_state = VersionState {
            active: Some(rec(2, 0xaa)),
            previous: None,
            failed: Some(rec(3, 0xbb)),
        };
        assert_eq!(
            decide_version(&failed_state, rec(3, 0xbb)),
            VersionDecision::FailedUnchanged
        );
        assert_eq!(
            decide_version(&failed_state, rec(3, 0xcc)),
            VersionDecision::VersionConflict
        );
        assert_eq!(
            decide_version(&failed_state, rec(2, 0xaa)),
            VersionDecision::AlreadyInstalled
        );
        assert_eq!(
            decide_version(&failed_state, rec(2, 0xdd)),
            VersionDecision::Downgrade
        );
        assert_eq!(
            decide_version(&failed_state, rec(4, 0xdd)),
            VersionDecision::Accept
        );

        assert_eq!(
            decide_version(&VersionState::default(), rec(1, 0x00)),
            VersionDecision::Accept
        );

        let package = sample_pi_os_package();
        assert_eq!(
            package.version_record().unwrap(),
            VersionRecord {
                version: 1,
                payload_sha256: <[u8; 32]>::try_from(Sha256::digest(package.payload()).as_slice())
                    .unwrap(),
            }
        );
    }

    #[test]
    fn builder_validates_inputs() {
        let files = sample_files();
        let health = sample_health_check();

        assert!(matches!(
            build_pi_os_package("pi-gateway", 0, "0.3.0", 1, &files, &health, &key1()),
            Err(OtaError::InvalidField("version", _))
        ));
        assert!(matches!(
            build_pi_os_package("Pi-Gateway", 1, "0.3.0", 1, &files, &health, &key1()),
            Err(OtaError::InvalidField("target", _))
        ));
        assert!(matches!(
            build_pi_os_package("pi-gateway", 1, "", 1, &files, &health, &key1()),
            Err(OtaError::InvalidField("label", _))
        ));
        assert!(matches!(
            build_pi_os_package("pi-gateway", 1, "0.3.0", 0, &files, &health, &key1()),
            Err(OtaError::InvalidField("key_id", _))
        ));
        assert!(matches!(
            build_pi_os_package("pi-gateway", 1, "0.3.0", 1, &[], &health, &key1()),
            Err(OtaError::InvalidField("files", _))
        ));
        assert!(matches!(
            build_stm32_node_package("stm32f103rb", 1, "0.3.0", 2, &[], &key2()),
            Err(OtaError::PayloadEmpty)
        ));
        assert!(matches!(
            build_stm32_node_package("STM32F103RB", 1, "0.3.0", 2, &sample_image(), &key2()),
            Err(OtaError::InvalidField("target", _))
        ));
    }

    #[test]
    fn golden_package_bytes() {
        let pi_os = sample_pi_os_package();
        let pi_os_bytes = pi_os.to_bytes().unwrap();
        let pi_os_hex = hex::encode(&pi_os_bytes);
        assert_eq!(pi_os_hex, GOLDEN_PI_OS_HEX);
        assert_eq!(
            hex::encode(pi_os.signature()),
            "168841a0658ee564404635d4696c87298f534995dbbb1690093b87108fb00f4cfef3de2668a68232d7aa279469a46bb972e85413d1c66f368a0f884929d5b700"
        );
        let parsed = Package::parse(&pi_os_bytes).unwrap();
        assert_eq!(parsed.verify(&trust_store()).unwrap(), 1);

        let stm32 = sample_stm32_package();
        let stm32_bytes = stm32.to_bytes().unwrap();
        let stm32_hex = hex::encode(&stm32_bytes);
        assert_eq!(stm32_hex, GOLDEN_STM32_HEX);
        assert_eq!(
            hex::encode(stm32.signature()),
            "4539aa864ffcb48225c54d1b9b8943d7ddd53b8f13a2aaee45261646620d50e998bd2854420c4a2ee3686e0c5aa5c9af4de3dd918eb0be642d7049e0a1f56d0e"
        );
        let parsed = Package::parse(&stm32_bytes).unwrap();
        assert_eq!(parsed.verify(&trust_store()).unwrap(), 2);

        // Rebuilding the same inputs produces identical bytes.
        assert_eq!(sample_pi_os_package().to_bytes().unwrap(), pi_os_bytes);
        assert_eq!(sample_stm32_package().to_bytes().unwrap(), stm32_bytes);
    }

    fn sample_model_artifact() -> inference::ModelArtifact {
        inference::ModelArtifact {
            schema: 1,
            model_id: "temp-ewma-baseline".to_string(),
            model_version: 1,
            algorithm: "ewma_control".to_string(),
            feature_schema: inference::FeatureSchema::schema_1_defaults(),
            parameters: inference::ModelParameters {
                mean_milli_c: 21500,
                sigma_milli_c: 150,
                advisory_sigma_milli: 3000,
                high_sigma_milli: 5000,
                novel_sigma_milli: 8000,
                training_min_milli_c: 20500,
                training_max_milli_c: 22500,
            },
            training: inference::TrainingSummary {
                dataset_id: "synthetic-normal-v1".to_string(),
                dataset_sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .to_string(),
                rows: 240,
                normal_rows: 240,
                anomaly_rows: 0,
                used_unlabeled: false,
            },
        }
    }

    fn sample_model_bytes() -> Vec<u8> {
        sample_model_artifact().to_canonical_bytes().unwrap()
    }

    fn sample_eval_report(model_sha256: &str, passed: bool) -> inference::EvaluationReport {
        let (metrics, rows, normal_rows, anomaly_rows) = if passed {
            (inference::Metrics::from_counts(36, 2, 118, 4), 160, 120, 40)
        } else {
            (inference::Metrics::from_counts(0, 0, 60, 20), 80, 60, 20)
        };
        inference::EvaluationReport {
            schema: 1,
            model_id: "temp-ewma-baseline".to_string(),
            model_version: 1,
            model_sha256: model_sha256.to_string(),
            dataset_id: "dataset-eval-v1".to_string(),
            dataset_sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .to_string(),
            rows,
            normal_rows,
            anomaly_rows,
            metrics,
            thresholds: inference::Thresholds::DEFAULT,
            passed,
        }
    }

    fn sample_eval_bytes(passed: bool) -> Vec<u8> {
        let model_sha256 = hex::encode(Sha256::digest(sample_model_bytes()));
        sample_eval_report(&model_sha256, passed)
            .to_canonical_bytes()
            .unwrap()
    }

    fn sample_model_package() -> Package {
        build_model_package(
            "fleet-server",
            1,
            "temp-ewma-baseline-v1",
            1,
            &sample_model_bytes(),
            &sample_eval_bytes(true),
            &key1(),
        )
        .unwrap()
    }

    fn sample_model_manifest() -> ModelManifest {
        match sample_model_package().manifest().clone() {
            Manifest::Model(manifest) => manifest,
            _ => panic!("expected model manifest"),
        }
    }

    fn model_payload_with_eval(eval_bytes: &[u8]) -> (ModelManifest, Vec<u8>) {
        let model_bytes = sample_model_bytes();
        let mut payload = Vec::new();
        payload.extend_from_slice(&model_bytes);
        payload.extend_from_slice(eval_bytes);
        let mut manifest = sample_model_manifest();
        manifest.payload_sha256 = hex::encode(Sha256::digest(&payload));
        manifest.payload_size = payload.len() as u32;
        manifest.files[1].size = eval_bytes.len() as u32;
        manifest.files[1].sha256 = hex::encode(Sha256::digest(eval_bytes));
        (manifest, payload)
    }

    #[test]
    fn round_trip_model_package_header_and_fields() {
        let package = sample_model_package();
        let model_bytes = sample_model_bytes();
        let eval_bytes = sample_eval_bytes(true);
        let bytes = package.to_bytes().unwrap();

        assert_eq!(&bytes[..8], b"NIXYOTA1");
        let manifest_len = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
        let payload_len = u32::from_le_bytes(bytes[14..18].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), 18 + manifest_len + payload_len + 64);

        let parsed = Package::parse(&bytes).unwrap();
        assert_eq!(parsed, package);
        assert_eq!(parsed.verify(&trust_store()).unwrap(), 1);
        assert_eq!(
            parsed
                .verify_for(&trust_store(), PackageKind::Model, "fleet-server")
                .unwrap(),
            1
        );
        assert_eq!(parsed.manifest().kind(), PackageKind::Model);
        assert_eq!(parsed.manifest().target(), "fleet-server");
        assert_eq!(parsed.manifest().version(), 1);
        assert_eq!(parsed.manifest().label(), "temp-ewma-baseline-v1");
        assert_eq!(parsed.manifest().key_id(), 1);
        assert_eq!(parsed.manifest().payload_size(), payload_len as u32);

        let Manifest::Model(manifest) = parsed.manifest() else {
            panic!("expected model manifest");
        };
        assert_eq!(manifest.model_id, "temp-ewma-baseline");
        assert_eq!(manifest.algorithm, "ewma_control");
        assert_eq!(
            manifest.feature_schema,
            inference::FeatureSchema::schema_1_defaults()
        );
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.files[0].path, MODEL_FILE);
        assert_eq!(manifest.files[0].mode, MODE_0644);
        assert_eq!(manifest.files[0].size as usize, model_bytes.len());
        assert_eq!(manifest.files[1].path, MODEL_EVAL_FILE);
        assert_eq!(manifest.files[1].mode, MODE_0644);
        assert_eq!(manifest.files[1].size as usize, eval_bytes.len());
        assert_eq!(
            manifest.payload_size as usize,
            model_bytes.len() + eval_bytes.len()
        );

        let (model, eval) = parsed.model_files().unwrap();
        assert_eq!(model, model_bytes.as_slice());
        assert_eq!(eval, eval_bytes.as_slice());
        assert_eq!(
            parsed.payload(),
            [model_bytes.as_slice(), eval_bytes.as_slice()].concat()
        );
    }

    #[test]
    fn model_manifest_json_has_schema_1_fields_in_fixed_order() {
        let text = String::from_utf8(sample_model_package().manifest_bytes().to_vec()).unwrap();
        assert!(text.starts_with(
            "{\"schema\":1,\"kind\":\"model\",\"target\":\"fleet-server\",\"version\":1,\
             \"label\":\"temp-ewma-baseline-v1\",\"key_id\":1,\"payload_sha256\":\""
        ));
        let payload_sha = text.find("\"payload_sha256\"").unwrap();
        let payload_size = text.find("\"payload_size\"").unwrap();
        let model_id = text.find("\"model_id\"").unwrap();
        let algorithm = text.find("\"algorithm\"").unwrap();
        let feature_schema = text.find("\"feature_schema\"").unwrap();
        let files = text.find("\"files\"").unwrap();
        assert!(payload_sha < payload_size);
        assert!(payload_size < model_id);
        assert!(model_id < algorithm);
        assert!(algorithm < feature_schema);
        assert!(feature_schema < files);
        assert!(text.contains("\"model_id\":\"temp-ewma-baseline\""));
        assert!(text.contains("\"algorithm\":\"ewma_control\""));
        assert!(text.contains(
            "\"feature_schema\":{\"schema\":1,\"quantity\":\"temperature\",\"unit\":\"celsius\",\
             \"input\":\"temperature_centi_c\",\"alpha_num\":1,\"alpha_den\":4,\
             \"warmup_readings\":4}"
        ));
        assert!(text.contains("\"files\":[{\"path\":\"model.json\",\"size\":"));
        assert!(text.contains("\"path\":\"model-eval.json\""));
        assert!(text.contains("\"mode\":420"));
        assert!(!text.contains("\"mode\":493"));
        assert!(!text.contains("health_check"));
        assert!(!text.contains("image_sha512"));
    }

    #[test]
    fn tampered_model_payload_and_signature_rejected() {
        let store = trust_store();
        let package = sample_model_package();
        let bytes = package.to_bytes().unwrap();

        // One flipped payload byte with the original signature/manifest.
        let mut flipped = bytes.clone();
        let payload_end = bytes.len() - SIGNATURE_LEN;
        flipped[payload_end - 1] ^= 0x01;
        let tampered = Package::parse(&flipped).unwrap();
        assert!(matches!(
            tampered.verify(&store),
            Err(OtaError::PayloadHashMismatch { .. })
        ));
        assert!(matches!(
            tampered.verify_for(&store, PackageKind::Model, "fleet-server"),
            Err(OtaError::PayloadHashMismatch { .. })
        ));

        // A correctly re-signed package whose manifest payload hash matches
        // the tampered payload but whose file hash does not.
        let mut manifest = sample_model_manifest();
        let mut tampered_payload = package.payload().to_vec();
        let last = tampered_payload.len() - 1;
        tampered_payload[last] ^= 0x01;
        manifest.payload_sha256 = hex::encode(Sha256::digest(&tampered_payload));
        let raw = encode_raw(&Manifest::Model(manifest), &tampered_payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::FileHashMismatch { ref path, .. }) if path == MODEL_EVAL_FILE
        ));

        // One flipped signature byte.
        let mut bad_signature = bytes.clone();
        let last = bad_signature.len() - 1;
        bad_signature[last] ^= 0x01;
        let parsed = Package::parse(&bad_signature).unwrap();
        assert!(matches!(
            parsed.verify(&store),
            Err(OtaError::SignatureInvalid)
        ));
        assert!(matches!(
            parsed.verify_for(&store, PackageKind::Model, "fleet-server"),
            Err(OtaError::SignatureInvalid)
        ));
    }

    #[test]
    fn model_wrong_target_kind_and_unknown_key_rejected() {
        let store = trust_store();
        let package = sample_model_package();

        assert!(matches!(
            package.verify_for(&store, PackageKind::Model, "pi-gateway"),
            Err(OtaError::WrongTarget { ref expected, ref got })
                if expected == "pi-gateway" && got == "fleet-server"
        ));
        assert!(matches!(
            package.verify_for(&store, PackageKind::PiOs, "fleet-server"),
            Err(OtaError::WrongKind {
                expected: PackageKind::PiOs,
                got: PackageKind::Model
            })
        ));
        assert!(matches!(
            package.verify_for(&store, PackageKind::Stm32Node, "stm32f103rb"),
            Err(OtaError::WrongKind {
                expected: PackageKind::Stm32Node,
                got: PackageKind::Model
            })
        ));
        assert!(matches!(
            sample_pi_os_package().verify_for(&store, PackageKind::Model, "fleet-server"),
            Err(OtaError::WrongKind {
                expected: PackageKind::Model,
                got: PackageKind::PiOs
            })
        ));
        assert!(matches!(
            sample_pi_os_package().model_files(),
            Err(OtaError::WrongKind {
                expected: PackageKind::Model,
                got: PackageKind::PiOs
            })
        ));

        // Key id 4 is valid but not in the 1..=3 test trust store.
        let unknown_key = build_model_package(
            "fleet-server",
            1,
            "temp-ewma-baseline-v1",
            4,
            &sample_model_bytes(),
            &sample_eval_bytes(true),
            &key1(),
        )
        .unwrap();
        assert!(matches!(
            unknown_key.verify(&store),
            Err(OtaError::UnknownKeyId(4))
        ));
    }

    #[test]
    fn model_manifest_file_set_rules_rejected() {
        let base = sample_model_manifest();
        assert_eq!(base.validate().unwrap(), ());

        let mut missing = base.clone();
        missing.files.pop();
        assert!(matches!(
            missing.validate(),
            Err(OtaError::InvalidField("files", ref message)) if message.contains("exactly 2")
        ));

        let mut extra = base.clone();
        extra.files.push(base.files[1].clone());
        assert!(matches!(
            extra.validate(),
            Err(OtaError::InvalidField("files", _))
        ));

        let mut wrong_path = base.clone();
        wrong_path.files[0].path = "other.json".to_string();
        assert!(matches!(
            wrong_path.validate(),
            Err(OtaError::InvalidField("files", ref message)) if message.contains("model.json")
        ));

        let mut swapped = base.clone();
        swapped.files.swap(0, 1);
        assert!(matches!(
            swapped.validate(),
            Err(OtaError::InvalidField("files", _))
        ));

        let mut wrong_mode = base.clone();
        wrong_mode.files[0].mode = MODE_0755;
        assert!(matches!(
            wrong_mode.validate(),
            Err(OtaError::InvalidField("files", ref message)) if message.contains("0644")
        ));

        let mut empty_file = base.clone();
        empty_file.files[0].size = 0;
        assert!(matches!(
            empty_file.validate(),
            Err(OtaError::InvalidField("files", ref message)) if message.contains("empty")
        ));

        let mut bad_sha = base.clone();
        bad_sha.files[1].sha256 = "ZZ".repeat(32);
        assert!(matches!(
            bad_sha.validate(),
            Err(OtaError::InvalidField("files.sha256", _))
        ));

        let mut bad_sum = base.clone();
        bad_sum.payload_size += 1;
        assert!(matches!(
            bad_sum.validate(),
            Err(OtaError::InvalidField("files", ref message)) if message.contains("payload_size")
        ));

        // A raw container with a missing-file manifest fails manifest
        // validation before payload checks.
        let raw = encode_raw(
            &Manifest::Model(missing),
            sample_model_package().payload(),
            &key1(),
        );
        let parsed = Package::parse(&raw).unwrap();
        assert!(matches!(
            parsed.verify(&trust_store()),
            Err(OtaError::InvalidField("files", _))
        ));
    }

    #[test]
    fn model_manifest_metadata_rules_rejected() {
        let base = sample_model_manifest();

        for model_id in ["", "Temp-EWMA"] {
            let mut manifest = base.clone();
            manifest.model_id = model_id.to_string();
            assert!(matches!(
                manifest.validate(),
                Err(OtaError::InvalidField("model_id", _))
            ));
        }

        for algorithm in ["", "EWMA", "ewma control"] {
            let mut manifest = base.clone();
            manifest.algorithm = algorithm.to_string();
            assert!(matches!(
                manifest.validate(),
                Err(OtaError::InvalidField("algorithm", _))
            ));
        }

        let mut bad_schema = base.clone();
        bad_schema.feature_schema.alpha_num = 0;
        assert!(matches!(
            bad_schema.validate(),
            Err(OtaError::InvalidField("feature_schema", _))
        ));

        let mut bad_kind = base.clone();
        bad_kind.kind = PackageKind::PiOs;
        assert!(matches!(
            bad_kind.validate(),
            Err(OtaError::InvalidField("kind", _))
        ));

        // Shape checks: missing/unknown fields are rejected at parse time.
        let json = Manifest::Model(base.clone()).to_json_bytes().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        for field in [
            "schema",
            "kind",
            "target",
            "version",
            "label",
            "key_id",
            "payload_sha256",
            "payload_size",
            "model_id",
            "algorithm",
            "feature_schema",
            "files",
        ] {
            let mut mutated = value.clone();
            mutated.as_object_mut().unwrap().remove(field);
            assert!(
                matches!(
                    Manifest::from_json_bytes(&serde_json::to_vec(&mutated).unwrap()),
                    Err(OtaError::InvalidManifestShape(_))
                ),
                "missing field {field} should fail shape decode"
            );
        }
        let mut mutated = value.clone();
        mutated
            .as_object_mut()
            .unwrap()
            .insert("extra".to_string(), serde_json::json!(1));
        assert!(matches!(
            Manifest::from_json_bytes(&serde_json::to_vec(&mutated).unwrap()),
            Err(OtaError::InvalidManifestShape(_))
        ));
    }

    #[test]
    fn model_manifest_payload_consistency_rejected() {
        let store = trust_store();

        // Manifest model_id/algorithm/feature_schema/version must match
        // model.json.
        struct Case {
            label: &'static str,
            mutate: fn(&mut ModelManifest),
            needle: &'static str,
        }
        let cases = [
            Case {
                label: "model_id",
                mutate: |manifest| manifest.model_id = "other-model".to_string(),
                needle: "model_id",
            },
            Case {
                label: "algorithm",
                mutate: |manifest| manifest.algorithm = "other_algorithm".to_string(),
                needle: "algorithm",
            },
            Case {
                label: "feature_schema",
                mutate: |manifest| manifest.feature_schema.warmup_readings = 5,
                needle: "feature_schema",
            },
            Case {
                label: "version",
                mutate: |manifest| manifest.version = 2,
                needle: "model_version",
            },
        ];
        for case in cases {
            let mut manifest = sample_model_manifest();
            (case.mutate)(&mut manifest);
            let raw = encode_raw(
                &Manifest::Model(manifest),
                sample_model_package().payload(),
                &key1(),
            );
            let parsed = Package::parse(&raw).unwrap();
            let error = parsed.verify(&store).unwrap_err();
            assert!(
                matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains(case.needle)),
                "{}: unexpected error {error}",
                case.label
            );
        }

        // model.json itself must parse and validate.
        let mut bad_model_manifest = sample_model_manifest();
        let bad_model = b"{\"schema\":1}".to_vec();
        let mut payload = Vec::new();
        payload.extend_from_slice(&bad_model);
        payload.extend_from_slice(&sample_eval_bytes(true));
        bad_model_manifest.payload_sha256 = hex::encode(Sha256::digest(&payload));
        bad_model_manifest.payload_size = payload.len() as u32;
        bad_model_manifest.files[0].size = bad_model.len() as u32;
        bad_model_manifest.files[0].sha256 = hex::encode(Sha256::digest(&bad_model));
        let raw = encode_raw(&Manifest::Model(bad_model_manifest), &payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        let error = parsed.verify(&store).unwrap_err();
        assert!(
            matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains("model.json invalid")),
            "unexpected error {error}"
        );
    }

    #[test]
    fn model_failing_and_mismatched_eval_rejected() {
        let store = trust_store();
        let model_bytes = sample_model_bytes();
        let model_sha256 = hex::encode(Sha256::digest(&model_bytes));

        // Failing report refused by the builder.
        let failing_eval = sample_eval_bytes(false);
        let error = build_model_package(
            "fleet-server",
            1,
            "temp-ewma-baseline-v1",
            1,
            &model_bytes,
            &failing_eval,
            &key1(),
        )
        .unwrap_err();
        assert!(
            matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains("did not pass")),
            "unexpected error {error}"
        );

        // Failing report inside a correctly signed package rejected by verify.
        let (manifest, payload) = model_payload_with_eval(&failing_eval);
        let raw = encode_raw(&Manifest::Model(manifest), &payload, &key1());
        let parsed = Package::parse(&raw).unwrap();
        let error = parsed.verify(&store).unwrap_err();
        assert!(
            matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains("did not pass")),
            "unexpected error {error}"
        );
        assert!(matches!(
            parsed.verify_for(&store, PackageKind::Model, "fleet-server"),
            Err(OtaError::InvalidModelPayload(_))
        ));

        // model_sha256, model_id, and model_version mismatches are rejected
        // both by the builder and by verification.
        let wrong_sha = "0".repeat(64);
        let mut wrong_id = sample_eval_report(&model_sha256, true);
        wrong_id.model_id = "other-model".to_string();
        let mut wrong_version = sample_eval_report(&model_sha256, true);
        wrong_version.model_version = 2;
        let mut bad_schema = sample_eval_report(&model_sha256, true);
        bad_schema.schema = 2;

        let mismatched: Vec<(&str, Vec<u8>, &str)> = vec![
            (
                "model_sha256",
                sample_eval_report(&wrong_sha, true)
                    .to_canonical_bytes()
                    .unwrap(),
                "model_sha256",
            ),
            (
                "model_id",
                wrong_id.to_canonical_bytes().unwrap(),
                "model_id",
            ),
            (
                "model_version",
                wrong_version.to_canonical_bytes().unwrap(),
                "model_version",
            ),
            (
                "schema",
                serde_json::to_vec(&bad_schema).unwrap(),
                "schema 2",
            ),
        ];
        for (label, eval_bytes, needle) in mismatched {
            let error = build_model_package(
                "fleet-server",
                1,
                "temp-ewma-baseline-v1",
                1,
                &model_bytes,
                &eval_bytes,
                &key1(),
            )
            .unwrap_err();
            assert!(
                matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains(needle)),
                "{label}: unexpected builder error {error}"
            );

            let (manifest, payload) = model_payload_with_eval(&eval_bytes);
            let raw = encode_raw(&Manifest::Model(manifest), &payload, &key1());
            let parsed = Package::parse(&raw).unwrap();
            let error = parsed.verify(&store).unwrap_err();
            assert!(
                matches!(error, OtaError::InvalidModelPayload(ref message) if message.contains(needle)),
                "{label}: unexpected verify error {error}"
            );
        }
    }

    #[test]
    fn model_builder_validates_inputs_and_is_deterministic() {
        let model_bytes = sample_model_bytes();
        let eval_bytes = sample_eval_bytes(true);

        assert!(matches!(
            build_model_package(
                "fleet-server",
                1,
                "temp-ewma-baseline-v1",
                1,
                &[],
                &eval_bytes,
                &key1()
            ),
            Err(OtaError::InvalidModelPayload(ref message)) if message.contains("model.json is empty")
        ));
        assert!(matches!(
            build_model_package(
                "fleet-server",
                1,
                "temp-ewma-baseline-v1",
                1,
                &model_bytes,
                &[],
                &key1()
            ),
            Err(OtaError::InvalidModelPayload(ref message)) if message.contains("model-eval.json is empty")
        ));
        assert!(matches!(
            build_model_package(
                "fleet-server",
                1,
                "temp-ewma-baseline-v1",
                1,
                b"{",
                &eval_bytes,
                &key1()
            ),
            Err(OtaError::InvalidModelPayload(ref message)) if message.contains("model.json invalid")
        ));
        assert!(matches!(
            build_model_package(
                "fleet-server",
                2,
                "temp-ewma-baseline-v1",
                1,
                &model_bytes,
                &eval_bytes,
                &key1()
            ),
            Err(OtaError::InvalidField("version", ref message)) if message.contains("model_version 1")
        ));
        assert!(matches!(
            build_model_package(
                "Fleet-Server",
                1,
                "temp-ewma-baseline-v1",
                1,
                &model_bytes,
                &eval_bytes,
                &key1()
            ),
            Err(OtaError::InvalidField("target", _))
        ));
        assert!(matches!(
            build_model_package("fleet-server", 1, "", 1, &model_bytes, &eval_bytes, &key1()),
            Err(OtaError::InvalidField("label", _))
        ));
        assert!(matches!(
            build_model_package(
                "fleet-server",
                1,
                "temp-ewma-baseline-v1",
                0,
                &model_bytes,
                &eval_bytes,
                &key1()
            ),
            Err(OtaError::InvalidField("key_id", _))
        ));

        let first = sample_model_package().to_bytes().unwrap();
        let second = sample_model_package().to_bytes().unwrap();
        assert_eq!(first, second);
        assert_eq!(Package::parse(&first).unwrap().to_bytes().unwrap(), first);
        assert_eq!(PackageKind::Model.as_str(), "model");
        assert_eq!(PackageKind::Model.default_target(), MODEL_DEFAULT_TARGET);
        assert_eq!(PackageKind::parse("model").unwrap(), PackageKind::Model);
        assert_eq!(MODEL_FILES, [MODEL_FILE, MODEL_EVAL_FILE]);
    }
}
