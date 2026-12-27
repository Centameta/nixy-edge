//! Allocation-free Postcard messages for the first nixy-edge bench deployment.
//!
//! The first byte is the wire version. Zenoh already provides message boundaries,
//! so this format does not add stream framing.
//!
//! Version 1 carries [`Message::Telemetry`], [`Message::DesiredConfig`], and
//! [`Message::AppliedConfig`]. Version 2 adds [`Message::Ack`]; a version-1
//! decoder rejects version-2 frames with [`WireError::UnsupportedVersion`].
//!
//! The UART field link wraps the same Postcard frames in line-delimited ASCII
//! hex frames; see [`encode_uart_line`] and [`decode_uart_line`]. Batched
//! queries concatenate version-1 frames in one payload; [`decode_prefix`]
//! splits one frame from the front of a slice without allocating.
#![no_std]

use core::{fmt, num::NonZeroU32};
use serde::de::{self, SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize};

mod uart;

pub use uart::{MAX_UART_LINE_BYTES, UartLineError, decode_uart_line, encode_uart_line};

/// Wire version emitted by [`encode`] for version-1 messages.
pub const VERSION: u8 = 1;

/// Wire version emitted by [`encode`] for [`Message::Ack`].
pub const VERSION_V2: u8 = 2;

/// Maximum number of record IDs carried by one [`Ack`].
pub const MAX_ACK_RECORDS: usize = 16;

/// Provisioned identity of the originating or target node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeId(pub [u8; 16]);

/// Identity assigned once at the source and retained across replay and forwarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordId(pub [u8; 16]);

/// A simulated temperature reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    /// Originating node, not its forwarding gateway.
    pub node: NodeId,
    /// Key used with the node ID to deduplicate delivery.
    pub record: RecordId,
    /// Temperature in hundredths of a degree Celsius.
    pub temperature_centi_c: i16,
}

/// Desired reporting configuration or the configuration confirmed by the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportingConfig {
    /// Target or confirming node.
    pub node: NodeId,
    /// Positive revision number assigned by the configuration authority.
    pub revision: NonZeroU32,
    /// Positive reporting interval in milliseconds.
    pub interval_ms: NonZeroU32,
}

/// Fixed-capacity list of record IDs carried by an [`Ack`].
///
/// Entries are stored inline, so encoding and decoding never allocate. The wire
/// form is a Postcard sequence: a varint length followed by that many 16-byte
/// record IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckRecords {
    records: [RecordId; MAX_ACK_RECORDS],
    len: u8,
}

/// Error returned when an [`AckRecords`] list would exceed [`MAX_ACK_RECORDS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckRecordsFull;

impl fmt::Display for AckRecordsFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ack carries more than {MAX_ACK_RECORDS} record ids")
    }
}

impl core::error::Error for AckRecordsFull {}

impl AckRecords {
    /// Creates an empty record list.
    pub const fn new() -> Self {
        Self {
            records: [RecordId([0; 16]); MAX_ACK_RECORDS],
            len: 0,
        }
    }

    /// Number of record IDs in the list.
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns `true` when the list contains no record IDs.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the stored record IDs in wire order.
    pub fn as_slice(&self) -> &[RecordId] {
        &self.records[..self.len as usize]
    }

    /// Appends a record ID, failing when the list is already at capacity.
    pub fn push(&mut self, record: RecordId) -> Result<(), AckRecordsFull> {
        let index = self.len as usize;
        if index >= MAX_ACK_RECORDS {
            return Err(AckRecordsFull);
        }
        self.records[index] = record;
        self.len += 1;
        Ok(())
    }

    /// Builds a list from a slice, rejecting more than [`MAX_ACK_RECORDS`] entries.
    pub fn from_slice(records: &[RecordId]) -> Result<Self, AckRecordsFull> {
        if records.len() > MAX_ACK_RECORDS {
            return Err(AckRecordsFull);
        }
        let mut list = Self::new();
        for &record in records {
            list.push(record)?;
        }
        Ok(list)
    }
}

impl Default for AckRecords {
    fn default() -> Self {
        Self::new()
    }
}

impl Serialize for AckRecords {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for record in self.as_slice() {
            sequence.serialize_element(record)?;
        }
        sequence.end()
    }
}

