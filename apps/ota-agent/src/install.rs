//! Update installation pipeline for the ota-agent (M4-5).
//!
//! `verify -> stage -> activating -> health -> confirm/rollback`. The pipeline
//! is exercised by unit tests here; M4-6 wires `check_offer`/`install_package`
//! into Zenoh delivery. Intentionally no `unwrap`/`expect`/`panic` outside
//! tests.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::store::{AgentState, ReleaseCandidate, ReleaseVersion, StateRow, Store, StoreError};
use ota::{self, PackageKind, VersionDecision, VersionRecord};

/// State detail of a release that is active and whose services run it.
const ACTIVATED: &str = "activated";
/// State detail between the activation and the end of the restart command, so
/// that a restarted agent knows that the command may not have run.
const RESTART_PENDING: &str = "restart_pending";
/// State detail of an active release whose restart command failed: the services
/// may still run the release before it.
const RESTART_FAILED: &str = "restart_failed";
/// How long the restart command may take.
const RESTART_TIMEOUT: Duration = Duration::from_secs(30);

/// `fn(&str)` logger used for all agent log lines (§4.4.4).
pub(crate) type Logger = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentConfig {
    pub root: PathBuf,
    pub device_id: String,
    pub target: String,
    pub max_package_bytes: usize,
    pub health_timeout_ms: u64,
    /// Program that restarts the services which run from `current`.
    pub restart_command: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HealthOutcome {
    Passed,
    Failed { exit: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallOutcomeKind {
    Installed,
    AlreadyInstalled,
    RolledBack,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallOutcome {
    pub outcome: InstallOutcomeKind,
    pub reason: String,
    pub version: u32,
    pub sha256: String,
    pub active_version: Option<u32>,
    pub active_sha256: Option<String>,
    pub state: AgentState,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OfferDecision {
    Ready,
    Have,
    Rejected(&'static str),
}

/// Offer metadata checked at `begin`/fleet-offer time, before the package
/// bytes are available. `sha256` and `size` describe the whole `NIXYOTA1`
/// package, matching the fleet `ota_packages.sha256` identity used by the
/// heartbeat, chunk, and phone-delivery protocols.
#[derive(Debug, Clone)]
pub(crate) struct OfferMeta<'a> {
    pub kind: PackageKind,
    pub target: &'a str,
    pub version: u32,
    pub sha256: &'a str,
    pub size: u64,
}

/// The agent: configuration, trust store, state store, logger.
pub(crate) struct Agent {
    config: AgentConfig,
    trust_store: ota::TrustStore,
    store: Store,
    log: Logger,
}

impl Agent {
    pub(crate) fn new(
        config: AgentConfig,
        store: Store,
        trust_store: ota::TrustStore,
        log: Logger,
    ) -> Self {
        Self {
            config,
            trust_store,
            store,
            log,
        }
    }

    /// §4.2.4 begin checks: decide whether an offered package may be installed.
    pub(crate) fn check_offer(&self, offer: &OfferMeta<'_>) -> Result<OfferDecision, StoreError> {
        let state = self.store.state()?;
        Ok(check_offer_state(&self.config, &state, offer))
    }

    /// Verify, stage, activate, health-check, and confirm or roll back one
    /// package (the §4.4 state machine).
    pub(crate) fn install_package(
        &mut self,
        package: &ota::Package,
        now_ms: i64,
    ) -> InstallOutcome {
        let sha256 = match package_sha256(package) {
            Some(sha256) => sha256,
            None => {
                return self.reject(
                    package.manifest().version(),
                    package.manifest().payload_sha256(),
                    "bad_manifest",
                    now_ms,
                );
            }
        };
        self.install_package_with_sha(package, &sha256, now_ms)
    }

    fn install_package_with_sha(
        &mut self,
        package: &ota::Package,
        package_sha256: &str,
        now_ms: i64,
    ) -> InstallOutcome {
        let manifest = package.manifest();
        let (record, sha256) = match self.preflight(package, manifest, package_sha256, now_ms) {
            Ok(preflight) => preflight,
            Err(outcome) => return outcome,
        };
        let manifest = match manifest {
            ota::Manifest::PiOs(manifest) => manifest,
            _ => return self.reject(record.version, &sha256, "wrong_target", now_ms),
        };
        let release_dir =
            match self.stage_release(manifest, package.payload(), &record, &sha256, now_ms) {
                Ok(dir) => dir,
                Err(outcome) => return outcome,
            };
        let previous = match self.record_activating(manifest, &record, &sha256, now_ms) {
            Ok(previous) => previous,
            Err(outcome) => return outcome,
        };
        if let Err(outcome) = self.switch_release(&record, &sha256, previous.as_ref(), now_ms) {
            return outcome;
        }
        self.health_and_confirm(
            manifest,
            &record,
            &sha256,
            &release_dir,
            previous.as_ref(),
            now_ms,
        )
    }

    /// Parse and install raw `NIXYOTA1` bytes (fleet chunk download or phone
    /// `commit`). Parse failures are recorded as rejections without touching
    /// `current` or `active_version`.
    pub(crate) fn install_package_bytes(&mut self, bytes: &[u8], now_ms: i64) -> InstallOutcome {
        let package = match ota::Package::parse_with_limit(bytes, self.config.max_package_bytes) {
            Ok(package) => package,
            Err(error) => {
                let reason = match error {
                    ota::OtaError::PayloadOversize { .. } => "too_large",
                    _ => "bad_manifest",
                };
                return self.reject(0, &sha256_hex(bytes), reason, now_ms);
            }
        };
        let sha256 = sha256_hex(bytes);
        self.install_package_with_sha(&package, &sha256, now_ms)
    }

    /// Log a refused phone `begin` without recording it: the metadata is
    /// unverified and anyone who reaches the device key can send it, so it
    /// must not change the state the fleet and `/api/status` report.
    pub(crate) fn decline_offer(&self, version: u32, sha256: &str, reason: &str) {
        self.log_rejected(version, sha256, reason);
    }

    fn log_rejected(&self, version: u32, sha256: &str, reason: &str) {
        (self.log)(&format!(
            "OTA package rejected version={version} sha256={sha256} reason={reason}"
        ));
    }

    /// Reject a fleet offer at metadata-check time (before chunks are
    /// downloaded), logging and recording the rejection (§4.4.2).
    pub(crate) fn reject_offer(
        &mut self,
        version: u32,
        sha256: &str,
        reason: &str,
        now_ms: i64,
    ) -> InstallOutcome {
        self.reject(version, sha256, reason, now_ms)
    }

    /// Idempotent `already_installed` ack for `begin`/fleet offers (§4.4.2):
    /// logs, sets `state = 'active'` with `detail = 'already_installed'`, and
    /// changes no files.
    pub(crate) fn mark_already_installed(&mut self, version: u32, sha256: &str, now_ms: i64) {
        self.already_installed_ack(version, sha256, now_ms);
    }

    fn already_installed_ack(&mut self, version: u32, sha256: &str, now_ms: i64) {
        (self.log)(&format!(
            "OTA already installed version={version} sha256={sha256}"
        ));
        if let Err(error) = self.store.mark_already_installed(now_ms) {
            (self.log)(&format!("OTA state store error: {error}"));
        }
    }

    /// Signature, kind/target, version rules, and size cap (§4.4.2 step 1).
    fn preflight(
        &mut self,
        package: &ota::Package,
        manifest: &ota::Manifest,
        package_sha256: &str,
        now_ms: i64,
    ) -> Result<(VersionRecord, String), InstallOutcome> {
        if let Err(error) = package.verify(&self.trust_store) {
            let reason = reject_reason(&error);
            let version = package
                .version_record()
                .map(|record| record.version)
                .unwrap_or(0);
            return Err(self.reject(version, package_sha256, reason, now_ms));
        }
        if manifest.kind() != PackageKind::PiOs || manifest.target() != self.config.target {
            return Err(self.reject(manifest.version(), package_sha256, "wrong_target", now_ms));
        }
        let version = match package.version_record() {
            Ok(record) => record.version,
            Err(_) => {
                return Err(self.reject(
                    manifest.version(),
                    package_sha256,
                    "bad_manifest",
                    now_ms,
                ));
            }
        };
        let sha256 = package_sha256.to_string();
        // The release identity is the package sha256; `VersionRecord` carries
        // that hash in its hash field for `decide_version`.
        let identity = match hex::decode(package_sha256)
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        {
            Some(payload_sha256) => VersionRecord {
                version,
                payload_sha256,
            },
            None => return Err(self.reject(version, &sha256, "bad_manifest", now_ms)),
        };
        let state = match self.store.state() {
            Ok(state) => state,
            Err(error) => {
                (self.log)(&format!("OTA state store error: {error}"));
                return Err(self.reject(version, &sha256, "state_error", now_ms));
            }
        };
        match ota::decide_version(&version_state(&state), identity) {
            VersionDecision::AlreadyInstalled => {
                self.already_installed_ack(version, &sha256, now_ms);
                return Err(self.outcome(
                    InstallOutcomeKind::AlreadyInstalled,
                    "",
                    version,
                    &sha256,
                    "already_installed",
                ));
            }
            VersionDecision::FailedUnchanged => {
                return Err(self.reject(version, &sha256, "failed_unchanged", now_ms));
            }
            VersionDecision::Downgrade => {
                return Err(self.reject(version, &sha256, "downgrade", now_ms));
            }
            VersionDecision::VersionConflict => {
                return Err(self.reject(version, &sha256, "version_conflict", now_ms));
            }
            VersionDecision::Accept => {}
        }
        (self.log)(&format!(
            "OTA package verified version={} sha256={} kind=pi-os target={}",
            version,
            sha256,
            manifest.target()
        ));
        if usize::try_from(manifest.payload_size()).unwrap_or(usize::MAX)
            > self.config.max_package_bytes
        {
            return Err(self.reject(version, &sha256, "too_large", now_ms));
        }
        Ok((identity, sha256))
    }

    /// Extract the payload into `releases/<version>` via `staging/<version>.tmp`.
    fn stage_release(
        &mut self,
        manifest: &ota::PiOsManifest,
        payload: &[u8],
        record: &VersionRecord,
        sha256: &str,
        now_ms: i64,
    ) -> Result<PathBuf, InstallOutcome> {
        match self.stage_package(manifest, payload, record.version) {
            Ok(dir) => {
                (self.log)(&format!(
                    "OTA staged version={} path={}",
                    record.version,
                    dir.display()
                ));
                Ok(dir)
            }
            Err(StageError::Reject(reason)) => {
                Err(self.reject(record.version, sha256, reason, now_ms))
            }
            Err(StageError::Io(detail)) => {
                (self.log)(&format!(
                    "OTA staging failed version={}: {detail}",
                    record.version
                ));
                // Give the space back: a full disk is a common reason.
                let staging = self.config.root.join("staging");
                let _ = remove_path(&staging.join(format!("{}.tmp", record.version)));
                Err(self.reject(record.version, sha256, "stage_failed", now_ms))
            }
        }
    }

    /// Commit `state = 'activating'` and carry the old active release over as
    /// `previous` (§4.4.2 step 3).
    fn record_activating(
        &mut self,
        manifest: &ota::PiOsManifest,
        record: &VersionRecord,
        sha256: &str,
        now_ms: i64,
    ) -> Result<Option<ReleaseVersion>, InstallOutcome> {
        let before = match self.store.state() {
            Ok(state) => state,
            Err(error) => {
                (self.log)(&format!("OTA state store error: {error}"));
                return Err(self.reject(record.version, sha256, "state_error", now_ms));
            }
        };
        let previous = before.active.clone();
        let candidate = ReleaseCandidate {
            version: record.version,
            sha256: sha256.to_string(),
            label: manifest.label.clone(),
            dir: format!("releases/{}", record.version),
        };
        if let Err(error) = self.store.begin_activating(&candidate, now_ms) {
            (self.log)(&format!("OTA state store error: {error}"));
            return Err(self.reject(record.version, sha256, "state_error", now_ms));
        }
        (self.log)(&format!(
            "OTA activating version={} previous={}",
            record.version,
            version_or_none(previous.as_ref().map(|release| release.version))
        ));
        Ok(previous)
    }

    /// Atomically point `current` (and `previous`) at the staged release
    /// (§4.4.2 step 4).
    fn switch_release(
        &mut self,
        record: &VersionRecord,
        sha256: &str,
        previous: Option<&ReleaseVersion>,
        now_ms: i64,
    ) -> Result<(), InstallOutcome> {
        let switch = (|| -> io::Result<()> {
            atomic_symlink(&self.config.root, "current", &release_rel(record.version))?;
            if let Some(previous) = previous {
                let want = release_rel(previous.version);
                match fs::read_link(self.config.root.join("previous")) {
                    Ok(current) if current == want => {}
                    _ => atomic_symlink(&self.config.root, "previous", &want)?,
                }
            }
            Ok(())
        })();
        if let Err(error) = switch {
            (self.log)(&format!(
                "OTA symlink switch failed version={}: {error}",
                record.version
            ));
            let _ = set_current(&self.config.root, previous.map(|release| release.version));
            if let Err(error) = self.store.rollback_failed(
                &ReleaseVersion {
                    version: record.version,
                    sha256: sha256.to_string(),
                },
                "switch_failed",
                now_ms,
            ) {
                (self.log)(&format!("OTA state store error: {error}"));
            }
            (self.log)(&format!(
                "OTA rolled back version={} previous={} reason=switch_failed",
                record.version,
                version_or_none(previous.map(|release| release.version))
            ));
            return Err(self.outcome(
                InstallOutcomeKind::RolledBack,
                "switch_failed",
                record.version,
                sha256,
                "switch_failed",
            ));
        }
        Ok(())
    }

    /// Run the signed health check and confirm or roll back (§4.4.2 step 5-6).
    fn health_and_confirm(
        &mut self,
        manifest: &ota::PiOsManifest,
        record: &VersionRecord,
        sha256: &str,
        release_dir: &Path,
        previous: Option<&ReleaseVersion>,
        now_ms: i64,
    ) -> InstallOutcome {
        let previous_version = previous.map(|release| release.version);
        let health = run_health_check(
            &manifest.health_check,
            release_dir,
            &self.config,
            record.version,
        );
        match health {
            HealthOutcome::Passed => {
                (self.log)(&format!(
                    "OTA health check passed version={}",
                    record.version
                ));
                let detail = match self.config.restart_command {
                    Some(_) => RESTART_PENDING,
                    None => ACTIVATED,
                };
                if let Err(error) = self.store.confirm_active(
                    &ReleaseVersion {
                        version: record.version,
                        sha256: sha256.to_string(),
                    },
                    detail,
                    now_ms,
                ) {
                    (self.log)(&format!("OTA state store error: {error}"));
                    return self.outcome(
                        InstallOutcomeKind::Rejected,
                        "state_error",
                        record.version,
                        sha256,
                        "state_error",
                    );
                }
                (self.log)(&format!(
                    "OTA activated version={} previous={}",
                    record.version,
                    version_or_none(previous_version)
                ));
                prune_releases(
                    &self.config.root,
                    &[Some(record.version), previous_version],
                    &self.log,
                );
                let detail = restart_services(&self.config, &mut self.store, &self.log, now_ms);
                self.outcome(
                    InstallOutcomeKind::Installed,
                    "",
                    record.version,
                    sha256,
                    detail,
                )
            }
            HealthOutcome::Failed { exit } => {
                (self.log)(&format!(
                    "OTA health check failed version={} exit={exit}",
                    record.version
                ));
                if let Err(error) = set_current(&self.config.root, previous_version) {
                    (self.log)(&format!(
                        "OTA rollback symlink restore failed version={}: {error}",
                        record.version
                    ));
                }
                if let Err(error) = self.store.rollback_failed(
                    &ReleaseVersion {
                        version: record.version,
                        sha256: sha256.to_string(),
                    },
                    "health_check_failed",
                    now_ms,
                ) {
                    (self.log)(&format!("OTA state store error: {error}"));
                }
                (self.log)(&format!(
                    "OTA rolled back version={} previous={} reason=health_check_failed",
                    record.version,
                    version_or_none(previous_version)
                ));
                self.outcome(
                    InstallOutcomeKind::RolledBack,
                    "health_check_failed",
                    record.version,
                    sha256,
                    "health_check_failed",
                )
            }
        }
    }

    fn reject(&mut self, version: u32, sha256: &str, reason: &str, now_ms: i64) -> InstallOutcome {
        self.log_rejected(version, sha256, reason);
        if let Err(error) = self.store.record_rejection(version, sha256, reason, now_ms) {
            (self.log)(&format!("OTA state store error: {error}"));
        }
        self.outcome(
            InstallOutcomeKind::Rejected,
            reason,
            version,
            sha256,
            &format!("rejected:{reason}"),
        )
    }

    fn outcome(
        &self,
        kind: InstallOutcomeKind,
        reason: &str,
        version: u32,
        sha256: &str,
        fallback_detail: &str,
    ) -> InstallOutcome {
        match self.store.state() {
            Ok(state) => InstallOutcome {
                outcome: kind,
                reason: reason.to_string(),
                version,
                sha256: sha256.to_string(),
                active_version: state.active.as_ref().map(|release| release.version),
                active_sha256: state.active.as_ref().map(|release| release.sha256.clone()),
                state: state.state,
                detail: state.detail.clone(),
            },
            Err(_) => InstallOutcome {
                outcome: kind,
                reason: reason.to_string(),
                version,
                sha256: sha256.to_string(),
                active_version: None,
                active_sha256: None,
                state: AgentState::Failed,
                detail: fallback_detail.to_string(),
            },
        }
    }

    /// Extract and verify payload files into `staging/<version>.tmp`, then
    /// atomically rename it to `releases/<version>`.
    fn stage_package(
        &self,
        manifest: &ota::PiOsManifest,
        payload: &[u8],
        version: u32,
    ) -> Result<PathBuf, StageError> {
        let root = &self.config.root;
        let staging = root.join("staging");
        let tmp = staging.join(format!("{version}.tmp"));
        let release_dir = root.join("releases").join(version.to_string());

        if tmp.exists() {
            remove_path(&tmp).map_err(|error| StageError::Io(error.to_string()))?;
        }
        fs::create_dir_all(&tmp).map_err(|error| StageError::Io(error.to_string()))?;

        let mut cursor: usize = 0;
        let mut synced_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for file in &manifest.files {
            let rel = validate_relative_path(&file.path)
                .map_err(|_| StageError::Reject("bad_manifest"))?;
            let dest = tmp.join(&rel);
            if !dest.starts_with(&tmp) {
                return Err(StageError::Reject("bad_manifest"));
            }
            let size: usize =
                usize::try_from(file.size).map_err(|_| StageError::Reject("bad_manifest"))?;
            let slice = payload
                .get(cursor..cursor + size)
                .ok_or(StageError::Reject("bad_manifest"))?;
            cursor += slice.len();
            let mut hasher = Sha256::new();
            hasher.update(slice);
            if hex::encode(hasher.finalize()) != file.sha256 {
                return Err(StageError::Reject("hash_mismatch"));
            }
            if let Some(parent) = dest.parent()
                && synced_dirs.insert(parent.to_path_buf())
            {
                fs::create_dir_all(parent).map_err(|error| StageError::Io(error.to_string()))?;
            }
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .truncate(false)
                .mode(file.mode)
                .open(&dest)
                .map_err(|error| StageError::Io(error.to_string()))?;
            out.write_all(slice)
                .map_err(|error| StageError::Io(error.to_string()))?;
            out.sync_all()
                .map_err(|error| StageError::Io(error.to_string()))?;
            fs::set_permissions(&dest, fs::Permissions::from_mode(file.mode))
                .map_err(|error| StageError::Io(error.to_string()))?;
        }
        if cursor != payload.len() {
            return Err(StageError::Reject("bad_manifest"));
        }

        fs::File::open(&tmp)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| StageError::Io(error.to_string()))?;
        for dir in &synced_dirs {
            fs::File::open(dir)
                .and_then(|dir| dir.sync_all())
                .map_err(|error| StageError::Io(error.to_string()))?;
        }

        if release_dir.exists() {
            remove_path(&release_dir).map_err(|error| StageError::Io(error.to_string()))?;
        }
        fs::create_dir_all(root.join("releases"))
            .map_err(|error| StageError::Io(error.to_string()))?;
        fs::rename(&tmp, &release_dir).map_err(|error| StageError::Io(error.to_string()))?;
        fs::File::open(root.join("releases"))
            .and_then(|dir| dir.sync_all())
            .map_err(|error| StageError::Io(error.to_string()))?;
        Ok(release_dir)
    }
}

/// §4.2.4 metadata decision for `begin` and fleet update offers.
pub(crate) fn check_offer_state(
    config: &AgentConfig,
    state: &StateRow,
    offer: &OfferMeta<'_>,
) -> OfferDecision {
    if offer.kind != PackageKind::PiOs || offer.target != config.target {
        return OfferDecision::Rejected("wrong_target");
    }
    if offer.size > u64::try_from(config.max_package_bytes).unwrap_or(u64::MAX) {
        return OfferDecision::Rejected("too_large");
    }
    let sha = hex::decode(offer.sha256)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok());
    let candidate = match sha {
        Some(payload_sha256) => VersionRecord {
            version: offer.version,
            payload_sha256,
        },
        None => return OfferDecision::Rejected("bad_manifest"),
    };
    match ota::decide_version(&version_state(state), candidate) {
        VersionDecision::Accept => OfferDecision::Ready,
        VersionDecision::AlreadyInstalled => OfferDecision::Have,
        VersionDecision::FailedUnchanged => OfferDecision::Rejected("failed_unchanged"),
        VersionDecision::Downgrade => OfferDecision::Rejected("downgrade"),
        VersionDecision::VersionConflict => OfferDecision::Rejected("version_conflict"),
    }
}

/// SHA-256 of the exact `NIXYOTA1` package bytes: the release identity used
/// by the fleet and phone protocols (`ota_packages.sha256`).
fn package_sha256(package: &ota::Package) -> Option<String> {
    let bytes = package.to_bytes().ok()?;
    Some(sha256_hex(&bytes))
}

/// Lowercase hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Shared handle to the single [`Agent`]: installs are serialized by this
/// mutex so a fleet update and a phone delivery cannot race (M4-6). A
/// concurrent delivery attempt uses [`AgentHandle::try_lock`] and gets
/// `busy` (or `have` when the package is already active).
pub(crate) struct AgentHandle {
    agent: Mutex<Agent>,
}

impl AgentHandle {
    pub(crate) fn new(agent: Agent) -> Self {
        Self {
            agent: Mutex::new(agent),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Agent> {
        self.agent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn try_lock(&self) -> Option<MutexGuard<'_, Agent>> {
        self.agent.try_lock().ok()
    }
}

fn version_state(state: &StateRow) -> ota::VersionState {
    ota::VersionState {
        active: state.active.as_ref().and_then(to_version_record),
        previous: state.previous.as_ref().and_then(to_version_record),
        failed: state.failed.as_ref().and_then(to_version_record),
    }
}

fn to_version_record(release: &ReleaseVersion) -> Option<VersionRecord> {
    let bytes = hex::decode(&release.sha256).ok()?;
    let payload_sha256: [u8; 32] = bytes.as_slice().try_into().ok()?;
    Some(VersionRecord {
        version: release.version,
        payload_sha256,
    })
}

fn reject_reason(error: &ota::OtaError) -> &'static str {
    match error {
        ota::OtaError::UnknownKeyId(_) | ota::OtaError::InvalidTrustedKey(_) => "unknown_key",
        ota::OtaError::SignatureInvalid => "invalid_signature",
        ota::OtaError::PayloadOversize { .. } => "too_large",
        ota::OtaError::WrongKind { .. } | ota::OtaError::WrongTarget { .. } => "wrong_target",
        ota::OtaError::PayloadSizeMismatch { .. }
        | ota::OtaError::PayloadHashMismatch { .. }
        | ota::OtaError::FileSizeMismatch { .. }
        | ota::OtaError::FileHashMismatch { .. }
        | ota::OtaError::ImageHashMismatch { .. } => "hash_mismatch",
        ota::OtaError::Truncated { .. }
        | ota::OtaError::BadMagic
        | ota::OtaError::UnsupportedFormatVersion(_)
        | ota::OtaError::ManifestLengthInvalid { .. }
        | ota::OtaError::PayloadEmpty
        | ota::OtaError::LengthMismatch { .. }
        | ota::OtaError::InvalidManifestJson(_)
        | ota::OtaError::InvalidManifestShape(_)
        | ota::OtaError::UnsupportedSchema(_)
        | ota::OtaError::UnsupportedKind(_)
        | ota::OtaError::InvalidField(_, _)
        | ota::OtaError::PathRejected(_)
        | ota::OtaError::BadMode { .. }
        | ota::OtaError::InvalidModelPayload(_)
        | ota::OtaError::ImageSignatureInvalid => "bad_manifest",
    }
}

#[derive(Debug)]
enum StageError {
    Reject(&'static str),
    Io(String),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StageError::Reject(reason) => write!(f, "rejected: {reason}"),
            StageError::Io(detail) => write!(f, "io: {detail}"),
        }
    }
}

/// `releases/<version>` relative to the state root.
fn release_rel(version: u32) -> PathBuf {
    PathBuf::from(format!("releases/{version}"))
}

/// Atomically replace `root/link_name` with a symlink to `target`.
fn atomic_symlink(root: &Path, link_name: &str, target: &Path) -> io::Result<()> {
    let next = root.join(format!("{link_name}.next"));
    let _ = fs::remove_file(&next);
    std::os::unix::fs::symlink(target, &next)?;
    fs::rename(&next, root.join(link_name))?;
    Ok(())
}

/// Point `root/current` at `version`, or remove it when `version` is `None`.
fn set_current(root: &Path, version: Option<u32>) -> io::Result<()> {
    match version {
        Some(version) => atomic_symlink(root, "current", &release_rel(version)),
        None => {
            let _ = fs::remove_file(root.join("current"));
            Ok(())
        }
    }
}

fn remove_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Validate a manifest file path: relative, no traversal, no empty or `.`
///`..` components.
pub(crate) fn validate_relative_path(path: &str) -> Result<PathBuf, String> {
    if path.is_empty() {
        return Err("file path is empty".to_string());
    }
    if path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return Err(format!("file path is not relative: {path}"));
    }
    let mut out = PathBuf::new();
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(format!("file path has an invalid component: {path}"));
        }
        out.push(component);
    }
    Ok(out)
}

