//! STM32F103 flash programming controller (FPEC) sequence for the boot-prefix
//! pages.
//!
//! [`persist`] performs the sequence from `docs/m2-hardware-recovery.md`
//! §4.2.1 on the page of one slot: unlock `KEYR`, clear the status
//! flags, erase the page with `PER`/`AR`/`STRT` when the plan asks for it,
//! program the 20-byte record as 16-bit half-words with `PG`, wait for each
//! operation, lock the controller, and read the slot back to verify magic,
//! CRC, and prefix. Every failure returns an error so the boot code can fail
//! closed and halt telemetry.

use core::ptr::{read_volatile, write_volatile};

use embassy_stm32::pac;

use crate::identity::{
    RECORD_LEN, SLOT_SIZE, Slot, SlotState, WriteAction, encode_record, slot_state,
};

/// First FPEC unlock key (RM0008 §3.4.5).
const KEY1: u32 = 0x4567_0123;
/// Second FPEC unlock key (RM0008 §3.4.5).
const KEY2: u32 = 0xCDEF_89AB;
/// Status polls allowed before a busy controller is treated as failed.
const BUSY_SPIN_LIMIT: u32 = 1_000_000;

/// Why persisting the next boot prefix failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError {
    /// The FPEC stayed locked after the KEY1/KEY2 sequence.
    Unlock,
    /// The page erase did not finish with EOP set.
    Erase,
    /// The FPEC reported a write-protection error (WRPRTERR).
    Protected,
    /// A half-word program reported PGERR or never set EOP.
    Program,
    /// The controller kept BSY set past the polling bound.
    Timeout,
    /// The slot read back does not hold the record that was programmed.
    Verify,
}

/// Read one 32-byte slot image from flash.
#[allow(unsafe_code)]
pub fn read_slot(slot: Slot) -> [u8; SLOT_SIZE] {
    let mut image = [0; SLOT_SIZE];
    for (offset, byte) in image.iter_mut().enumerate() {
        // SAFETY: `slot.address()` is the base of a boot-prefix flash page, which
        // is mapped readable, and `offset` stays inside the 32-byte slot.
        *byte = unsafe { read_volatile((slot.address() + offset as u32) as *const u8) };
    }
    image
}

/// Persist the planned next-prefix record and verify the slot reads back.
///
/// # Errors
///
/// Returns a [`FlashError`] when the controller does not unlock, the erase or
/// a half-word program reports an error or times out, or the read-back slot
/// does not hold the record just programmed.
pub fn persist(action: &WriteAction) -> Result<(), FlashError> {
    let (slot, prefix, erase_page) = match *action {
        WriteAction::Program { slot, prefix } => (slot, prefix, false),
        WriteAction::EraseAndProgram { slot, prefix } => (slot, prefix, true),
    };
    let result = write_record(slot, prefix, erase_page);
    lock();
    result?;
    verify_slot(slot, prefix)
}

/// Unlock, clear flags, erase when requested, and program the record.
fn write_record(slot: Slot, prefix: u64, erase_first: bool) -> Result<(), FlashError> {
    unlock()?;
    clear_status_flags();
    if erase_first {
        erase_page(slot.address())?;
    }
    program_record(slot.address(), &encode_record(prefix))
}

/// Check that the programmed slot decodes to the expected prefix.
fn verify_slot(slot: Slot, prefix: u64) -> Result<(), FlashError> {
    match slot_state(&read_slot(slot)) {
        SlotState::Valid(found) if found == prefix => Ok(()),
        _ => Err(FlashError::Verify),
    }
}

/// Unlock the FPEC with the two-key sequence and confirm `CR.LOCK` cleared.
fn unlock() -> Result<(), FlashError> {
    if pac::FLASH.cr().read().lock() {
        pac::FLASH.keyr().write_value(KEY1);
        pac::FLASH.keyr().write_value(KEY2);
    }
    if pac::FLASH.cr().read().lock() {
        return Err(FlashError::Unlock);
    }
    Ok(())
}

/// Lock the FPEC again.
fn lock() {
    pac::FLASH.cr().modify(|w| w.set_lock(true));
}

/// Clear the write-one-to-clear FPEC status flags (EOP, PGERR, WRPRTERR).
fn clear_status_flags() {
    pac::FLASH.sr().write(|w| {
        w.set_eop(true);
        w.set_pgerr(true);
        w.set_wrprterr(true);
    });
}

/// Poll `SR.BSY` until the controller is idle, within the spin bound.
fn wait_ready() -> Result<(), FlashError> {
    for _ in 0..BUSY_SPIN_LIMIT {
        if !pac::FLASH.sr().read().bsy() {
            return Ok(());
        }
    }
    Err(FlashError::Timeout)
}

/// Erase the flash page at `base` (`PER` + `AR` + `STRT`).
fn erase_page(base: u32) -> Result<(), FlashError> {
    clear_status_flags();
    pac::FLASH.cr().modify(|w| w.set_per(true));
    pac::FLASH.ar().write(|w| w.set_far(base));
    pac::FLASH.cr().modify(|w| w.set_strt(true));
    // Reading CR after STRT covers the one-cycle BSY assertion delay before
    // the status poll (RM0008 §3.4.5).
    pac::FLASH.cr().read();
    let ready = wait_ready();
    let status = pac::FLASH.sr().read();
    pac::FLASH.cr().modify(|w| w.set_per(false));
    ready?;
    if status.wrprterr() || status.pgerr() || !status.eop() {
        return Err(FlashError::Erase);
    }
    clear_status_flags();
    Ok(())
}

/// Program the record with `CR.PG` set, clearing `PG` again on every path.
fn program_record(address: u32, record: &[u8; RECORD_LEN]) -> Result<(), FlashError> {
    pac::FLASH.cr().modify(|w| w.set_pg(true));
    let result = program_halfwords(address, record);
    pac::FLASH.cr().modify(|w| w.set_pg(false));
    result
}

/// Program the record one little-endian 16-bit half-word at a time.
fn program_halfwords(mut address: u32, record: &[u8; RECORD_LEN]) -> Result<(), FlashError> {
    let (halfwords, _) = record.as_chunks::<2>();
    for halfword in halfwords {
        clear_status_flags();
        write_halfword(address, u16::from_le_bytes(*halfword));
        address += 2;
        wait_ready()?;
        let status = pac::FLASH.sr().read();
        if status.wrprterr() {
            return Err(FlashError::Protected);
        }
        if status.pgerr() || !status.eop() {
            return Err(FlashError::Program);
        }
    }
    Ok(())
}

/// Store one 16-bit half-word into the unlocked, `PG`-enabled FPEC.
#[allow(unsafe_code)]
fn write_halfword(address: u32, value: u16) {
    // SAFETY: `address` is a half-word-aligned address inside the erased
    // boot-prefix slot, and the caller unlocked the FPEC and set `CR.PG`
    // before this store.
    unsafe { write_volatile(address as *mut u16, value) };
}
