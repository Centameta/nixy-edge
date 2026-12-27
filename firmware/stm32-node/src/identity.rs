//! Pure two-slot boot-prefix record logic for the STM32 node.
//!
//! The last 1 KiB flash page (`0x0801_FC00..0x0801_FFFF`) holds two 32-byte
//! slots at `0x0801_FC00` (A) and `0x0801_FC20` (B). Each slot carries a
//! 20-byte record: the ASCII magic `NIXYBOOT`, the 8-byte boot prefix in
//! little-endian order, and the IEEE CRC-32 of magic+prefix in little-endian
//! order.
//!
//! This module owns the layout, encoding, validation, and boot selection
//! without touching hardware so host unit tests can cover it. The FPEC
//! sequence that persists the chosen record lives in `crate::flash` on the
//! firmware target.

/// Base address of the last 1 KiB flash page that holds both slots.
pub const PAGE_BASE: u32 = 0x0801_FC00;
/// Size of the boot-prefix flash page in bytes.
pub const PAGE_SIZE: u32 = 1024;
/// Size of one slot in bytes.
pub const SLOT_SIZE: usize = 32;
/// Length of the encoded record in bytes.
pub const RECORD_LEN: usize = 20;
/// Magic bytes that start every valid record.
pub const MAGIC: [u8; 8] = *b"NIXYBOOT";
/// Value of an erased flash byte.
pub const ERASED_BYTE: u8 = 0xFF;

/// One of the two record slots in the boot-prefix page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Slot at [`PAGE_BASE`] (`0x0801_FC00`).
    A,
    /// Slot at `0x0801_FC20`, right after slot A.
    B,
}

impl Slot {
    /// Absolute flash address of the slot.
    pub const fn address(self) -> u32 {
        match self {
            Self::A => PAGE_BASE,
            Self::B => PAGE_BASE + SLOT_SIZE as u32,
        }
    }
}

/// Classified content of one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// The slot is still fully erased.
    Blank,
    /// The magic and CRC are valid and the slot holds this prefix.
    Valid(u64),
    /// The slot is not blank but does not decode to a valid record, for
    /// example after a torn write.
    Invalid,
}

/// Flash action that persists the next boot prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAction {
    /// Program the record into a blank slot without erasing the page.
    Program {
        /// Slot to program.
        slot: Slot,
        /// Prefix to persist.
        prefix: u64,
    },
    /// Erase the whole page, then program the record into the slot.
    EraseAndProgram {
        /// Slot to program after the erase.
        slot: Slot,
        /// Prefix to persist.
        prefix: u64,
    },
}

/// Boot identity decision derived from both slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootPlan {
    /// Record prefix this boot must use for telemetry.
    pub current: u64,
    /// Prefix that must be persisted for the next boot.
    pub next: u64,
    /// Persistence action that must succeed before telemetry may be emitted.
    pub write: WriteAction,
}

/// Reason the boot identity could not be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityError {
    /// The highest valid prefix is `u64::MAX`, so no higher prefix exists.
    PrefixExhausted,
}

/// IEEE CRC-32 (reflected polynomial `0xEDB8_8320`) of `data`.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Encode the 20-byte record for `prefix`.
pub fn encode_record(prefix: u64) -> [u8; RECORD_LEN] {
    let mut record = [0; RECORD_LEN];
    record[..8].copy_from_slice(&MAGIC);
    record[8..16].copy_from_slice(&prefix.to_le_bytes());
    let crc = crc32_ieee(&record[..16]);
    record[16..].copy_from_slice(&crc.to_le_bytes());
    record
}

/// Decode the prefix from the first [`RECORD_LEN`] bytes of a slot image.
///
/// Returns `None` when the image is too short, the magic does not match, or
/// the CRC does not match the stored value.
pub fn decode_record(bytes: &[u8]) -> Option<u64> {
    let record = bytes.get(..RECORD_LEN)?;
    if record[..8] != MAGIC {
        return None;
    }
    let mut crc = [0; 4];
    crc.copy_from_slice(&record[16..20]);
    if crc32_ieee(&record[..16]) != u32::from_le_bytes(crc) {
        return None;
    }
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&record[8..16]);
    Some(u64::from_le_bytes(prefix))
}

/// Classify one 32-byte slot image.
pub fn slot_state(slot: &[u8; SLOT_SIZE]) -> SlotState {
    if slot.iter().all(|&byte| byte == ERASED_BYTE) {
        return SlotState::Blank;
    }
    match decode_record(&slot[..RECORD_LEN]) {
        Some(prefix) => SlotState::Valid(prefix),
        None => SlotState::Invalid,
    }
}

