//! Versioned schema-1 EWMA baseline model artifact, evaluation report, and
//! advisory scoring engine.
//!
//! This crate implements the model artifact and scoring contract from
//! `docs/m5-scale-analytics.md` §4.3.2 and §4.3.3:
//!
//! - [`ModelArtifact`] (`model.json`, schema 1) with [`FeatureSchema`],
//!   [`ModelParameters`], and [`TrainingSummary`].
//! - [`EvaluationReport`] (`model-eval.json`, schema 1) with [`Metrics`] and
//!   [`Thresholds`].
//! - [`Engine`], the per-node EWMA scorer that emits deterministic
//!   [`Advisory`] values with [`Confidence`] bands and [`Routing`].
//!
//! Both artifacts serialize to canonical compact JSON with fixed field order
//! and one trailing newline, and contain integers only. Scoring uses the
//! shared fixed-point EWMA state from `crates/features` so training and
//! inference interpret readings identically. The crate does not link the
//! training stack.

use std::collections::BTreeMap;
use std::fmt;

use features::{EwmaConfig, EwmaState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Schema version of the model artifact and evaluation report contracts.
pub const SCHEMA_VERSION: u32 = 1;

/// Maximum length of a `model_id` in characters.
const MAX_MODEL_ID_LEN: usize = 64;

/// Length of a lowercase SHA-256 hex digest.
const SHA256_HEX_LEN: usize = 64;

/// Reason an [`InferenceError`] occurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InferenceError {
    /// JSON parsing or canonical serialization failed.
    Json {
        /// Artifact or operation that failed.
        context: &'static str,
        /// Underlying `serde_json` message.
        message: String,
    },
    /// The artifact's `schema` field is not [`SCHEMA_VERSION`].
    UnsupportedSchema {
        /// Artifact kind: `"model artifact"` or `"evaluation report"`.
        artifact: &'static str,
        /// Schema version found in the JSON.
        found: u32,
    },
    /// `model_id` is empty, too long, or contains characters outside
    /// `[a-z0-9-]`.
    InvalidModelId {
        /// Rejected identifier.
        model_id: String,
        /// Short reason the identifier was rejected.
        reason: &'static str,
    },
    /// `model_version` is zero; it must be at least 1.
    InvalidModelVersion {
        /// Rejected version.
        found: u32,
    },
    /// `algorithm` is not the supported `ewma_control` algorithm.
    UnsupportedAlgorithm {
        /// Rejected algorithm identifier.
        algorithm: String,
    },
    /// The feature schema does not match the `crates/features` schema-1
    /// constants.
    FeatureSchemaMismatch {
        /// Field that differs.
        field: &'static str,
        /// Value required by `crates/features`.
        expected: String,
        /// Value found in the model artifact.
        found: String,
    },
    /// The feature schema's EWMA configuration is invalid.
    InvalidEwmaConfig {
        /// Validation error from `crates/features`.
        source: features::EwmaConfigError,
    },
    /// `sigma_milli_c` is below 1.
    InvalidSigma {
        /// Rejected sigma in milli-Celsius.
        sigma_milli_c: i64,
    },
    /// Model thresholds violate `1 <= advisory < high < novel`.
    InvalidThresholds {
        /// Rejected advisory threshold.
        advisory: i64,
        /// Rejected high threshold.
        high: i64,
        /// Rejected novel threshold.
        novel: i64,
    },
    /// The training envelope has `min > max`.
    InvalidTrainingEnvelope {
        /// Rejected training minimum.
        min_milli_c: i64,
        /// Rejected training maximum.
        max_milli_c: i64,
    },
    /// Training row counts are zero.
    InvalidTrainingCounts {
        /// Total training rows.
        rows: u64,
        /// Normal rows used to fit the baseline.
        normal_rows: u64,
    },
    /// Training row counts are inconsistent: labeled rows exceed total rows.
    InvalidTrainingSplit {
        /// Total training rows.
        rows: u64,
        /// Normal rows used to fit the baseline.
        normal_rows: u64,
        /// Anomaly rows present in the training dataset.
        anomaly_rows: u64,
    },
    /// A SHA-256 field is not 64 lowercase hex characters.
    InvalidSha256 {
        /// Field path or name.
        field: &'static str,
        /// Rejected value.
        value: String,
    },
    /// Evaluation row counts are inconsistent.
    InvalidEvaluationCounts {
        /// Total evaluation rows.
        rows: u64,
        /// Labeled normal rows.
        normal_rows: u64,
        /// Labeled anomaly rows.
        anomaly_rows: u64,
    },
    /// An evaluation threshold is outside the milli range `0..=1000`.
    InvalidEvaluationThresholds {
        /// Field that is out of range.
        field: &'static str,
        /// Rejected threshold value.
        value: u64,
    },
    /// Evaluation metrics are inconsistent with the counts or formulas.
    InconsistentMetrics {
        /// Metric or count that is inconsistent.
        field: &'static str,
        /// Value implied by the counts.
        expected: u64,
        /// Value found in the report.
        found: u64,
    },
    /// `passed` does not match the gate result computed from the fields.
    InconsistentPassed {
        /// Value found in the report.
        passed: bool,
        /// Value the gate evaluates to.
        expected: bool,
    },
    /// The evaluation report did not pass the validation gate.
    EvaluationNotPassed,
    /// The evaluation report does not match the model it claims to evaluate.
    ModelMismatch {
        /// Field that differs.
        field: &'static str,
        /// Value expected from the model or model bytes.
        expected: String,
        /// Value found in the evaluation report.
        found: String,
    },
}

impl fmt::Display for InferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json { context, message } => write!(f, "{context} JSON error: {message}"),
            Self::UnsupportedSchema { artifact, found } => write!(
                f,
                "unsupported {artifact} schema {found} (expected {SCHEMA_VERSION})"
            ),
            Self::InvalidModelId { model_id, reason } => {
                write!(f, "invalid model_id {model_id:?}: {reason}")
            }
            Self::InvalidModelVersion { found } => {
                write!(f, "model_version must be >= 1, found {found}")
            }
            Self::UnsupportedAlgorithm { algorithm } => write!(
                f,
                "unsupported algorithm {algorithm:?} (expected {:?})",
                features::ALGORITHM
            ),
            Self::FeatureSchemaMismatch {
                field,
                expected,
                found,
            } => write!(
                f,
                "feature schema mismatch: {field} expected {expected:?}, found {found:?}"
            ),
            Self::InvalidEwmaConfig { source } => {
                write!(f, "invalid feature EWMA config: {source}")
            }
            Self::InvalidSigma { sigma_milli_c } => {
                write!(f, "sigma_milli_c must be >= 1, found {sigma_milli_c}")
            }
            Self::InvalidThresholds {
                advisory,
                high,
                novel,
            } => write!(
                f,
                "invalid thresholds: require 1 <= advisory ({advisory}) < high ({high}) < novel ({novel})"
            ),
            Self::InvalidTrainingEnvelope {
                min_milli_c,
                max_milli_c,
            } => write!(
                f,
                "invalid training envelope: min ({min_milli_c}) > max ({max_milli_c})"
            ),
            Self::InvalidTrainingCounts { rows, normal_rows } => write!(
                f,
                "invalid training counts: rows={rows}, normal_rows={normal_rows} (require rows > 0 and normal_rows > 0)"
            ),
            Self::InvalidTrainingSplit {
                rows,
                normal_rows,
                anomaly_rows,
            } => write!(
                f,
                "invalid training split: normal_rows ({normal_rows}) + anomaly_rows ({anomaly_rows}) exceeds rows ({rows})"
            ),
            Self::InvalidSha256 { field, value } => write!(
                f,
                "invalid {field}: must be 64 lowercase hex characters, found {value:?}"
            ),
            Self::InvalidEvaluationCounts {
                rows,
                normal_rows,
                anomaly_rows,
            } => write!(
                f,
                "invalid evaluation counts: rows ({rows}) must equal normal_rows ({normal_rows}) + anomaly_rows ({anomaly_rows})"
            ),
            Self::InvalidEvaluationThresholds { field, value } => write!(
                f,
                "invalid evaluation threshold {field}={value}: milli thresholds must be <= 1000"
            ),
            Self::InconsistentMetrics {
                field,
                expected,
                found,
            } => write!(
                f,
                "inconsistent metrics: {field} expected {expected}, found {found}"
            ),
            Self::InconsistentPassed { passed, expected } => write!(
                f,
                "inconsistent passed flag: found {passed}, gate evaluates to {expected}"
            ),
            Self::EvaluationNotPassed => {
                f.write_str("evaluation report did not pass the validation gate")
            }
            Self::ModelMismatch {
                field,
                expected,
                found,
            } => write!(
                f,
                "evaluation report {field} mismatch: expected {expected:?}, found {found:?}"
            ),
        }
    }
}

impl std::error::Error for InferenceError {}

/// Schema-1 model artifact (`model.json`).
///
/// Field order is the canonical JSON order: `schema`, `model_id`,
/// `model_version`, `algorithm`, `feature_schema`, `parameters`, `training`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelArtifact {
    /// Artifact schema version; must be [`SCHEMA_VERSION`].
    pub schema: u32,
    /// Model identifier, 1..=64 characters of `[a-z0-9-]`.
    pub model_id: String,
    /// Model version; must be at least 1.
    pub model_version: u32,
    /// Algorithm identifier; must be `"ewma_control"`.
    pub algorithm: String,
    /// Feature schema and EWMA configuration the model consumes.
    pub feature_schema: FeatureSchema,
    /// Fitted baseline parameters and advisory thresholds.
    pub parameters: ModelParameters,
    /// Summary of the training data the baseline was fitted on.
    pub training: TrainingSummary,
}

impl ModelArtifact {
    /// Parse and validate a model artifact from JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::Json`] when the bytes are not valid JSON for
    /// this schema, or any validation error from [`Self::validate`].
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, InferenceError> {
        let artifact: Self =
            serde_json::from_slice(bytes).map_err(|error| InferenceError::Json {
                context: "model artifact",
                message: error.to_string(),
            })?;
        artifact.validate()?;
        Ok(artifact)
    }

    /// Parse and validate a model artifact from a JSON string.
    ///
    /// # Errors
    ///
    /// Same as [`Self::from_json_bytes`].
    pub fn from_json_str(json: &str) -> Result<Self, InferenceError> {
        Self::from_json_bytes(json.as_bytes())
    }

    /// Validate the schema version, model metadata, feature schema,
    /// parameters, and training summary.
    ///
    /// # Errors
    ///
    /// Returns the first violated rule from `docs/m5-scale-analytics.md`
    /// §4.3.2.
    pub fn validate(&self) -> Result<(), InferenceError> {
        if self.schema != SCHEMA_VERSION {
            return Err(InferenceError::UnsupportedSchema {
                artifact: "model artifact",
                found: self.schema,
            });
        }
        validate_model_id(&self.model_id)?;
        if self.model_version == 0 {
            return Err(InferenceError::InvalidModelVersion {
                found: self.model_version,
            });
        }
        if self.algorithm != features::ALGORITHM {
            return Err(InferenceError::UnsupportedAlgorithm {
                algorithm: self.algorithm.clone(),
            });
        }
        self.feature_schema.validate()?;
        self.parameters.validate()?;
        self.training.validate()
    }

