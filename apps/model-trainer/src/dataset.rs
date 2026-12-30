//! Dataset JSONL schema 1 (`docs/m5-scale-analytics.md` §4.2.1).
//!
//! One reading per line in per-node chronological order:
//! `{"node":"<32 hex>","record":"<32 hex>","received_at_ms":<int>,
//! "temperature_centi_c":<i16>,"label":"normal|anomaly|unlabeled",
//! "source":"synthetic|recorded"}`.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Label of a dataset row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Label {
    /// Normal baseline reading.
    Normal,
    /// Anomalous reading.
    Anomaly,
    /// Unlabeled reading (exported telemetry).
    Unlabeled,
}

/// Provenance of a dataset row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Deterministic synthetic fixture row.
    Synthetic,
    /// Row exported from recorded fleet telemetry.
    Recorded,
}

/// One schema-1 dataset row in canonical field order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetRow {
    /// 32 lowercase hex characters (16-byte node ID).
    pub node: String,
    /// 32 lowercase hex characters (16-byte record ID).
    pub record: String,
    /// Unix milliseconds; ordering/evidence only, not used by the EWMA.
    pub received_at_ms: i64,
    /// Temperature in hundredths of a degree Celsius.
    pub temperature_centi_c: i16,
    /// Ground-truth label.
    pub label: Label,
    /// Data provenance.
    pub source: Source,
}

impl DatasetRow {
    /// Decode the validated 16-byte node ID.
    ///
    /// # Errors
    ///
    /// Returns a message when `node` is not 32 lowercase hex characters.
    pub fn node_bytes(&self) -> Result<[u8; 16], String> {
        parse_hex_16(&self.node)
    }

    /// Decode the validated 16-byte record ID.
    ///
    /// # Errors
    ///
    /// Returns a message when `record` is not 32 lowercase hex characters.
    pub fn record_bytes(&self) -> Result<[u8; 16], String> {
        parse_hex_16(&self.record)
    }
}

/// Parse a 32-character lowercase hex string into 16 bytes.
///
/// # Errors
///
/// Returns a message when the value is not 32 lowercase hex characters.
pub fn parse_hex_16(value: &str) -> Result<[u8; 16], String> {
    if value.len() != 32 {
        return Err(format!(
            "{value:?} must be 32 lowercase hex characters (got {} characters)",
            value.len()
        ));
    }
    if !value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!(
            "{value:?} must contain only lowercase hex characters"
        ));
    }
    let decoded = hex::decode(value).map_err(|error| format!("{value:?} is not hex: {error}"))?;
    decoded
        .as_slice()
        .try_into()
        .map_err(|_| format!("{value:?} must decode to 16 bytes"))
}

/// Parse and validate dataset JSONL bytes.
///
/// Rejects empty input, blank lines, unknown fields, unknown labels or
/// sources, non-integer fields, and node/record IDs that are not 32 lowercase
/// hex characters.
///
/// # Errors
///
/// Returns a message naming the offending line and reason.
pub fn parse_dataset(bytes: &[u8]) -> Result<Vec<DatasetRow>, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|error| format!("dataset is not UTF-8: {error}"))?;
    if text.trim().is_empty() {
        return Err("dataset is empty".to_string());
    }
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        if line.trim().is_empty() {
            return Err(format!("dataset line {line_number}: empty line"));
        }
        let row: DatasetRow = serde_json::from_str(line)
            .map_err(|error| format!("dataset line {line_number}: {error}"))?;
        parse_hex_16(&row.node)
            .map_err(|error| format!("dataset line {line_number}: node {error}"))?;
        parse_hex_16(&row.record)
            .map_err(|error| format!("dataset line {line_number}: record {error}"))?;
        rows.push(row);
    }
    Ok(rows)
}

/// Read and validate a dataset file, returning its exact bytes and rows.
///
/// # Errors
///
/// Returns a message when the file cannot be read or fails validation.
pub fn read_dataset(path: &Path) -> Result<(Vec<u8>, Vec<DatasetRow>), String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("failed to read dataset {}: {error}", path.display()))?;
    let rows =
        parse_dataset(&bytes).map_err(|error| format!("dataset {}: {error}", path.display()))?;
    Ok((bytes, rows))
}

/// Encode one dataset row as canonical compact JSON with a trailing newline.
///
/// # Errors
///
/// Returns a message when serialization fails.
pub fn encode_row(row: &DatasetRow) -> Result<String, String> {
    let mut line = serde_json::to_string(row)
        .map_err(|error| format!("failed to encode dataset row: {error}"))?;
    line.push('\n');
    Ok(line)
}

/// Dataset identifier derived from the input file stem.
///
/// # Errors
///
/// Returns a message when the path has no non-empty UTF-8 file stem.
pub fn dataset_id_from_path(path: &Path) -> Result<String, String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("dataset path {} has no UTF-8 file stem", path.display()))
}