/// Choose this boot's prefix and the write that persists the next one.
///
/// `current` is the highest valid prefix, or 0 when neither slot holds a
/// valid record; `next` is `current + 1`. Two valid slots erase the page and
/// restart at slot A. One valid slot writes `next` into the other slot when
/// that slot is blank. A torn slot is not blank and the F1 FPEC cannot
/// program over non-erased half-words, so a torn slot is reclaimed by erasing
/// the page and programming slot A; the valid slot's prefix stays this boot's
/// `current`, and the next boot alternates from a clean page. Blank flash
/// programs `1` into slot A without an erase.
///
/// # Errors
///
/// Returns [`IdentityError::PrefixExhausted`] when `current` is `u64::MAX`.
pub fn plan_boot(
    slot_a: &[u8; SLOT_SIZE],
    slot_b: &[u8; SLOT_SIZE],
) -> Result<BootPlan, IdentityError> {
    let state_a = slot_state(slot_a);
    let state_b = slot_state(slot_b);
    let current = match (state_a, state_b) {
        (SlotState::Valid(a), SlotState::Valid(b)) => a.max(b),
        (SlotState::Valid(a), _) => a,
        (_, SlotState::Valid(b)) => b,
        _ => 0,
    };
    let next = current
        .checked_add(1)
        .ok_or(IdentityError::PrefixExhausted)?;
    let write = match (state_a, state_b) {
        (SlotState::Valid(_), SlotState::Valid(_)) => WriteAction::EraseAndProgram {
            slot: Slot::A,
            prefix: next,
        },
        (SlotState::Valid(_), other) => plan_other(Slot::B, other, next),
        (other, SlotState::Valid(_)) => plan_other(Slot::A, other, next),
        (SlotState::Blank, _) => WriteAction::Program {
            slot: Slot::A,
            prefix: next,
        },
        (SlotState::Invalid, _) => WriteAction::EraseAndProgram {
            slot: Slot::A,
            prefix: next,
        },
    };
    Ok(BootPlan {
        current,
        next,
        write,
    })
}

