//! Pure two-slot boot-prefix record logic for the STM32 node.
//!
//! Two 32-byte slots start the 1 KiB flash pages at `0x0801_FC00` (A) and
//! `0x0801_F400` (B). Each slot has a page of its own: the F1 erases whole
//! pages, so with both slots in one page a power cut between the erase and the
//! write would lose both. Each slot carries a 20-byte record: the ASCII magic `NIXYBOOT`, the 8-byte boot prefix in
//! little-endian order, and the IEEE CRC-32 of magic+prefix in little-endian
//! order.
//!
//! This module owns the layout, encoding, validation, and boot selection
//! without touching hardware so host unit tests can cover it. The FPEC
//! sequence that persists the chosen record lives in `crate::flash` on the
//! firmware target.

/// Base address of slot A's flash page, the last one.
pub const PAGE_A_BASE: u32 = 0x0801_FC00;
/// Base address of slot B's flash page. The page between the two belongs to the
/// bootloader's state in the signed-update layout.
pub const PAGE_B_BASE: u32 = 0x0801_F400;
/// Size of a flash page in bytes.
pub const PAGE_SIZE: u32 = 1024;
/// Size of one slot in bytes.
pub const SLOT_SIZE: usize = 32;
/// Length of the encoded record in bytes.
pub const RECORD_LEN: usize = 20;
/// Magic bytes that start every valid record.
pub const MAGIC: [u8; 8] = *b"NIXYBOOT";
/// Value of an erased flash byte.
pub const ERASED_BYTE: u8 = 0xFF;

/// One of the two record slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Slot at [`PAGE_A_BASE`] (`0x0801_FC00`).
    A,
    /// Slot at [`PAGE_B_BASE`] (`0x0801_F400`).
    B,
}

