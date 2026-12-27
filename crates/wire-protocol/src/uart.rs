//! Line-delimited ASCII hex framing for the UART field link.
//!
//! Each line is `<KIND> <hex-payload>\r\n`, where the payload is the Postcard
//! wire frame produced by [`encode`](crate::encode). `TELEMETRY`, `CONFIG`, and
//! `APPLIED` carry version-1 messages decoded with [`decode`](crate::decode);
//! the reserved `ACK` kind carries the version-2 [`Message::Ack`] decoded with
//! [`decode_v2`](crate::decode_v2).

use core::fmt;

use crate::{Message, WireError, decode, decode_v2, encode};

/// Maximum length in bytes of one UART field-link line, including the
/// trailing `\r\n`.
pub const MAX_UART_LINE_BYTES: usize = 600;

/// Largest payload that can fit in a line of [`MAX_UART_LINE_BYTES`].
const MAX_PAYLOAD_BYTES: usize = (MAX_UART_LINE_BYTES - 2) / 2;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Line kinds of the UART field-link protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Telemetry,
    Config,
    Applied,
    Ack,
}

impl LineKind {
    /// Exact uppercase kind followed by the single separating space.
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Telemetry => b"TELEMETRY ",
            Self::Config => b"CONFIG ",
            Self::Applied => b"APPLIED ",
            Self::Ack => b"ACK ",
        }
    }

    /// Kind that carries the given message variant.
    fn of(message: &Message) -> Self {
        match message {
            Message::Telemetry(_) => Self::Telemetry,
            Message::DesiredConfig(_) => Self::Config,
            Message::AppliedConfig(_) => Self::Applied,
            Message::Ack(_) => Self::Ack,
        }
    }
}

/// An error encoding or decoding a UART field-link line.
#[derive(Debug, PartialEq, Eq)]
pub enum UartLineError {
    /// The line does not end with `\r\n`.
    MissingLineEnding,
    /// The line is longer than [`MAX_UART_LINE_BYTES`].
    LineTooLong(usize),
    /// The line does not start with one of the exact uppercase kinds followed
    /// by a space.
    UnknownKind,
    /// The payload contains an odd number of hex digits.
    OddHexLength(usize),
    /// The payload contains a byte that is not an ASCII hex digit.
    InvalidHexDigit(u8),
    /// The line kind does not match the decoded message variant.
    KindMismatch,
    /// The supplied buffer cannot hold the encoded line.
    BufferTooSmall(usize),
    /// The payload failed to decode as a wire message.
    Wire(WireError),
}

impl fmt::Display for UartLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingLineEnding => f.write_str("UART line does not end with \\r\\n"),
            Self::LineTooLong(len) => {
                write!(
                    f,
                    "UART line is {len} bytes, limit is {MAX_UART_LINE_BYTES}"
                )
            }
            Self::UnknownKind => f.write_str("unknown UART line kind"),
            Self::OddHexLength(len) => write!(f, "UART payload has odd hex length: {len}"),
            Self::InvalidHexDigit(byte) => write!(f, "invalid hex digit: 0x{byte:02x}"),
            Self::KindMismatch => f.write_str("UART line kind does not match message variant"),
            Self::BufferTooSmall(needed) => write!(f, "UART line needs {needed} bytes"),
            Self::Wire(error) => write!(f, "UART payload: {error}"),
        }
    }
}

impl core::error::Error for UartLineError {}