/// Lowercase hex SHA-256 of exact bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "02020202020202020202020202020202";
    const RECORD: &str = "00000000000000000000000000000001";
    const ROW: &str = r#"{"node":"02020202020202020202020202020202","record":"00000000000000000000000000000001","received_at_ms":1798585000000,"temperature_centi_c":2150,"label":"normal","source":"synthetic"}"#;

    #[test]
    fn parses_valid_row_and_canonical_bytes() {
        let rows = parse_dataset(ROW.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.node, NODE);
        assert_eq!(row.record, RECORD);
        assert_eq!(row.received_at_ms, 1_798_585_000_000);
        assert_eq!(row.temperature_centi_c, 2150);
        assert_eq!(row.label, Label::Normal);
        assert_eq!(row.source, Source::Synthetic);
        assert_eq!(row.node_bytes().unwrap(), [2_u8; 16]);
        assert_eq!(
            row.record_bytes().unwrap(),
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
        );
        assert_eq!(encode_row(row).unwrap(), format!("{ROW}\n"));
    }

    #[test]
    fn parses_all_labels_and_sources() {
        for (label, expected) in [
            ("normal", Label::Normal),
            ("anomaly", Label::Anomaly),
            ("unlabeled", Label::Unlabeled),
        ] {
            for (source, expected_source) in [
                ("synthetic", Source::Synthetic),
                ("recorded", Source::Recorded),
            ] {
                let line = ROW
                    .replace("\"normal\"", &format!("\"{label}\""))
                    .replace("\"synthetic\"", &format!("\"{source}\""));
                let rows = parse_dataset(line.as_bytes()).unwrap();
                assert_eq!(rows[0].label, expected);
                assert_eq!(rows[0].source, expected_source);
            }
        }
    }

    #[test]
    fn rejects_invalid_node_and_record_hex() {
        let uppercase_node = ROW.replace(NODE, "0202020202020202020202020202020A");
        assert!(
            parse_dataset(uppercase_node.as_bytes())
                .unwrap_err()
                .contains("lowercase hex")
        );
        let short_node = ROW.replace(NODE, "0202");
        assert!(
            parse_dataset(short_node.as_bytes())
                .unwrap_err()
                .contains("32 lowercase hex")
        );
        let non_hex_record = ROW.replace(RECORD, "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz");
        assert!(
            parse_dataset(non_hex_record.as_bytes())
                .unwrap_err()
                .contains("lowercase hex")
        );
        assert!(parse_hex_16("").is_err());
        assert!(parse_hex_16(&"0".repeat(31)).is_err());
        assert!(parse_hex_16(&"g".repeat(32)).is_err());
        assert!(parse_hex_16(&"A".repeat(32)).is_err());
        assert!(parse_hex_16(&"0".repeat(32)).is_ok());
    }

    #[test]
    fn rejects_unknown_fields_labels_sources_and_types() {
        let unknown_field = ROW.replace(
            "\"source\":\"synthetic\"",
            "\"source\":\"synthetic\",\"extra\":1",
        );
        assert!(
            parse_dataset(unknown_field.as_bytes())
                .unwrap_err()
                .contains("unknown field")
        );
        let unknown_label = ROW.replace("\"normal\"", "\"weird\"");
        let error = parse_dataset(unknown_label.as_bytes()).unwrap_err();
        assert!(error.contains("dataset line 1"));
        assert!(error.contains("unknown variant"));
        let unknown_source = ROW.replace("\"synthetic\"", "\"field\"");
        assert!(
            parse_dataset(unknown_source.as_bytes())
                .unwrap_err()
                .contains("unknown variant")
        );
        let float_temperature = ROW.replace(
            "\"temperature_centi_c\":2150",
            "\"temperature_centi_c\":2150.5",
        );
        assert!(parse_dataset(float_temperature.as_bytes()).is_err());
        let out_of_range = ROW.replace(
            "\"temperature_centi_c\":2150",
            "\"temperature_centi_c\":40000",
        );
        assert!(parse_dataset(out_of_range.as_bytes()).is_err());
        let missing_field = ROW.replace(",\"source\":\"synthetic\"", "");
        assert!(
            parse_dataset(missing_field.as_bytes())
                .unwrap_err()
                .contains("missing field")
        );
        let bad_json = ROW.trim_end_matches('}');
        assert!(
            parse_dataset(bad_json.as_bytes())
                .unwrap_err()
                .contains("dataset line 1")
        );
    }

    #[test]
    fn rejects_empty_and_blank_lines_and_reports_line_number() {
        assert_eq!(parse_dataset(b"").unwrap_err(), "dataset is empty");
        assert_eq!(parse_dataset(b"  \n\n").unwrap_err(), "dataset is empty");
        let with_blank = format!("{ROW}\n\n{ROW}\n");
        let error = parse_dataset(with_blank.as_bytes()).unwrap_err();
        assert_eq!(error, "dataset line 2: empty line");
        let second_bad = format!("{ROW}\nnot json\n");
        let error = parse_dataset(second_bad.as_bytes()).unwrap_err();
        assert!(error.starts_with("dataset line 2: "));
        let invalid_utf8 = parse_dataset(&[0xff, 0xfe]).unwrap_err();
        assert!(invalid_utf8.contains("UTF-8"));
    }

    #[test]
    fn dataset_id_is_file_stem_and_sha256_matches_known_vector() {
        assert_eq!(
            dataset_id_from_path(Path::new(
                "bench/fixtures/analytics/dataset-normal-v1.jsonl"
            ))
            .unwrap(),
            "dataset-normal-v1"
        );
        assert!(dataset_id_from_path(Path::new("/")).is_err());
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