pub(crate) fn prepare_directories(root: &Path) -> io::Result<()> {
    for sub in ["releases", "staging", "incoming"] {
        fs::create_dir_all(root.join(sub))?;
    }
    let staging = root.join("staging");
    for entry in fs::read_dir(&staging)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".tmp") {
            remove_path(&entry.path())?;
        }
    }
    let incoming = root.join("incoming");
    for entry in fs::read_dir(&incoming)? {
        let entry = entry?;
        remove_path(&entry.path())?;
    }
    for next in ["current.next", "previous.next"] {
        let _ = fs::remove_file(root.join(next));
    }
    Ok(())
}

fn reconcile_current(root: &Path, state: &StateRow, log: &Logger) -> io::Result<()> {
    match &state.active {
        Some(active) => {
            let want = release_rel(active.version);
            match fs::read_link(root.join("current")) {
                Ok(current) if current == want => {}
                _ => {
                    atomic_symlink(root, "current", &want)?;
                    log(&format!(
                        "OTA reconciled current symlink version={}",
                        active.version
                    ));
                }
            }
        }
        None => {
            let _ = fs::remove_file(root.join("current"));
        }
    }
    Ok(())
}

/// Startup recovery for interrupted updates (§4.4.4): `Store::open` already
/// rolled back any `activating` state; record the attempted (still `staged`)
/// version as `failed` and point `current` at the previous release.
///
/// Services that already started from the interrupted release, or that an
/// interrupted restart command left on the old one, are restarted.
pub(crate) fn recover(
    config: &AgentConfig,
    store: &mut Store,
    log: &Logger,
    now_ms: i64,
) -> io::Result<()> {
    let current = config.root.join("current");
    let before = fs::read_link(&current).ok();
    recover_interrupted(&config.root, store, log, now_ms)?;
    let state = store.state().map_err(store_error)?;
    if state.active.is_some()
        && (fs::read_link(&current).ok() != before || state.detail == RESTART_PENDING)
    {
        restart_services(config, store, log, now_ms);
    }
    Ok(())
}