/// Encode a message as one UART field-link line.
///
/// The line is `<KIND> <hex-payload>\r\n` with lowercase hex. Version-1
/// messages are emitted with [`encode`]; [`Message::Ack`] is emitted as a
/// version-2 frame.
///
/// # Errors
///
/// Returns [`UartLineError::Wire`] if the message cannot be encoded, or
/// [`UartLineError::BufferTooSmall`] when `buffer` cannot hold the full line.
pub fn encode_uart_line<'a>(
    message: &Message,
    buffer: &'a mut [u8],
) -> Result<&'a [u8], UartLineError> {
    let prefix = LineKind::of(message).prefix();
    let mut payload_buffer = [0u8; MAX_PAYLOAD_BYTES];
    let payload = encode(message, &mut payload_buffer).map_err(UartLineError::Wire)?;
    let line_len = prefix.len() + payload.len() * 2 + 2;
    if line_len > MAX_UART_LINE_BYTES {
        return Err(UartLineError::LineTooLong(line_len));
    }
    if buffer.len() < line_len {
        return Err(UartLineError::BufferTooSmall(line_len));
    }

    buffer[..prefix.len()].copy_from_slice(prefix);
    let hex = &mut buffer[prefix.len()..prefix.len() + payload.len() * 2];
    for (byte, pair) in payload.iter().zip(hex.as_chunks_mut::<2>().0) {
        pair[0] = HEX_DIGITS[usize::from(byte >> 4)];
        pair[1] = HEX_DIGITS[usize::from(byte & 0x0f)];
    }
    buffer[line_len - 2] = b'\r';
    buffer[line_len - 1] = b'\n';
    Ok(&buffer[..line_len])
}

/// Decode exactly one UART field-link line.
///
/// The line must include its trailing `\r\n` and be at most
/// [`MAX_UART_LINE_BYTES`] bytes. Kinds are exact uppercase; hex digits may be
/// lowercase or uppercase.
///
/// # Errors
///
/// Rejects overlong lines, lines missing `\r\n`, unknown kinds, odd-length or
/// non-hex payloads, a decoded variant that does not match the kind, and
/// payloads with trailing bytes.
pub fn decode_uart_line(line: &[u8]) -> Result<Message, UartLineError> {
    if line.len() > MAX_UART_LINE_BYTES {
        return Err(UartLineError::LineTooLong(line.len()));
    }
    let body = line
        .strip_suffix(b"\r\n".as_slice())
        .ok_or(UartLineError::MissingLineEnding)?;
    let (kind, hex) = parse_kind(body)?;
    if !hex.len().is_multiple_of(2) {
        return Err(UartLineError::OddHexLength(hex.len()));
    }

    let payload_len = hex.len() / 2;
    let mut payload = [0u8; MAX_PAYLOAD_BYTES];
    for (index, pair) in hex.as_chunks::<2>().0.iter().enumerate() {
        let high = hex_nibble(pair[0]).ok_or(UartLineError::InvalidHexDigit(pair[0]))?;
        let low = hex_nibble(pair[1]).ok_or(UartLineError::InvalidHexDigit(pair[1]))?;
        payload[index] = (high << 4) | low;
    }

    let message = match kind {
        LineKind::Telemetry | LineKind::Config | LineKind::Applied => {
            decode(&payload[..payload_len]).map_err(UartLineError::Wire)?
        }
        LineKind::Ack => decode_v2(&payload[..payload_len]).map_err(UartLineError::Wire)?,
    };
    if LineKind::of(&message) != kind {
        return Err(UartLineError::KindMismatch);
    }
    Ok(message)
}