impl<'de> Deserialize<'de> for AckRecords {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct AckRecordsVisitor;

        impl<'de> Visitor<'de> for AckRecordsVisitor {
            type Value = AckRecords;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "at most {MAX_ACK_RECORDS} record ids")
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                if let Some(length) = sequence.size_hint()
                    && length > MAX_ACK_RECORDS
                {
                    return Err(de::Error::invalid_length(length, &self));
                }
                let mut records = AckRecords::new();
                while let Some(record) = sequence.next_element::<RecordId>()? {
                    records
                        .push(record)
                        .map_err(|_| de::Error::invalid_length(MAX_ACK_RECORDS + 1, &self))?;
                }
                Ok(records)
            }
        }

        deserializer.deserialize_seq(AckRecordsVisitor)
    }
}

/// Acknowledgment that a node's records were durably committed.
///
/// This payload is only valid under [`VERSION_V2`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    /// Node whose records were committed.
    pub node: NodeId,
    /// Committed record IDs, in the order supplied by the node.
    pub records: AckRecords,
}

/// Stable message variants, in wire order.
///
/// `Telemetry`, `DesiredConfig`, and `AppliedConfig` are version-1 variants.
/// `Ack` is appended as variant 3 and is encoded under [`VERSION_V2`].
///
/// `Ack` carries up to [`MAX_ACK_RECORDS`] record IDs inline (273 bytes), so
/// the enum is large; this crate is `no_std` and allocation-free, so the
/// variant cannot be boxed and the size difference is accepted deliberately.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    /// A sample generated by a node.
    Telemetry(Reading),
    /// A request to apply a specific configuration revision.
    DesiredConfig(ReportingConfig),
    /// Confirmation emitted by the target node after applying the configuration.
    AppliedConfig(ReportingConfig),
    /// Acknowledgment that the listed records were committed (version 2).
    Ack(Ack),
}

/// A wire encoding or decoding error.
#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    /// No version byte was supplied.
    MissingVersion,
    /// The version is not supported.
    UnsupportedVersion(u8),
    /// A frame carried a message variant that requires a newer wire version.
    UnsupportedVariant,
    /// A valid message was followed by extra bytes.
    TrailingBytes,
    /// Serialization or deserialization failed.
    Codec(postcard::Error),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingVersion => f.write_str("missing wire version"),
            Self::UnsupportedVersion(version) => write!(f, "unsupported wire version: {version}"),
            Self::UnsupportedVariant => f.write_str("unsupported message variant for this version"),
            Self::TrailingBytes => f.write_str("trailing bytes in wire message"),
            Self::Codec(error) => write!(f, "wire codec: {error}"),
        }
    }
}

impl core::error::Error for WireError {}

fn version_of(message: &Message) -> u8 {
    match message {
        Message::Ack(_) => VERSION_V2,
        Message::Telemetry(_) | Message::DesiredConfig(_) | Message::AppliedConfig(_) => VERSION,
    }
}

/// Encode a versioned message into a caller-owned buffer.
///
/// Version-1 variants are emitted under [`VERSION`]; [`Message::Ack`] is
/// emitted under [`VERSION_V2`].
///
/// # Errors
///
/// Returns a codec error if the supplied buffer cannot hold the message.
pub fn encode<'a>(message: &Message, buffer: &'a mut [u8]) -> Result<&'a [u8], WireError> {
    postcard::to_slice(&(version_of(message), message), buffer)
        .map(|bytes| &*bytes)
        .map_err(WireError::Codec)
}

/// Decode one version-1 message from the front of a slice.
///
/// Returns the decoded message and the bytes that follow it. Those bytes may
/// hold more concatenated version-1 frames or trailing data; validating them
/// is the caller's job, so extra bytes are not an error here.
///
/// # Errors
///
/// Rejects missing or unsupported versions (including version-2 frames),
/// malformed or truncated messages, and version-2 variants.
pub fn decode_prefix(bytes: &[u8]) -> Result<(Message, &[u8]), WireError> {
    let (&version, body) = bytes.split_first().ok_or(WireError::MissingVersion)?;
    if version != VERSION {
        return Err(WireError::UnsupportedVersion(version));
    }

    let (message, remaining) = postcard::take_from_bytes(body).map_err(WireError::Codec)?;
    if matches!(message, Message::Ack(_)) {
        return Err(WireError::UnsupportedVariant);
    }
    Ok((message, remaining))
}

