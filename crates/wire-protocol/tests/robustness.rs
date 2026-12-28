//! Robustness checks for the decoders: every input, however malformed, must
//! return `Ok` or `Err` and never panic, and a frame that decodes must encode
//! back to the same bytes.
//!
//! This is a small, deterministic stand-in for coverage-guided fuzzing. It uses
//! a fixed-seed generator, so a failure reproduces exactly; no extra
//! dependencies are needed.

use core::num::NonZeroU32;
use wire_protocol::{
    Ack, AckRecords, MAX_ACK_RECORDS, Message, NodeId, Reading, RecordId, ReportingConfig, decode,
    decode_prefix, decode_uart_line, decode_v2, encode, encode_uart_line,
};

/// Iterations for each input family. Fixed so CI time stays predictable.
const ROUNDS: usize = 20_000;

/// Xorshift64*: tiny, deterministic, good enough to spread inputs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound as u64).expect("bound fits in usize")
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

fn samples() -> Vec<Message> {
    let node = NodeId([1; 16]);
    let config = ReportingConfig {
        node,
        revision: NonZeroU32::MIN,
        interval_ms: NonZeroU32::new(5000).expect("non-zero"),
    };
    let mut records = AckRecords::new();
    for i in 0..MAX_ACK_RECORDS {
        records
            .push(RecordId([u8::try_from(i).expect("small"); 16]))
            .expect("within capacity");
    }
    vec![
        Message::Telemetry(Reading {
            node,
            record: RecordId([2; 16]),
            temperature_centi_c: -5,
        }),
        Message::DesiredConfig(config),
        Message::AppliedConfig(config),
        Message::Ack(Ack { node, records }),
    ]
}

/// Runs every binary decoder on `bytes`; a decoded message must re-encode to
/// exactly the bytes it was decoded from.
fn check_binary(bytes: &[u8]) {
    let mut buffer = [0_u8; 512];
    if let Ok(message) = decode(bytes) {
        assert_eq!(encode(&message, &mut buffer), Ok(bytes), "v1 round trip");
    }
    if let Ok(message) = decode_v2(bytes) {
        assert_eq!(encode(&message, &mut buffer), Ok(bytes), "v2 round trip");
    }
    if let Ok((message, rest)) = decode_prefix(bytes) {
        let used = bytes.len() - rest.len();
        assert_eq!(
            encode(&message, &mut buffer),
            Ok(&bytes[..used]),
            "prefix round trip"
        );
    }
}

#[test]
fn random_bytes_never_panic_any_decoder() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut input = [0_u8; 320];
    for _ in 0..ROUNDS {
        let len = rng.below(input.len() + 1);
        for byte in &mut input[..len] {
            *byte = rng.byte();
        }
        // Force a valid version byte half the time so the codec is reached.
        if len > 0 && rng.below(2) == 0 {
            input[0] = 1 + u8::try_from(rng.below(2)).expect("0 or 1");
        }
        check_binary(&input[..len]);
        let _ = decode_uart_line(&input[..len]);
    }
}

#[test]
fn mutated_valid_frames_never_panic_any_decoder() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut buffer = [0_u8; 512];
    for message in samples() {
        let frame = encode(&message, &mut buffer)
            .expect("sample encodes")
            .to_vec();
        check_binary(&frame);
        for _ in 0..ROUNDS / 4 {
            let mut mutated = frame.clone();
            match rng.below(4) {
                0 => {
                    let at = rng.below(mutated.len());
                    mutated[at] ^= 1 << rng.below(8);
                }
                1 => {
                    let at = rng.below(mutated.len());
                    mutated[at] = rng.byte();
                }
                2 => mutated.truncate(rng.below(mutated.len())),
                _ => mutated.push(rng.byte()),
            }
            check_binary(&mutated);
        }
    }
}

#[test]
fn mutated_uart_lines_never_panic() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let mut line = [0_u8; 1024];
    for message in samples() {
        let Ok(valid) = encode_uart_line(&message, &mut line) else {
            continue;
        };
        let valid = valid.to_vec();
        assert_eq!(decode_uart_line(&valid), Ok(message), "uart round trip");
        for _ in 0..ROUNDS / 4 {
            let mut mutated = valid.clone();
            if mutated.is_empty() {
                break;
            }
            let at = rng.below(mutated.len());
            match rng.below(3) {
                0 => mutated[at] = rng.byte(),
                1 => mutated.truncate(at),
                _ => mutated.insert(at, rng.byte()),
            }
            let _ = decode_uart_line(&mutated);
        }
    }
}
