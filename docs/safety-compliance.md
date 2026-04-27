# Safety Compliance: ISO 26262, ASIL C-D, ISO 9001, SAE, AUTOSAR, MISRA

nixy-edge is designed from the ground up to comply with the most stringent
automotive safety and quality standards.

---

## ISO 26262 – Functional Safety for Road Vehicles

ISO 26262 is the international standard for functional safety of road vehicles.
It covers the entire safety lifecycle from concept to decommissioning.

### ASIL Determination

nixy-edge components are classified by their Automotive Safety Integrity Level:

| Component | ASIL | Rationale |
|-----------|------|-----------|
| Watchdog timer | D | Detects subsystem hangs; failure could prevent safe-state entry |
| Safety monitor fault counting | D | Determines safe-state transitions |
| OTA integrity verification | C | Corrupt firmware could disable safety functions |
| CAN bus error detection | C | Loss of J1939 data may prevent safe operation |
| GPS / speed data | B | Used for geofencing and HOS; not primary safety path |
| MQTT telemetry | A | Loss of uplink is recoverable |
| Fleet maintenance scheduling | QM | No direct safety impact |

### Software-Level Requirements (ISO 26262-6)

| Requirement | Implementation |
|-------------|----------------|
| §8.4 – Error detection | `SafetyMonitor` tracks all ASIL C/D faults |
| §8.4.7 – Timeout supervision | `Watchdog` with configurable timeout |
| §9.2 – Software unit testing | Unit tests in every crate (`cargo test`) |
| §9.3 – Software integration test | Workspace-level integration via `cargo test` |
| §10 – Qualification of SW tools | Rust compiler + Cargo are established tools |

### Safe State

When the fault threshold (`max_fault_count`) is reached, the safety monitor
transitions to `SystemSafetyState::SafeState`.  The daemon:

1. Logs the safe-state entry with all accumulated DTCs.
2. Attempts a clean shutdown of the MQTT client.
3. Exits with a non-zero status code.
4. `systemd` restarts the daemon (configurable `Restart=on-failure`).

---

## MISRA Guidelines (adapted for Rust)

MISRA-C:2012 was designed for C; nixy-edge applies equivalent principles in Rust:

| MISRA Rule | Rust enforcement |
|------------|-----------------|
| No undefined behaviour | `#[deny(unsafe_code)]` workspace-wide |
| No unreachable code | `#[deny(unreachable_patterns)]` |
| All code paths handled | Exhaustive `match`; no `_ =>` catch-all where avoidable |
| No implicit type conversions | Explicit casts (`as u32`) with documented rationale |
| No dynamic memory in safety paths | Bounded `Vec` allocations; no unbounded growth |
| Single exit point | `Result<T>` propagation with `?`; no early `return` in hot paths |
| No recursion | All functions are iterative |
| Defensive coding | `get()` instead of index `[]`; no `unwrap()` in production |

The workspace `Cargo.toml` enforces:

```toml
[workspace.lints.rust]
unsafe_code = "deny"
missing_docs = "warn"
```

---

## ISO 9001 – Quality Management Systems

nixy-edge follows ISO 9001 principles for software quality:

| Principle | Implementation |
|-----------|---------------|
| Customer focus | Competitor analysis → feature roadmap |
| Leadership | Architecture Decision Records (ADRs) in `docs/` |
| Process approach | Defined crate interfaces with stable public APIs |
| Continual improvement | Semantic versioning; CHANGELOG |
| Evidence-based decisions | Test coverage; CI pipeline |
| Traceability | Every safety requirement mapped to a code location |

---

## SAE Standards

| Standard | Relevance | Implementation |
|----------|-----------|---------------|
| SAE J1939 | Heavy-duty vehicle network protocol | `nixy-canbus` PGN decode |
| SAE J1939-21 | Data link layer | `CanFrame` extended ID parsing |
| SAE J1939-71 | Vehicle application layer | Signal decode (EEC1, CCVS, ET1…) |
| SAE J1939-73 | Diagnostics (DM messages) | `DM1` PGN → `DiagnosticTroubleCode` |
| SAE J3061 | Cybersecurity guidebook | OTA SHA-256 integrity; TLS MQTT |
| SAE J1045 | Vehicle Identification Number | `Vin` type with ISO 3779 validation |
| FMCSA 49 CFR §395 | Hours-of-Service | `HoursOfService` struct |
| FMCSA 49 CFR §396.11 | DVIR | `InspectionReport` struct |

---

## AUTOSAR (Adaptive Platform)

nixy-edge is inspired by AUTOSAR Adaptive Platform concepts:

| AUTOSAR AP Module | nixy-edge Equivalent |
|-------------------|----------------------|
| Update and Configuration Management (UCM) | `nixy-ota` |
| Diagnostics (DM) | `nixy-canbus` DM1 decoding + `nixy-safety` DTC tracking |
| Communication Management (CM) | `nixy-mqtt` |
| Execution Management | `systemd` service (NixOS module) |
| Platform Health Management (PHM) | `nixy-safety` watchdog + monitor |
| Crypto | SHA-256 OTA payload verification (`sha2` crate) |

---

## Cryptographic Security (SAE J3061)

| Mechanism | Implementation |
|-----------|---------------|
| OTA payload integrity | SHA-256 hash (`sha2` crate) |
| OTA transport security | MQTT over TLS (rumqttc + rustls) |
| Reserved: payload authentication | Ed25519 signature field in `OtaManifest` |
| Reserved: mutual TLS | rumqttc client certificate support |

---

## Test Coverage Summary

| Crate | Tests |
|-------|-------|
| `nixy-common` | 8 (ASIL levels, VIN including lowercase forbidden chars, DTC display) |
| `nixy-canbus` | 8 (frame encoding, J1939 decode, PGN coverage) |
| `nixy-telemetry` | 14 (GPS, engine, fuel, driver events, vehicle state) |
| `nixy-mqtt` | 2 (topic builder, doc-test compile check) |
| `nixy-ota` | 7 (hash verify, state machine transitions, display) |
| `nixy-safety` | 8 (monitor states, watchdog timing) |
| `nixy-fleet` | 14 (registry, HOS, safety score, maintenance by km+hours, alerts) |
| `nixy-edge` | 1 (config parsing) |
| **Total** | **63** |