/// Persist `next` into `slot` when it is blank, otherwise reclaim the page
/// and write slot A.
fn plan_other(slot: Slot, state: SlotState, next: u64) -> WriteAction {
    match state {
        SlotState::Blank => WriteAction::Program { slot, prefix: next },
        _ => WriteAction::EraseAndProgram {
            slot: Slot::A,
            prefix: next,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank() -> [u8; SLOT_SIZE] {
        [ERASED_BYTE; SLOT_SIZE]
    }

    fn record(prefix: u64) -> [u8; SLOT_SIZE] {
        let mut slot = blank();
        slot[..RECORD_LEN].copy_from_slice(&encode_record(prefix));
        slot
    }

    #[test]
    fn slots_live_in_the_last_page() {
        assert_eq!(Slot::A.address(), 0x0801_FC00);
        assert_eq!(Slot::B.address(), 0x0801_FC20);
        assert_eq!(PAGE_BASE + PAGE_SIZE, 0x0802_0000);
    }

    #[test]
    fn crc32_matches_the_standard_check_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0);
    }

    #[test]
    fn record_layout_is_magic_then_little_endian_prefix_then_crc() {
        let prefix = 0x0102_0304_0506_0708;
        let record = encode_record(prefix);
        assert_eq!(&record[..8], b"NIXYBOOT");
        assert_eq!(
            &record[8..16],
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
        );
        let expected_crc = crc32_ieee(&record[..16]).to_le_bytes();
        assert_eq!(&record[16..], &expected_crc);
        assert_eq!(decode_record(&record), Some(prefix));
    }

    #[test]
    fn slot_state_classifies_blank_valid_and_invalid_slots() {
        assert_eq!(slot_state(&blank()), SlotState::Blank);
        assert_eq!(slot_state(&record(7)), SlotState::Valid(7));

        // Valid magic and prefix with a corrupted CRC.
        let mut bad_crc = record(7);
        bad_crc[16] ^= 0x01;
        assert_eq!(slot_state(&bad_crc), SlotState::Invalid);

        // A matching CRC over a wrong magic is still not a valid record.
        let mut bad_magic = record(7);
        bad_magic[0] = b'X';
        let crc = crc32_ieee(&bad_magic[..16]).to_le_bytes();
        bad_magic[16..20].copy_from_slice(&crc);
        assert_eq!(slot_state(&bad_magic), SlotState::Invalid);

        // A torn write: magic and prefix present, CRC half-words erased.
        let mut torn = blank();
        torn[..16].copy_from_slice(&encode_record(9)[..16]);
        assert_eq!(slot_state(&torn), SlotState::Invalid);

        assert_eq!(decode_record(&encode_record(1)[..10]), None);
    }

    #[test]
    fn blank_flash_uses_prefix_zero_and_programs_one_into_slot_a() {
        let plan = plan_boot(&blank(), &blank()).expect("blank flash plans");
        assert_eq!(plan.current, 0);
        assert_eq!(plan.next, 1);
        assert_eq!(
            plan.write,
            WriteAction::Program {
                slot: Slot::A,
                prefix: 1,
            }
        );
    }

    #[test]
    fn one_valid_slot_programs_the_blank_other_slot() {
        let a = plan_boot(&record(4), &blank()).expect("one valid slot plans");
        assert_eq!((a.current, a.next), (4, 5));
        assert_eq!(
            a.write,
            WriteAction::Program {
                slot: Slot::B,
                prefix: 5,
            }
        );

        let b = plan_boot(&blank(), &record(7)).expect("one valid slot plans");
        assert_eq!((b.current, b.next), (7, 8));
        assert_eq!(
            b.write,
            WriteAction::Program {
                slot: Slot::A,
                prefix: 8,
            }
        );
    }

    #[test]
    fn two_valid_slots_erase_the_page_and_program_slot_a() {
        let ascending = plan_boot(&record(3), &record(4)).expect("two valid slots plan");
        assert_eq!((ascending.current, ascending.next), (4, 5));
        assert_eq!(
            ascending.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 5,
            }
        );

        let descending = plan_boot(&record(9), &record(4)).expect("two valid slots plan");
        assert_eq!((descending.current, descending.next), (9, 10));
        assert_eq!(
            descending.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 10,
            }
        );

        let equal = plan_boot(&record(6), &record(6)).expect("two valid slots plan");
        assert_eq!((equal.current, equal.next), (6, 7));
        assert_eq!(
            equal.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 7,
            }
        );
    }

    #[test]
    fn torn_slot_keeps_the_valid_prefix_and_reclaims_the_page() {
        // Slot B torn after a failed write of prefix 6; slot A still holds 5.
        let mut torn_b = blank();
        torn_b[..16].copy_from_slice(&encode_record(6)[..16]);
        let plan = plan_boot(&record(5), &torn_b).expect("torn slot plans");
        assert_eq!((plan.current, plan.next), (5, 6));
        assert_eq!(
            plan.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 6,
            }
        );

        // Slot A torn; slot B is the valid one.
        let mut torn_a = record(11);
        torn_a[19] ^= 0x80;
        let plan = plan_boot(&torn_a, &record(11)).expect("torn slot plans");
        assert_eq!((plan.current, plan.next), (11, 12));
        assert_eq!(
            plan.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 12,
            }
        );
    }

    #[test]
    fn no_valid_slot_after_a_torn_slot_programs_slot_a() {
        // Both slots invalid: prefix 0, and slot A must be erased first.
        let mut torn_a = blank();
        torn_a[..8].copy_from_slice(&MAGIC);
        let mut torn_b = blank();
        torn_b[..16].copy_from_slice(&encode_record(3)[..16]);
        let plan = plan_boot(&torn_a, &torn_b).expect("torn slots plan");
        assert_eq!((plan.current, plan.next), (0, 1));
        assert_eq!(
            plan.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 1,
            }
        );

        // Blank slot A with a torn slot B: slot A accepts programming directly.
        let plan = plan_boot(&blank(), &torn_b).expect("blank slot A plans");
        assert_eq!((plan.current, plan.next), (0, 1));
        assert_eq!(
            plan.write,
            WriteAction::Program {
                slot: Slot::A,
                prefix: 1,
            }
        );
    }

    #[test]
    fn next_selection_uses_the_highest_valid_prefix_plus_one() {
        let plan = plan_boot(&record(41), &record(7)).expect("prefixes plan");
        assert_eq!(plan.current, 41);
        assert_eq!(plan.next, 42);
        assert_eq!(
            plan.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 42,
            }
        );

        let plan = plan_boot(&record(7), &record(41)).expect("prefixes plan");
        assert_eq!(plan.current, 41);
        assert_eq!(plan.next, 42);
    }

    #[test]
    fn prefix_exhaustion_is_reported() {
        assert_eq!(
            plan_boot(&record(u64::MAX), &blank()),
            Err(IdentityError::PrefixExhausted)
        );
    }
}
