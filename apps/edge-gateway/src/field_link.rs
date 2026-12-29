//! Optional UART field-link transport for the edge gateway.
//!
//! The field link is a raw byte stream (a character device such as
//! `/dev/ttyUSB0` or a FIFO in the container bench). Input lines are
//! `<KIND> <hex-payload>\r\n` frames decoded with [`decode_uart_line`]:
//! telemetry goes to the gateway spool and applied configuration goes to the
//! Zenoh uplink. Desired configuration from Zenoh is written to the output
//! path as `CONFIG <hex>\r\n`. Both directions reconnect every 500 ms after
//! an open failure or end of file, and the gateway process never exits on
//! field-link loss.

use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc;
use wire_protocol::{
    MAX_UART_LINE_BYTES, Message, ReportingConfig, UartLineError, decode_uart_line, encode,
    encode_uart_line,
};

use crate::{Logger, now_unix_ms};

/// Delay between field-link open or read attempts after a failure or EOF.
pub const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// Input and output paths of one configured field link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldLinkPaths {
    /// Path read for node-to-gateway lines.
    pub input: PathBuf,
    /// Path written with gateway-to-node `CONFIG` lines.
    pub output: PathBuf,
}

/// A message decoded from a field-link input line that the gateway forwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    /// A version-1 telemetry wire frame to commit through the gateway spool,
    /// with the Unix milliseconds at which the field link received it.
    Telemetry { frame: Vec<u8>, received_at_ms: i64 },
    /// Configuration applied by a node on the field link.
    AppliedConfig(ReportingConfig),
}

/// Outcome of decoding one complete field-link input line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineOutcome {
    /// A message the gateway forwards.
    Inbound(Inbound),
    /// The line was rejected; the string is the log reason.
    Invalid(String),
}

/// A complete line or an overlong line observed on the input stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramedLine {
    /// A complete line including its trailing `\n`, at most
    /// [`MAX_UART_LINE_BYTES`] bytes long.
    Line(Vec<u8>),
    /// A line longer than [`MAX_UART_LINE_BYTES`]; carries the total byte
    /// count including the trailing `\n`.
    TooLong(usize),
}

/// Splits a byte stream into lines on `\n` while bounding memory per line.
#[derive(Debug, Default)]
pub struct LineFramer {
    buffer: Vec<u8>,
    overflow_len: Option<usize>,
}

impl LineFramer {
    /// Creates an empty framer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Discards any partial line, for example after a link reconnect.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.overflow_len = None;
    }

    /// Consumes bytes and returns every line completed by this chunk.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<FramedLine> {
        let mut lines = Vec::new();
        for &byte in bytes {
            if let Some(len) = self.overflow_len.as_mut() {
                *len += 1;
                if byte == b'\n' {
                    let len = *len;
                    self.overflow_len = None;
                    lines.push(FramedLine::TooLong(len));
                }
                continue;
            }
            if byte == b'\n' {
                self.buffer.push(byte);
                if self.buffer.len() > MAX_UART_LINE_BYTES {
                    lines.push(FramedLine::TooLong(self.buffer.len()));
                    self.buffer.clear();
                } else {
                    lines.push(FramedLine::Line(std::mem::take(&mut self.buffer)));
                }
                continue;
            }
            if self.buffer.len() >= MAX_UART_LINE_BYTES {
                // This byte is byte MAX_UART_LINE_BYTES + 1 of the line.
                self.buffer.clear();
                self.overflow_len = Some(MAX_UART_LINE_BYTES + 1);
                continue;
            }
            self.buffer.push(byte);
        }
        lines
    }
}