impl Slot {
    /// Absolute flash address of the slot, which is the base of its page.
    pub const fn address(self) -> u32 {
        match self {
            Self::A => PAGE_A_BASE,
            Self::B => PAGE_B_BASE,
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
    /// Program the record into a blank slot without erasing its page.
    Program {
        /// Slot to program.
        slot: Slot,
        /// Prefix to persist.
        prefix: u64,
    },
    /// Erase the slot's page, then program the record into the slot.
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
/// `current` is the highest valid prefix, or 0 when neither slot holds a valid
/// record; `next` is `current + 1`. The write goes to the slot that does not
/// hold `current`, so `current` stays readable however the write ends: a torn
/// or missing `next` makes the following boot plan `current` again, and this
/// boot emits nothing before its write is verified. A slot that is not blank,
/// also a torn one, needs its page erased first. Blank flash programs `1` into
/// slot A.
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
    let (current, slot, replaced) = match (state_a, state_b) {
        (SlotState::Valid(a), SlotState::Valid(b)) if a >= b => (a, Slot::B, state_b),
        (_, SlotState::Valid(b)) => (b, Slot::A, state_a),
        (SlotState::Valid(a), _) => (a, Slot::B, state_b),
        _ => (0, Slot::A, state_a),
    };
    let prefix = current
        .checked_add(1)
        .ok_or(IdentityError::PrefixExhausted)?;
    let write = if replaced == SlotState::Blank {
        WriteAction::Program { slot, prefix }
    } else {
        WriteAction::EraseAndProgram { slot, prefix }
    };
    Ok(BootPlan {
        current,
        next: prefix,
        write,
    })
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
    fn slots_live_in_separate_pages() {
        assert_eq!(Slot::A.address(), 0x0801_FC00);
        assert_eq!(PAGE_A_BASE + PAGE_SIZE, 0x0802_0000);
        // A page each, on both sides of the bootloader's state page.
        assert_eq!(Slot::B.address(), 0x0801_F400);
        assert_eq!(PAGE_B_BASE % PAGE_SIZE, 0);
        assert_eq!(PAGE_A_BASE - PAGE_B_BASE, 2 * PAGE_SIZE);
        // The linker keeps code out of both.
        let flash_kib = (PAGE_B_BASE - 0x0800_0000) / 1024;
        assert_eq!(flash_kib, 125);
        assert!(include_str!("../memory.x").contains("ORIGIN = 0x08000000, LENGTH = 125K"));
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
    fn two_valid_slots_replace_the_older_one() {
        for (a, b, current, slot) in [
            (3, 4, 4, Slot::A),
            (9, 4, 9, Slot::B),
            (6, 6, 6, Slot::B),
            (7, 41, 41, Slot::A),
        ] {
            let plan = plan_boot(&record(a), &record(b)).expect("two valid slots plan");
            assert_eq!((plan.current, plan.next), (current, current + 1));
            assert_eq!(
                plan.write,
                WriteAction::EraseAndProgram {
                    slot,
                    prefix: current + 1,
                }
            );
        }
    }

    #[test]
    fn torn_slot_keeps_the_valid_prefix_and_is_erased_first() {
        // Slot B torn after a failed write of prefix 6; slot A still holds 5.
        let plan = plan_boot(&record(5), &torn(6)).expect("torn slot plans");
        assert_eq!((plan.current, plan.next), (5, 6));
        assert_eq!(
            plan.write,
            WriteAction::EraseAndProgram {
                slot: Slot::B,
                prefix: 6,
            }
        );

        // Slot A torn; slot B is the valid one.
        let plan = plan_boot(&torn(12), &record(11)).expect("torn slot plans");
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
    fn a_torn_first_write_starts_over_at_prefix_zero() {
        // The first boot emitted nothing before its write was verified.
        let plan = plan_boot(&torn(1), &blank()).expect("torn slot plans");
        assert_eq!((plan.current, plan.next), (0, 1));
        assert_eq!(
            plan.write,
            WriteAction::EraseAndProgram {
                slot: Slot::A,
                prefix: 1,
            }
        );
    }

    /// A slot whose record lost power before its CRC half-words.
    fn torn(prefix: u64) -> [u8; SLOT_SIZE] {
        let mut slot = blank();
        slot[..16].copy_from_slice(&encode_record(prefix)[..16]);
        slot
    }

    /// Cut the power after every step of every boot's write, and check that no
    /// prefix is handed out twice. A boot uses its prefix only when its write
    /// completed.
    #[test]
    fn a_power_cut_at_any_step_never_reuses_a_prefix() {
        // Step 0 is the page erase, then one step for each half-word.
        const STEPS: usize = 1 + RECORD_LEN / 2;
        for cut_boot in 0..6 {
            for cut_step in 0..STEPS {
                let mut slots = [blank(), blank()];
                let mut last_used = None;
                for boot in 0..12 {
                    let plan = plan_boot(&slots[0], &slots[1]).expect("boot plans");
                    let (slot, prefix, erase) = match plan.write {
                        WriteAction::Program { slot, prefix } => (slot, prefix, false),
                        WriteAction::EraseAndProgram { slot, prefix } => (slot, prefix, true),
                    };
                    let steps = if boot == cut_boot { cut_step } else { STEPS };
                    let flash = &mut slots[slot as usize];
                    if erase && steps > 0 {
                        *flash = blank();
                    }
                    let written = steps.saturating_sub(1) * 2;
                    let record = encode_record(prefix);
                    if steps > 0 {
                        assert!(flash.iter().all(|&byte| byte == ERASED_BYTE));
                    }
                    flash[..written].copy_from_slice(&record[..written]);
                    if steps == STEPS {
                        assert!(last_used < Some(plan.current), "prefix reused");
                        last_used = Some(plan.current);
                    }
                }
                assert_eq!(last_used, Some(10), "boot {cut_boot} step {cut_step}");
            }
        }
    }

    #[test]
    fn prefix_exhaustion_is_reported() {
        assert_eq!(
            plan_boot(&record(u64::MAX), &blank()),
            Err(IdentityError::PrefixExhausted)
        );
    }
}
