//! Minimal append-only file backing for the fleet server's bounded history.
//!
//! Each line stores one reading as `<node-hex> <record-hex> <temperature_centi_c>`.
//! The format is intentionally simple so it can be replaced by the fleet database
//! without changing the rest of the server.

use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};
use wire_protocol::{NodeId, Reading, RecordId};

/// Append-only handle to a history file on local disk.
#[derive(Debug)]
pub(crate) struct HistoryStore {
    path: PathBuf,
    file: File,
}

impl HistoryStore {
    /// Opens `path`, creating it when missing, and returns the store together
    /// with up to `limit` most recent valid readings in file order.
    ///
    /// A missing or empty file yields no readings. Malformed lines are reported
    /// on stderr and skipped. Any other I/O failure names the path in the error.
    pub(crate) fn open(path: &Path, limit: usize) -> Result<(Self, Vec<Reading>), String> {
        let loaded = load_recent(path, limit)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| {
                format!(
                    "cannot open history file {} for append: {error}",
                    path.display()
                )
            })?;
        Ok((
            Self {
                path: path.to_path_buf(),
                file,
            },
            loaded,
        ))
    }

    /// Path this store appends to.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one reading as a single line and flushes it to disk.
    pub(crate) fn append(&mut self, reading: &Reading) -> io::Result<()> {
        let mut line = encode_line(reading);
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()
    }
}

fn load_recent(path: &Path, limit: usize) -> Result<Vec<Reading>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "cannot read history file {}: {error}",
                path.display()
            ));
        }
    };

    let mut readings = VecDeque::new();
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut index = 0usize;
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| format!("cannot read history file {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        index += 1;
        let Ok(text) = std::str::from_utf8(&line) else {
            eprintln!(
                "Ignoring malformed line {index} in history file {}: not valid UTF-8",
                path.display()
            );
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match parse_line(text) {
            Some(reading) => {
                if limit > 0 {
                    if readings.len() == limit {
                        readings.pop_front();
                    }
                    readings.push_back(reading);
                }
            }
            None => eprintln!(
                "Ignoring malformed line {index} in history file {}: {text:?}",
                path.display()
            ),
        }
    }
    Ok(readings.into())
}

fn encode_line(reading: &Reading) -> String {
    format!(
        "{} {} {}",
        encode_hex(&reading.node.0),
        encode_hex(&reading.record.0),
        reading.temperature_centi_c
    )
}

fn parse_line(line: &str) -> Option<Reading> {
    let mut fields = line.split_whitespace();
    let node = parse_hex_16(fields.next()?)?;
    let record = parse_hex_16(fields.next()?)?;
    let temperature_centi_c = fields.next()?.parse::<i16>().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some(Reading {
        node: NodeId(node),
        record: RecordId(record),
        temperature_centi_c,
    })
}

fn encode_hex(bytes: &[u8; 16]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_hex_16(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let high = hex_digit(pair[0])?;
        let low = hex_digit(pair[1])?;
        out[index] = (high << 4) | low;
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) struct TempHistoryPath(PathBuf);

#[cfg(test)]
impl TempHistoryPath {
    pub(crate) fn new(label: &str) -> Self {
        use std::{
            sync::atomic::{AtomicU64, Ordering},
            time::{SystemTime, UNIX_EPOCH},
        };

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the unix epoch")
            .as_nanos();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "fleet-server-history-{label}-{}-{nanos}-{id}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TempHistoryPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(record_byte: u8, temperature_centi_c: i16) -> Reading {
        Reading {
            node: NodeId([1; 16]),
            record: RecordId([record_byte; 16]),
            temperature_centi_c,
        }
    }

    #[test]
    fn missing_history_file_starts_empty_and_is_created() {
        let temp = TempHistoryPath::new("missing");
        assert!(!temp.path().exists());
        let (store, loaded) = HistoryStore::open(temp.path(), 128).unwrap();
        assert!(loaded.is_empty());
        assert!(temp.path().exists());
        assert_eq!(store.path(), temp.path());
    }

    #[test]
    fn empty_history_file_starts_empty() {
        let temp = TempHistoryPath::new("empty");
        std::fs::write(temp.path(), b"").unwrap();
        let (_store, loaded) = HistoryStore::open(temp.path(), 128).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn appended_readings_round_trip_identically() {
        let temp = TempHistoryPath::new("roundtrip");
        let readings = [
            sample(1, 2000),
            sample(2, -5),
            sample(3, i16::MAX),
            sample(4, i16::MIN),
        ];
        {
            let (mut store, loaded) = HistoryStore::open(temp.path(), 128).unwrap();
            assert!(loaded.is_empty());
            for reading in &readings {
                store.append(reading).unwrap();
            }
        }
        let (_store, loaded) = HistoryStore::open(temp.path(), 128).unwrap();
        assert_eq!(loaded, readings);
    }

    #[test]
    fn malformed_trailing_line_is_ignored() {
        let temp = TempHistoryPath::new("malformed");
        let readings = [sample(1, 2000), sample(2, 2001)];
        {
            let (mut store, _) = HistoryStore::open(temp.path(), 128).unwrap();
            for reading in &readings {
                store.append(reading).unwrap();
            }
        }
        let mut file = OpenOptions::new().append(true).open(temp.path()).unwrap();
        file.write_all(b"not a reading at all\n").unwrap();
        // Corrupted bytes that are not valid UTF-8 must not fail startup.
        file.write_all(b"\xff\xfe not utf8\n").unwrap();
        // A torn final write without a newline must be ignored too.
        file.write_all(b"zzzz").unwrap();
        drop(file);

        let (_store, loaded) = HistoryStore::open(temp.path(), 128).unwrap();
        assert_eq!(loaded, readings);
    }

    #[test]
    fn reload_after_more_than_the_limit_keeps_only_the_last_readings() {
        let temp = TempHistoryPath::new("limit");
        let total = 200usize;
        let limit = 128usize;
        {
            let (mut store, _) = HistoryStore::open(temp.path(), limit).unwrap();
            for index in 0..total {
                store
                    .append(&sample(index as u8 + 1, index as i16))
                    .unwrap();
            }
        }
        let (_store, loaded) = HistoryStore::open(temp.path(), limit).unwrap();
        assert_eq!(loaded.len(), limit);
        let expected: Vec<Reading> = ((total - limit)..total)
            .map(|index| sample(index as u8 + 1, index as i16))
            .collect();
        assert_eq!(loaded, expected);
        assert_eq!(loaded.first(), Some(&sample(73, 72)));
        assert_eq!(loaded.last(), Some(&sample(200, 199)));
    }

    #[test]
    fn unreadable_or_unwritable_paths_name_the_path_in_the_error() {
        let temp = TempHistoryPath::new("directory");
        std::fs::create_dir(temp.path()).unwrap();
        let error = HistoryStore::open(temp.path(), 128).unwrap_err();
        assert!(
            error.contains(&temp.path().display().to_string()),
            "error was {error}"
        );
        std::fs::remove_dir(temp.path()).unwrap();

        let missing_parent = std::env::temp_dir().join(format!(
            "fleet-server-history-missing-parent-{}/history.log",
            std::process::id()
        ));
        let error = HistoryStore::open(&missing_parent, 128).unwrap_err();
        assert!(
            error.contains(&missing_parent.display().to_string()),
            "error was {error}"
        );
    }
}