    /// Serialize to canonical compact JSON with fixed field order and one
    /// trailing newline.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the artifact is invalid, or
    /// [`InferenceError::Json`] if serialization fails.
    pub fn to_canonical_json(&self) -> Result<String, InferenceError> {
        self.validate()?;
        canonical_json(self, "model artifact")
    }

    /// Canonical JSON bytes (the UTF-8 encoding of [`Self::to_canonical_json`]).
    ///
    /// # Errors
    ///
    /// Same as [`Self::to_canonical_json`].
    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>, InferenceError> {
        Ok(self.to_canonical_json()?.into_bytes())
    }

    /// Lowercase hex SHA-256 of [`Self::to_canonical_bytes`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::to_canonical_json`].
    pub fn sha256_hex(&self) -> Result<String, InferenceError> {
        let bytes = self.to_canonical_bytes()?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    }
}

/// Schema-1 feature schema embedded in a [`ModelArtifact`].
///
/// Field order is canonical: `schema`, `quantity`, `unit`, `input`,
/// `alpha_num`, `alpha_den`, `warmup_readings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureSchema {
    /// Feature schema version; must equal `crates/features` schema 1.
    pub schema: u32,
    /// Physical quantity; must be `"temperature"`.
    pub quantity: String,
    /// Unit of the scaled value; must be `"celsius"`.
    pub unit: String,
    /// Telemetry input field; must be `"temperature_centi_c"`.
    pub input: String,
    /// EWMA smoothing numerator; at least 1 and at most `alpha_den`.
    pub alpha_num: u32,
    /// EWMA smoothing denominator; at least 1.
    pub alpha_den: u32,
    /// Readings required before the node counts as warm; at least 1.
    pub warmup_readings: u32,
}

impl FeatureSchema {
    /// Schema-1 defaults from `crates/features`: `1/4` smoothing with
    /// `warmup_readings = 4`.
    #[must_use]
    pub fn schema_1_defaults() -> Self {
        Self {
            schema: features::FEATURE_SCHEMA_VERSION,
            quantity: features::QUANTITY.to_string(),
            unit: features::UNIT.to_string(),
            input: features::INPUT.to_string(),
            alpha_num: features::DEFAULT_ALPHA_NUM,
            alpha_den: features::DEFAULT_ALPHA_DEN,
            warmup_readings: features::DEFAULT_WARMUP_READINGS,
        }
    }

    /// Validate the schema constants and EWMA configuration against
    /// `crates/features`.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::FeatureSchemaMismatch`] when a constant
    /// differs from `crates/features`, or [`InferenceError::InvalidEwmaConfig`]
    /// when the EWMA configuration is invalid.
    pub fn validate(&self) -> Result<(), InferenceError> {
        self.ewma_config().map(|_| ())
    }

    /// Validate the schema constants and return the equivalent
    /// [`EwmaConfig`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::validate`].
    pub fn ewma_config(&self) -> Result<EwmaConfig, InferenceError> {
        if self.schema != features::FEATURE_SCHEMA_VERSION {
            return Err(InferenceError::FeatureSchemaMismatch {
                field: "schema",
                expected: features::FEATURE_SCHEMA_VERSION.to_string(),
                found: self.schema.to_string(),
            });
        }
        let text_fields = [
            ("quantity", features::QUANTITY, self.quantity.as_str()),
            ("unit", features::UNIT, self.unit.as_str()),
            ("input", features::INPUT, self.input.as_str()),
        ];
        for (field, expected, found) in text_fields {
            if expected != found {
                return Err(InferenceError::FeatureSchemaMismatch {
                    field,
                    expected: expected.to_string(),
                    found: found.to_string(),
                });
            }
        }
        EwmaConfig::new(self.alpha_num, self.alpha_den, self.warmup_readings)
            .map_err(|source| InferenceError::InvalidEwmaConfig { source })
    }
}

impl Default for FeatureSchema {
    fn default() -> Self {
        Self::schema_1_defaults()
    }
}

/// Schema-1 fitted baseline parameters and advisory thresholds.
///
/// Field order is canonical: `mean_milli_c`, `sigma_milli_c`,
/// `advisory_sigma_milli`, `high_sigma_milli`, `novel_sigma_milli`,
/// `training_min_milli_c`, `training_max_milli_c`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelParameters {
    /// Baseline mean in milli-Celsius.
    pub mean_milli_c: i64,
    /// Baseline standard deviation in milli-Celsius; must be at least 1.
    pub sigma_milli_c: i64,
    /// Advisory threshold in milli-sigma; at least 1 and below `high`.
    pub advisory_sigma_milli: i64,
    /// High-confidence threshold in milli-sigma; above `advisory` and below
    /// `novel`.
    pub high_sigma_milli: i64,
    /// Novelty threshold in milli-sigma; above `high`.
    pub novel_sigma_milli: i64,
    /// Minimum normal training value in milli-Celsius.
    pub training_min_milli_c: i64,
    /// Maximum normal training value in milli-Celsius.
    pub training_max_milli_c: i64,
}

impl ModelParameters {
    /// Validate `sigma_milli_c >= 1`, the training envelope ordering, and
    /// `1 <= advisory_sigma_milli < high_sigma_milli < novel_sigma_milli`.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::InvalidSigma`],
    /// [`InferenceError::InvalidTrainingEnvelope`], or
    /// [`InferenceError::InvalidThresholds`].
    pub fn validate(&self) -> Result<(), InferenceError> {
        if self.sigma_milli_c < 1 {
            return Err(InferenceError::InvalidSigma {
                sigma_milli_c: self.sigma_milli_c,
            });
        }
        if self.training_min_milli_c > self.training_max_milli_c {
            return Err(InferenceError::InvalidTrainingEnvelope {
                min_milli_c: self.training_min_milli_c,
                max_milli_c: self.training_max_milli_c,
            });
        }
        if self.advisory_sigma_milli < 1
            || self.advisory_sigma_milli >= self.high_sigma_milli
            || self.high_sigma_milli >= self.novel_sigma_milli
        {
            return Err(InferenceError::InvalidThresholds {
                advisory: self.advisory_sigma_milli,
                high: self.high_sigma_milli,
                novel: self.novel_sigma_milli,
            });
        }
        Ok(())
    }
}

/// Schema-1 training summary embedded in a [`ModelArtifact`].
///
/// Field order is canonical: `dataset_id`, `dataset_sha256`, `rows`,
/// `normal_rows`, `anomaly_rows`, `used_unlabeled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainingSummary {
    /// Identifier of the training dataset (input file stem).
    pub dataset_id: String,
    /// Lowercase hex SHA-256 of the exact training dataset bytes.
    pub dataset_sha256: String,
    /// Total training rows.
    pub rows: u64,
    /// Normal rows used to fit the baseline.
    pub normal_rows: u64,
    /// Anomaly rows present in the training dataset.
    pub anomaly_rows: u64,
    /// Whether unlabeled rows were included when fitting the baseline.
    pub used_unlabeled: bool,
}

impl TrainingSummary {
    /// Validate `rows > 0`, `normal_rows > 0`, `normal_rows + anomaly_rows
    /// <= rows`, and the dataset SHA-256 format.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::InvalidTrainingCounts`],
    /// [`InferenceError::InvalidTrainingSplit`], or
    /// [`InferenceError::InvalidSha256`].
    pub fn validate(&self) -> Result<(), InferenceError> {
        if self.rows == 0 || self.normal_rows == 0 {
            return Err(InferenceError::InvalidTrainingCounts {
                rows: self.rows,
                normal_rows: self.normal_rows,
            });
        }
        let labeled_rows = u128::from(self.normal_rows) + u128::from(self.anomaly_rows);
        if labeled_rows > u128::from(self.rows) {
            return Err(InferenceError::InvalidTrainingSplit {
                rows: self.rows,
                normal_rows: self.normal_rows,
                anomaly_rows: self.anomaly_rows,
            });
        }
        validate_sha256("training.dataset_sha256", &self.dataset_sha256)
    }
}

/// Schema-1 evaluation report (`model-eval.json`).
///
/// Field order is canonical: `schema`, `model_id`, `model_version`,
/// `model_sha256`, `dataset_id`, `dataset_sha256`, `rows`, `normal_rows`,
/// `anomaly_rows`, `metrics`, `thresholds`, `passed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationReport {
    /// Report schema version; must be [`SCHEMA_VERSION`].
    pub schema: u32,
    /// Model identifier, 1..=64 characters of `[a-z0-9-]`.
    pub model_id: String,
    /// Model version; must be at least 1.
    pub model_version: u32,
    /// Lowercase hex SHA-256 of the exact `model.json` bytes.
    pub model_sha256: String,
    /// Identifier of the evaluation dataset (input file stem).
    pub dataset_id: String,
    /// Lowercase hex SHA-256 of the exact evaluation dataset bytes.
    pub dataset_sha256: String,
    /// Total evaluation rows; must equal `normal_rows + anomaly_rows`.
    pub rows: u64,
    /// Labeled normal rows.
    pub normal_rows: u64,
    /// Labeled anomaly rows.
    pub anomaly_rows: u64,
    /// Per-reading confusion counts and derived milli metrics.
    pub metrics: Metrics,
    /// Validation thresholds enforced by `passed`.
    pub thresholds: Thresholds,
    /// Whether the evaluation passed the gate.
    pub passed: bool,
}

impl EvaluationReport {
    /// Parse and validate an evaluation report from JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::Json`] when the bytes are not valid JSON for
    /// this schema, or any validation error from [`Self::validate`].
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, InferenceError> {
        let report: Self = serde_json::from_slice(bytes).map_err(|error| InferenceError::Json {
            context: "evaluation report",
            message: error.to_string(),
        })?;
        report.validate()?;
        Ok(report)
    }

    /// Parse and validate an evaluation report from a JSON string.
    ///
    /// # Errors
    ///
    /// Same as [`Self::from_json_bytes`].
    pub fn from_json_str(json: &str) -> Result<Self, InferenceError> {
        Self::from_json_bytes(json.as_bytes())
    }

    /// Validate schema, model metadata, SHA-256 fields, row counts, metrics,
    /// thresholds, and the `passed` flag.
    ///
    /// # Errors
    ///
    /// Returns the first violated rule from `docs/m5-scale-analytics.md`
    /// §4.4.
    pub fn validate(&self) -> Result<(), InferenceError> {
        if self.schema != SCHEMA_VERSION {
            return Err(InferenceError::UnsupportedSchema {
                artifact: "evaluation report",
                found: self.schema,
            });
        }
        validate_model_id(&self.model_id)?;
        if self.model_version == 0 {
            return Err(InferenceError::InvalidModelVersion {
                found: self.model_version,
            });
        }
        validate_sha256("model_sha256", &self.model_sha256)?;
        validate_sha256("dataset_sha256", &self.dataset_sha256)?;
        let labeled_rows = u128::from(self.normal_rows) + u128::from(self.anomaly_rows);
        if labeled_rows != u128::from(self.rows) {
            return Err(InferenceError::InvalidEvaluationCounts {
                rows: self.rows,
                normal_rows: self.normal_rows,
                anomaly_rows: self.anomaly_rows,
            });
        }
        self.metrics.validate(self.normal_rows, self.anomaly_rows)?;
        self.thresholds.validate()?;
        let expected = self.gate_passed();
        if self.passed != expected {
            return Err(InferenceError::InconsistentPassed {
                passed: self.passed,
                expected,
            });
        }
        Ok(())
    }

