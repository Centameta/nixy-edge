# nixy-edge Architecture

## Overview

nixy-edge is a **safety-critical automotive fleet management daemon** running
on NixOS-based edge devices (telematics control units, on-board computers).
It processes real-time vehicle data from the CAN bus, publishes it over MQTT,
manages over-the-air updates, and enforces ISO 26262 safety requirements.

```
┌─────────────────────────────────────────────────────────────────────┐
│                        nixy-edge daemon                             │
│                                                                     │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────────────────┐  │
│  │  nixy-canbus │  │nixy-telemetry│  │      nixy-safety         │  │
│  │              │  │              │  │  ISO 26262 / ASIL C-D    │  │
│  │  J1939 / CAN │─►│  GPS  Engine │  │  SafetyMonitor  Watchdog │  │
│  │  Frame decode│  │  Fuel  Driver│  └──────────────────────────┘  │
│  └──────┬───────┘  └──────┬───────┘                                │
│         │                 │                                         │
│         └────────┬────────┘                                         │
│                  ▼                                                   │
│         ┌────────────────┐   ┌──────────────┐   ┌───────────────┐  │
│         │   nixy-mqtt    │   │   nixy-ota   │   │  nixy-fleet   │  │
│         │  MQTT publish  │   │  OTA updates │   │ Vehicle / HOS │  │
│         │  & subscribe   │   │  SHA-256 sig │   │ Maintenance   │  │
│         └───────┬────────┘   └──────────────┘   └───────────────┘  │
└─────────────────┼───────────────────────────────────────────────────┘
                  │ MQTT (TLS)
                  ▼
        ┌─────────────────┐
        │  Fleet back-end │  (cloud / on-premise)
        │  MQTT broker    │
        │  Dashboard      │
        └─────────────────┘
```

## Crate structure

| Crate | Responsibility |
|-------|---------------|
| `nixy-common` | Shared types, error handling, ASIL levels, VIN, timestamps |
| `nixy-canbus` | CAN frame I/O, J1939 PGN decoding (EEC1, CCVS, ET1, LFE, DM1…) |
| `nixy-telemetry` | GPS, engine, fuel, driver-event data models and pipeline |
| `nixy-mqtt` | Async MQTT client; topic builder; JSON publish helpers |
| `nixy-ota` | OTA manifest parsing, SHA-256 verification, update state machine |
| `nixy-safety` | ISO 26262 safety monitor, software watchdog, DTC tracking |
| `nixy-fleet` | Vehicle registry, driver management, HOS, maintenance, alerts |
| `nixy-edge` | Main binary – CLI, config loading, subsystem orchestration |

## Data flow

```
CAN bus (J1939)
      │
      ▼
CanInterface::recv() → CanFrame
      │
      ▼
J1939Frame::from_can_frame() → J1939Signal
      │                        (EngineSpeedRpm, VehicleSpeedKmh,
      │                         CoolantTempC, FuelRateLph, …)
      ▼
VehicleState (aggregated snapshot)
      │
      ├──► SafetyMonitor::report()   (threshold checks → safe state)
      │
      ├──► MqttClient::publish_json()
      │        nixy/{vid}/telemetry/state
      │        nixy/{vid}/telemetry/gps
      │        nixy/{vid}/telemetry/engine
      │
      └──► VehicleRegistry::get_mut() (update odometer, engine hours)
                │
                └──► MaintenanceSchedule::is_due() → Alert
```

## MQTT topic map

| Topic (Publish) | Payload type |
|-----------------|-------------|
| `nixy/{vid}/telemetry/state` | `VehicleState` JSON |
| `nixy/{vid}/telemetry/gps` | `GpsData` JSON |
| `nixy/{vid}/telemetry/engine` | `EngineData` JSON |
| `nixy/{vid}/telemetry/fuel` | `FuelData` JSON |
| `nixy/{vid}/telemetry/driver_events` | `DriverEvent` JSON |
| `nixy/{vid}/safety/events` | `SafetyEvent` JSON |
| `nixy/{vid}/ota/status` | `UpdateState` JSON |

| Topic (Subscribe) | Handler |
|-------------------|---------|
| `nixy/{vid}/commands/ota_trigger` | Trigger OTA check |
| `nixy/{vid}/commands/reset_safety` | Reset safety monitor |
| `nixy/{vid}/commands/#` | Generic command handler |

## OTA update flow

```
Idle ──► Checking ──► Downloading ──► Verifying ──► Applying
          │                                            │
          └── (no update) ──► Idle        Complete ◄──┘
                                             │
                                          Failed ──► RollingBack ──► Idle
```

1. Periodic timer or MQTT command triggers `OtaManager::check_for_update()`.
2. If a new manifest is found, the package is downloaded and SHA-256 verified.
3. On NixOS the apply step calls `nixos-rebuild switch --flake …`.
4. If apply fails the daemon rolls back to the previous known-good generation.

## Configuration

The daemon reads `/etc/nixy-edge/config.toml`:

```toml
[vehicle]
vin = "1HGCM82633A004352"
make = "Volvo"
model = "FH 16"
year = 2023

[mqtt]
host = "mqtt.fleet.example.com"
port = 1883
client_id = "nixy-edge-001"

[ota]
server_url = "https://update.nixy-edge.io"
current_version = "1.0.0"
check_interval_secs = 3600

[safety]
watchdog_timeout_secs = 30
max_fault_count = 5

[canbus]
interface = "can0"
bitrate = 250000
```