fn recover_interrupted(
    root: &Path,
    store: &mut Store,
    log: &Logger,
    now_ms: i64,
) -> io::Result<()> {
    let state = store.state().map_err(store_error)?;
    if let Some(staged) = store.staged_release().map_err(store_error)? {
        // `Store::open` already promoted the previous release back to active
        // when it rolled back the interrupted `activating` state.
        let previous = state.active.as_ref().map(|release| release.version);
        store
            .rollback_failed(
                &ReleaseVersion {
                    version: staged.version,
                    sha256: staged.sha256,
                },
                "interrupted",
                now_ms,
            )
            .map_err(store_error)?;
        let state = store.state().map_err(store_error)?;
        set_current(root, state.active.as_ref().map(|release| release.version))?;
        log(&format!(
            "OTA recovered interrupted update version={} previous={}",
            staged.version,
            version_or_none(previous)
        ));
    } else {
        reconcile_current(root, &state, log)?;
    }
    prepare_directories(root)
}

/// Restart the services that run from `current` with the configured command.
/// Returns the state detail to report.
fn restart_services(
    config: &AgentConfig,
    store: &mut Store,
    log: &Logger,
    now_ms: i64,
) -> &'static str {
    let Some(program) = &config.restart_command else {
        return ACTIVATED;
    };
    let mut command = std::process::Command::new(program);
    command
        .stdin(std::process::Stdio::null())
        .env("NIXY_OTA_ROOT", &config.root);
    let detail = match run_bounded(command, RESTART_TIMEOUT) {
        HealthOutcome::Passed => {
            log("OTA restart command finished");
            ACTIVATED
        }
        HealthOutcome::Failed { exit } => {
            log(&format!("OTA restart command failed exit={exit}"));
            RESTART_FAILED
        }
    };
    // After a rollback the detail says why: keep it.
    let pending = store
        .state()
        .is_ok_and(|state| state.detail == RESTART_PENDING);
    if pending && let Err(error) = store.set_detail(detail, now_ms) {
        log(&format!("OTA state store error: {error}"));
    }
    detail
}