    /// Check that this report is a passing evaluation of `model` whose exact
    /// `model.json` bytes hash to `model_sha256`.
    ///
    /// # Errors
    ///
    /// Returns validation errors, [`InferenceError::ModelMismatch`] for a
    /// differing `model_id`, `model_version`, or `model_sha256`, and
    /// [`InferenceError::EvaluationNotPassed`] when `passed` is false.
    pub fn validate_for_model(
        &self,
        model: &ModelArtifact,
        model_sha256: &str,
    ) -> Result<(), InferenceError> {
        self.validate()?;
        model.validate()?;
        validate_sha256("model_sha256", model_sha256)?;
        if self.model_id != model.model_id {
            return Err(InferenceError::ModelMismatch {
                field: "model_id",
                expected: model.model_id.clone(),
                found: self.model_id.clone(),
            });
        }
        if self.model_version != model.model_version {
            return Err(InferenceError::ModelMismatch {
                field: "model_version",
                expected: model.model_version.to_string(),
                found: self.model_version.to_string(),
            });
        }
        if self.model_sha256 != model_sha256 {
            return Err(InferenceError::ModelMismatch {
                field: "model_sha256",
                expected: model_sha256.to_string(),
                found: self.model_sha256.clone(),
            });
        }
        if !self.passed {
            return Err(InferenceError::EvaluationNotPassed);
        }
        Ok(())
    }

    /// Compute the gate result from the row counts, metrics, and thresholds.
    #[must_use]
    pub fn gate_passed(&self) -> bool {
        self.thresholds
            .is_satisfied_by(self.normal_rows, self.anomaly_rows, &self.metrics)
    }

    /// Serialize to canonical compact JSON with fixed field order and one
    /// trailing newline.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the report is invalid, or
    /// [`InferenceError::Json`] if serialization fails.
    pub fn to_canonical_json(&self) -> Result<String, InferenceError> {
        self.validate()?;
        canonical_json(self, "evaluation report")
    }

    /// Canonical JSON bytes (the UTF-8 encoding of [`Self::to_canonical_json`]).
    ///
    /// # Errors
    ///
    /// Same as [`Self::to_canonical_json`].
    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>, InferenceError> {
        Ok(self.to_canonical_json()?.into_bytes())
    }
}

/// Schema-1 per-reading evaluation metrics (integers only).
///
/// Field order is canonical: `true_positives`, `false_positives`,
/// `true_negatives`, `false_negatives`, `precision_milli`, `recall_milli`,
/// `f1_milli`, `false_positive_rate_milli`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metrics {
    /// Anomaly rows where an advisory was emitted.
    pub true_positives: u64,
    /// Normal rows where an advisory was emitted.
    pub false_positives: u64,
    /// Normal rows with no advisory.
    pub true_negatives: u64,
    /// Anomaly rows with no advisory.
    pub false_negatives: u64,
    /// `tp * 1000 / (tp + fp)`, or 0 when the denominator is 0.
    pub precision_milli: u64,
    /// `tp * 1000 / (tp + fn)`, or 0 when the denominator is 0.
    pub recall_milli: u64,
    /// `2 * tp * 1000 / (2 * tp + fp + fn)`, or 0 when the denominator is 0.
    pub f1_milli: u64,
    /// `fp * 1000 / (fp + tn)`, or 0 when the denominator is 0.
    pub false_positive_rate_milli: u64,
}

impl Metrics {
    /// Compute the milli metrics from confusion counts using the §4.4
    /// integer formulas.
    #[must_use]
    pub fn from_counts(
        true_positives: u64,
        false_positives: u64,
        true_negatives: u64,
        false_negatives: u64,
    ) -> Self {
        let predicted_positive = u128::from(true_positives) + u128::from(false_positives);
        let actual_positive = u128::from(true_positives) + u128::from(false_negatives);
        let f1_denominator = 2 * u128::from(true_positives)
            + u128::from(false_positives)
            + u128::from(false_negatives);
        let negative_total = u128::from(false_positives) + u128::from(true_negatives);
        Self {
            true_positives,
            false_positives,
            true_negatives,
            false_negatives,
            precision_milli: milli_ratio(u128::from(true_positives), predicted_positive),
            recall_milli: milli_ratio(u128::from(true_positives), actual_positive),
            f1_milli: milli_ratio(2 * u128::from(true_positives), f1_denominator),
            false_positive_rate_milli: milli_ratio(u128::from(false_positives), negative_total),
        }
    }

    /// Validate that the confusion counts match the row counts and that the
    /// milli rates match [`Self::from_counts`].
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::InconsistentMetrics`] for the first
    /// inconsistent field.
    pub fn validate(&self, normal_rows: u64, anomaly_rows: u64) -> Result<(), InferenceError> {
        let Some(anomaly_count) = self.true_positives.checked_add(self.false_negatives) else {
            return Err(InferenceError::InconsistentMetrics {
                field: "true_positives + false_negatives",
                expected: anomaly_rows,
                found: u64::MAX,
            });
        };
        if anomaly_count != anomaly_rows {
            return Err(InferenceError::InconsistentMetrics {
                field: "true_positives + false_negatives",
                expected: anomaly_rows,
                found: anomaly_count,
            });
        }
        let Some(normal_count) = self.false_positives.checked_add(self.true_negatives) else {
            return Err(InferenceError::InconsistentMetrics {
                field: "false_positives + true_negatives",
                expected: normal_rows,
                found: u64::MAX,
            });
        };
        if normal_count != normal_rows {
            return Err(InferenceError::InconsistentMetrics {
                field: "false_positives + true_negatives",
                expected: normal_rows,
                found: normal_count,
            });
        }
        let expected = Self::from_counts(
            self.true_positives,
            self.false_positives,
            self.true_negatives,
            self.false_negatives,
        );
        let rate_fields = [
            (
                "precision_milli",
                expected.precision_milli,
                self.precision_milli,
            ),
            ("recall_milli", expected.recall_milli, self.recall_milli),
            ("f1_milli", expected.f1_milli, self.f1_milli),
            (
                "false_positive_rate_milli",
                expected.false_positive_rate_milli,
                self.false_positive_rate_milli,
            ),
        ];
        for (field, expected_value, found) in rate_fields {
            if expected_value != found {
                return Err(InferenceError::InconsistentMetrics {
                    field,
                    expected: expected_value,
                    found,
                });
            }
        }
        Ok(())
    }
}

/// Schema-1 evaluation gate thresholds (integers only).
///
/// Field order is canonical: `min_normal_rows`, `min_anomaly_rows`,
/// `min_recall_milli`, `min_precision_milli`,
/// `max_false_positive_rate_milli`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    /// Minimum labeled normal rows required by the gate.
    pub min_normal_rows: u64,
    /// Minimum labeled anomaly rows required by the gate.
    pub min_anomaly_rows: u64,
    /// Minimum recall in milli (0..=1000).
    pub min_recall_milli: u64,
    /// Minimum precision in milli (0..=1000).
    pub min_precision_milli: u64,
    /// Maximum false-positive rate in milli (0..=1000).
    pub max_false_positive_rate_milli: u64,
}

impl Thresholds {
    /// §4.4 defaults: `min_normal_rows = 50`, `min_anomaly_rows = 20`,
    /// `min_recall_milli = 800`, `min_precision_milli = 800`,
    /// `max_false_positive_rate_milli = 50`.
    pub const DEFAULT: Self = Self {
        min_normal_rows: 50,
        min_anomaly_rows: 20,
        min_recall_milli: 800,
        min_precision_milli: 800,
        max_false_positive_rate_milli: 50,
    };

    /// Validate that the milli thresholds are at most 1000.
    ///
    /// # Errors
    ///
    /// Returns [`InferenceError::InvalidEvaluationThresholds`] for the first
    /// out-of-range threshold.
    pub fn validate(&self) -> Result<(), InferenceError> {
        let milli_fields = [
            ("min_recall_milli", self.min_recall_milli),
            ("min_precision_milli", self.min_precision_milli),
            (
                "max_false_positive_rate_milli",
                self.max_false_positive_rate_milli,
            ),
        ];
        for (field, value) in milli_fields {
            if value > 1000 {
                return Err(InferenceError::InvalidEvaluationThresholds { field, value });
            }
        }
        Ok(())
    }

    /// Evaluate the §4.4 gate: enough normal and anomaly rows, recall and
    /// precision at or above their minima, and false-positive rate at or
    /// below its maximum.
    #[must_use]
    pub fn is_satisfied_by(&self, normal_rows: u64, anomaly_rows: u64, metrics: &Metrics) -> bool {
        normal_rows >= self.min_normal_rows
            && anomaly_rows >= self.min_anomaly_rows
            && metrics.recall_milli >= self.min_recall_milli
            && metrics.precision_milli >= self.min_precision_milli
            && metrics.false_positive_rate_milli <= self.max_false_positive_rate_milli
    }
}

impl Default for Thresholds {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Confidence band of an advisory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Confidence {
    /// Warm baseline, inside the training envelope, score at or above the
    /// high threshold.
    High,
    /// Warm baseline, inside the training envelope, score below the high
    /// threshold.
    Medium,
    /// Warmup incomplete or a novel anomaly.
    Low,
}

impl Confidence {
    /// Lowercase string used in logs, storage, and the HTTP API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

impl fmt::Display for Confidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Routing decision of an advisory. No advisory is an actuation command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Routing {
    /// Advisory only: shown as a dashboard advisory alert.
    Advisory,
    /// Low confidence or a novel anomaly; a human inspects the reading.
    NeedsHumanInspection,
}

impl Routing {
    /// Lowercase string used in logs, storage, and the HTTP API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Advisory => "advisory",
            Self::NeedsHumanInspection => "needs_human_inspection",
        }
    }
}

impl fmt::Display for Routing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Advisory emitted by the scoring [`Engine`] for one reading.
///
/// `advisory_id` is deterministic:
/// `advisory-<model_id>-<model_version>-<node hex>-<record hex>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advisory {
    /// Deterministic advisory identifier.
    pub advisory_id: String,
    /// Identifier of the model that produced the advisory.
    pub model_id: String,
    /// Positive version of the model that produced the advisory.
    pub model_version: u32,
    /// Node whose reading triggered the advisory.
    pub node: [u8; 16],
    /// Reading record that triggered the advisory.
    pub record: [u8; 16],
    /// Distance score in thousandths of a model sigma.
    pub score_milli_sigma: u64,
    /// Confidence band for the advisory.
    pub confidence: Confidence,
    /// Routing for the advisory.
    pub routing: Routing,
    /// Human-readable evidence formatted from integers.
    pub detail: String,
}

/// Per-node EWMA scoring engine over a validated [`ModelArtifact`].
///
/// Each node keeps an independent [`EwmaState`]; the state is updated with
/// the shared `crates/features` arithmetic before scoring. The engine emits
/// no advisory when the score is below `advisory_sigma_milli`.
#[derive(Debug, Clone)]
pub struct Engine {
    model: ModelArtifact,
    config: EwmaConfig,
    states: BTreeMap<[u8; 16], EwmaState>,
}

impl Engine {
    /// Build an engine from a model artifact, validating it before scoring.
    ///
    /// # Errors
    ///
    /// Returns any validation error from [`ModelArtifact::validate`].
    pub fn new(model: ModelArtifact) -> Result<Self, InferenceError> {
        model.validate()?;
        let config = model.feature_schema.ewma_config()?;
        Ok(Self {
            model,
            config,
            states: BTreeMap::new(),
        })
    }

