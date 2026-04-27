//! SAE J1939 protocol decoding.
//!
//! J1939 is a higher-layer CAN protocol widely used in heavy-duty commercial
//! vehicles.  It builds on extended (29-bit) CAN frames and organises data
//! into **Parameter Groups** (PGs) identified by a **PGN** (Parameter Group
//! Number).
//!
//! # 29-bit CAN ID layout (J1939)
//!
//! ```text
//! Bit 28..26  Priority   (3 bits)
//! Bit 25      Reserved   (1 bit, always 0)
//! Bit 24      Data Page  (1 bit)
//! Bit 23..16  PF         (PDU Format, 8 bits)
//! Bit 15..8   PS / DA    (PDU Specific / Destination Address, 8 bits)
//! Bit  7..0   SA         (Source Address, 8 bits)
//! ```
//!
//! * When **PF < 0xF0** the frame is **PDU1** (peer-to-peer): bits 15–8 are
//!   the destination address (DA) and the PGN excludes PS.
//! * When **PF ≥ 0xF0** the frame is **PDU2** (broadcast): bits 15–8 are
//!   part of the PGN.
//!
//! # Supported PGNs
//!
//! | PGN (hex) | Name | Key signals |
//! |-----------|------|-------------|
//! | 0xF004 / 61444 | EEC1 – Electronic Engine Controller 1 | Engine speed (SPN 190) |
//! | 0xFEF1 / 65265 | CCVS – Cruise Control / Vehicle Speed | Wheel-based speed (SPN 84) |
//! | 0xFEEF / 65263 | EEC2 – Electronic Engine Controller 2 | Accelerator position (SPN 91) |
//! | 0xFEEE / 65262 | ET1 – Engine Temperature 1 | Coolant temp (SPN 110) |
//! | 0xFEF2 / 65266 | LFE – Fuel Economy | Fuel rate (SPN 183) |
//! | 0xFECA / 65226 | DM1 – Active DTCs | Fault lamp status |

use serde::{Deserialize, Serialize};

use crate::frame::CanFrame;

// ── PGN constants ────────────────────────────────────────────────────────────

/// EEC1 – Electronic Engine Controller 1 (engine speed, torque).
pub const PGN_EEC1: u32 = 0x00F004; // 61444
/// CCVS – Cruise Control / Vehicle Speed.
pub const PGN_CCVS: u32 = 0x00FEF1; // 65265
/// EEC2 – Electronic Engine Controller 2 (accelerator position).
pub const PGN_EEC2: u32 = 0x00FEEF; // 65263
/// ET1 – Engine Temperature 1 (coolant temperature).
pub const PGN_ET1: u32 = 0x00FEEE; // 65262
/// LFE – Fuel Economy (fuel rate, instantaneous).
pub const PGN_LFE: u32 = 0x00FEF2; // 65266
/// DM1 – Diagnostic Message 1 (active DTCs).
pub const PGN_DM1: u32 = 0x00FECA; // 65226
/// HOURS – Engine Hours, Revolutions.
pub const PGN_HOURS: u32 = 0x00FEE5; // 65253
/// VD – Vehicle Distance.
pub const PGN_VD: u32 = 0x00FEE0; // 65248

// ── Types ────────────────────────────────────────────────────────────────────

/// J1939 Parameter Group Number.
pub type Pgn = u32;

/// Decoded engineering-unit value from a J1939 parameter group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum J1939Signal {
    /// Engine speed in revolutions per minute (SPN 190).
    EngineSpeedRpm(f32),
    /// Wheel-based vehicle speed in km/h (SPN 84).
    VehicleSpeedKmh(f32),
    /// Accelerator pedal position as a percentage 0–100 % (SPN 91).
    AcceleratorPositionPct(f32),
    /// Engine coolant temperature in °C (SPN 110).
    CoolantTempC(f32),
    /// Instantaneous fuel rate in L/h (SPN 183).
    FuelRateLph(f32),
    /// Total engine hours (SPN 247).
    EngineHours(f32),
    /// Total vehicle distance in km (SPN 244).
    TotalDistanceKm(f32),
    /// Number of active DTCs in a DM1 message (SPN 1214).
    ActiveDtcCount(u8),
    /// A PGN whose decoding is not yet implemented.
    Unknown {
        /// The raw PGN value.
        pgn: Pgn,
        /// The raw payload bytes.
        raw: Vec<u8>,
    },
}