/// Delete release folders other than `keep`: only the active release and the
/// one before it can be needed again.
fn prune_releases(root: &Path, keep: &[Option<u32>], log: &Logger) {
    let Ok(entries) = fs::read_dir(root.join("releases")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(version) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        if keep.contains(&Some(version)) {
            continue;
        }
        match remove_path(&entry.path()) {
            Ok(()) => log(&format!("OTA removed old release version={version}")),
            Err(error) => log(&format!(
                "OTA removing old release failed version={version}: {error}"
            )),
        }
    }
}

fn version_or_none(version: Option<u32>) -> String {
    match version {
        Some(version) => version.to_string(),
        None => "none".to_string(),
    }
}

fn store_error(error: crate::store::StoreError) -> io::Error {
    io::Error::other(error.to_string())
}

/// Run the signed manifest's health check: argv[0] executed directly (no
/// shell) with `cwd` set to the release directory, bounded by
/// `health_timeout_ms`.
pub(crate) fn run_health_check(
    health_check: &ota::HealthCheck,
    release_dir: &Path,
    config: &AgentConfig,
    version: u32,
) -> HealthOutcome {
    let mut command = std::process::Command::new(release_dir.join(&health_check.argv[0]));
    command
        .args(&health_check.argv[1..])
        .current_dir(release_dir)
        .stdin(std::process::Stdio::null())
        .env("NIXY_OTA_ROOT", &config.root)
        .env("NIXY_OTA_VERSION", version.to_string())
        .env("NIXY_OTA_RELEASE_DIR", release_dir)
        .env("NIXY_OTA_DEVICE_ID", &config.device_id)
        .env("NIXY_OTA_TARGET", &config.target);
    run_bounded(command, Duration::from_millis(config.health_timeout_ms))
}