    /// Parse and validate a model artifact from JSON bytes and build an
    /// engine.
    ///
    /// # Errors
    ///
    /// Same as [`ModelArtifact::from_json_bytes`].
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, InferenceError> {
        Self::new(ModelArtifact::from_json_bytes(bytes)?)
    }

    /// Parse and validate a model artifact from a JSON string and build an
    /// engine.
    ///
    /// # Errors
    ///
    /// Same as [`ModelArtifact::from_json_str`].
    pub fn from_json_str(json: &str) -> Result<Self, InferenceError> {
        Self::new(ModelArtifact::from_json_str(json)?)
    }

    /// Model artifact the engine scores with.
    #[must_use]
    pub fn model(&self) -> &ModelArtifact {
        &self.model
    }

    /// Number of nodes with EWMA state in this engine.
    #[must_use]
    pub fn tracked_nodes(&self) -> usize {
        self.states.len()
    }

    /// Current EWMA state for `node`, if it has produced a reading.
    #[must_use]
    pub fn node_state(&self, node: &[u8; 16]) -> Option<EwmaState> {
        self.states.get(node).copied()
    }

    /// Score one reading for `node`.
    ///
    /// The node's EWMA state is updated first with the shared
    /// `crates/features` update. Returns `None` when the score is below
    /// `advisory_sigma_milli`; otherwise returns the advisory with the §4.3.3
    /// confidence band and routing.
    pub fn score(
        &mut self,
        node: [u8; 16],
        record: [u8; 16],
        temperature_centi_c: i16,
    ) -> Option<Advisory> {
        let value_milli_c = features::centi_c_to_milli_c(temperature_centi_c);
        let config = self.config;
        let state = self.states.entry(node).or_default();
        let ewma_milli_c = state.update(value_milli_c, &config);
        let warm = state.is_warm(&config);

        let parameters = &self.model.parameters;
        let distance_milli_c = ewma_milli_c.abs_diff(parameters.mean_milli_c);
        let score_milli_sigma = scaled_score(distance_milli_c, parameters.sigma_milli_c);
        let score = i128::from(score_milli_sigma);
        if score < i128::from(parameters.advisory_sigma_milli) {
            return None;
        }
        let novel = value_milli_c < parameters.training_min_milli_c
            || value_milli_c > parameters.training_max_milli_c
            || score >= i128::from(parameters.novel_sigma_milli);
        let (confidence, routing) = if !warm || novel {
            (Confidence::Low, Routing::NeedsHumanInspection)
        } else if score >= i128::from(parameters.high_sigma_milli) {
            (Confidence::High, Routing::Advisory)
        } else {
            (Confidence::Medium, Routing::Advisory)
        };
        let advisory_id = advisory_id(
            &self.model.model_id,
            self.model.model_version,
            &node,
            &record,
        );
        let detail = format!(
            "EWMA {} °C is {} milli-sigma from baseline {} °C",
            format_celsius(ewma_milli_c),
            score_milli_sigma,
            format_celsius(parameters.mean_milli_c)
        );
        Some(Advisory {
            advisory_id,
            model_id: self.model.model_id.clone(),
            model_version: self.model.model_version,
            node,
            record,
            score_milli_sigma,
            confidence,
            routing,
            detail,
        })
    }
}

/// Deterministic advisory identifier:
/// `advisory-<model_id>-<model_version>-<node 32 hex>-<record 32 hex>`.
#[must_use]
pub fn advisory_id(
    model_id: &str,
    model_version: u32,
    node: &[u8; 16],
    record: &[u8; 16],
) -> String {
    format!(
        "advisory-{model_id}-{model_version}-{}-{}",
        hex::encode(node),
        hex::encode(record)
    )
}

/// Serialize a value as compact JSON with one trailing newline.
fn canonical_json<T: Serialize>(
    value: &T,
    context: &'static str,
) -> Result<String, InferenceError> {
    let mut json = serde_json::to_string(value).map_err(|error| InferenceError::Json {
        context,
        message: error.to_string(),
    })?;
    json.push('\n');
    Ok(json)
}

/// Validate a model identifier: 1..=64 characters of `[a-z0-9-]`.
fn validate_model_id(model_id: &str) -> Result<(), InferenceError> {
    if model_id.is_empty() || model_id.len() > MAX_MODEL_ID_LEN {
        return Err(InferenceError::InvalidModelId {
            model_id: model_id.to_string(),
            reason: "must be 1..=64 characters",
        });
    }
    if !model_id
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(InferenceError::InvalidModelId {
            model_id: model_id.to_string(),
            reason: "must contain only [a-z0-9-]",
        });
    }
    Ok(())
}

/// Validate that a SHA-256 field is 64 lowercase hex characters.
fn validate_sha256(field: &'static str, value: &str) -> Result<(), InferenceError> {
    let valid = value.len() == SHA256_HEX_LEN
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if valid {
        Ok(())
    } else {
        Err(InferenceError::InvalidSha256 {
            field,
            value: value.to_string(),
        })
    }
}

/// `numerator * 1000 / denominator` with 0 when the denominator is 0.
fn milli_ratio(numerator: u128, denominator: u128) -> u64 {
    if denominator == 0 {
        return 0;
    }
    let ratio = numerator * 1000 / denominator;
    ratio.min(u128::from(u64::MAX)) as u64
}

/// `(distance_milli_c * 1000) / sigma_milli_c`, saturating at `u64::MAX`.
fn scaled_score(distance_milli_c: u64, sigma_milli_c: i64) -> u64 {
    let sigma = u128::from(sigma_milli_c.unsigned_abs()).max(1);
    let score = u128::from(distance_milli_c) * 1000 / sigma;
    score.min(u128::from(u64::MAX)) as u64
}

