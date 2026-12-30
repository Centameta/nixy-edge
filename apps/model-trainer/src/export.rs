//! `model-trainer export`: copy fleet `readings` into dataset JSONL.
//!
//! The fleet database is opened read-only, so export is an offline copy and
//! never mutates the fleet store.

use std::error::Error;
use std::fs;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};

use crate::cli::ExportArgs;
use crate::dataset::{DatasetRow, Label, Source, encode_row};

/// Run `model-trainer export`.
///
/// # Errors
///
/// Returns an error when the database is missing or unreadable, the `readings`
/// table cannot be queried, or the output file cannot be written.
pub fn run(args: &ExportArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    export(&args.db, args.node, &args.out)?;
    Ok(())
}

/// Export `readings` rows in insertion order into `out` and return the count.
///
/// # Errors
///
/// Returns an actionable message when the database is missing or unreadable,
/// a row cannot be decoded, or the output file cannot be written.
pub fn export(db: &Path, node: Option<[u8; 16]>, out: &Path) -> Result<usize, String> {
    if !db.is_file() {
        return Err(format!("database file not found: {}", db.display()));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(db, flags)
        .map_err(|error| format!("failed to open fleet database {}: {error}", db.display()))?;
    let rows = read_rows(&connection, node)?;
    let mut output = String::new();
    for row in &rows {
        output.push_str(&encode_row(row)?);
    }
    fs::write(out, output)
        .map_err(|error| format!("failed to write dataset {}: {error}", out.display()))?;
    Ok(rows.len())
}

fn read_rows(connection: &Connection, node: Option<[u8; 16]>) -> Result<Vec<DatasetRow>, String> {
    let mut statement = connection
        .prepare(
            "SELECT node_id, record_id, temperature_centi_c, received_at_ms
             FROM readings
             WHERE (?1 IS NULL OR node_id = ?1)
             ORDER BY id ASC",
        )
        .map_err(|error| format!("failed to read fleet readings: {error}"))?;
    let mapped = statement
        .query_map(params![node], map_row)
        .map_err(|error| format!("failed to read fleet readings: {error}"))?;
    let mut rows = Vec::new();
    for row in mapped {
        let (node_id, record_id, temperature_centi_c, received_at_ms) =
            row.map_err(|error| format!("failed to read fleet reading: {error}"))?;
        rows.push(DatasetRow {
            node: hex::encode(node_id),
            record: hex::encode(record_id),
            received_at_ms,
            temperature_centi_c,
            label: Label::Unlabeled,
            source: Source::Recorded,
        });
    }
    Ok(rows)
}

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<([u8; 16], [u8; 16], i16, i64)> {
    Ok((
        row.get::<_, [u8; 16]>(0)?,
        row.get::<_, [u8; 16]>(1)?,
        row.get::<_, i16>(2)?,
        row.get::<_, i64>(3)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run;

    const NODE_A: [u8; 16] = [2; 16];
    const NODE_B: [u8; 16] = [3; 16];

    fn record(sequence: u64) -> [u8; 16] {
        let mut bytes = [0_u8; 16];
        bytes[8..].copy_from_slice(&sequence.to_be_bytes());
        bytes
    }

    fn create_db(path: &Path) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE readings (
                    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
                    node_id             BLOB    NOT NULL CHECK (length(node_id) = 16),
                    record_id           BLOB    NOT NULL CHECK (length(record_id) = 16),
                    temperature_centi_c INTEGER NOT NULL,
                    received_at_ms      INTEGER NOT NULL,
                    UNIQUE (node_id, record_id)
                );",
            )
            .unwrap();
    }

    fn insert(path: &Path, node: [u8; 16], record: [u8; 16], temperature_centi_c: i64, ts: i64) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute(
                "INSERT INTO readings (node_id, record_id, temperature_centi_c, received_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![node, record, temperature_centi_c, ts],
            )
            .unwrap();
    }

    #[test]
    fn exports_all_rows_in_insertion_order_with_unlabeled_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fleet.db");
        let out = dir.path().join("dataset.jsonl");
        create_db(&db);
        insert(&db, NODE_A, record(1), 2150, 1_000);
        insert(&db, NODE_B, record(1), 2200, 1_500);
        insert(&db, NODE_A, record(2), 2160, 2_000);
        let before = fs::read(&db).unwrap();

        assert_eq!(export(&db, None, &out).unwrap(), 3);
        assert_eq!(fs::read(&db).unwrap(), before);
        let text = fs::read_to_string(&out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            r#"{"node":"02020202020202020202020202020202","record":"00000000000000000000000000000001","received_at_ms":1000,"temperature_centi_c":2150,"label":"unlabeled","source":"recorded"}"#
        );
        assert_eq!(
            lines[1],
            r#"{"node":"03030303030303030303030303030303","record":"00000000000000000000000000000001","received_at_ms":1500,"temperature_centi_c":2200,"label":"unlabeled","source":"recorded"}"#
        );
        assert_eq!(
            lines[2],
            r#"{"node":"02020202020202020202020202020202","record":"00000000000000000000000000000002","received_at_ms":2000,"temperature_centi_c":2160,"label":"unlabeled","source":"recorded"}"#
        );
        assert!(text.ends_with('\n'));
        let parsed = crate::dataset::parse_dataset(text.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 3);
        assert!(parsed.iter().all(|row| row.label == Label::Unlabeled));
        assert!(parsed.iter().all(|row| row.source == Source::Recorded));
    }

    #[test]
    fn node_filter_preserves_order_and_cli_run_writes_output() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fleet.db");
        let out = dir.path().join("node-b.jsonl");
        create_db(&db);
        insert(&db, NODE_A, record(1), 2150, 1_000);
        insert(&db, NODE_B, record(1), 2200, 1_500);
        insert(&db, NODE_B, record(2), 2210, 2_500);

        let args = vec![
            "export".to_string(),
            "--db".to_string(),
            db.display().to_string(),
            "--node".to_string(),
            hex::encode(NODE_B),
            "--out".to_string(),
            out.display().to_string(),
        ];
        run(args.into_iter()).unwrap();
        let rows = crate::dataset::parse_dataset(&fs::read(&out).unwrap()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].record, hex::encode(record(1)));
        assert_eq!(rows[0].temperature_centi_c, 2200);
        assert_eq!(rows[1].record, hex::encode(record(2)));
        assert_eq!(rows[1].received_at_ms, 2_500);
        assert!(rows.iter().all(|row| row.node == hex::encode(NODE_B)));
    }

    #[test]
    fn empty_readings_table_writes_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fleet.db");
        let out = dir.path().join("empty.jsonl");
        create_db(&db);
        assert_eq!(export(&db, None, &out).unwrap(), 0);
        assert_eq!(fs::read_to_string(&out).unwrap(), "");
    }

    #[test]
    fn rejects_missing_database_missing_table_and_bad_rows() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.jsonl");
        let missing = dir.path().join("missing.db");
        assert!(
            export(&missing, None, &out)
                .unwrap_err()
                .contains("not found")
        );

        let no_table = dir.path().join("no-table.db");
        Connection::open(&no_table).unwrap();
        assert!(
            export(&no_table, None, &out)
                .unwrap_err()
                .contains("failed to read fleet readings")
        );

        let bad_temp = dir.path().join("bad-temp.db");
        create_db(&bad_temp);
        insert(&bad_temp, NODE_A, record(1), 40_000, 1_000);
        assert!(
            export(&bad_temp, None, &out)
                .unwrap_err()
                .contains("failed to read fleet reading")
        );

        let unwritable = dir.path().join("missing-dir").join("out.jsonl");
        let db = dir.path().join("ok.db");
        create_db(&db);
        insert(&db, NODE_A, record(1), 2150, 1_000);
        assert!(
            export(&db, None, &unwritable)
                .unwrap_err()
                .contains("failed to write dataset")
        );
    }
}
