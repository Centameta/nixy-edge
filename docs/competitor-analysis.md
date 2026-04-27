# Competitor Analysis: Sibros · Geotab · Samsara · Motive · Fleetio

This document summarises the key products and features of nixy-edge's
principal competitors and maps them to the features implemented in this
codebase.

---

## 1. Sibros

**Focus:** Deep Connected Platform (DCP) – OEM-level vehicle connectivity.

| Product / Feature | Detail |
|-------------------|--------|
| Deep Connected Platform | End-to-end vehicle data management for OEMs |
| **Full OTA** | ECU firmware, software configs, calibration files – unique among competitors |
| **CAN / J1939** | Bi-directional, raw CAN data logging and signal decoding |
| Remote diagnostics | UDS / OBD-II over-the-air |
| Recall management | Targeted software campaign delivery |
| Data lake | Structured vehicle-data storage for OEM analytics |
| Target customers | OEMs, Tier-1 suppliers |

**nixy-edge parity:** `nixy-ota` (full ECU OTA), `nixy-canbus` (J1939),
`nixy-telemetry` (structured data).

---

## 2. Geotab (MyGeotab)

**Focus:** Scalable fleet telematics with open API ecosystem.

| Product / Feature | Detail |
|-------------------|--------|
| GO device | Plug-in OBD-II / J-Bus hardware dongle |
| **CAN / J1939 / J1708** | Full heavy-duty vehicle diagnostics |
| GPS tracking | Real-time and historical |
| Driver scoring | Harsh events, idling, speeding |
| Fuel management | Consumption, idle reports |
| ELD / HOS | Electronic Logging Device compliance |
| Maintenance | Service schedules, odometer-triggered alerts |
| Open Marketplace | Third-party integrations |
| SDK / API | Full REST API |

**nixy-edge parity:** `nixy-canbus` (J1939 / J1708 signals),
`nixy-telemetry` (GPS, engine, fuel), `nixy-fleet` (driver scoring,
maintenance schedules, ELD/HOS), `nixy-mqtt` (open data publishing).

---

## 3. Samsara

**Focus:** Connected operations with AI safety and video.

| Product / Feature | Detail |
|-------------------|--------|
| Vehicle gateway | LTE-connected telematics hardware |
| **AI dashcams** | Real-time in-cab coaching, automatic event detection |
| Driver safety score | 0–100 composite score based on harsh events |
| Real-time GPS | Sub-second updates |
| Geofencing | Entry/exit alerts |
| Maintenance | Service intervals, DTC alerts |
| Workflows | Digital inspection forms (DVIR) |
| Compliance | FMCSA ELD, DVIR, IFTA |
| Video query | Fleet-wide historical video search |

**nixy-edge parity:** `nixy-telemetry` (GPS, driver events),
`nixy-fleet` (safety score, geofence alerts, DVIR inspection reports,
ELD/HOS), `nixy-safety` (DTC-triggered safety events).

---

## 4. Motive (formerly KeepTruckin)

**Focus:** Compliance-first fleet management for trucking fleets.

| Product / Feature | Detail |
|-------------------|--------|
| ELD device | FMCSA-certified electronic logging |
| **HOS compliance** | 11/14-hour, 60/70-hour, 34-hour restart rules |
| GPS tracking | Historical playback |
| Dashcam | Event-triggered video clips |
| Dispatch | Load management, driver assignment |
| Fuel management | IFTA mileage, idle reporting |
| Driver coaching | In-app feedback |
| Maintenance | Preventive maintenance scheduling |

**nixy-edge parity:** `nixy-fleet::driver` (HOS tracking, duty-status
enum, compliance checks), `nixy-fleet::maintenance` (preventive maintenance
schedules), `nixy-telemetry` (fuel, GPS).

---

## 5. Fleetio

**Focus:** Fleet maintenance and asset lifecycle management.

| Product / Feature | Detail |
|-------------------|--------|
| Work orders | Digital maintenance work orders |
| Preventive maintenance | Odometer / time-based schedules |
| **Parts inventory** | Parts tracking, low-stock alerts |
| Inspections | DVIR-style digital inspection forms |
| Fuel tracking | Manual fuel entries |
| Vendor management | Service provider records |
| Reporting | Fleet cost, utilisation, downtime |
| Integrations | Geotab, Samsara, Zubie telematics |

**nixy-edge parity:** `nixy-fleet::maintenance` (work orders,
inspection reports, preventive schedules, parts usage tracking).

---

## Feature Coverage Matrix

| Feature | Sibros | Geotab | Samsara | Motive | Fleetio | nixy-edge |
|---------|:------:|:------:|:-------:|:------:|:-------:|:---------:|
| Full ECU OTA | ✅ | ❌ | ❌ | ❌ | ❌ | ✅ |
| CAN / J1939 | ✅ | ✅ | ✅ | ✅ | via API | ✅ |
| GPS tracking | ✅ | ✅ | ✅ | ✅ | via API | ✅ |
| Driver safety score | ❌ | ✅ | ✅ | ✅ | ❌ | ✅ |
| HOS / ELD | ❌ | ✅ | ✅ | ✅ | ❌ | ✅ |
| DVIR inspections | ❌ | ✅ | ✅ | ❌ | ✅ | ✅ |
| Maintenance schedules | ❌ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Parts tracking | ❌ | ❌ | ❌ | ❌ | ✅ | ✅ |
| MQTT open protocol | ❌ | ❌ | ❌ | ❌ | ❌ | ✅ |
| ISO 26262 / ASIL C-D | ❌ | ❌ | ❌ | ❌ | ❌ | ✅ |
| NixOS-native | ❌ | ❌ | ❌ | ❌ | ❌ | ✅ |
| Open-source | ❌ | ❌ | ❌ | ❌ | ❌ | ✅ |

---

## Differentiators of nixy-edge

1. **Safety-certified architecture** – ISO 26262 ASIL C-D from day one.
2. **Full OTA** comparable only to Sibros – including ECU firmware.
3. **Open standards** – MQTT, J1939, NixOS instead of proprietary lock-in.
4. **Memory safety** – implemented in Rust; no unsafe blocks.
5. **Reproducible deployments** – NixOS flake ensures bit-for-bit reproducibility.
6. **Edge-first** – designed to operate with intermittent connectivity.