/// Decode exactly one version-1 message.
///
/// Version-2 frames (including [`Message::Ack`]) are rejected with
/// [`WireError::UnsupportedVersion`]; use [`decode_v2`] for them.
///
/// # Errors
///
/// Rejects missing or unsupported versions, malformed messages, version-2
/// variants, and trailing data.
pub fn decode(bytes: &[u8]) -> Result<Message, WireError> {
    let (message, remaining) = decode_prefix(bytes)?;
    if !remaining.is_empty() {
        return Err(WireError::TrailingBytes);
    }
    Ok(message)
}

/// Decode exactly one version-2 message.
///
/// Version-1 frames are rejected with [`WireError::UnsupportedVersion`].
///
/// # Errors
///
/// Rejects missing or unsupported versions, malformed messages, ack lists that
/// exceed [`MAX_ACK_RECORDS`], and trailing data.
pub fn decode_v2(bytes: &[u8]) -> Result<Message, WireError> {
    let (&version, body) = bytes.split_first().ok_or(WireError::MissingVersion)?;
    if version != VERSION_V2 {
        return Err(WireError::UnsupportedVersion(version));
    }

    let (message, remaining) = postcard::take_from_bytes(body).map_err(WireError::Codec)?;
    if !remaining.is_empty() {
        return Err(WireError::TrailingBytes);
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: NodeId = NodeId([1; 16]);
    const CONFIG: ReportingConfig = ReportingConfig {
        node: NODE,
        revision: NonZeroU32::MIN,
        interval_ms: NonZeroU32::new(5000).unwrap(),
    };

    #[test]
    fn golden_telemetry_packet_preserves_source_record_and_signed_value() {
        let expected = [
            1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
            2, 2, 2, 2, 2, 9,
        ];
        let message = Message::Telemetry(Reading {
            node: NODE,
            record: RecordId([2; 16]),
            temperature_centi_c: -5,
        });
        assert_eq!(encode(&message, &mut [0; 35]), Ok(expected.as_slice()));
        assert_eq!(decode(&expected), Ok(message));
    }

    #[test]
    fn desired_config_and_node_confirmation_are_not_interchangeable() {
        let golden_config = [
            1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 136, 39,
        ];
        let mut golden_applied = golden_config;
        golden_applied[1] = 2;
        let mut buffer = [0; 21];
        for (message, packet) in [
            (Message::DesiredConfig(CONFIG), golden_config),
            (Message::AppliedConfig(CONFIG), golden_applied),
        ] {
            assert_eq!(encode(&message, &mut buffer), Ok(packet.as_slice()));
            assert_eq!(decode(&packet), Ok(message));
        }
    }

    #[test]
    fn rejects_unknown_versions_malformed_config_and_extra_bytes() {
        assert_eq!(decode(&[]), Err(WireError::MissingVersion));
        assert_eq!(decode(&[2]), Err(WireError::UnsupportedVersion(2)));
        let mut buffer = [0; 22];
        assert_eq!(
            encode(&Message::DesiredConfig(CONFIG), &mut buffer)
                .unwrap()
                .len(),
            21
        );
        assert_eq!(decode(&buffer), Err(WireError::TrailingBytes));
        assert!(matches!(decode(&buffer[..20]), Err(WireError::Codec(_))));
        buffer[19] = 0;
        assert!(matches!(decode(&buffer[..20]), Err(WireError::Codec(_))));
    }

    const RECORD_A: RecordId = RecordId([2; 16]);
    const RECORD_B: RecordId = RecordId([3; 16]);
    const RECORD_C: RecordId = RecordId([4; 16]);

    fn ack(records: &[RecordId]) -> Message {
        Message::Ack(Ack {
            node: NODE,
            records: AckRecords::from_slice(records).unwrap(),
        })
    }

    #[test]
    fn ack_round_trips_with_zero_one_multiple_and_max_records() {
        let zero: [RecordId; 0] = [];
        let one = [RECORD_A];
        let many = [RECORD_A, RECORD_B, RECORD_C];
        let max = [RECORD_A; MAX_ACK_RECORDS];
        let mut buffer = [0; 1 + 1 + 16 + 1 + MAX_ACK_RECORDS * 16];

        for records in [&zero[..], &one[..], &many[..], &max[..]] {
            let message = ack(records);
            let encoded = encode(&message, &mut buffer).unwrap();
            assert_eq!(encoded.len(), 1 + 1 + 16 + 1 + records.len() * 16);
            assert_eq!(encoded[0], VERSION_V2);
            assert_eq!(decode_v2(encoded), Ok(message));
            assert_eq!(
                decode(encoded),
                Err(WireError::UnsupportedVersion(VERSION_V2))
            );
        }
    }

    #[test]
    fn golden_v2_ack_packet_layout() {
        let mut expected = [0u8; 35];
        expected[0] = VERSION_V2;
        expected[1] = 3;
        expected[2..18].fill(1);
        expected[18] = 1;
        expected[19..35].fill(2);

        let message = ack(&[RECORD_A]);
        assert_eq!(encode(&message, &mut [0; 35]), Ok(expected.as_slice()));
        assert_eq!(decode_v2(&expected), Ok(message));
        assert_eq!(
            decode(&expected),
            Err(WireError::UnsupportedVersion(VERSION_V2))
        );
    }

    #[test]
    fn rejects_truncated_oversized_and_v1_framed_ack_payloads() {
        let message = ack(&[RECORD_A]);
        let mut buffer = [0; 35];
        let encoded = encode(&message, &mut buffer).unwrap();

        for length in 0..encoded.len() {
            assert!(
                decode_v2(&encoded[..length]).is_err(),
                "truncated ack of length {length} must be rejected"
            );
        }
        assert!(matches!(decode_v2(&[VERSION_V2]), Err(WireError::Codec(_))));
        assert!(matches!(
            encode(&message, &mut [0; 34]),
            Err(WireError::Codec(_))
        ));

        let mut oversized = [0u8; 1 + 1 + 16 + 1 + (MAX_ACK_RECORDS + 1) * 16];
        oversized[0] = VERSION_V2;
        oversized[1] = 3;
        oversized[2..18].fill(1);
        oversized[18] = (MAX_ACK_RECORDS + 1) as u8;
        assert!(matches!(decode_v2(&oversized), Err(WireError::Codec(_))));

        let mut records = AckRecords::new();
        for _ in 0..MAX_ACK_RECORDS {
            records.push(RECORD_A).unwrap();
        }
        assert_eq!(records.push(RECORD_A), Err(AckRecordsFull));
        assert_eq!(
            AckRecords::from_slice(&[RECORD_A; MAX_ACK_RECORDS + 1]),
            Err(AckRecordsFull)
        );

        let mut extended = [0u8; 36];
        extended[..35].copy_from_slice(encoded);
        assert_eq!(decode_v2(&extended), Err(WireError::TrailingBytes));

        let mut v1_framed = [0u8; 35];
        v1_framed.copy_from_slice(encoded);
        v1_framed[0] = VERSION;
        assert_eq!(decode(&v1_framed), Err(WireError::UnsupportedVariant));

        assert_eq!(
            decode_v2(&[VERSION]),
            Err(WireError::UnsupportedVersion(VERSION))
        );
        assert_eq!(
            decode(&[VERSION_V2]),
            Err(WireError::UnsupportedVersion(VERSION_V2))
        );
    }

    fn telemetry_message(record_byte: u8, temperature_centi_c: i16) -> Message {
        Message::Telemetry(Reading {
            node: NODE,
            record: RecordId([record_byte; 16]),
            temperature_centi_c,
        })
    }

    #[test]
    fn decode_prefix_splits_one_two_and_sixteen_concatenated_frames() {
        let mut payload = [0u8; MAX_ACK_RECORDS * 64];
        let mut scratch = [0u8; 64];
        for count in [1usize, 2, MAX_ACK_RECORDS] {
            let mut expected = [telemetry_message(1, 0); MAX_ACK_RECORDS];
            let mut total = 0;
            for (index, slot) in expected.iter_mut().enumerate().take(count) {
                let message = telemetry_message(
                    u8::try_from(index + 1).unwrap(),
                    2_000 + i16::try_from(index).unwrap(),
                );
                *slot = message;
                let encoded = encode(&message, &mut scratch).unwrap();
                payload[total..total + encoded.len()].copy_from_slice(encoded);
                total += encoded.len();
            }

            let mut remaining = &payload[..total];
            let mut decoded = 0;
            while !remaining.is_empty() {
                let (message, rest) = decode_prefix(remaining).unwrap();
                assert_eq!(message, expected[decoded], "frame {decoded} of {count}");
                assert!(
                    rest.len() < remaining.len(),
                    "frame {decoded} of {count} must consume bytes"
                );
                decoded += 1;
                remaining = rest;
            }
            assert_eq!(decoded, count);
            if count == 1 {
                assert_eq!(decode(&payload[..total]), Ok(expected[0]));
            } else {
                assert_eq!(decode(&payload[..total]), Err(WireError::TrailingBytes));
            }
        }
    }

    #[test]
    fn decode_prefix_rejects_empty_truncated_v2_and_v1_framed_ack_frames() {
        assert_eq!(decode_prefix(&[]), Err(WireError::MissingVersion));

        let frame = telemetry_message(2, -5);
        let mut scratch = [0u8; 64];
        let encoded = encode(&frame, &mut scratch).unwrap();
        assert_eq!(decode_prefix(encoded), Ok((frame, &[][..])));
        for length in 1..encoded.len() {
            assert!(
                matches!(decode_prefix(&encoded[..length]), Err(WireError::Codec(_))),
                "truncated frame of length {length} must be rejected"
            );
        }

        let ack_frame = ack(&[RECORD_A]);
        let mut ack_buffer = [0u8; 35];
        let encoded_ack = encode(&ack_frame, &mut ack_buffer).unwrap();
        assert_eq!(
            decode_prefix(encoded_ack),
            Err(WireError::UnsupportedVersion(VERSION_V2))
        );

        let mut v1_framed_ack = [0u8; 35];
        v1_framed_ack.copy_from_slice(encoded_ack);
        v1_framed_ack[0] = VERSION;
        assert_eq!(
            decode_prefix(&v1_framed_ack),
            Err(WireError::UnsupportedVariant)
        );
    }

    #[test]
    fn decode_prefix_returns_trailing_bytes_for_the_caller_to_reject() {
        let first = telemetry_message(2, -5);
        let second = telemetry_message(3, 10);
        let mut scratch = [0u8; 64];
        let mut payload = [0u8; 128];
        let mut total = 0;
        for message in [first, second] {
            let encoded = encode(&message, &mut scratch).unwrap();
            payload[total..total + encoded.len()].copy_from_slice(encoded);
            total += encoded.len();
        }

        let (message, remaining) = decode_prefix(&payload[..total]).unwrap();
        assert_eq!(message, first);
        let (message, remaining) = decode_prefix(remaining).unwrap();
        assert_eq!(message, second);
        assert!(remaining.is_empty());
        assert_eq!(decode(&payload[..total]), Err(WireError::TrailingBytes));
        let frames_total = total;

        payload[total] = b'x';
        total += 1;
        let (message, remaining) = decode_prefix(&payload[..total]).unwrap();
        assert_eq!(message, first);
        let (message, remaining) = decode_prefix(remaining).unwrap();
        assert_eq!(message, second);
        assert_eq!(remaining, &b"x"[..]);
        assert_eq!(
            decode_prefix(remaining),
            Err(WireError::UnsupportedVersion(b'x'))
        );
        assert_eq!(decode(&payload[..total]), Err(WireError::TrailingBytes));

        let ack_frame = ack(&[RECORD_A]);
        let mut ack_buffer = [0u8; 35];
        let encoded_ack = encode(&ack_frame, &mut ack_buffer).unwrap();
        payload[frames_total..frames_total + encoded_ack.len()].copy_from_slice(encoded_ack);
        let total = frames_total + encoded_ack.len();
        let (message, remaining) = decode_prefix(&payload[..total]).unwrap();
        assert_eq!(message, first);
        let (message, remaining) = decode_prefix(remaining).unwrap();
        assert_eq!(message, second);
        assert_eq!(
            decode_prefix(remaining),
            Err(WireError::UnsupportedVersion(VERSION_V2))
        );
    }
}