/// Format milli-Celsius as two-decimal Celsius from integers (truncating the
/// third decimal).
fn format_celsius(milli_c: i64) -> String {
    let sign = if milli_c < 0 { "-" } else { "" };
    let absolute = milli_c.unsigned_abs();
    format!("{sign}{}.{:02}", absolute / 1000, (absolute % 1000) / 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

    const DATASET_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const MODEL_SHA: &str = "232e06989be8f3d870ea33b670c95870b0f0d24101337aab4ffb557efe406777";
    const EVAL_SHA: &str = "020e8cae90d770779a2ec0e3f6e4c1d2867d4930594a90a24e665d35d86acec6";

    const MODEL_JSON: &str = concat!(
        r#"{"schema":1,"model_id":"temp-ewma-baseline","model_version":1,"algorithm":"ewma_control","#,
        r#""feature_schema":{"schema":1,"quantity":"temperature","unit":"celsius","input":"temperature_centi_c","alpha_num":1,"alpha_den":4,"warmup_readings":4},"#,
        r#""parameters":{"mean_milli_c":21500,"sigma_milli_c":150,"advisory_sigma_milli":3000,"high_sigma_milli":5000,"novel_sigma_milli":8000,"training_min_milli_c":20500,"training_max_milli_c":22500},"#,
        r#""training":{"dataset_id":"synthetic-normal-v1","dataset_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","rows":240,"normal_rows":240,"anomaly_rows":0,"used_unlabeled":false}}"#,
        "\n"
    );

    const EVAL_JSON: &str = concat!(
        r#"{"schema":1,"model_id":"temp-ewma-baseline","model_version":1,"model_sha256":"232e06989be8f3d870ea33b670c95870b0f0d24101337aab4ffb557efe406777","#,
        r#""dataset_id":"synthetic-eval-v1","dataset_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","rows":160,"normal_rows":120,"anomaly_rows":40,"#,
        r#""metrics":{"true_positives":36,"false_positives":2,"true_negatives":118,"false_negatives":4,"precision_milli":947,"recall_milli":900,"f1_milli":923,"false_positive_rate_milli":16},"#,
        r#""thresholds":{"min_normal_rows":50,"min_anomaly_rows":20,"min_recall_milli":800,"min_precision_milli":800,"max_false_positive_rate_milli":50},"passed":true}"#,
        "\n"
    );

    fn golden_model() -> ModelArtifact {
        ModelArtifact {
            schema: SCHEMA_VERSION,
            model_id: "temp-ewma-baseline".to_string(),
            model_version: 1,
            algorithm: features::ALGORITHM.to_string(),
            feature_schema: FeatureSchema::default(),
            parameters: ModelParameters {
                mean_milli_c: 21_500,
                sigma_milli_c: 150,
                advisory_sigma_milli: 3000,
                high_sigma_milli: 5000,
                novel_sigma_milli: 8000,
                training_min_milli_c: 20_500,
                training_max_milli_c: 22_500,
            },
            training: TrainingSummary {
                dataset_id: "synthetic-normal-v1".to_string(),
                dataset_sha256: DATASET_SHA.to_string(),
                rows: 240,
                normal_rows: 240,
                anomaly_rows: 0,
                used_unlabeled: false,
            },
        }
    }

    fn golden_report() -> EvaluationReport {
        EvaluationReport {
            schema: SCHEMA_VERSION,
            model_id: "temp-ewma-baseline".to_string(),
            model_version: 1,
            model_sha256: MODEL_SHA.to_string(),
            dataset_id: "synthetic-eval-v1".to_string(),
            dataset_sha256: DATASET_SHA.to_string(),
            rows: 160,
            normal_rows: 120,
            anomaly_rows: 40,
            metrics: Metrics::from_counts(36, 2, 118, 4),
            thresholds: Thresholds::default(),
            passed: true,
        }
    }

    /// Boundary model with alpha 1/1, warmup 1, sigma 1000, and thresholds
    /// 1000/2000/3000 so exact score boundaries can be exercised.
    fn boundary_model() -> ModelArtifact {
        ModelArtifact {
            schema: SCHEMA_VERSION,
            model_id: "boundary-model".to_string(),
            model_version: 2,
            algorithm: features::ALGORITHM.to_string(),
            feature_schema: FeatureSchema {
                schema: features::FEATURE_SCHEMA_VERSION,
                quantity: features::QUANTITY.to_string(),
                unit: features::UNIT.to_string(),
                input: features::INPUT.to_string(),
                alpha_num: 1,
                alpha_den: 1,
                warmup_readings: 1,
            },
            parameters: ModelParameters {
                mean_milli_c: 20_000,
                sigma_milli_c: 1000,
                advisory_sigma_milli: 1000,
                high_sigma_milli: 2000,
                novel_sigma_milli: 3000,
                training_min_milli_c: 19_000,
                training_max_milli_c: 23_000,
            },
            training: TrainingSummary {
                dataset_id: "boundary-normal".to_string(),
                dataset_sha256: DATASET_SHA.to_string(),
                rows: 10,
                normal_rows: 10,
                anomaly_rows: 0,
                used_unlabeled: false,
            },
        }
    }

    fn node(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    fn record(index: u8) -> [u8; 16] {
        let mut value = [0_u8; 16];
        value[15] = index;
        value
    }

    #[test]
    fn model_artifact_canonical_json_matches_contract() {
        let model = golden_model();
        let canonical = model.to_canonical_json().unwrap();
        assert_eq!(canonical, MODEL_JSON);
        assert!(canonical.ends_with('\n'));
        assert!(!canonical.contains(": "));
        assert_eq!(model.to_canonical_bytes().unwrap(), MODEL_JSON.as_bytes());
        assert_eq!(model.sha256_hex().unwrap(), MODEL_SHA);
        assert_eq!(
            hex::encode(Sha256::digest(MODEL_JSON.as_bytes())),
            MODEL_SHA
        );

        let parsed = ModelArtifact::from_json_str(MODEL_JSON).unwrap();
        assert_eq!(parsed, model);
        assert_eq!(parsed.to_canonical_json().unwrap(), MODEL_JSON);
        assert_eq!(
            ModelArtifact::from_json_bytes(MODEL_JSON.as_bytes()).unwrap(),
            model
        );

        // Pretty-printed input parses to the same artifact and re-serializes
        // to the canonical bytes.
        let pretty = serde_json::to_string_pretty(&model).unwrap() + "\n";
        let parsed_pretty = ModelArtifact::from_json_str(&pretty).unwrap();
        assert_eq!(parsed_pretty, model);
        assert_eq!(parsed_pretty.to_canonical_json().unwrap(), MODEL_JSON);
    }

    #[test]
    fn eval_report_canonical_json_matches_contract() {
        let report = golden_report();
        let canonical = report.to_canonical_json().unwrap();
        assert_eq!(canonical, EVAL_JSON);
        assert!(canonical.ends_with('\n'));
        assert!(!canonical.contains(": "));
        assert_eq!(report.to_canonical_bytes().unwrap(), EVAL_JSON.as_bytes());
        assert_eq!(hex::encode(Sha256::digest(EVAL_JSON.as_bytes())), EVAL_SHA);
        assert!(report.passed);
        assert!(report.gate_passed());

        let parsed = EvaluationReport::from_json_str(EVAL_JSON).unwrap();
        assert_eq!(parsed, report);
        assert_eq!(parsed.to_canonical_json().unwrap(), EVAL_JSON);
        assert_eq!(
            EvaluationReport::from_json_bytes(EVAL_JSON.as_bytes()).unwrap(),
            report
        );

        let pretty = serde_json::to_string_pretty(&report).unwrap() + "\n";
        let parsed_pretty = EvaluationReport::from_json_str(&pretty).unwrap();
        assert_eq!(parsed_pretty, report);
        assert_eq!(parsed_pretty.to_canonical_json().unwrap(), EVAL_JSON);
    }

    #[test]
    fn model_artifact_rejects_unknown_schema() {
        let mut model = golden_model();
        model.schema = 2;
        assert_eq!(
            model.validate(),
            Err(InferenceError::UnsupportedSchema {
                artifact: "model artifact",
                found: 2,
            })
        );
        let json = MODEL_JSON.replace(r#""schema":1,"model_id""#, r#""schema":2,"model_id""#);
        assert_eq!(
            ModelArtifact::from_json_str(&json),
            Err(InferenceError::UnsupportedSchema {
                artifact: "model artifact",
                found: 2,
            })
        );
        model.schema = 0;
        assert!(matches!(
            model.validate(),
            Err(InferenceError::UnsupportedSchema { found: 0, .. })
        ));
    }

    #[test]
    fn model_artifact_validates_model_id() {
        for valid in ["a", "temp-ewma-baseline", "0-9-a-z"] {
            let mut model = golden_model();
            model.model_id = valid.to_string();
            assert!(model.validate().is_ok(), "expected {valid:?} to be valid");
        }
        let long = "a".repeat(64);
        let mut model = golden_model();
        model.model_id = long;
        assert!(model.validate().is_ok());

        let too_long = "a".repeat(65);
        for invalid in [
            "",
            too_long.as_str(),
            "Temp-Ewma",
            "temp_ewma",
            "temp ewma",
            "tëmp",
        ] {
            let mut model = golden_model();
            model.model_id = invalid.to_string();
            let error = model.validate().unwrap_err();
            assert!(
                matches!(error, InferenceError::InvalidModelId { .. }),
                "expected InvalidModelId for {invalid:?}, got {error:?}"
            );
        }
    }

    #[test]
    fn model_artifact_rejects_zero_version() {
        let mut model = golden_model();
        model.model_version = 0;
        assert_eq!(
            model.validate(),
            Err(InferenceError::InvalidModelVersion { found: 0 })
        );
    }

    #[test]
    fn model_artifact_rejects_unknown_algorithm() {
        for algorithm in ["ewma", "EWMA_CONTROL", "mean_shift", ""] {
            let mut model = golden_model();
            model.algorithm = algorithm.to_string();
            assert_eq!(
                model.validate(),
                Err(InferenceError::UnsupportedAlgorithm {
                    algorithm: algorithm.to_string(),
                })
            );
        }
    }

    #[test]
    fn feature_schema_mismatch_is_rejected() {
        let mut model = golden_model();
        model.feature_schema.schema = 2;
        assert_eq!(
            model.validate(),
            Err(InferenceError::FeatureSchemaMismatch {
                field: "schema",
                expected: "1".to_string(),
                found: "2".to_string(),
            })
        );

        for (field, value) in [
            ("quantity", "humidity"),
            ("unit", "kelvin"),
            ("input", "temperature"),
        ] {
            let mut model = golden_model();
            match field {
                "quantity" => model.feature_schema.quantity = value.to_string(),
                "unit" => model.feature_schema.unit = value.to_string(),
                _ => model.feature_schema.input = value.to_string(),
            }
            let error = model.validate().unwrap_err();
            match error {
                InferenceError::FeatureSchemaMismatch {
                    field: found_field,
                    expected,
                    found,
                } => {
                    assert_eq!(found_field, field);
                    assert_eq!(found, value);
                    assert_ne!(expected, found);
                }
                other => panic!("expected FeatureSchemaMismatch, got {other:?}"),
            }
        }
    }

    #[test]
    fn feature_schema_rejects_invalid_ewma_config() {
        let cases = [
            (
                FeatureSchema {
                    alpha_num: 0,
                    ..FeatureSchema::default()
                },
                features::EwmaConfigError::AlphaNumZero,
            ),
            (
                FeatureSchema {
                    alpha_den: 0,
                    ..FeatureSchema::default()
                },
                features::EwmaConfigError::AlphaDenZero,
            ),
            (
                FeatureSchema {
                    alpha_num: 3,
                    alpha_den: 2,
                    ..FeatureSchema::default()
                },
                features::EwmaConfigError::AlphaNumExceedsDen {
                    alpha_num: 3,
                    alpha_den: 2,
                },
            ),
            (
                FeatureSchema {
                    warmup_readings: 0,
                    ..FeatureSchema::default()
                },
                features::EwmaConfigError::WarmupReadingsZero,
            ),
        ];
        for (schema, expected) in cases {
            let mut model = golden_model();
            model.feature_schema = schema;
            assert_eq!(
                model.validate(),
                Err(InferenceError::InvalidEwmaConfig { source: expected })
            );
        }
    }

    #[test]
    fn feature_schema_accepts_valid_custom_ewma_config() {
        let schema = FeatureSchema {
            alpha_num: 2,
            alpha_den: 3,
            warmup_readings: 6,
            ..FeatureSchema::default()
        };
        let config = schema.ewma_config().unwrap();
        assert_eq!(config.alpha_num(), 2);
        assert_eq!(config.alpha_den(), 3);
        assert_eq!(config.warmup_readings(), 6);
        schema.validate().unwrap();

        let defaults = FeatureSchema::default();
        assert_eq!(defaults, FeatureSchema::schema_1_defaults());
        assert_eq!(defaults.schema, features::FEATURE_SCHEMA_VERSION);
        assert_eq!(defaults.quantity, features::QUANTITY);
        assert_eq!(defaults.unit, features::UNIT);
        assert_eq!(defaults.input, features::INPUT);
        assert_eq!(defaults.alpha_num, features::DEFAULT_ALPHA_NUM);
        assert_eq!(defaults.alpha_den, features::DEFAULT_ALPHA_DEN);
        assert_eq!(defaults.warmup_readings, features::DEFAULT_WARMUP_READINGS);

        let mut model = golden_model();
        model.feature_schema = schema;
        assert!(model.validate().is_ok());
    }

    #[test]
    fn model_artifact_rejects_invalid_sigma_and_thresholds() {
        for sigma in [0, -1, i64::MIN] {
            let mut model = golden_model();
            model.parameters.sigma_milli_c = sigma;
            assert_eq!(
                model.validate(),
                Err(InferenceError::InvalidSigma {
                    sigma_milli_c: sigma,
                })
            );
        }

        let invalid_thresholds = [
            (0, 5000, 8000),
            (-10, 5000, 8000),
            (5000, 5000, 8000),
            (6000, 5000, 8000),
            (3000, 8000, 8000),
            (3000, 9000, 8000),
        ];
        for (advisory, high, novel) in invalid_thresholds {
            let mut model = golden_model();
            model.parameters.advisory_sigma_milli = advisory;
            model.parameters.high_sigma_milli = high;
            model.parameters.novel_sigma_milli = novel;
            assert_eq!(
                model.validate(),
                Err(InferenceError::InvalidThresholds {
                    advisory,
                    high,
                    novel,
                })
            );
        }

        let mut model = golden_model();
        model.parameters.training_min_milli_c = 22_501;
        model.parameters.training_max_milli_c = 22_500;
        assert_eq!(
            model.validate(),
            Err(InferenceError::InvalidTrainingEnvelope {
                min_milli_c: 22_501,
                max_milli_c: 22_500,
            })
        );

        // Boundary values are accepted.
        let mut model = golden_model();
        model.parameters.advisory_sigma_milli = 1;
        model.parameters.high_sigma_milli = 2;
        model.parameters.novel_sigma_milli = 3;
        model.parameters.sigma_milli_c = 1;
        model.parameters.training_min_milli_c = 21_500;
        model.parameters.training_max_milli_c = 21_500;
        assert!(model.validate().is_ok());
    }

    #[test]
    fn model_artifact_rejects_invalid_training_summary() {
        for (rows, normal_rows) in [(0, 1), (0, 0), (10, 0)] {
            let mut model = golden_model();
            model.training.rows = rows;
            model.training.normal_rows = normal_rows;
            assert_eq!(
                model.validate(),
                Err(InferenceError::InvalidTrainingCounts { rows, normal_rows }),
                "rows={rows} normal={normal_rows}"
            );
        }

        let short = "a".repeat(63);
        let long = "a".repeat(65);
        let uppercase = DATASET_SHA.to_uppercase();
        let non_hex = "g".repeat(64);
        for bad in [
            short.as_str(),
            long.as_str(),
            uppercase.as_str(),
            non_hex.as_str(),
            "",
        ] {
            let mut model = golden_model();
            model.training.dataset_sha256 = bad.to_string();
            assert_eq!(
                model.validate(),
                Err(InferenceError::InvalidSha256 {
                    field: "training.dataset_sha256",
                    value: bad.to_string(),
                })
            );
        }

        let mut model = golden_model();
        model.training.rows = 300;
        model.training.normal_rows = 240;
        model.training.anomaly_rows = 10;
        model.training.used_unlabeled = true;
        assert!(model.validate().is_ok());

        // Labeled rows must fit inside the total row count.
        for (rows, normal_rows, anomaly_rows) in
            [(100, 90, 11), (100, 101, 0), (u64::MAX, u64::MAX, 1)]
        {
            let mut model = golden_model();
            model.training.rows = rows;
            model.training.normal_rows = normal_rows;
            model.training.anomaly_rows = anomaly_rows;
            assert_eq!(
                model.validate(),
                Err(InferenceError::InvalidTrainingSplit {
                    rows,
                    normal_rows,
                    anomaly_rows,
                })
            );
        }
        let mut model = golden_model();
        model.training.rows = 250;
        model.training.normal_rows = 240;
        model.training.anomaly_rows = 10;
        assert!(model.validate().is_ok());
    }

    #[test]
    fn model_artifact_parse_rejects_invalid_json() {
        for bad in [
            "",
            "{",
            "{}",
            r#"{"schema":1}"#,
            r#"{"schema":1,"model_id":"temp-ewma-baseline","model_version":1,"algorithm":"ewma_control","feature_schema":{"schema":1,"quantity":"temperature","unit":"celsius","input":"temperature_centi_c","alpha_num":1,"alpha_den":4,"warmup_readings":4},"parameters":{"mean_milli_c":21500,"sigma_milli_c":150,"advisory_sigma_milli":3000,"high_sigma_milli":5000,"novel_sigma_milli":8000,"training_min_milli_c":20500,"training_max_milli_c":22500},"training":{"dataset_id":"synthetic-normal-v1","dataset_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","rows":240,"normal_rows":240,"anomaly_rows":0,"used_unlabeled":false},"extra":1}"#,
            r#"{"schema":1,"model_id":"temp-ewma-baseline","model_version":1,"algorithm":"ewma_control","feature_schema":{"schema":1,"quantity":"temperature","unit":"celsius","input":"temperature_centi_c","alpha_num":1.0,"alpha_den":4,"warmup_readings":4},"parameters":{"mean_milli_c":21500,"sigma_milli_c":150,"advisory_sigma_milli":3000,"high_sigma_milli":5000,"novel_sigma_milli":8000,"training_min_milli_c":20500,"training_max_milli_c":22500},"training":{"dataset_id":"synthetic-normal-v1","dataset_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","rows":240,"normal_rows":240,"anomaly_rows":0,"used_unlabeled":false}}"#,
            r#"{"schema":1,"model_id":"temp-ewma-baseline","model_version":1,"algorithm":"ewma_control","feature_schema":{"schema":1,"quantity":"temperature","unit":"celsius","input":"temperature_centi_c","alpha_num":1,"alpha_den":4,"warmup_readings":4},"parameters":{"mean_milli_c":21500.5,"sigma_milli_c":150,"advisory_sigma_milli":3000,"high_sigma_milli":5000,"novel_sigma_milli":8000,"training_min_milli_c":20500,"training_max_milli_c":22500},"training":{"dataset_id":"synthetic-normal-v1","dataset_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","rows":240,"normal_rows":240,"anomaly_rows":0,"used_unlabeled":false}}"#,
        ] {
            let error = ModelArtifact::from_json_str(bad).unwrap_err();
            assert!(
                matches!(
                    error,
                    InferenceError::Json {
                        context: "model artifact",
                        ..
                    }
                ),
                "unexpected error for {bad:?}: {error:?}"
            );
        }
        assert!(matches!(
            ModelArtifact::from_json_bytes(&[0xff, 0xfe]),
            Err(InferenceError::Json { .. })
        ));
        let with_garbage = format!("{MODEL_JSON} trailing");
        assert!(matches!(
            ModelArtifact::from_json_str(&with_garbage),
            Err(InferenceError::Json { .. })
        ));
    }

    #[test]
    fn eval_report_rejects_invalid_fields() {
        let mut report = golden_report();
        report.schema = 2;
        assert_eq!(
            report.validate(),
            Err(InferenceError::UnsupportedSchema {
                artifact: "evaluation report",
                found: 2,
            })
        );

        let mut report = golden_report();
        report.model_id = "Bad_Id".to_string();
        assert!(matches!(
            report.validate(),
            Err(InferenceError::InvalidModelId { .. })
        ));

        let mut report = golden_report();
        report.model_version = 0;
        assert_eq!(
            report.validate(),
            Err(InferenceError::InvalidModelVersion { found: 0 })
        );

        let mut report = golden_report();
        report.model_sha256 = "A".repeat(64);
        assert_eq!(
            report.validate(),
            Err(InferenceError::InvalidSha256 {
                field: "model_sha256",
                value: "A".repeat(64),
            })
        );

        let mut report = golden_report();
        report.dataset_sha256 = "abc".to_string();
        assert_eq!(
            report.validate(),
            Err(InferenceError::InvalidSha256 {
                field: "dataset_sha256",
                value: "abc".to_string(),
            })
        );

        let mut report = golden_report();
        report.rows = 161;
        assert_eq!(
            report.validate(),
            Err(InferenceError::InvalidEvaluationCounts {
                rows: 161,
                normal_rows: 120,
                anomaly_rows: 40,
            })
        );

        let mut report = golden_report();
        report.metrics.true_positives = 35;
        assert_eq!(
            report.validate(),
            Err(InferenceError::InconsistentMetrics {
                field: "true_positives + false_negatives",
                expected: 40,
                found: 39,
            })
        );

        let mut report = golden_report();
        report.metrics.false_positives = 1;
        assert_eq!(
            report.validate(),
            Err(InferenceError::InconsistentMetrics {
                field: "false_positives + true_negatives",
                expected: 120,
                found: 119,
            })
        );

        for (field, mutate) in [
            ("precision_milli", 1),
            ("recall_milli", 2),
            ("f1_milli", 3),
            ("false_positive_rate_milli", 4),
        ] {
            let mut report = golden_report();
            match mutate {
                1 => report.metrics.precision_milli += 1,
                2 => report.metrics.recall_milli += 1,
                3 => report.metrics.f1_milli += 1,
                _ => report.metrics.false_positive_rate_milli += 1,
            }
            let error = report.validate().unwrap_err();
            match error {
                InferenceError::InconsistentMetrics {
                    field: found_field, ..
                } => assert_eq!(found_field, field),
                other => panic!("expected InconsistentMetrics for {field}, got {other:?}"),
            }
        }

        for (field, mutate) in [
            ("min_recall_milli", 1),
            ("min_precision_milli", 2),
            ("max_false_positive_rate_milli", 3),
        ] {
            let mut report = golden_report();
            match mutate {
                1 => report.thresholds.min_recall_milli = 1001,
                2 => report.thresholds.min_precision_milli = 1001,
                _ => report.thresholds.max_false_positive_rate_milli = 1001,
            }
            let error = report.validate().unwrap_err();
            match error {
                InferenceError::InvalidEvaluationThresholds {
                    field: found_field,
                    value,
                } => {
                    assert_eq!(found_field, field);
                    assert_eq!(value, 1001);
                }
                other => panic!("expected InvalidEvaluationThresholds for {field}, got {other:?}"),
            }
        }

        // passed=false while the gate passes.
        let mut report = golden_report();
        report.passed = false;
        assert_eq!(
            report.validate(),
            Err(InferenceError::InconsistentPassed {
                passed: false,
                expected: true,
            })
        );

        // passed=true while the gate fails (recall below threshold).
        let mut report = golden_report();
        assert!(report.gate_passed());
        report.thresholds.min_recall_milli = 901;
        assert!(!report.gate_passed());
        assert_eq!(
            report.validate(),
            Err(InferenceError::InconsistentPassed {
                passed: true,
                expected: false,
            })
        );
        report.passed = false;
        assert!(report.validate().is_ok());
    }

    #[test]
    fn eval_report_parse_rejects_invalid_json() {
        let unknown_field = EVAL_JSON.replace(r#""passed":true}"#, r#""passed":true,"extra":1}"#);
        let float_rate =
            EVAL_JSON.replace(r#""precision_milli":947"#, r#""precision_milli":947.0"#);
        for bad in [unknown_field.as_str(), float_rate.as_str(), "{", "{}"] {
            let error = EvaluationReport::from_json_str(bad).unwrap_err();
            assert!(
                matches!(
                    error,
                    InferenceError::Json {
                        context: "evaluation report",
                        ..
                    }
                ),
                "unexpected error: {error:?}"
            );
        }
        // Valid JSON that violates the schema rules is rejected by validation.
        let wrong_schema = EVAL_JSON.replace(r#"{"schema":1,"#, r#"{"schema":2,"#);
        assert!(matches!(
            EvaluationReport::from_json_str(&wrong_schema),
            Err(InferenceError::UnsupportedSchema {
                artifact: "evaluation report",
                found: 2,
            })
        ));
    }

    #[test]
    fn metrics_from_counts_matches_contract() {
        assert_eq!(
            Metrics::from_counts(36, 2, 118, 4),
            Metrics {
                true_positives: 36,
                false_positives: 2,
                true_negatives: 118,
                false_negatives: 4,
                precision_milli: 947,
                recall_milli: 900,
                f1_milli: 923,
                false_positive_rate_milli: 16,
            }
        );
        let empty = Metrics::from_counts(0, 0, 0, 0);
        assert_eq!(empty.precision_milli, 0);
        assert_eq!(empty.recall_milli, 0);
        assert_eq!(empty.f1_milli, 0);
        assert_eq!(empty.false_positive_rate_milli, 0);
        assert_eq!(
            Metrics::from_counts(10, 0, 0, 0),
            Metrics {
                true_positives: 10,
                false_positives: 0,
                true_negatives: 0,
                false_negatives: 0,
                precision_milli: 1000,
                recall_milli: 1000,
                f1_milli: 1000,
                false_positive_rate_milli: 0,
            }
        );
        assert_eq!(
            Metrics::from_counts(0, 5, 5, 0).false_positive_rate_milli,
            500
        );
        assert_eq!(Metrics::from_counts(0, 5, 5, 0).precision_milli, 0);
        assert_eq!(Metrics::from_counts(0, 5, 5, 0).recall_milli, 0);
        assert_eq!(Metrics::from_counts(0, 5, 5, 0).f1_milli, 0);
    }

    #[test]
    fn metrics_validate_rejects_inconsistent_rates() {
        let mut metrics = Metrics::from_counts(36, 2, 118, 4);
        metrics.recall_milli = 901;
        assert_eq!(
            metrics.validate(120, 40),
            Err(InferenceError::InconsistentMetrics {
                field: "recall_milli",
                expected: 900,
                found: 901,
            })
        );

        let mut metrics = Metrics::from_counts(36, 2, 118, 4);
        metrics.precision_milli = 0;
        assert_eq!(
            metrics.validate(120, 40),
            Err(InferenceError::InconsistentMetrics {
                field: "precision_milli",
                expected: 947,
                found: 0,
            })
        );

        let mut metrics = Metrics::from_counts(36, 2, 118, 4);
        metrics.f1_milli = 0;
        assert_eq!(
            metrics.validate(120, 40),
            Err(InferenceError::InconsistentMetrics {
                field: "f1_milli",
                expected: 923,
                found: 0,
            })
        );

        let mut metrics = Metrics::from_counts(36, 2, 118, 4);
        metrics.false_positive_rate_milli = 0;
        assert_eq!(
            metrics.validate(120, 40),
            Err(InferenceError::InconsistentMetrics {
                field: "false_positive_rate_milli",
                expected: 16,
                found: 0,
            })
        );

        let mut metrics = Metrics::from_counts(36, 2, 118, 4);
        metrics.true_positives = u64::MAX;
        assert!(matches!(
            metrics.validate(120, 40),
            Err(InferenceError::InconsistentMetrics {
                field: "true_positives + false_negatives",
                found: u64::MAX,
                ..
            })
        ));

        let mut metrics = Metrics::from_counts(36, 2, 118, 4);
        metrics.false_positives = u64::MAX;
        assert!(matches!(
            metrics.validate(120, 40),
            Err(InferenceError::InconsistentMetrics {
                field: "false_positives + true_negatives",
                found: u64::MAX,
                ..
            })
        ));
    }

    #[test]
    fn thresholds_gate_boundaries() {
        let thresholds = Thresholds::DEFAULT;
        assert_eq!(thresholds, Thresholds::default());
        assert_eq!(thresholds.min_normal_rows, 50);
        assert_eq!(thresholds.min_anomaly_rows, 20);
        assert_eq!(thresholds.min_recall_milli, 800);
        assert_eq!(thresholds.min_precision_milli, 800);
        assert_eq!(thresholds.max_false_positive_rate_milli, 50);

        let good = Metrics::from_counts(36, 2, 118, 4);
        assert!(thresholds.is_satisfied_by(50, 20, &good));
        assert!(!thresholds.is_satisfied_by(49, 20, &good));
        assert!(!thresholds.is_satisfied_by(50, 19, &good));

        let mut metrics = good.clone();
        metrics.recall_milli = 799;
        assert!(!thresholds.is_satisfied_by(50, 20, &metrics));
        metrics.recall_milli = 800;
        assert!(thresholds.is_satisfied_by(50, 20, &metrics));

        let mut metrics = good.clone();
        metrics.precision_milli = 799;
        assert!(!thresholds.is_satisfied_by(50, 20, &metrics));
        metrics.precision_milli = 800;
        assert!(thresholds.is_satisfied_by(50, 20, &metrics));

        let mut metrics = good.clone();
        metrics.false_positive_rate_milli = 51;
        assert!(!thresholds.is_satisfied_by(50, 20, &metrics));
        metrics.false_positive_rate_milli = 50;
        assert!(thresholds.is_satisfied_by(50, 20, &metrics));

        assert!(thresholds.validate().is_ok());
        let max = Thresholds {
            min_recall_milli: 1000,
            min_precision_milli: 1000,
            max_false_positive_rate_milli: 1000,
            ..Thresholds::DEFAULT
        };
        assert!(max.validate().is_ok());
    }

    #[test]
    fn validate_for_model_checks_identity_and_gate() {
        let model = golden_model();
        let report = golden_report();
        report.validate_for_model(&model, MODEL_SHA).unwrap();

        let mut wrong_id = report.clone();
        wrong_id.model_id = "other-model".to_string();
        assert_eq!(
            wrong_id.validate_for_model(&model, MODEL_SHA),
            Err(InferenceError::ModelMismatch {
                field: "model_id",
                expected: "temp-ewma-baseline".to_string(),
                found: "other-model".to_string(),
            })
        );

        let mut wrong_version = report.clone();
        wrong_version.model_version = 2;
        assert_eq!(
            wrong_version.validate_for_model(&model, MODEL_SHA),
            Err(InferenceError::ModelMismatch {
                field: "model_version",
                expected: "1".to_string(),
                found: "2".to_string(),
            })
        );

        let other_sha = "f".repeat(64);
        let mut wrong_sha = report.clone();
        wrong_sha.model_sha256 = other_sha.clone();
        assert_eq!(
            wrong_sha.validate_for_model(&model, MODEL_SHA),
            Err(InferenceError::ModelMismatch {
                field: "model_sha256",
                expected: MODEL_SHA.to_string(),
                found: other_sha,
            })
        );
        assert!(matches!(
            report.validate_for_model(&model, &"A".repeat(64)),
            Err(InferenceError::InvalidSha256 {
                field: "model_sha256",
                ..
            })
        ));

        let mut failing = golden_report();
        failing.metrics = Metrics::from_counts(0, 0, 120, 40);
        failing.passed = false;
        failing.validate().unwrap();
        assert_eq!(
            failing.validate_for_model(&model, MODEL_SHA),
            Err(InferenceError::EvaluationNotPassed)
        );

        let mut invalid_model = golden_model();
        invalid_model.parameters.sigma_milli_c = 0;
        assert!(matches!(
            report.validate_for_model(&invalid_model, MODEL_SHA),
            Err(InferenceError::InvalidSigma { .. })
        ));
    }

    #[test]
    fn engine_emits_nothing_for_normal_telemetry() {
        let mut engine = Engine::new(golden_model()).unwrap();
        assert_eq!(engine.tracked_nodes(), 0);
        assert_eq!(engine.node_state(&node(0x02)), None);
        assert_eq!(engine.model(), &golden_model());

        for index in 0..6 {
            assert_eq!(engine.score(node(0x02), record(index), 2150), None);
        }
        assert_eq!(engine.tracked_nodes(), 1);
        let state = engine.node_state(&node(0x02)).unwrap();
        assert_eq!(state.ewma_milli_c, 21_500);
        assert_eq!(state.history, 4);
    }

    #[test]
    fn engine_cold_reading_reports_low_confidence_with_doc_detail() {
        let mut engine = Engine::new(golden_model()).unwrap();
        let advisory = engine
            .score(node(0x02), record(0x0c), 2220)
            .expect("cold 22.20 C reading should emit an advisory");
        assert_eq!(advisory.model_id, "temp-ewma-baseline");
        assert_eq!(advisory.model_version, 1);
        assert_eq!(advisory.node, node(0x02));
        assert_eq!(advisory.record, record(0x0c));
        assert_eq!(advisory.score_milli_sigma, 4666);
        assert_eq!(advisory.confidence, Confidence::Low);
        assert_eq!(advisory.routing, Routing::NeedsHumanInspection);
        assert_eq!(
            advisory.detail,
            "EWMA 22.20 °C is 4666 milli-sigma from baseline 21.50 °C"
        );
        assert_eq!(
            advisory.advisory_id,
            "advisory-temp-ewma-baseline-1-02020202020202020202020202020202-0000000000000000000000000000000c"
        );
        let state = engine.node_state(&node(0x02)).unwrap();
        assert_eq!(state.ewma_milli_c, 22_200);
        assert_eq!(state.history, 1);
    }

    #[test]
    fn engine_medium_then_high_bands() {
        let mut engine = Engine::new(golden_model()).unwrap();
        for index in 0..4 {
            assert_eq!(engine.score(node(0x02), record(index), 2150), None);
        }

        // First two 22.50 C readings stay below the advisory threshold.
        assert_eq!(engine.score(node(0x02), record(10), 2250), None);
        assert_eq!(engine.score(node(0x02), record(11), 2250), None);

        let medium = engine
            .score(node(0x02), record(12), 2250)
            .expect("third drift reading should be medium");
        assert_eq!(medium.score_milli_sigma, 3846);
        assert_eq!(medium.confidence, Confidence::Medium);
        assert_eq!(medium.routing, Routing::Advisory);
        assert_eq!(
            medium.detail,
            "EWMA 22.07 °C is 3846 milli-sigma from baseline 21.50 °C"
        );

        let medium = engine
            .score(node(0x02), record(13), 2250)
            .expect("fourth drift reading should be medium");
        assert_eq!(medium.score_milli_sigma, 4546);
        assert_eq!(medium.confidence, Confidence::Medium);
        assert_eq!(medium.routing, Routing::Advisory);

        let high = engine
            .score(node(0x02), record(14), 2250)
            .expect("fifth drift reading should be high");
        assert_eq!(high.score_milli_sigma, 5073);
        assert_eq!(high.confidence, Confidence::High);
        assert_eq!(high.routing, Routing::Advisory);
        assert_eq!(
            high.detail,
            "EWMA 22.26 °C is 5073 milli-sigma from baseline 21.50 °C"
        );
    }

    #[test]
    fn engine_novel_outside_envelope_is_low() {
        let mut engine = Engine::new(golden_model()).unwrap();
        for index in 0..4 {
            assert_eq!(engine.score(node(0x02), record(index), 2150), None);
        }
        let advisory = engine
            .score(node(0x02), record(10), 2500)
            .expect("out-of-envelope excursion should emit");
        assert_eq!(advisory.score_milli_sigma, 5833);
        assert_eq!(advisory.confidence, Confidence::Low);
        assert_eq!(advisory.routing, Routing::NeedsHumanInspection);
        assert_eq!(
            advisory.detail,
            "EWMA 22.37 °C is 5833 milli-sigma from baseline 21.50 °C"
        );
    }

    #[test]
    fn engine_threshold_boundaries() {
        let mut engine = Engine::new(boundary_model()).unwrap();

        assert_eq!(engine.score(node(0x01), record(0), 2000), None);
        assert_eq!(engine.score(node(0x01), record(1), 2099), None);

        // score == advisory threshold (1000) emits medium.
        let at_advisory = engine.score(node(0x01), record(2), 2100).unwrap();
        assert_eq!(at_advisory.score_milli_sigma, 1000);
        assert_eq!(at_advisory.confidence, Confidence::Medium);
        assert_eq!(at_advisory.routing, Routing::Advisory);

        let below_high = engine.score(node(0x01), record(3), 2199).unwrap();
        assert_eq!(below_high.score_milli_sigma, 1990);
        assert_eq!(below_high.confidence, Confidence::Medium);
        assert_eq!(below_high.routing, Routing::Advisory);

        // score == high threshold (2000) is high.
        let at_high = engine.score(node(0x01), record(4), 2200).unwrap();
        assert_eq!(at_high.score_milli_sigma, 2000);
        assert_eq!(at_high.confidence, Confidence::High);
        assert_eq!(at_high.routing, Routing::Advisory);

        let below_novel = engine.score(node(0x01), record(5), 2299).unwrap();
        assert_eq!(below_novel.score_milli_sigma, 2990);
        assert_eq!(below_novel.confidence, Confidence::High);
        assert_eq!(below_novel.routing, Routing::Advisory);

        // score == novel threshold (3000) is novel even inside the envelope.
        let at_novel = engine.score(node(0x01), record(6), 2300).unwrap();
        assert_eq!(at_novel.score_milli_sigma, 3000);
        assert_eq!(at_novel.confidence, Confidence::Low);
        assert_eq!(at_novel.routing, Routing::NeedsHumanInspection);

        // Just outside the training envelope is novel even below the novel
        // score threshold.
        let outside = engine.score(node(0x01), record(7), 2301).unwrap();
        assert_eq!(outside.score_milli_sigma, 3010);
        assert_eq!(outside.confidence, Confidence::Low);
        assert_eq!(outside.routing, Routing::NeedsHumanInspection);

        // Envelope lower bound is inclusive; 1899 is outside.
        let mut lower = Engine::new(boundary_model()).unwrap();
        let at_min = lower.score(node(0x01), record(8), 1900).unwrap();
        assert_eq!(at_min.score_milli_sigma, 1000);
        assert_eq!(at_min.confidence, Confidence::Medium);
        let below_min = lower.score(node(0x01), record(9), 1899).unwrap();
        assert_eq!(below_min.score_milli_sigma, 1010);
        assert_eq!(below_min.confidence, Confidence::Low);
        assert_eq!(below_min.routing, Routing::NeedsHumanInspection);
    }

    #[test]
    fn engine_uses_custom_feature_schema_ewma() {
        let mut model = golden_model();
        model.model_id = "custom-alpha".to_string();
        model.feature_schema = FeatureSchema {
            alpha_num: 2,
            alpha_den: 3,
            warmup_readings: 2,
            ..FeatureSchema::default()
        };
        model.parameters = ModelParameters {
            mean_milli_c: 0,
            sigma_milli_c: 1000,
            advisory_sigma_milli: 1000,
            high_sigma_milli: 2000,
            novel_sigma_milli: 3000,
            training_min_milli_c: -100_000,
            training_max_milli_c: 100_000,
        };
        let mut engine = Engine::new(model).unwrap();

        // First reading: history 1 < warmup 2, so low confidence.
        let first = engine.score(node(0x05), record(0), 100).unwrap();
        assert_eq!(first.score_milli_sigma, 1000);
        assert_eq!(first.confidence, Confidence::Low);
        assert_eq!(first.routing, Routing::NeedsHumanInspection);

        // Second reading warms the node (history 2).
        let second = engine.score(node(0x05), record(1), 100).unwrap();
        assert_eq!(second.confidence, Confidence::Medium);
        assert_eq!(second.routing, Routing::Advisory);

        // 1300 milli with alpha 2/3: delta 300 -> +200 -> EWMA 1200.
        // The default 1/4 config would give 1075.
        let third = engine.score(node(0x05), record(2), 130).unwrap();
        assert_eq!(third.score_milli_sigma, 1200);
        let state = engine.node_state(&node(0x05)).unwrap();
        assert_eq!(state.ewma_milli_c, 1200);
        assert_eq!(state.history, 2);
    }

    #[test]
    fn engine_isolates_per_node_state() {
        let mut engine = Engine::new(golden_model()).unwrap();
        let node_a = node(0xaa);
        let node_b = node(0xbb);

        for index in 0..4 {
            assert_eq!(engine.score(node_a, record(index), 2150), None);
        }
        assert_eq!(engine.tracked_nodes(), 1);

        // Same reading on both nodes: A is warm (small EWMA move, no
        // advisory), B is cold (advisory, low confidence).
        assert_eq!(engine.score(node_a, record(10), 2220), None);
        let advisory_b = engine
            .score(node_b, record(10), 2220)
            .expect("cold node B should emit");
        assert_eq!(advisory_b.node, node_b);
        assert_eq!(advisory_b.record, record(10));
        assert_eq!(advisory_b.score_milli_sigma, 4666);
        assert_eq!(advisory_b.confidence, Confidence::Low);
        assert_eq!(
            advisory_b.advisory_id,
            "advisory-temp-ewma-baseline-1-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-0000000000000000000000000000000a"
        );
        assert_eq!(engine.tracked_nodes(), 2);

        let state_a = engine.node_state(&node_a).unwrap();
        assert_eq!(state_a.ewma_milli_c, 21_675);
        assert_eq!(state_a.history, 4);
        let state_b = engine.node_state(&node_b).unwrap();
        assert_eq!(state_b.ewma_milli_c, 22_200);
        assert_eq!(state_b.history, 1);

        // Warm node B independently; node A's state must not change. The
        // first warmup reading still scores above the advisory threshold and
        // is emitted with low confidence.
        let warmup_advisory = engine
            .score(node_b, record(11), 2150)
            .expect("first warmup reading should emit low confidence");
        assert_eq!(warmup_advisory.score_milli_sigma, 3500);
        assert_eq!(warmup_advisory.confidence, Confidence::Low);
        assert_eq!(warmup_advisory.routing, Routing::NeedsHumanInspection);
        assert_eq!(engine.score(node_b, record(12), 2150), None);
        assert_eq!(engine.score(node_b, record(13), 2150), None);
        let state_b = engine.node_state(&node_b).unwrap();
        assert_eq!(state_b.ewma_milli_c, 21_796);
        assert_eq!(state_b.history, 4);
        let state_a = engine.node_state(&node_a).unwrap();
        assert_eq!(state_a.ewma_milli_c, 21_675);
        assert_eq!(state_a.history, 4);

        assert_eq!(engine.score(node_a, record(14), 2150), None);
        assert_eq!(engine.node_state(&node_a).unwrap().ewma_milli_c, 21_632);
        assert_eq!(engine.node_state(&node_b).unwrap().ewma_milli_c, 21_796);
    }

    #[test]
    fn advisory_id_is_deterministic() {
        let model = node(0x02);
        let rec = record(0x0c);
        let id = advisory_id("temp-ewma-baseline", 1, &model, &rec);
        assert_eq!(
            id,
            "advisory-temp-ewma-baseline-1-02020202020202020202020202020202-0000000000000000000000000000000c"
        );
        assert_eq!(id, advisory_id("temp-ewma-baseline", 1, &model, &rec));
        assert_ne!(id, advisory_id("temp-ewma-baseline", 2, &model, &rec));
        assert_ne!(id, advisory_id("other-model", 1, &model, &rec));
        assert_ne!(id, advisory_id("temp-ewma-baseline", 1, &node(0x03), &rec));
        assert_ne!(
            id,
            advisory_id("temp-ewma-baseline", 1, &model, &record(0x0d))
        );

        let mut first = Engine::new(golden_model()).unwrap();
        let mut second = Engine::new(golden_model()).unwrap();
        let left = first.score(model, rec, 2220).unwrap();
        let right = second.score(model, rec, 2220).unwrap();
        assert_eq!(left, right);
        assert_eq!(left.advisory_id, id);
    }

    #[test]
    fn engine_from_json_matches_new_and_rejects_invalid() {
        let from_str = Engine::from_json_str(MODEL_JSON).unwrap();
        let from_bytes = Engine::from_json_bytes(MODEL_JSON.as_bytes()).unwrap();
        let from_new = Engine::new(golden_model()).unwrap();
        assert_eq!(from_str.model(), from_new.model());
        assert_eq!(from_bytes.model(), from_new.model());

        let mut invalid = golden_model();
        invalid.feature_schema.alpha_num = 0;
        assert!(matches!(
            Engine::new(invalid),
            Err(InferenceError::InvalidEwmaConfig { .. })
        ));
        assert!(matches!(
            Engine::from_json_str("{not json}"),
            Err(InferenceError::Json { .. })
        ));
        let mut bad_model = golden_model();
        bad_model.parameters.sigma_milli_c = 0;
        let bad_json = serde_json::to_string(&bad_model).unwrap();
        assert!(matches!(
            Engine::from_json_str(&bad_json),
            Err(InferenceError::InvalidSigma { .. })
        ));
    }

    #[test]
    fn confidence_and_routing_strings() {
        assert_eq!(Confidence::High.as_str(), "high");
        assert_eq!(Confidence::Medium.as_str(), "medium");
        assert_eq!(Confidence::Low.as_str(), "low");
        assert_eq!(Confidence::High.to_string(), "high");
        assert_eq!(Confidence::Medium.to_string(), "medium");
        assert_eq!(Confidence::Low.to_string(), "low");

        assert_eq!(Routing::Advisory.as_str(), "advisory");
        assert_eq!(
            Routing::NeedsHumanInspection.as_str(),
            "needs_human_inspection"
        );
        assert_eq!(Routing::Advisory.to_string(), "advisory");
        assert_eq!(
            Routing::NeedsHumanInspection.to_string(),
            "needs_human_inspection"
        );
    }

    #[test]
    fn format_celsius_truncates_to_two_decimals() {
        assert_eq!(format_celsius(0), "0.00");
        assert_eq!(format_celsius(21_500), "21.50");
        assert_eq!(format_celsius(22_200), "22.20");
        assert_eq!(format_celsius(21_505), "21.50");
        assert_eq!(format_celsius(-50), "-0.05");
        assert_eq!(format_celsius(-12_345), "-12.34");
    }

    #[test]
    fn error_display_is_actionable() {
        let cases: Vec<(InferenceError, &str)> = vec![
            (
                InferenceError::Json {
                    context: "model artifact",
                    message: "boom".to_string(),
                },
                "model artifact JSON error: boom",
            ),
            (
                InferenceError::UnsupportedSchema {
                    artifact: "model artifact",
                    found: 2,
                },
                "unsupported model artifact schema 2 (expected 1)",
            ),
            (
                InferenceError::InvalidModelId {
                    model_id: "Bad".to_string(),
                    reason: "must contain only [a-z0-9-]",
                },
                "invalid model_id \"Bad\": must contain only [a-z0-9-]",
            ),
            (
                InferenceError::InvalidModelVersion { found: 0 },
                "model_version must be >= 1, found 0",
            ),
            (
                InferenceError::UnsupportedAlgorithm {
                    algorithm: "mean_shift".to_string(),
                },
                "unsupported algorithm \"mean_shift\" (expected \"ewma_control\")",
            ),
            (
                InferenceError::FeatureSchemaMismatch {
                    field: "unit",
                    expected: "celsius".to_string(),
                    found: "kelvin".to_string(),
                },
                "feature schema mismatch: unit expected \"celsius\", found \"kelvin\"",
            ),
            (
                InferenceError::InvalidEwmaConfig {
                    source: features::EwmaConfigError::AlphaNumZero,
                },
                "invalid feature EWMA config: alpha_num must be >= 1",
            ),
            (
                InferenceError::InvalidSigma { sigma_milli_c: 0 },
                "sigma_milli_c must be >= 1, found 0",
            ),
            (
                InferenceError::InvalidThresholds {
                    advisory: 0,
                    high: 5000,
                    novel: 8000,
                },
                "invalid thresholds: require 1 <= advisory (0) < high (5000) < novel (8000)",
            ),
            (
                InferenceError::InvalidTrainingEnvelope {
                    min_milli_c: 22_501,
                    max_milli_c: 22_500,
                },
                "invalid training envelope: min (22501) > max (22500)",
            ),
            (
                InferenceError::InvalidTrainingCounts {
                    rows: 0,
                    normal_rows: 0,
                },
                "invalid training counts: rows=0, normal_rows=0",
            ),
            (
                InferenceError::InvalidTrainingSplit {
                    rows: 100,
                    normal_rows: 90,
                    anomaly_rows: 11,
                },
                "invalid training split: normal_rows (90) + anomaly_rows (11) exceeds rows (100)",
            ),
            (
                InferenceError::InvalidSha256 {
                    field: "training.dataset_sha256",
                    value: "abc".to_string(),
                },
                "invalid training.dataset_sha256: must be 64 lowercase hex characters, found \"abc\"",
            ),
            (
                InferenceError::InvalidEvaluationCounts {
                    rows: 160,
                    normal_rows: 120,
                    anomaly_rows: 41,
                },
                "invalid evaluation counts: rows (160) must equal normal_rows (120) + anomaly_rows (41)",
            ),
            (
                InferenceError::InvalidEvaluationThresholds {
                    field: "min_recall_milli",
                    value: 1001,
                },
                "invalid evaluation threshold min_recall_milli=1001: milli thresholds must be <= 1000",
            ),
            (
                InferenceError::InconsistentMetrics {
                    field: "recall_milli",
                    expected: 900,
                    found: 901,
                },
                "inconsistent metrics: recall_milli expected 900, found 901",
            ),
            (
                InferenceError::InconsistentPassed {
                    passed: false,
                    expected: true,
                },
                "inconsistent passed flag: found false, gate evaluates to true",
            ),
            (
                InferenceError::EvaluationNotPassed,
                "evaluation report did not pass the validation gate",
            ),
            (
                InferenceError::ModelMismatch {
                    field: "model_id",
                    expected: "temp-ewma-baseline".to_string(),
                    found: "other".to_string(),
                },
                "evaluation report model_id mismatch: expected \"temp-ewma-baseline\", found \"other\"",
            ),
        ];
        for (error, expected) in cases {
            let display = error.to_string();
            assert!(
                display.contains(expected),
                "expected {display:?} to contain {expected:?}"
            );
            let _: &dyn std::error::Error = &error;
        }
    }
}