/// Decodes one complete input line (including its trailing `\r\n`), received
/// at `received_at_ms` Unix milliseconds.
///
/// `Telemetry` is re-encoded into its version-1 wire frame for the spool and
/// keeps the receipt time; `AppliedConfig` is forwarded as-is. Other message
/// variants and decoder errors become [`LineOutcome::Invalid`].
pub fn decode_input_line(line: &[u8], received_at_ms: i64) -> LineOutcome {
    match decode_uart_line(line) {
        Ok(Message::Telemetry(reading)) => {
            let mut buffer = [0u8; 64];
            match encode(&Message::Telemetry(reading), &mut buffer) {
                Ok(frame) => LineOutcome::Inbound(Inbound::Telemetry {
                    frame: frame.to_vec(),
                    received_at_ms,
                }),
                Err(error) => LineOutcome::Invalid(error.to_string()),
            }
        }
        Ok(Message::AppliedConfig(config)) => LineOutcome::Inbound(Inbound::AppliedConfig(config)),
        Ok(Message::DesiredConfig(_)) => {
            LineOutcome::Invalid("unexpected CONFIG line on field link input".to_string())
        }
        Ok(Message::Ack(_)) => {
            LineOutcome::Invalid("unexpected ACK line on field link input".to_string())
        }
        Err(error) => LineOutcome::Invalid(error.to_string()),
    }
}

/// Encodes one desired configuration as the output line `CONFIG <hex>\r\n`.
///
/// # Errors
///
/// Returns [`UartLineError`] when the message cannot be encoded into a
/// field-link line.
pub fn encode_config_line(desired: &ReportingConfig) -> Result<Vec<u8>, UartLineError> {
    let mut buffer = [0u8; MAX_UART_LINE_BYTES];
    let message = Message::DesiredConfig(*desired);
    encode_uart_line(&message, &mut buffer).map(<[u8]>::to_vec)
}

/// Starts the field-link input reader thread and returns the event stream.
pub fn spawn_reader(path: PathBuf, log: Logger) -> mpsc::UnboundedReceiver<Inbound> {
    let (sender, receiver) = mpsc::unbounded_channel();
    thread::spawn(move || {
        reader_loop(&path, log.as_ref(), RECONNECT_DELAY, open_input, |event| {
            let _ = sender.send(event);
            ControlFlow::Continue(())
        });
    });
    receiver
}

/// Starts the field-link output writer thread and returns the line sender.
pub fn spawn_writer(path: PathBuf, log: Logger) -> std::sync::mpsc::Sender<Vec<u8>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        writer_loop(&path, log.as_ref(), RECONNECT_DELAY, open_output, || {
            receiver.recv().ok()
        });
    });
    sender
}

fn open_input(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).open(path)
}

fn open_output(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).open(path)
}

fn log_unavailable(path: &Path, reason: &str, retry: Duration, log: &(dyn Fn(&str) + Send + Sync)) {
    log(&format!(
        "Field link unavailable: {}: {reason}; retrying in {} ms",
        path.display(),
        retry.as_millis()
    ));
}

/// Reads lines from `path`, reconnecting after open failures and EOF until
/// `on_event` returns [`ControlFlow::Break`].
pub fn reader_loop<R, F>(
    path: &Path,
    log: &(dyn Fn(&str) + Send + Sync),
    retry: Duration,
    mut open: F,
    mut on_event: impl FnMut(Inbound) -> ControlFlow<()>,
) where
    R: Read,
    F: FnMut(&Path) -> io::Result<R>,
{
    let mut framer = LineFramer::new();
    loop {
        let mut input = match open(path) {
            Ok(input) => {
                log(&format!("Field link open {}", path.display()));
                input
            }
            Err(error) => {
                log_unavailable(path, &error.to_string(), retry, log);
                thread::sleep(retry);
                continue;
            }
        };
        framer.reset();
        let mut buffer = [0u8; 1024];
        loop {
            let read = match input.read(&mut buffer) {
                Ok(0) => {
                    log_unavailable(path, "end of file", retry, log);
                    break;
                }
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    log_unavailable(path, &error.to_string(), retry, log);
                    break;
                }
            };
            // Stamp when the bytes were read, not when the single gateway
            // loop gets to the event after a slow spool or uplink step.
            let received_at_ms = now_unix_ms();
            for framed in framer.push(&buffer[..read]) {
                let outcome = match framed {
                    FramedLine::Line(line) => decode_input_line(&line, received_at_ms),
                    FramedLine::TooLong(len) => {
                        LineOutcome::Invalid(UartLineError::LineTooLong(len).to_string())
                    }
                };
                match outcome {
                    LineOutcome::Inbound(event) => {
                        if on_event(event).is_break() {
                            return;
                        }
                    }
                    LineOutcome::Invalid(reason) => {
                        log(&format!("Ignoring invalid field-link line: {reason}"));
                    }
                }
            }
        }
        thread::sleep(retry);
    }
}

