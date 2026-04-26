//! Raw CAN frame types and basic encoding/decoding utilities.
//!
//! Supports both **standard** (11-bit) and **extended** (29-bit) CAN ID
//! formats as specified in ISO 11898-1.

use serde::{Deserialize, Serialize};

/// Maximum data length for a classical CAN frame (ISO 11898-1).
pub const CAN_MAX_DLC: usize = 8;

/// Discriminates between standard and extended CAN frame formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanIdFormat {
    /// Standard 11-bit CAN identifier.
    Standard,
    /// Extended 29-bit CAN identifier (used by J1939).
    Extended,
}

/// A raw CAN data frame.
///
/// The `id` field holds the CAN identifier in the native bit-width of its
/// format:
/// * `Standard` – lower 11 bits are used (`id ≤ 0x7FF`).
/// * `Extended` – lower 29 bits are used (`id ≤ 0x1FFF_FFFF`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanFrame {
    /// CAN arbitration identifier (11-bit or 29-bit depending on `format`).
    pub id: u32,
    /// Whether this frame uses extended (29-bit) ID format.
    pub format: CanIdFormat,
    /// Data bytes (0–8 bytes).
    pub data: Vec<u8>,
}

impl CanFrame {
    /// Construct a new extended (29-bit) CAN frame.
    ///
    /// # Errors
    /// Returns `Err` if `data.len() > 8` or `id > 0x1FFF_FFFF`.
    pub fn new_extended(id: u32, data: impl Into<Vec<u8>>) -> nixy_common::Result<Self> {
        let data = data.into();
        if data.len() > CAN_MAX_DLC {
            return Err(nixy_common::EdgeError::InvalidData(format!(
                "CAN DLC {len} exceeds maximum of {CAN_MAX_DLC}",
                len = data.len()
            )));
        }
        if id > 0x1FFF_FFFF {
            return Err(nixy_common::EdgeError::InvalidData(format!(
                "Extended CAN ID 0x{id:08X} exceeds 29 bits"
            )));
        }
        Ok(Self {
            id,
            format: CanIdFormat::Extended,
            data,
        })
    }

    /// Construct a new standard (11-bit) CAN frame.
    ///
    /// # Errors
    /// Returns `Err` if `data.len() > 8` or `id > 0x7FF`.
    pub fn new_standard(id: u32, data: impl Into<Vec<u8>>) -> nixy_common::Result<Self> {
        let data = data.into();
        if data.len() > CAN_MAX_DLC {
            return Err(nixy_common::EdgeError::InvalidData(format!(
                "CAN DLC {len} exceeds maximum of {CAN_MAX_DLC}",
                len = data.len()
            )));
        }
        if id > 0x7FF {
            return Err(nixy_common::EdgeError::InvalidData(format!(
                "Standard CAN ID 0x{id:03X} exceeds 11 bits"
            )));
        }
        Ok(Self {
            id,
            format: CanIdFormat::Standard,
            data,
        })
    }

    /// Data Length Code — the number of payload bytes.
    #[must_use]
    pub fn dlc(&self) -> usize {
        self.data.len()
    }
}

impl std::fmt::Display for CanFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id_str = match self.format {
            CanIdFormat::Standard => format!("{:03X}", self.id),
            CanIdFormat::Extended => format!("{:08X}", self.id),
        };
        let data_hex: Vec<String> = self.data.iter().map(|b| format!("{b:02X}")).collect();
        write!(f, "[{}] {} [{}]", id_str, self.data.len(), data_hex.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_frame_round_trip() {
        let frame = CanFrame::new_extended(0x18FEF100, [0xAA, 0xBB, 0xCC, 0xDD].to_vec())
            .expect("valid frame");
        assert_eq!(frame.id, 0x18FEF100);
        assert_eq!(frame.dlc(), 4);
        assert_eq!(frame.format, CanIdFormat::Extended);
    }

    #[test]
    fn dlc_overflow_rejected() {
        let result = CanFrame::new_extended(0x100, vec![0u8; 9]);
        assert!(result.is_err());
    }

    #[test]
    fn id_overflow_rejected() {
        let result = CanFrame::new_extended(0x2000_0000, vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn frame_display() {
        let frame = CanFrame::new_extended(0x18FEF100, vec![0xDE, 0xAD]).expect("valid frame");
        let s = frame.to_string();
        assert!(s.contains("18FEF100"));
        assert!(s.contains("DE"));
    }
}
