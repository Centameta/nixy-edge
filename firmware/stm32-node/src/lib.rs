//! Host-testable pieces of the STM32 node firmware.
//!
//! [`identity`] holds the pure two-slot boot-prefix record logic; on the
//! firmware target [`flash`] adds the STM32F103 FPEC sequence that persists
//! and verifies the record.
#![no_std]

pub mod identity;

#[cfg(target_os = "none")]
pub mod flash;