/// Writes `CONFIG` lines to `path`, reconnecting after open or write failures
/// until `next_line` returns `None`.
pub fn writer_loop<W, F, N>(
    path: &Path,
    log: &(dyn Fn(&str) + Send + Sync),
    retry: Duration,
    mut open: F,
    mut next_line: N,
) where
    W: Write,
    F: FnMut(&Path) -> io::Result<W>,
    N: FnMut() -> Option<Vec<u8>>,
{
    let mut output: Option<W> = None;
    let mut pending: Option<Vec<u8>> = None;
    loop {
        if output.is_none() {
            match open(path) {
                Ok(writer) => {
                    log(&format!("Field link open {}", path.display()));
                    output = Some(writer);
                }
                Err(error) => {
                    log_unavailable(path, &error.to_string(), retry, log);
                    thread::sleep(retry);
                    continue;
                }
            }
        }
        let line = match pending.take() {
            Some(line) => line,
            None => match next_line() {
                Some(line) => line,
                None => return,
            },
        };
        let Some(writer) = output.as_mut() else {
            unreachable!("field-link output is opened above");
        };
        if let Err(error) = writer.write_all(&line).and_then(|()| writer.flush()) {
            log_unavailable(path, &error.to_string(), retry, log);
            output = None;
            pending = Some(line);
            thread::sleep(retry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};
    use wire_protocol::{Ack, AckRecords, NodeId, Reading, RecordId};

    const GOLDEN_TELEMETRY_LINE: &[u8] =
        b"TELEMETRY 010002020202020202020202020202020202000000000000000000000000000000019c31\r\n";
    const GOLDEN_CONFIG_LINE: &[u8] = b"CONFIG 010102020202020202020202020202020202010a\r\n";
    const GOLDEN_APPLIED_LINE: &[u8] = b"APPLIED 010202020202020202020202020202020202010a\r\n";

    fn golden_config() -> ReportingConfig {
        ReportingConfig {
            node: NodeId([2; 16]),
            revision: std::num::NonZeroU32::MIN,
            interval_ms: std::num::NonZeroU32::new(10).unwrap(),
        }
    }

    fn recording_logger() -> (Logger, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let log: Logger = Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_string());
        });
        (log, lines)
    }

    type OpenScript = Arc<Mutex<VecDeque<io::Result<Cursor<Vec<u8>>>>>>;

    fn scripted_open(script: OpenScript) -> impl FnMut(&Path) -> io::Result<Cursor<Vec<u8>>> {
        move |_path: &Path| {
            script
                .lock()
                .unwrap()
                .pop_front()
                .expect("reader asked for more opens than scripted")
        }
    }

    #[test]
    fn framer_splits_lines_across_chunks() {
        let mut framer = LineFramer::new();
        assert_eq!(framer.push(b"TELEMETRY abc"), Vec::new());
        assert_eq!(
            framer.push(b"def\r\nCONFIG 01"),
            vec![FramedLine::Line(b"TELEMETRY abcdef\r\n".to_vec())]
        );
        assert_eq!(
            framer.push(b"02\r\n"),
            vec![FramedLine::Line(b"CONFIG 0102\r\n".to_vec())]
        );
    }

    #[test]
    fn framer_accepts_a_line_at_the_limit_and_reports_overlong_lines() {
        let mut at_limit = vec![b'a'; MAX_UART_LINE_BYTES - 2];
        at_limit.extend_from_slice(b"\r\n");
        let mut framer = LineFramer::new();
        assert_eq!(
            framer.push(&at_limit),
            vec![FramedLine::Line(at_limit.clone())]
        );

        let mut overlong = vec![b'a'; MAX_UART_LINE_BYTES + 10];
        overlong.extend_from_slice(b"\r\n");
        let expected_len = overlong.len();
        let mut framed = framer.push(&overlong);
        framed.extend(framer.push(GOLDEN_TELEMETRY_LINE));
        assert_eq!(
            framed,
            vec![
                FramedLine::TooLong(expected_len),
                FramedLine::Line(GOLDEN_TELEMETRY_LINE.to_vec()),
            ]
        );
    }

    #[test]
    fn framer_reset_discards_a_partial_line() {
        let mut framer = LineFramer::new();
        assert_eq!(framer.push(b"TELEMETRY partial"), Vec::new());
        framer.reset();
        assert_eq!(
            framer.push(GOLDEN_TELEMETRY_LINE),
            vec![FramedLine::Line(GOLDEN_TELEMETRY_LINE.to_vec())]
        );
    }

    #[test]
    fn decodes_golden_telemetry_line_into_its_wire_frame() {
        let LineOutcome::Inbound(Inbound::Telemetry {
            frame,
            received_at_ms,
        }) = decode_input_line(GOLDEN_TELEMETRY_LINE, 1_700_000_000_123)
        else {
            panic!("golden telemetry line should decode to telemetry");
        };
        let reading = Reading {
            node: NodeId([2; 16]),
            record: RecordId(1_u128.to_be_bytes()),
            temperature_centi_c: 3150,
        };
        let mut buffer = [0u8; 64];
        let expected = encode(&Message::Telemetry(reading), &mut buffer)
            .unwrap()
            .to_vec();
        assert_eq!(frame, expected);
        assert_eq!(received_at_ms, 1_700_000_000_123);
    }

    #[test]
    fn decodes_golden_applied_line_into_applied_config() {
        assert_eq!(
            decode_input_line(GOLDEN_APPLIED_LINE, 1),
            LineOutcome::Inbound(Inbound::AppliedConfig(golden_config()))
        );
    }

    #[test]
    fn rejects_invalid_and_unexpected_lines_with_reasons() {
        assert_eq!(
            decode_input_line(b"bogus\r\n", 1),
            LineOutcome::Invalid("unknown UART line kind".to_string())
        );
        assert_eq!(
            decode_input_line(b"TELEMETRY 0100\n", 1),
            LineOutcome::Invalid("UART line does not end with \\r\\n".to_string())
        );
        assert_eq!(
            decode_input_line(GOLDEN_CONFIG_LINE, 1),
            LineOutcome::Invalid("unexpected CONFIG line on field link input".to_string())
        );

        let mut ack_buffer = [0u8; 128];
        let ack = Message::Ack(Ack {
            node: NodeId([1; 16]),
            records: AckRecords::from_slice(&[RecordId([1; 16])]).unwrap(),
        });
        let line = encode_uart_line(&ack, &mut ack_buffer).unwrap();
        assert_eq!(
            decode_input_line(line, 1),
            LineOutcome::Invalid("unexpected ACK line on field link input".to_string())
        );
    }

    #[test]
    fn encodes_desired_config_as_the_golden_config_line() {
        assert_eq!(
            encode_config_line(&golden_config()).unwrap(),
            GOLDEN_CONFIG_LINE
        );
    }

    #[test]
    fn reader_logs_and_drops_invalid_and_overlong_lines() {
        let (log, lines) = recording_logger();
        let mut overlong = vec![b'a'; MAX_UART_LINE_BYTES + 10];
        overlong.extend_from_slice(b"\r\n");
        let mut input = b"bogus\r\n".to_vec();
        input.extend_from_slice(&overlong);
        input.extend_from_slice(GOLDEN_TELEMETRY_LINE);
        let script = Arc::new(Mutex::new(VecDeque::from([Ok(Cursor::new(input))])));
        let mut events = Vec::new();
        reader_loop(
            Path::new("/dev/field-link"),
            log.as_ref(),
            Duration::from_millis(1),
            scripted_open(script),
            |event| {
                events.push(event);
                ControlFlow::Break(())
            },
        );
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Inbound::Telemetry { .. }));
        let Inbound::Telemetry { received_at_ms, .. } = &events[0] else {
            unreachable!("checked above");
        };
        assert!(*received_at_ms > 0);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 3, "lines were: {lines:?}");
        assert_eq!(lines[0], "Field link open /dev/field-link");
        assert_eq!(
            lines[1],
            "Ignoring invalid field-link line: unknown UART line kind"
        );
        assert_eq!(
            lines[2],
            format!(
                "Ignoring invalid field-link line: {}",
                UartLineError::LineTooLong(overlong.len())
            )
        );
    }

    #[test]
    fn reader_reconnects_after_open_failure_and_eof() {
        let (log, lines) = recording_logger();
        let script = Arc::new(Mutex::new(VecDeque::from([
            Err(io::Error::new(io::ErrorKind::NotFound, "no such device")),
            Ok(Cursor::new(GOLDEN_TELEMETRY_LINE.to_vec())),
            Ok(Cursor::new(GOLDEN_APPLIED_LINE.to_vec())),
        ])));
        let mut events = Vec::new();
        reader_loop(
            Path::new("/dev/field-link"),
            log.as_ref(),
            Duration::from_millis(1),
            scripted_open(script),
            |event| {
                events.push(event);
                if events.len() == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        );
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Inbound::Telemetry { .. }));
        assert_eq!(events[1], Inbound::AppliedConfig(golden_config()));
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                "Field link unavailable: /dev/field-link: no such device; retrying in 1 ms"
                    .to_string(),
                "Field link open /dev/field-link".to_string(),
                "Field link unavailable: /dev/field-link: end of file; retrying in 1 ms"
                    .to_string(),
                "Field link open /dev/field-link".to_string(),
            ]
        );
    }

    #[test]
    fn reader_logs_the_500_ms_reconnect_delay() {
        let (log, lines) = recording_logger();
        let script = Arc::new(Mutex::new(VecDeque::from([
            Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
            Ok(Cursor::new(GOLDEN_TELEMETRY_LINE.to_vec())),
        ])));
        reader_loop(
            Path::new("/dev/field-link"),
            log.as_ref(),
            RECONNECT_DELAY,
            scripted_open(script),
            |_| ControlFlow::Break(()),
        );
        let lines = lines.lock().unwrap();
        assert_eq!(
            lines[0],
            "Field link unavailable: /dev/field-link: missing; retrying in 500 ms"
        );
        assert_eq!(lines[1], "Field link open /dev/field-link");
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct SwitchWriter {
        fail: bool,
        sink: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for SwitchWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
            }
            self.sink.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writer_writes_the_encoded_config_line_to_the_output() {
        let (log, lines) = recording_logger();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer_sink = Arc::clone(&sink);
        let mut queued = VecDeque::from([GOLDEN_CONFIG_LINE.to_vec()]);
        writer_loop(
            Path::new("/dev/field-link-out"),
            log.as_ref(),
            Duration::from_millis(1),
            move |_path| Ok(SharedWriter(Arc::clone(&writer_sink))),
            move || queued.pop_front(),
        );
        assert_eq!(*sink.lock().unwrap(), GOLDEN_CONFIG_LINE);
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Field link open /dev/field-link-out".to_string()]
        );
    }

    #[test]
    fn writer_retries_open_and_write_failures_then_delivers_the_line() {
        let (log, lines) = recording_logger();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let sink_for_open = Arc::clone(&sink);
        let mut opens = VecDeque::from([
            Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
            Ok(true),
            Ok(false),
        ]);
        let mut queued = VecDeque::from([GOLDEN_CONFIG_LINE.to_vec()]);
        writer_loop(
            Path::new("/dev/field-link-out"),
            log.as_ref(),
            Duration::from_millis(1),
            move |_path| match opens.pop_front().expect("scripted open") {
                Ok(fail) => Ok(SwitchWriter {
                    fail,
                    sink: Arc::clone(&sink_for_open),
                }),
                Err(error) => Err(error),
            },
            move || queued.pop_front(),
        );
        assert_eq!(*sink.lock().unwrap(), GOLDEN_CONFIG_LINE);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                "Field link unavailable: /dev/field-link-out: missing; retrying in 1 ms"
                    .to_string(),
                "Field link open /dev/field-link-out".to_string(),
                "Field link unavailable: /dev/field-link-out: broken pipe; retrying in 1 ms"
                    .to_string(),
                "Field link open /dev/field-link-out".to_string(),
            ]
        );
    }
}
