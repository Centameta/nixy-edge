# nixy-edge

**Automotive fleet management daemon for NixOS-based edge devices.**

nixy-edge is an open-source, safety-critical vehicle telematics and fleet
management platform built with **Rust**, **MQTT**, **NixOS**, **OTA**, **CAN bus**,
and **J1939**.  It competes feature-for-feature with proprietary platforms such as
[Sibros](https://www.sibros.tech), [Geotab](https://www.geotab.com),
[Samsara](https://www.samsara.com), [Motive](https://www.gomotive.com), and
[Fleetio](https://www.fleetio.com) while adding:

* **Full ISO 26262 ASIL C-D safety compliance** – including software watchdog,
  safety monitor, and DTC tracking.
* **Reproducible edge deployments** via NixOS flakes.
* **Open standards** – MQTT, J1939, SAE, AUTOSAR instead of vendor lock-in.
* **Memory safety** – zero unsafe code, enforced at workspace level.

---

## Rust-first fleet architecture

nixy-edge implements the edge-tier role in Centameta's [Unified Rust-First Fleet & AI Architectural Blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html). It keeps vehicle ingestion and the safety-critical runtime in Rust and NixOS, while exposing the fleet boundary through open MQTT and J1939/CAN interfaces.

The primary architecture currently provided in this repository is Rust + NixOS + MQTT + CAN/J1939. Future layers may add a shared Rust data schema and Zenoh transport for integration with a Rust Axum server, telemetry database, ML inference worker, and dashboard.

---

## Feature Matrix

| Feature | nixy-edge | Sibros | Geotab | Samsara | Motive | Fleetio |
|---------|:---------:|:------:|:------:|:-------:|:------:|:-------:|
| Full ECU OTA (firmware + config) | ✅ | ✅ | ❌ | ❌ | ❌ | ❌ |
| CAN / J1939 decoding | ✅ | ✅ | ✅ | ✅ | ✅ | via API |
| GPS tracking | ✅ | ✅ | ✅ | ✅ | ✅ | via API |
| Driver safety score | ✅ | ❌ | ✅ | ✅ | ✅ | ❌ |
| HOS / ELD compliance | ✅ | ❌ | ✅ | ✅ | ✅ | ❌ |
| DVIR inspection reports | ✅ | ❌ | ✅ | ✅ | ❌ | ✅ |
| Preventive maintenance | ✅ | ❌ | ✅ | ✅ | ✅ | ✅ |
| Parts inventory tracking | ✅ | ❌ | ❌ | ❌ | ❌ | ✅ |
| MQTT open data protocol | ✅ | ❌ | ❌ | ❌ | ❌ | ❌ |
| ISO 26262 / ASIL C-D | ✅ | ❌ | ❌ | ❌ | ❌ | ❌ |
| MISRA-aligned coding | ✅ | ❌ | ❌ | ❌ | ❌ | ❌ |
| NixOS-native | ✅ | ❌ | ❌ | ❌ | ❌ | ❌ |
| Open-source | ✅ | ❌ | ❌ | ❌ | ❌ | ❌ |

---

## Architecture

```
┌─────────────────────────────────────────────────────────────────────┐
│                        nixy-edge daemon                             │
│                                                                     │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────────────────┐  │
│  │  nixy-canbus │  │nixy-telemetry│  │      nixy-safety         │  │
│  │  J1939 / CAN │─►│  GPS  Engine │  │  ISO 26262 / ASIL C-D    │  │
│  │  Frame decode│  │  Fuel  Driver│  │  SafetyMonitor  Watchdog │  │
│  └──────┬───────┘  └──────┬───────┘  └──────────────────────────┘  │
│         └────────┬────────┘                                         │
│                  ▼                                                   │
│  ┌────────────────┐  ┌──────────────┐  ┌───────────────────────┐   │
│  │   nixy-mqtt    │  │   nixy-ota   │  │      nixy-fleet       │   │
│  │  MQTT publish  │  │  Full ECU OTA│  │  Registry  HOS  DVIR  │   │
│  │  & subscribe   │  │  SHA-256 sig │  │  Maintenance  Alerts  │   │
│  └───────┬────────┘  └──────────────┘  └───────────────────────┘   │
└──────────┼──────────────────────────────────────────────────────────┘
           │ MQTT (TLS 1.3)
           ▼
  ┌─────────────────┐
  │  Fleet back-end │
  │  MQTT broker    │
  │  Dashboard API  │
  └─────────────────┘
```

See [docs/architecture.md](docs/architecture.md) for full detail.

---

## Crate Structure

| Crate | Description |
|-------|-------------|
| [`nixy-common`](crates/nixy-common) | Shared types, error handling, ASIL levels, VIN validation |
| [`nixy-canbus`](crates/nixy-canbus) | CAN frame I/O, J1939 PGN decoding |
| [`nixy-telemetry`](crates/nixy-telemetry) | GPS, engine, fuel, and driver-event data models |
| [`nixy-mqtt`](crates/nixy-mqtt) | Async MQTT client and topic builder |
| [`nixy-ota`](crates/nixy-ota) | OTA manifest, SHA-256 verification, update state machine |
| [`nixy-safety`](crates/nixy-safety) | ISO 26262 safety monitor and software watchdog |
| [`nixy-fleet`](crates/nixy-fleet) | Vehicle registry, driver HOS, maintenance, alerts |
| [`nixy-edge`](crates/nixy-edge) | Main binary – CLI, config, subsystem orchestration |

---

## Tech Stack

| Component | Technology |
|-----------|-----------|
| Language | **Rust** (memory-safe, zero unsafe blocks) |
| Messaging | **MQTT** v3.1.1 (rumqttc, TLS via rustls) |
| OS / Deployment | **NixOS** (reproducible, atomic updates) |
| OTA | **SHA-256 verified packages** + NixOS `nixos-rebuild switch` |
| Vehicle bus | **CAN bus** / **J1939** (SAE J1939-21/71/73) |
| Async runtime | **Tokio** |
| Serialization | **serde** + JSON |

---

## Safety Standards

| Standard | Level | Notes |
|----------|-------|-------|
| ISO 26262 | ASIL C–D | Functional safety; watchdog, safety monitor, DTC |
| ISO 9001 | — | Quality management; test coverage, traceability |
| SAE J1939 | — | CAN bus protocol; PGN decoding |
| SAE J3061 | — | Cybersecurity; OTA integrity, TLS transport |
| AUTOSAR AP | — | UCM (OTA), PHM (watchdog), CM (MQTT) concepts |
| MISRA | — | No unsafe, no unwrap, exhaustive match, no panics |
| FMCSA 49 CFR §395 | — | Hours-of-Service (ELD) |

See [docs/safety-compliance.md](docs/safety-compliance.md) for full detail.

---

## Getting Started

### Development shell (NixOS / nix with flakes)

```bash
nix develop
cargo build
cargo test
cargo clippy
cargo doc --open
```

### Traditional Rust

```bash
# Prerequisites: Rust stable ≥ 1.75
cargo build --release
cargo test
```

### Run the daemon

```bash
# Create a minimal config
cat > /tmp/nixy-edge-config.toml << 'EOF'
[vehicle]
vin = "1HGCM82633A004352"
make = "TestVehicle"
model = "Edge-1"
year = 2024

[mqtt]
host = "localhost"
port = 1883
client_id = "nixy-edge-dev"

[ota]
server_url = "https://update.nixy-edge.io"
current_version = "0.1.0"

[safety]
watchdog_timeout_secs = 30
max_fault_count = 5

[canbus]
interface = "vcan0"
bitrate = 250000
EOF

./target/release/nixy-edge --config /tmp/nixy-edge-config.toml
```

### NixOS system integration

```nix
# In your NixOS configuration:
{
  imports = [ nixy-edge.nixosModules.default ];

  services.nixy-edge = {
    enable = true;
    configFile = "/etc/nixy-edge/config.toml";
  };
}
```

---

## Documentation

* [Architecture](docs/architecture.md) – system design, data flow, MQTT topics
* [Competitor Analysis](docs/competitor-analysis.md) – Sibros, Geotab, Samsara, Motive, Fleetio
* [Safety Compliance](docs/safety-compliance.md) – ISO 26262, MISRA, SAE, AUTOSAR

---

## License

MIT – see [LICENSE](LICENSE).