/// Run a program to its end, or kill it after `timeout`.
fn run_bounded(mut command: std::process::Command, timeout: Duration) -> HealthOutcome {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            return HealthOutcome::Failed {
                exit: "spawn".to_string(),
            };
        }
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return HealthOutcome::Passed;
                }
                let exit = status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".to_string());
                return HealthOutcome::Failed { exit };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return HealthOutcome::Failed {
                        exit: "timeout".to_string(),
                    };
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return HealthOutcome::Failed {
                    exit: "spawn".to_string(),
                };
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn test_trust_store() -> ota::TrustStore {
        let bytes = include_bytes!("../../../bench/fixtures/ota/test-trusted-keys.json");
        ota::TrustStore::from_json_bytes(bytes).unwrap()
    }

    fn test_config(root: &Path) -> AgentConfig {
        AgentConfig {
            root: root.to_path_buf(),
            device_id: "pi-gateway-01".into(),
            target: "pi-gateway".into(),
            max_package_bytes: 67_108_864,
            health_timeout_ms: 5000,
            restart_command: None,
        }
    }

    fn pi_os(manifest: &ota::Manifest) -> &ota::PiOsManifest {
        match manifest {
            ota::Manifest::PiOs(manifest) => manifest,
            _ => panic!("expected a pi-os manifest"),
        }
    }

    fn make_agent_with(
        dir: &tempfile::TempDir,
        trust_store: ota::TrustStore,
    ) -> (Agent, Arc<Mutex<Vec<String>>>) {
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log = {
            let logs = Arc::clone(&logs);
            Arc::new(move |line: &str| logs.lock().unwrap().push(line.to_string()))
        };
        let root = dir.path().to_path_buf();
        let config = test_config(&root);
        let store = Store::open(dir.path().join("ota.db"), "test-device", 1000).unwrap();
        let agent = Agent::new(config, store, trust_store, log);
        (agent, logs)
    }

    fn make_agent(dir: &tempfile::TempDir) -> (Agent, Arc<Mutex<Vec<String>>>) {
        make_agent_with(dir, test_trust_store())
    }

    fn make_agent_with_timeout(
        dir: &tempfile::TempDir,
        health_timeout_ms: u64,
    ) -> (Agent, Arc<Mutex<Vec<String>>>) {
        let (mut agent, logs) = make_agent(dir);
        agent.config.health_timeout_ms = health_timeout_ms;
        (agent, logs)
    }

    fn log_text(logs: &Arc<Mutex<Vec<String>>>) -> String {
        logs.lock().unwrap().join("\n")
    }

    fn package_from_fixture(name: &str) -> ota::Package {
        let path = format!("../../bench/fixtures/ota/{name}");
        let bytes = std::fs::read(path).unwrap();
        ota::Package::parse(&bytes).unwrap()
    }

    fn package_sha(package: &ota::Package) -> String {
        sha256_hex(&package.to_bytes().unwrap())
    }

    #[test]
    fn validate_relative_path_rejects_unsafe() {
        for bad in [
            "../escape",
            "/abs",
            "a//b",
            "a/./b",
            "a\\b",
            "a\0b",
            "",
            "..",
            ".",
        ] {
            assert!(
                validate_relative_path(bad).is_err(),
                "{bad} should be rejected"
            );
        }
        assert_eq!(
            validate_relative_path("bin/health-check")
                .unwrap()
                .as_os_str(),
            "bin/health-check"
        );
        assert_eq!(
            validate_relative_path("etc/nixy.conf").unwrap().as_os_str(),
            "etc/nixy.conf"
        );
    }

    #[test]
    fn install_valid_package_activates() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent(&dir);
        let package = package_from_fixture("pi-os-v1.nixyota");
        let sha256 = package_sha(&package);
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Installed);
        assert_eq!(outcome.version, 1);
        assert_eq!(outcome.sha256, sha256);
        assert_eq!(outcome.active_version, Some(1));
        assert_eq!(outcome.active_sha256, Some(sha256.clone()));
        assert_eq!(outcome.state, AgentState::Active);
        assert_eq!(outcome.detail, "activated");

        let root = dir.path();
        let current = fs::read_link(root.join("current")).unwrap();
        assert_eq!(current, PathBuf::from("releases/1"));
        let release_dir = root.join("releases/1");
        assert!(release_dir.join("bin/health-check").exists());
        let meta = fs::metadata(release_dir.join("bin/health-check")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert!(release_dir.join("etc/nixy.conf").exists());

        let logs = log_text(&logs);
        assert!(logs.contains("OTA package verified version=1 sha256="));
        assert!(logs.contains("OTA staged version=1 path="));
        assert!(logs.contains("OTA activating version=1 previous=none"));
        assert!(logs.contains("OTA health check passed version=1"));
        assert!(logs.contains("OTA activated version=1 previous=none"));
        let state = agent.store.state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed, None);
    }

    #[test]
    fn reinstall_same_version_is_already_installed() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent(&dir);
        let package = package_from_fixture("pi-os-v1.nixyota");
        let first = agent.install_package(&package, 1000);
        assert_eq!(first.outcome, InstallOutcomeKind::Installed);
        let second = agent.install_package(&package, 2000);
        assert_eq!(second.outcome, InstallOutcomeKind::AlreadyInstalled);
        assert_eq!(second.version, 1);
        assert_eq!(second.state, AgentState::Active);
        assert_eq!(second.detail, "already_installed");
        let release_count = fs::read_dir(dir.path().join("releases")).unwrap().count();
        assert_eq!(release_count, 1);
        let logs = log_text(&logs);
        assert!(logs.contains("OTA already installed version=1 sha256="));
        assert_eq!(logs.matches("OTA staged").count(), 1);
    }

    #[test]
    fn install_tampered_signature_is_invalid_signature() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent(&dir);
        let mut bytes = std::fs::read("../../bench/fixtures/ota/pi-os-v1.nixyota").unwrap();
        let last = bytes.last_mut().unwrap();
        *last = last.wrapping_add(1);
        let package = ota::Package::parse(&bytes).unwrap();
        let sha256 = package_sha(&package);
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "invalid_signature");
        assert_eq!(outcome.version, 1);
        assert_eq!(outcome.sha256, sha256);
        assert_eq!(agent.store.state().unwrap().state, AgentState::Failed);
        let logs = log_text(&logs);
        assert!(logs.contains(&format!(
            "OTA package rejected version=1 sha256={sha256} reason=invalid_signature"
        )));
    }

    #[test]
    fn install_tampered_payload_is_hash_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let mut bytes = std::fs::read("../../bench/fixtures/ota/pi-os-v1.nixyota").unwrap();
        let manifest_len = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
        let payload_start = 18 + manifest_len;
        bytes[payload_start] = bytes[payload_start].wrapping_add(1);
        let package = ota::Package::parse(&bytes).unwrap();
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "hash_mismatch");
        assert_eq!(agent.store.state().unwrap().state, AgentState::Failed);
    }

    #[test]
    fn install_unknown_key_is_unknown_key() {
        let dir = tempfile::tempdir().unwrap();
        let value: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../bench/fixtures/ota/test-trusted-keys.json"
        ))
        .unwrap();
        let filtered: Vec<_> = value
            .as_array()
            .unwrap()
            .iter()
            .filter(|key| key.get("key_id").and_then(|value| value.as_u64()) != Some(1))
            .cloned()
            .collect();
        let trust_store =
            ota::TrustStore::from_json_bytes(&serde_json::to_vec(&filtered).unwrap()).unwrap();
        let (mut agent, _) = make_agent_with(&dir, trust_store);
        let package = package_from_fixture("pi-os-v1.nixyota"); // signed by key 1
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "unknown_key");
        assert_eq!(agent.store.state().unwrap().state, AgentState::Failed);
    }

    #[test]
    fn install_wrong_target_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let package = package_from_fixture("pi-os-v3-wrong-target.nixyota"); // target pi-gateway-02
        assert_eq!(package.manifest().target(), "pi-gateway-02");
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "wrong_target");
        assert_eq!(outcome.version, 3);
        assert_eq!(agent.store.state().unwrap().state, AgentState::Failed);
    }

    #[test]
    fn install_stm32_node_is_wrong_target() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let package = package_from_fixture("mcu-v1.nixyota");
        assert_eq!(package.manifest().kind(), ota::PackageKind::Stm32Node);
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.reason, "wrong_target");
        assert_eq!(agent.store.state().unwrap().state, AgentState::Failed);
    }

    #[test]
    fn install_version_conflict_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent(&dir);
        let v5 = package_from_fixture("pi-os-v5.nixyota");
        assert_eq!(
            agent.install_package(&v5, 1000).outcome,
            InstallOutcomeKind::Installed
        );
        let v5_other = package_from_fixture("pi-os-v5-other.nixyota"); // same version, different sha256
        assert_eq!(v5.manifest().version(), v5_other.manifest().version());
        assert_ne!(package_sha(&v5), package_sha(&v5_other));
        let outcome = agent.install_package(&v5_other, 2000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "version_conflict");
        assert_eq!(
            agent
                .store
                .state()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .version,
            5
        );
        let logs = log_text(&logs);
        assert!(logs.contains("reason=version_conflict"));
    }

    #[test]
    fn install_downgrade_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let v5 = package_from_fixture("pi-os-v5.nixyota");
        assert_eq!(
            agent.install_package(&v5, 1000).outcome,
            InstallOutcomeKind::Installed
        );
        let v1 = package_from_fixture("pi-os-v1.nixyota");
        let outcome = agent.install_package(&v1, 2000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "downgrade");
        assert_eq!(
            agent
                .store
                .state()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .version,
            5
        );
    }

    #[test]
    fn install_bad_health_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent(&dir);
        let v1 = package_from_fixture("pi-os-v1.nixyota");
        assert_eq!(
            agent.install_package(&v1, 1000).outcome,
            InstallOutcomeKind::Installed
        );
        let v4 = package_from_fixture("pi-os-v4-bad-health.nixyota"); // health-check-fail exits 1
        assert_eq!(
            pi_os(v4.manifest()).health_check.argv,
            ["bin/health-check-fail"]
        );
        let outcome = agent.install_package(&v4, 2000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::RolledBack);
        assert_eq!(outcome.reason, "health_check_failed");
        assert_eq!(outcome.detail, "health_check_failed");
        assert_eq!(outcome.version, 4);
        let state = agent.store.state().unwrap();
        assert_eq!(state.state, AgentState::RolledBack);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
        let current = fs::read_link(dir.path().join("current")).unwrap();
        assert_eq!(current, PathBuf::from("releases/1"));
        let logs = log_text(&logs);
        assert!(logs.contains("OTA health check failed version=4 exit=1"));
        assert!(logs.contains("OTA rolled back version=4 previous=1 reason=health_check_failed"));
    }

    #[test]
    fn install_failed_unchanged_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let v4 = package_from_fixture("pi-os-v4-bad-health.nixyota");
        assert_eq!(
            agent.install_package(&v4, 1000).outcome,
            InstallOutcomeKind::RolledBack
        );
        let outcome = agent.install_package(&v4, 2000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "failed_unchanged");
        let state = agent.store.state().unwrap();
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
    }

    #[test]
    fn staging_failure_does_not_blacklist_the_release() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        // A file where the staging directory belongs makes every write fail,
        // as a full disk would.
        let staging = dir.path().join("staging");
        let _ = fs::remove_dir_all(&staging);
        fs::write(&staging, b"").unwrap();
        let v1 = package_from_fixture("pi-os-v1.nixyota");
        let outcome = agent.install_package(&v1, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "stage_failed");

        fs::remove_file(&staging).unwrap();
        assert_eq!(
            agent.install_package(&v1, 2000).outcome,
            InstallOutcomeKind::Installed
        );
    }

    #[test]
    fn rejected_downgrade_after_rollback_keeps_failed_floor() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let v1 = package_from_fixture("pi-os-v1.nixyota");
        assert_eq!(
            agent.install_package(&v1, 1000).outcome,
            InstallOutcomeKind::Installed
        );
        let v4 = package_from_fixture("pi-os-v4-bad-health.nixyota");
        assert_eq!(
            agent.install_package(&v4, 2000).outcome,
            InstallOutcomeKind::RolledBack
        );
        let state = agent.store.state().unwrap();
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);

        // v3 is below the floor max(active=1, failed=4)=4: rejected without
        // lowering the recorded failed version.
        let v3 = package_from_fixture("pi-os-v3-wrong-target.nixyota");
        let outcome = agent.install_package(&v3, 3000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "wrong_target");
        assert_eq!(outcome.detail, "rejected:wrong_target");
        let state = agent.store.state().unwrap();
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
        assert!(
            !agent
                .store
                .releases()
                .unwrap()
                .iter()
                .any(|release| release.version == 3)
        );

        // The previously failed v4 must still be `failed_unchanged`, not
        // accepted again.
        let outcome = agent.install_package(&v4, 4000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "failed_unchanged");
        let state = agent.store.state().unwrap();
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
    }

    #[test]
    fn successful_activation_clears_failed_version() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let v1 = package_from_fixture("pi-os-v1.nixyota");
        assert_eq!(
            agent.install_package(&v1, 1000).outcome,
            InstallOutcomeKind::Installed
        );
        let v4 = package_from_fixture("pi-os-v4-bad-health.nixyota");
        assert_eq!(
            agent.install_package(&v4, 2000).outcome,
            InstallOutcomeKind::RolledBack
        );
        assert_eq!(agent.store.state().unwrap().failed.unwrap().version, 4);

        let v5 = package_from_fixture("pi-os-v5.nixyota");
        let outcome = agent.install_package(&v5, 3000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Installed);
        assert_eq!(outcome.active_version, Some(5));
        let state = agent.store.state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 5);
        assert_eq!(state.failed, None);
        let status = crate::http::build_status(&agent.store, "pi-gateway").unwrap();
        assert_eq!(status.state, "active");
        assert_eq!(status.active_version, Some(5));
        assert_eq!(status.failed_version, None);
    }

    #[test]
    fn install_slow_health_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent_with_timeout(&dir, 100);
        let v6 = package_from_fixture("pi-os-v6-slow-health.nixyota"); // health-check-slow sleeps 30s
        assert_eq!(
            pi_os(v6.manifest()).health_check.argv,
            ["bin/health-check-slow"]
        );
        let start = std::time::Instant::now();
        let outcome = agent.install_package(&v6, 1000);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(outcome.outcome, InstallOutcomeKind::RolledBack);
        assert_eq!(outcome.reason, "health_check_failed");
        let logs = log_text(&logs);
        assert!(logs.contains("OTA health check failed version=6 exit=timeout"));
    }

    #[test]
    fn install_health_check_spawn_failure_is_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, logs) = make_agent(&dir);
        let seed: [u8; 32] = *b"nixy-edge-test-only-seed-0000001";
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
        let health_check = ota::HealthCheck {
            argv: vec!["bin/health-check".to_string()],
        };
        let files = [ota::PiOsFile {
            path: "bin/health-check".to_string(),
            mode: 0o644, // not executable -> spawn fails
            data: b"#!/bin/sh\nexit 0\n".to_vec(),
        }];
        let package = ota::build_pi_os_package(
            "pi-gateway",
            9,
            "spawn-fail",
            1,
            &files,
            &health_check,
            &signing_key,
        )
        .unwrap();
        let outcome = agent.install_package(&package, 1000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::RolledBack);
        assert_eq!(outcome.reason, "health_check_failed");
        let logs = log_text(&logs);
        assert!(logs.contains("OTA health check failed version=9 exit=spawn"));
    }

    #[test]
    fn stage_package_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, _) = make_agent(&dir);
        let manifest = ota::PiOsManifest {
            schema: 1,
            kind: ota::PackageKind::PiOs,
            target: "pi-gateway".to_string(),
            version: 7,
            label: "7.0.0".to_string(),
            key_id: 1,
            payload_sha256: "00".repeat(32),
            payload_size: 0,
            health_check: ota::HealthCheck { argv: vec![] },
            files: vec![ota::PackageFile {
                path: "../../etc/evil".to_string(),
                size: 0,
                sha256: "00".repeat(32),
                mode: 0o644,
            }],
        };
        let error = agent.stage_package(&manifest, b"", 7).unwrap_err();
        assert!(matches!(error, StageError::Reject("bad_manifest")));
        assert!(!dir.path().join("etc/evil").exists());
        assert!(!dir.path().join("releases/7").exists());
    }

    #[test]
    fn recover_interrupted_restores_previous_release() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (mut agent, _) = make_agent(&dir);
            let v1 = package_from_fixture("pi-os-v1.nixyota");
            assert_eq!(
                agent.install_package(&v1, 1000).outcome,
                InstallOutcomeKind::Installed
            );
            // Simulate a crash after staging v5 and flipping `current`, before
            // the health check ran.
            let v5 = package_from_fixture("pi-os-v5.nixyota");
            let manifest = match v5.manifest() {
                ota::Manifest::PiOs(manifest) => manifest,
                _ => unreachable!(),
            };
            agent.stage_package(manifest, v5.payload(), 5).unwrap();
            agent
                .store
                .begin_activating(
                    &ReleaseCandidate {
                        version: 5,
                        sha256: package_sha(&v5),
                        label: v5.manifest().label().to_string(),
                        dir: "releases/5".to_string(),
                    },
                    2000,
                )
                .unwrap();
            set_current(dir.path(), Some(5)).unwrap();
        }
        let mut store = Store::open(dir.path().join("ota.db"), "test-device", 9000).unwrap();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log: Logger = {
            let logs = Arc::clone(&logs);
            Arc::new(move |line: &str| logs.lock().unwrap().push(line.to_string()))
        };
        recover_interrupted(dir.path(), &mut store, &log, 9001).unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::RolledBack);
        assert_eq!(state.active.as_ref().unwrap().version, 1); // previous promoted back
        assert_eq!(state.failed.as_ref().unwrap().version, 5);
        assert_eq!(state.previous, None);
        assert_eq!(state.detail, "interrupted");
        let current = fs::read_link(dir.path().join("current")).unwrap();
        assert_eq!(current, PathBuf::from("releases/1"));
        assert!(!dir.path().join("staging/5.tmp").exists());
        let logs = log_text(&logs);
        assert!(logs.contains("OTA recovered interrupted update version=5 previous=1"));
        let releases = store.releases().unwrap();
        assert_eq!(releases[0].version, 5);
        assert_eq!(releases[0].state, "rolled_back");
        assert_eq!(releases[1].version, 1);
        assert_eq!(releases[1].state, "active");
    }

    /// A restart command that notes the release it was run for in `restarts`.
    fn restart_command(dir: &tempfile::TempDir, exit: u8) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = dir.path().join("restart.sh");
        let script = format!(
            "#!/bin/sh\nreadlink \"$NIXY_OTA_ROOT/current\" >>\"$NIXY_OTA_ROOT/restarts\"\nexit {exit}\n"
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn restarts(dir: &tempfile::TempDir) -> String {
        fs::read_to_string(dir.path().join("restarts")).unwrap_or_default()
    }

    #[test]
    fn services_restart_after_an_activation_only() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _logs) = make_agent(&dir);
        agent.config.restart_command = Some(restart_command(&dir, 0));
        let install = |agent: &mut Agent, name| {
            agent
                .install_package(&package_from_fixture(name), 2000)
                .detail
        };
        assert_eq!(install(&mut agent, "pi-os-v1.nixyota"), "activated");
        assert_eq!(
            install(&mut agent, "pi-os-v4-bad-health.nixyota"),
            "health_check_failed"
        );
        assert_eq!(restarts(&dir), "releases/1\n");
        assert_eq!(install(&mut agent, "pi-os-v5.nixyota"), "activated");
        assert_eq!(restarts(&dir), "releases/1\nreleases/5\n");

        agent.config.restart_command = Some(restart_command(&dir, 3));
        assert_eq!(install(&mut agent, "pi-os-v7.nixyota"), "restart_failed");
        let state = agent.store.state().unwrap();
        assert_eq!(state.detail, "restart_failed");
        assert_eq!(state.active.unwrap().version, 7);
    }

    #[test]
    fn an_interrupted_restart_runs_again_when_the_agent_starts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _logs) = make_agent(&dir);
        agent.install_package(&package_from_fixture("pi-os-v1.nixyota"), 2000);
        agent.config.restart_command = Some(restart_command(&dir, 0));
        let log: Logger = Arc::new(|_: &str| {});

        recover(&agent.config, &mut agent.store, &log, 3000).unwrap();
        assert_eq!(restarts(&dir), "");

        agent.store.set_detail(RESTART_PENDING, 4000).unwrap();
        recover(&agent.config, &mut agent.store, &log, 5000).unwrap();
        assert_eq!(restarts(&dir), "releases/1\n");
        assert_eq!(agent.store.state().unwrap().detail, "activated");

        // The services started from a release that is taken back.
        set_current(dir.path(), Some(5)).unwrap();
        recover(&agent.config, &mut agent.store, &log, 6000).unwrap();
        assert_eq!(restarts(&dir), "releases/1\nreleases/1\n");
    }

    #[test]
    fn only_the_active_and_the_previous_release_stay_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _logs) = make_agent(&dir);
        fs::create_dir_all(dir.path().join("releases/notes")).unwrap();
        for name in [
            "pi-os-v1.nixyota",
            "pi-os-v4-bad-health.nixyota",
            "pi-os-v5.nixyota",
            "pi-os-v7.nixyota",
        ] {
            agent.install_package(&package_from_fixture(name), 2000);
        }
        let mut left: Vec<String> = fs::read_dir(dir.path().join("releases"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["5", "7", "notes"]);
    }

    #[test]
    fn recover_interrupted_without_previous_removes_current() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (mut agent, _) = make_agent(&dir);
            // Simulate a crash mid-activation of the very first release: no
            // previous release exists, so `current` must be removed.
            agent
                .store
                .begin_activating(
                    &ReleaseCandidate {
                        version: 3,
                        sha256: "33".repeat(32),
                        label: "3.0.0".into(),
                        dir: "releases/3".into(),
                    },
                    2000,
                )
                .unwrap();
            set_current(dir.path(), Some(3)).unwrap();
        }
        let log: Logger = Arc::new(|_| {});
        recover_interrupted(
            dir.path(),
            &mut Store::open(dir.path().join("ota.db"), "test-device", 9001).unwrap(),
            &log,
            9001,
        )
        .unwrap();
        let store = Store::open(dir.path().join("ota.db"), "test-device", 9002).unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::RolledBack);
        assert_eq!(state.active, None);
        assert_eq!(state.failed.as_ref().unwrap().version, 3);
        assert!(!dir.path().join("current").exists());
    }

    #[test]
    fn check_offer_ready_have_and_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, _) = make_agent(&dir);
        let sha = |n: u32| format!("{n:0>64}");
        let target = "pi-gateway";
        let s1 = sha(1);
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target,
                    version: 1,
                    sha256: &s1,
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Ready
        );
        agent
            .store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: sha(1),
                },
                "activated",
                1000,
            )
            .unwrap();
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target,
                    version: 1,
                    sha256: &s1,
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Have
        );
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target,
                    version: 0,
                    sha256: &sha(0),
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Rejected("downgrade")
        );
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target,
                    version: 1,
                    sha256: &sha(2),
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Rejected("version_conflict")
        );
        let s9 = sha(9);
        // A rejection leaves the floor alone; a failed activation raises it.
        agent
            .store
            .record_rejection(9, &s9, "wrong_target", 2000)
            .unwrap();
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target,
                    version: 2,
                    sha256: &sha(2),
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Ready
        );
        let release = ReleaseVersion {
            version: 9,
            sha256: s9.clone(),
        };
        agent
            .store
            .rollback_failed(&release, "health_check_failed", 2000)
            .unwrap();
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target,
                    version: 9,
                    sha256: &s9,
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Rejected("failed_unchanged")
        );
        let s2 = sha(2);
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target: "other-gateway",
                    version: 2,
                    sha256: &s2,
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Rejected("wrong_target")
        );
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::Stm32Node,
                    target: "pi-gateway",
                    version: 2,
                    sha256: &s2,
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Rejected("wrong_target")
        );
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target: "pi-gateway",
                    version: 2,
                    sha256: &s2,
                    size: u64::MAX,
                })
                .unwrap(),
            OfferDecision::Rejected("too_large")
        );
        assert_eq!(
            agent
                .check_offer(&OfferMeta {
                    kind: PackageKind::PiOs,
                    target: "pi-gateway",
                    version: 2,
                    sha256: "not-hex",
                    size: 100,
                })
                .unwrap(),
            OfferDecision::Rejected("bad_manifest")
        );
    }
}
