//! Host-testable pieces of the STM32F103RB Embassy Boot bootloader.
//!
//! [`layout`] holds the flash partition table from `docs/m4-signed-ota.md`
//! §4.7.2 as constants and the Embassy Boot invariants, checked by host
//! tests. The target-only `src/main.rs` binary uses the same constants with
//! the `__bootloader_*` linker symbols in `memory.x`.
#![no_std]

pub mod layout;