fn parse_kind(body: &[u8]) -> Result<(LineKind, &[u8]), UartLineError> {
    for kind in [
        LineKind::Telemetry,
        LineKind::Config,
        LineKind::Applied,
        LineKind::Ack,
    ] {
        if let Some(hex) = body.strip_prefix(kind.prefix()) {
            return Ok((kind, hex));
        }
    }
    Err(UartLineError::UnknownKind)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Ack, AckRecords, MAX_ACK_RECORDS, NodeId, Reading, RecordId, ReportingConfig, VERSION,
        VERSION_V2,
    };
    use core::num::NonZeroU32;

    const GOLDEN_TELEMETRY_LINE: &[u8] =
        b"TELEMETRY 010002020202020202020202020202020202000000000000000000000000000000019c31\r\n";
    const GOLDEN_CONFIG_LINE: &[u8] = b"CONFIG 010102020202020202020202020202020202010a\r\n";
    const GOLDEN_APPLIED_LINE: &[u8] = b"APPLIED 010202020202020202020202020202020202010a\r\n";

    fn golden_telemetry() -> Message {
        Message::Telemetry(Reading {
            node: NodeId([2; 16]),
            record: RecordId(1_u128.to_be_bytes()),
            temperature_centi_c: 3150,
        })
    }

    fn golden_config() -> ReportingConfig {
        ReportingConfig {
            node: NodeId([2; 16]),
            revision: NonZeroU32::MIN,
            interval_ms: NonZeroU32::new(10).unwrap(),
        }
    }

    fn max_ack() -> Message {
        let mut records = [RecordId([0; 16]); MAX_ACK_RECORDS];
        for (index, record) in records.iter_mut().enumerate() {
            *record = RecordId([0xa0 + index as u8; 16]);
        }
        Message::Ack(Ack {
            node: NodeId([1; 16]),
            records: AckRecords::from_slice(&records).unwrap(),
        })
    }

    fn uppercase_hex<'a>(line: &[u8], buffer: &'a mut [u8]) -> &'a [u8] {
        assert!(line.len() <= buffer.len());
        buffer[..line.len()].copy_from_slice(line);
        for byte in &mut buffer[..line.len()] {
            if matches!(*byte, b'a'..=b'f') {
                *byte -= b'a' - b'A';
            }
        }
        &buffer[..line.len()]
    }

    #[test]
    fn golden_telemetry_line_round_trips() {
        let message = golden_telemetry();
        let mut buffer = [0u8; MAX_UART_LINE_BYTES];
        let line = encode_uart_line(&message, &mut buffer).unwrap();
        assert_eq!(line, GOLDEN_TELEMETRY_LINE);
        assert_eq!(decode_uart_line(line), Ok(message));
    }

    #[test]
    fn golden_config_and_applied_lines_round_trip() {
        let config = golden_config();
        let mut buffer = [0u8; MAX_UART_LINE_BYTES];

        let desired = Message::DesiredConfig(config);
        let line = encode_uart_line(&desired, &mut buffer).unwrap();
        assert_eq!(line, GOLDEN_CONFIG_LINE);
        assert_eq!(decode_uart_line(line), Ok(desired));

        let applied = Message::AppliedConfig(config);
        let line = encode_uart_line(&applied, &mut buffer).unwrap();
        assert_eq!(line, GOLDEN_APPLIED_LINE);
        assert_eq!(decode_uart_line(line), Ok(applied));
    }

    #[test]
    fn sixteen_record_ack_line_round_trips_with_lowercase_hex() {
        let message = max_ack();
        let mut buffer = [0u8; MAX_UART_LINE_BYTES];
        let line = encode_uart_line(&message, &mut buffer).unwrap();

        assert_eq!(line.len(), 556);
        assert!(line.len() <= MAX_UART_LINE_BYTES);
        assert!(line.starts_with(b"ACK 02030101010101010101010101010101010110"));
        assert!(line.ends_with(b"\r\n"));
        let hex = &line[b"ACK ".len()..line.len() - 2];
        assert!(hex.iter().any(|&byte| matches!(byte, b'a'..=b'f')));
        assert!(!hex.iter().any(|&byte| matches!(byte, b'A'..=b'F')));
        assert_eq!(decode_uart_line(line), Ok(message));
    }

    #[test]
    fn accepts_uppercase_hex_digits() {
        let message = golden_telemetry();
        let mut buffer = [0u8; MAX_UART_LINE_BYTES];
        let uppercase = uppercase_hex(GOLDEN_TELEMETRY_LINE, &mut buffer);
        assert_eq!(decode_uart_line(uppercase), Ok(message));

        let config = golden_config();
        let uppercase = uppercase_hex(GOLDEN_CONFIG_LINE, &mut buffer);
        assert_eq!(
            decode_uart_line(uppercase),
            Ok(Message::DesiredConfig(config))
        );

        let uppercase = uppercase_hex(GOLDEN_APPLIED_LINE, &mut buffer);
        assert_eq!(
            decode_uart_line(uppercase),
            Ok(Message::AppliedConfig(config))
        );

        let ack = max_ack();
        let mut ack_buffer = [0u8; MAX_UART_LINE_BYTES];
        let ack_line = encode_uart_line(&ack, &mut ack_buffer).unwrap();
        let mut uppercase_buffer = [0u8; MAX_UART_LINE_BYTES];
        let uppercase = uppercase_hex(ack_line, &mut uppercase_buffer);
        assert_eq!(decode_uart_line(uppercase), Ok(ack));
    }

    #[test]
    fn rejects_unknown_and_mis_cased_kinds() {
        for line in [
            &b"STATUS 0100\r\n"[..],
            &b"telemetry 0100\r\n"[..],
            &b"Telemetry 0100\r\n"[..],
            &b"CONFIG\t0100\r\n"[..],
            &b"TELEMETRY\r\n"[..],
            &b"\r\n"[..],
        ] {
            assert_eq!(
                decode_uart_line(line),
                Err(UartLineError::UnknownKind),
                "line {line:?}"
            );
        }
    }

    #[test]
    fn rejects_odd_length_and_non_hex_payloads() {
        assert_eq!(
            decode_uart_line(b"TELEMETRY 010\r\n"),
            Err(UartLineError::OddHexLength(3))
        );
        assert_eq!(
            decode_uart_line(b"CONFIG 010102020202020202020202020202020202010a0\r\n"),
            Err(UartLineError::OddHexLength(41))
        );
        assert_eq!(
            decode_uart_line(b"TELEMETRY 0g\r\n"),
            Err(UartLineError::InvalidHexDigit(b'g'))
        );
        assert_eq!(
            decode_uart_line(b"TELEMETRY 0x0102\r\n"),
            Err(UartLineError::InvalidHexDigit(b'x'))
        );
        assert_eq!(
            decode_uart_line(b"TELEMETRY 01 0\r\n"),
            Err(UartLineError::InvalidHexDigit(b' '))
        );
        assert_eq!(
            decode_uart_line(b"TELEMETRY \r\n"),
            Err(UartLineError::Wire(WireError::MissingVersion))
        );
        assert!(matches!(
            decode_uart_line(b"TELEMETRY 01\r\n"),
            Err(UartLineError::Wire(WireError::Codec(_)))
        ));
    }

    #[test]
    fn rejects_lines_missing_crlf() {
        let golden = GOLDEN_TELEMETRY_LINE;
        assert_eq!(
            decode_uart_line(&golden[..golden.len() - 2]),
            Err(UartLineError::MissingLineEnding)
        );
        assert_eq!(
            decode_uart_line(&golden[..golden.len() - 1]),
            Err(UartLineError::MissingLineEnding)
        );
        assert_eq!(
            decode_uart_line(b"TELEMETRY 0100\n"),
            Err(UartLineError::MissingLineEnding)
        );
        assert_eq!(
            decode_uart_line(b"TELEMETRY 0100\r"),
            Err(UartLineError::MissingLineEnding)
        );
        assert_eq!(decode_uart_line(b""), Err(UartLineError::MissingLineEnding));
    }

    #[test]
    fn enforces_max_uart_line_bytes() {
        assert_eq!(MAX_UART_LINE_BYTES, 600);

        let mut at_limit = [b'0'; MAX_UART_LINE_BYTES];
        at_limit[..b"TELEMETRY ".len()].copy_from_slice(b"TELEMETRY ");
        at_limit[MAX_UART_LINE_BYTES - 2] = b'\r';
        at_limit[MAX_UART_LINE_BYTES - 1] = b'\n';
        assert_eq!(
            decode_uart_line(&at_limit),
            Err(UartLineError::Wire(WireError::UnsupportedVersion(0)))
        );

        let mut overlong = [b'0'; MAX_UART_LINE_BYTES + 1];
        overlong[..b"TELEMETRY ".len()].copy_from_slice(b"TELEMETRY ");
        overlong[MAX_UART_LINE_BYTES - 1] = b'\r';
        overlong[MAX_UART_LINE_BYTES] = b'\n';
        assert_eq!(
            decode_uart_line(&overlong),
            Err(UartLineError::LineTooLong(MAX_UART_LINE_BYTES + 1))
        );
    }

    #[test]
    fn encode_requires_room_for_the_whole_line() {
        let message = golden_telemetry();
        let mut short = [0u8; GOLDEN_TELEMETRY_LINE.len() - 1];
        assert_eq!(
            encode_uart_line(&message, &mut short),
            Err(UartLineError::BufferTooSmall(GOLDEN_TELEMETRY_LINE.len()))
        );
        let mut exact = [0u8; GOLDEN_TELEMETRY_LINE.len()];
        assert_eq!(
            encode_uart_line(&message, &mut exact),
            Ok(GOLDEN_TELEMETRY_LINE)
        );
    }

    #[test]
    fn rejects_kind_variant_mismatch() {
        assert_eq!(
            decode_uart_line(b"TELEMETRY 010102020202020202020202020202020202010a\r\n"),
            Err(UartLineError::KindMismatch)
        );
        assert_eq!(
            decode_uart_line(
                b"CONFIG 010002020202020202020202020202020202000000000000000000000000000000019c31\r\n"
            ),
            Err(UartLineError::KindMismatch)
        );
        assert_eq!(
            decode_uart_line(b"APPLIED 010102020202020202020202020202020202010a\r\n"),
            Err(UartLineError::KindMismatch)
        );
        assert_eq!(
            decode_uart_line(b"CONFIG 010202020202020202020202020202020202010a\r\n"),
            Err(UartLineError::KindMismatch)
        );

        let ack = max_ack();
        let mut ack_buffer = [0u8; MAX_UART_LINE_BYTES];
        let ack_line = encode_uart_line(&ack, &mut ack_buffer).unwrap();
        let mut telemetry_framed = [0u8; MAX_UART_LINE_BYTES];
        telemetry_framed[..b"TELEMETRY ".len()].copy_from_slice(b"TELEMETRY ");
        let framed_len = b"TELEMETRY ".len() + ack_line.len() - b"ACK ".len();
        telemetry_framed[b"TELEMETRY ".len()..framed_len]
            .copy_from_slice(&ack_line[b"ACK ".len()..]);
        assert_eq!(
            decode_uart_line(&telemetry_framed[..framed_len]),
            Err(UartLineError::Wire(WireError::UnsupportedVersion(
                VERSION_V2
            )))
        );

        let mut ack_framed = [0u8; MAX_UART_LINE_BYTES];
        ack_framed[..b"ACK ".len()].copy_from_slice(b"ACK ");
        let framed_len = b"ACK ".len() + GOLDEN_TELEMETRY_LINE.len() - b"TELEMETRY ".len();
        ack_framed[b"ACK ".len()..framed_len]
            .copy_from_slice(&GOLDEN_TELEMETRY_LINE[b"TELEMETRY ".len()..]);
        assert_eq!(
            decode_uart_line(&ack_framed[..framed_len]),
            Err(UartLineError::Wire(WireError::UnsupportedVersion(VERSION)))
        );
    }

    #[test]
    fn rejects_payloads_with_trailing_bytes() {
        assert_eq!(
            decode_uart_line(
                b"TELEMETRY 010002020202020202020202020202020202000000000000000000000000000000019c3100\r\n"
            ),
            Err(UartLineError::Wire(WireError::TrailingBytes))
        );
        assert_eq!(
            decode_uart_line(b"CONFIG 010102020202020202020202020202020202010a00\r\n"),
            Err(UartLineError::Wire(WireError::TrailingBytes))
        );

        let ack = max_ack();
        let mut ack_buffer = [0u8; MAX_UART_LINE_BYTES];
        let ack_line = encode_uart_line(&ack, &mut ack_buffer).unwrap();
        let mut extended = [0u8; MAX_UART_LINE_BYTES];
        let body_len = ack_line.len() - 2;
        extended[..body_len].copy_from_slice(&ack_line[..body_len]);
        extended[body_len..body_len + 2].copy_from_slice(b"00");
        extended[body_len + 2..body_len + 4].copy_from_slice(b"\r\n");
        assert_eq!(
            decode_uart_line(&extended[..body_len + 4]),
            Err(UartLineError::Wire(WireError::TrailingBytes))
        );
    }

    #[test]
    fn rejects_more_than_one_message_per_line() {
        let mut two = [0u8; 2 * GOLDEN_TELEMETRY_LINE.len()];
        two[..GOLDEN_TELEMETRY_LINE.len()].copy_from_slice(GOLDEN_TELEMETRY_LINE);
        two[GOLDEN_TELEMETRY_LINE.len()..].copy_from_slice(GOLDEN_TELEMETRY_LINE);
        assert_eq!(
            decode_uart_line(&two),
            Err(UartLineError::InvalidHexDigit(b'\r'))
        );
    }
}