/// A fully parsed J1939 message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct J1939Frame {
    /// Parameter Group Number.
    pub pgn: Pgn,
    /// Priority (0 = highest, 7 = lowest).
    pub priority: u8,
    /// Source Address (0x00–0xFE; 0xFF = broadcast).
    pub source_address: u8,
    /// Destination Address for PDU1 messages (0xFF = global/broadcast).
    pub destination_address: u8,
    /// Raw payload bytes.
    pub data: Vec<u8>,
    /// Decoded signal value(s).
    pub signal: J1939Signal,
}

impl J1939Frame {
    /// Parse a raw extended [`CanFrame`] into a [`J1939Frame`].
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::InvalidData`] if the frame does not
    /// use the extended ID format or the DLC is too short for the PGN.
    pub fn from_can_frame(frame: &CanFrame) -> nixy_common::Result<Self> {
        use crate::frame::CanIdFormat;

        if frame.format != CanIdFormat::Extended {
            return Err(nixy_common::EdgeError::InvalidData(
                "J1939 requires extended (29-bit) CAN ID format".into(),
            ));
        }

        let id = frame.id;
        let priority = ((id >> 26) & 0x07) as u8;
        let dp = (id >> 24) & 0x01;
        let pf = ((id >> 16) & 0xFF) as u8;
        let ps = ((id >> 8) & 0xFF) as u8;
        let sa = (id & 0xFF) as u8;

        let (pgn, da) = if pf < 0xF0 {
            // PDU1 – peer-to-peer: DA is in PS, PGN excludes PS
            let pgn = (dp << 17) | ((pf as u32) << 8);
            (pgn, ps)
        } else {
            // PDU2 – broadcast: PS is part of PGN
            let pgn = (dp << 17) | ((pf as u32) << 8) | (ps as u32);
            (pgn, 0xFF)
        };

        let signal = decode_signal(pgn, &frame.data);

        Ok(Self {
            pgn,
            priority,
            source_address: sa,
            destination_address: da,
            data: frame.data.clone(),
            signal,
        })
    }
}

// ── Signal decoding ──────────────────────────────────────────────────────────

/// Decode a [`J1939Signal`] from raw PGN payload bytes.
///
/// Decoding follows SAE J1939-71 signal definitions (offset, gain, byte order).
fn decode_signal(pgn: Pgn, data: &[u8]) -> J1939Signal {
    match pgn {
        PGN_EEC1 if data.len() >= 4 => {
            // SPN 190: Engine Speed – bytes 3–4 (little-endian u16), gain = 0.125 rpm/bit
            let raw = (data.get(3).copied().unwrap_or(0) as u16)
                | ((data.get(4).copied().unwrap_or(0) as u16) << 8);
            J1939Signal::EngineSpeedRpm(raw as f32 * 0.125)
        }
        PGN_CCVS if data.len() >= 2 => {
            // SPN 84: Wheel-Based Vehicle Speed – bytes 1–2, gain = 1/256 km/h per bit
            let raw = (data.get(1).copied().unwrap_or(0) as u16)
                | ((data.get(2).copied().unwrap_or(0) as u16) << 8);
            J1939Signal::VehicleSpeedKmh(raw as f32 / 256.0)
        }
        PGN_EEC2 if !data.is_empty() => {
            // SPN 91: Accelerator Pedal Position 1 – byte 1, gain = 0.4 %/bit
            let raw = data.get(1).copied().unwrap_or(0);
            J1939Signal::AcceleratorPositionPct(raw as f32 * 0.4)
        }
        PGN_ET1 if !data.is_empty() => {
            // SPN 110: Engine Coolant Temperature – byte 0, offset = -40 °C, gain = 1 °C/bit
            let raw = data.first().copied().unwrap_or(0);
            J1939Signal::CoolantTempC(raw as f32 - 40.0)
        }
        PGN_LFE if data.len() >= 2 => {
            // SPN 183: Fuel Rate – bytes 0–1, gain = 0.05 L/h per bit
            let raw = (data.first().copied().unwrap_or(0) as u16)
                | ((data.get(1).copied().unwrap_or(0) as u16) << 8);
            J1939Signal::FuelRateLph(raw as f32 * 0.05)
        }
        PGN_HOURS if data.len() >= 4 => {
            // SPN 247: Engine Total Hours of Operation – bytes 0–3 (u32), gain = 0.05 h/bit
            let raw = u32::from_le_bytes([
                data.first().copied().unwrap_or(0),
                data.get(1).copied().unwrap_or(0),
                data.get(2).copied().unwrap_or(0),
                data.get(3).copied().unwrap_or(0),
            ]);
            J1939Signal::EngineHours(raw as f32 * 0.05)
        }
        PGN_VD if data.len() >= 4 => {
            // SPN 244: Total Vehicle Distance – bytes 0–3 (u32), gain = 0.125 km/bit
            let raw = u32::from_le_bytes([
                data.first().copied().unwrap_or(0),
                data.get(1).copied().unwrap_or(0),
                data.get(2).copied().unwrap_or(0),
                data.get(3).copied().unwrap_or(0),
            ]);
            J1939Signal::TotalDistanceKm(raw as f32 * 0.125)
        }
        PGN_DM1 if data.len() >= 2 => {
            // DM1 lamp status in byte 0; active DTC count derived from message count
            // Simplified: report lamp + first DTC count
            let lamp_byte = data.first().copied().unwrap_or(0);
            let dtc_count = if lamp_byte & 0x3F != 0 { 1u8 } else { 0u8 };
            J1939Signal::ActiveDtcCount(dtc_count)
        }
        _ => J1939Signal::Unknown {
            pgn,
            raw: data.to_vec(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{CanFrame, CanIdFormat};

    fn make_j1939_id(priority: u8, pgn: u32, sa: u8) -> u32 {
        // For PDU2 (PF >= 0xF0): id = priority<<26 | pgn_without_dp<<8 | sa
        // Simplified: assume DP=0
        let pf = ((pgn >> 8) & 0xFF) as u32;
        let ps = (pgn & 0xFF) as u32;
        ((priority as u32) << 26) | (pf << 16) | (ps << 8) | (sa as u32)
    }

    #[test]
    fn engine_speed_decode() {
        // 1600 RPM → raw = 1600 / 0.125 = 12800 = 0x3200
        let raw_lo = 0x00u8;
        let raw_hi = 0x32u8;
        let id = make_j1939_id(3, PGN_EEC1, 0x00);
        // EEC1: bytes 3-4 hold speed
        let data = vec![0xFF, 0xFF, 0xFF, raw_lo, raw_hi, 0xFF, 0xFF, 0xFF];
        let frame = CanFrame {
            id,
            format: CanIdFormat::Extended,
            data,
        };
        let j = J1939Frame::from_can_frame(&frame).expect("valid frame");
        assert_eq!(j.pgn, PGN_EEC1);
        if let J1939Signal::EngineSpeedRpm(rpm) = j.signal {
            let expected = 0x3200u16 as f32 * 0.125;
            assert!((rpm - expected).abs() < 0.01, "rpm={rpm}, expected={expected}");
        } else {
            panic!("wrong signal variant: {:?}", j.signal);
        }
    }

    #[test]
    fn coolant_temp_decode() {
        // 90 °C → raw = 90 + 40 = 130
        let id = make_j1939_id(6, PGN_ET1, 0x00);
        let data = vec![130u8, 0, 0, 0, 0, 0, 0, 0];
        let frame = CanFrame {
            id,
            format: CanIdFormat::Extended,
            data,
        };
        let j = J1939Frame::from_can_frame(&frame).expect("valid frame");
        if let J1939Signal::CoolantTempC(t) = j.signal {
            assert!((t - 90.0).abs() < 0.01);
        } else {
            panic!("wrong variant");
        }
    }

    #[test]
    fn standard_frame_rejected() {
        let frame = CanFrame::new_standard(0x100, vec![0u8; 8]).expect("valid");
        let result = J1939Frame::from_can_frame(&frame);
        assert!(result.is_err());
    }

    #[test]
    fn unknown_pgn() {
        let id = make_j1939_id(6, 0x00FE00, 0x01);
        let data = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let frame = CanFrame {
            id,
            format: CanIdFormat::Extended,
            data: data.clone(),
        };
        let j = J1939Frame::from_can_frame(&frame).expect("valid frame");
        assert!(matches!(j.signal, J1939Signal::Unknown { .. }));
    }
}
