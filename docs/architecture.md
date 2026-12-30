# Architecture and roadmap

The first planned hardware bench uses two simulated nodes and a Raspberry
Pi gateway on an existing Wi-Fi network. The reference bench uses Zenoh on
both legs, but future sensor links need not carry Zenoh. The phone is a second
gateway and a local service tool (container slice landed; physical validation
pending); the Pi can also become a source node.

The [local bench](development.md#running-the-local-bench) proves the live path
with one simulated node. It uses separate Zenoh keys for node and forwarded
telemetry; the server subscribes only to forwarded telemetry. The browser
dashboard reads the server's HTTP API, not Zenoh. All processes run on one
machine. The gateway spools readings and the server stores them durably.

See the [decision log](decisions.md) for why these boundaries and priorities
were chosen.

## Component boundaries

The [repository layout](../README.md#monorepo-layout) separates runnable
software, shared Rust libraries, board firmware, and host deployment. Build
native services, WASM, and Cortex-M packages for their own targets in the
root Cargo workspace. LabWired lives in the same repository as a separate
workspace; `cargo xtask` orchestrates checks that use both.

- The Pi gateway owns local buffering and replay. It saves readings
  independently of Zenoh and keeps them until the server acknowledges durable
  storage. The server owns cloud ingestion, the operator API, and device
  management; Ubuntu is its deployment target, not a second application.
- Cloud SQL migrations and Rust database access belong together. Database
  provisioning belongs in the Ubuntu deployment if the selected database
  requires it. Prefer Rust runtime components for the current bench;
  configuration and SQL migrations can use their native formats.
- The trainer exports a versioned model artifact. The Pi or server can load
  and score it without linking the training stack. Share feature definitions
  so training and inference interpret telemetry the same way. **M5 container
  slice landed**: `apps/model-trainer` exports, trains, and evaluates the
  schema-1 EWMA baseline, `crates/features` holds the shared fixed-point
  feature contract, `crates/inference` validates and scores the artifact, and
  `fleet-server` performs server-side scoring with signed `model` packages;
  edge inference on a Pi remains gated on M5-H1.
- Before enabling remote management, define who may issue a configuration
  and how the target is authenticated. OTA artifact verification is a
  separate trust boundary.

## Sensor links and gateway uplinks

A deployment chooses its **sensor-to-gateway link** independently from its
**gateway-to-server uplink**. These are candidate combinations, not a support
matrix:

| Layer | Examples | Boundary |
| --- | --- | --- |
| Sensor input on a device | GPIO, I2C, SPI, analog input | A sensor may be wired to an STM32 or gateway rather than be a network node. |
| Device-to-gateway link | UART/RS-485, CAN bus, BLE, Zigbee, LoRa or LoRaWAN, IP | Decode and validate link-specific input in a device or gateway adapter. An existing device does not need to speak Zenoh or Postcard. |
| Gateway-to-server uplink | IP over Ethernet or Wi-Fi with Zenoh | Choose independently of sensor links. For example, a gateway can collect BLE and CAN readings and forward both over Ethernet. |

List gateway interfaces by role in each setup. A gateway's LoRa radio or CAN
controller can be a field interface without being its server uplink. Raw LoRa
and LoRaWAN are distinct choices; a LoRaWAN deployment must account for its
network server and where readings and commands are translated.

Adapters map incoming data to a transport-independent reading model with
source identity, measurement type, and units. Transport addresses and gateway
IDs are not substitutes for source identity. Preserve a source-provided
record ID when available; for legacy devices without one, define and test
what can be deduplicated across receivers before promising duplicate-free
replay. Document whether each link supports only telemetry or also supports
configuration and OTA. The bench's fixed temperature message does not yet
define the general reading model.

## Deployment profiles

Field variants can differ in enclosure, installation, sensor workload, and
assurance requirements without changing the role of the gateway. Use the
[deployment profiles guide](deployment-profiles.md) to scope environmental,
safety, security, and quality requirements. High-rate camera, lidar, and radar
streams need explicit processing, storage, and uplink budgets.

## Foundation contract

`wire-protocol` is a transport-independent, allocation-free Postcard codec.
Zenoh messages carry one packet: a version byte followed by the versioned
message. Byte-stream transports such as UART will need their own framing.
Neither the codec nor source IDs provide authentication.

- A sample includes its original node ID, a source-assigned record ID, and a
  fixed-point temperature. Retries and alternate gateways preserve the pair
  `(node ID, record ID)` so the receiver can deduplicate without a wall clock.
- A desired config names one node, a positive revision, and a positive
  reporting interval. The node sends a distinct applied message with the same
  revision and actual interval only after applying it. Sending the desired
  configuration is not proof of application.
- Version 1 is the bench schema, not a general sensor format. The golden
  packets protect the byte contract; incompatible changes require a new version.

## Milestones

| Milestone | Outcome |
| --- | --- |
| M0. Foundation | Versioned contract, locked Rust/Nix development environment, and host and cross-target CI checks. |
| M1. Bench to cloud | Collect from two simulators over Zenoh with WAN blocked. Read back the same records after restarting the Pi service. Restore WAN, replay into a cloud store without duplicate rows, and display them on a dashboard. Change one node's reporting interval remotely and show applied only after that node confirms. |
| M2. Hardware and offline recovery | Exercise the Pi as a source, add the [NUCLEO-F103RB/BME280 telemetry node](../firmware/stm32-node/README.md), and prove one additional field link with a real device. Test field-link loss separately from uplink loss, plus reboot, capacity limits, and recovery. Decide whether nodes retain readings with neither gateway available. See [M2 hardware and offline recovery plan](m2-hardware-recovery.md) (M2-12 docs close-out at §7; container-verifiable slice M2-1..M2-12, physical-hardware split M2-13..M2-16). |
| S1. Simulated slice | Prove the workflow in simulation before the hardware cards: one command builds firmware from a device description, runs node, gateway, server and dashboard, injects four fault types, and shows each one as detected. **Done**; see [the simulated slice](sim-slice.md). The hardware cards M2-13..M2-16 come next. |
| M3. Mobile gateway | Collect and plot data locally, upload it when connected, deduplicate across phone and Pi, and manage local configuration without silently overriding cloud changes. See [M3 mobile gateway plan](m3-mobile-gateway.md) (container-verifiable slice M3-1..M3-13, physical-phone split M3-H1..M3-H2). **Container slice landed**: `apps/mobile-gateway`, the `apps/mobile-ui` PWA, phone/Pi dedupe, and the durable config conflict policy are merged; physical phone validation (M3-H1, M3-H2) is hardware-gated and records evidence in [hosts/mobile/README.md](../hosts/mobile/README.md). |
| M4. Signed OTA | Prove verified installation, failed-update recovery and rollback, rollout status, and mobile-assisted delivery. Treat Pi OS and MCU firmware updates separately. See [M4 signed OTA plan](m4-signed-ota.md) (container-verifiable slice M4-1..M4-14, physical-hardware split M4-H1..M4-H3). **Container slice landed**: `crates/ota`, `apps/ota-agent`, fleet-server rollouts and heartbeats, the mobile Updates view, the dashboard read-only status panel, and the `firmware/stm32-bootloader` Embassy Boot evaluation are merged; physical OTA validation (M4-H1..M4-H3) is hardware-gated and records evidence in [hosts/rpi/README.md](../hosts/rpi/README.md) and [firmware/stm32-node/README.md](../firmware/stm32-node/README.md). |
| M5. Scale and analytics | Measure storage and ingestion needs. Train on collected telemetry, validate a model before deployment, and prove that edge or server inference can surface an advisory alert. See [M5 scale and analytics plan](m5-scale-analytics.md) (container-verifiable slice M5-1..M5-11, physical-hardware split M5-H1..M5-H3). **Container slice landed**: storage/ingestion measurement and caps (`bench/check-scale.sh`), `crates/features`, `crates/inference`, `apps/model-trainer`, signed `model` packages (`crates/ota`, `cargo xtask model-package`), fleet-server advisory scoring with `GET /advisories`, `node-sim --replay`, and the dashboard advisory alerts panel are merged; Pi inference measurement, field telemetry capture, and fleet canary validation (M5-H1..M5-H3) are hardware-gated and record evidence in [hosts/rpi/README.md](../hosts/rpi/README.md). |

## Simulation and device management roadmap

The first slice is implemented locally, and the M4 and M5 container slices are
implemented; later slices are planned.

1. **Process controls.** The [browser-controlled bench](development.md#running-the-browser-controlled-bench)
   provides ON/OFF, process status, and logs for the STM32 simulator, Pi
   gateway, and fleet server. The controller hosts the local Zenoh router
   independently, so a gateway restart does not restart the routing fabric.
   OFF terminates a process abruptly, not electrical power-loss simulation.
   Uplink disconnect and on-disk recovery are separate future tests.
2. **Customer setups.** Move from the fixed bench to versioned definitions
   of devices, software versions, inputs, and explicit field links and
   uplinks. Give each run separate state and keep it isolated from real
   customer devices. Reference the target deployment profile and model only
   the conditions needed for the scenario. If a gateway is the only upstream
   path, losing it makes the attached devices unreachable to the server, not
   proven off.
3. **Dashboard commands.** Expose reporting-config changes through the fleet
   server once command authorization and target authentication are in place.
   Show requested separately from node-confirmed applied. M4 adds a read-only
   OTA rollout and heartbeat status panel (`id="ota-status"`) to the dashboard;
   triggering signed OTA rollouts from the dashboard remains open until
   command authorization exists. Keep Pi OS and STM32 firmware updates
   separate. M5 adds a read-only advisory alerts panel
   (`id="advisory-alerts"`) from `GET /advisories`; advisories are decision
   support only and trigger no device command.
4. **Device and circuit debugging.** Start with repeatable sensor input and
   fault injection. Add register inspection, peripheral inputs, and circuit
   interactions for supported STM32 targets using a board emulator or
   attached debug hardware. For the Pi, start with service logs and emulated
   GPIO/I/O, and use real hardware for behavior the emulator cannot model.
   Keep debug controls on the simulator side, not in the operator dashboard.

### Future product-design and environment lab

Let developers, designers, and agents propose changes to versioned circuit
and mechanical designs. Start by integrating existing ECAD/MCAD tools rather
than building editors. A setup should reference exact design revisions and
declare the connections that matter to a scenario, such as a sensor pin,
mounting location, or thermal contact. Keep design changes reviewable.

Use the [headless RC reference](development.md#running-the-headless-circuit-lab-reference)
for agents and CI environments without a screen. The
[Rust/WASM Circuit Lab](development.md#running-circuit-lab-in-a-browser)
uses the same LabWired engine, firmware, and circuit model. Compare waveforms
at matching simulation timestamps before adding interactive circuits.
Native scenario runs do not require a browser.

Start environmental simulation with one repeatable thermal scenario, without
waiting for full CAD integration. Give it a virtual clock, explicit units,
initial conditions, and expected results. Change ambient room temperature,
model how it reaches the sensor, feed the modeled sensor response into the
node, and verify what the gateway, server, and dashboard receive. Start with
a temperature step and a sensor at its limits; record the scenario inputs
and outputs so failures can be replayed.

Add coupled electrical, mechanical, or environmental models only when a
specific product question needs them. Calibrate against bench measurements;
a passing scenario verifies behavior under its model assumptions, not the
real product under all conditions. This work does not block durable replay.

## Blueprint alignment

The [Centameta blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html)
describes a direction, not the current release. Where it or an older roadmap
names another component than the one built here, the built one stays
([decision 16](decisions.md#16-the-built-stack-replaces-older-roadmaps)).
This repo proves offline
collection and replay, the container-verifiable signed OTA slice, and the M5
container analytics slice (fixed-point EWMA baseline, signed model packages,
and server-side advisory alerts); Pi edge inference, field accuracy, and
fleet canary validation are hardware-gated, and the blueprint's cloud layers
remain planned.

| Rust-first blog goal | Repo milestones and decisions |
| --- | --- |
| 1. Cargo/Nix monorepo and binary cache | M0 provides the pinned workspace and Postcard codec. Keep `rust-overlay` for now; Fenix/Crane, Attic, and Headscale/WireGuard are not configured here. Add stream framing for the M2 UART link: line-delimited ASCII frames (`encode_uart_line`/`decode_uart_line` in `crates/wire-protocol`); COBS binary framing is deferred until a link proves line framing insufficient. |
| 2. Cross-platform edge and offline OTA | M1/M2 prove the gateway and offline recovery; M3 adds the phone-side Rust gateway and Leptos/WASM PWA served on loopback ([decision 13](decisions.md#13-m3-mobile-gateway-pwa-client-phone-gateway-store-and-config-conflict-policy); container slice, physical phone validation pending); M4 adds signed `pi-os`/`stm32-node` packages, `ota-agent` activation with health-checked rollback, fleet rollouts and heartbeats, and mobile-assisted delivery ([decision 14](decisions.md#14-m4-signed-ota-package-format-separate-pi-os-and-mcu-paths-rollbackheartbeats-and-mobile-assisted-delivery); container slice landed, physical Pi validation M4-H1 pending). The 8 GB image and update-size budgets are targets to measure on hardware, not verified capabilities; M4 proves a signed host software bundle, not a full OS image. |
| 3. Cloud, dashboard, and AI | M1 targets durable ingestion and dashboard visibility; the M5 container slice adds the fixed-point EWMA baseline, signed `model` packages, server-side advisory scoring with confidence bands and `Needs Human Inspection` routing, `GET /advisories`, and a read-only dashboard advisory panel ([decision 15](decisions.md#15-m5-scale-and-analytics-fixed-point-ewma-baseline-signed-model-packages-advisory-alerts-and-growth-caps); container slice landed, Pi edge inference and field accuracy hardware-gated in M5-H1/M5-H2). The [stack decision](decisions.md#7-select-rust-components-by-milestone) selects Turso for the gateway spool and SQLite for the fleet store rather than adopting the blueprint's PostgreSQL stack. |
| 4. Embassy on STM32 | M2 covers physical telemetry; M4 covers signed MCU firmware updates separately from Pi OS updates: `firmware/stm32-bootloader` is a compile/link-verified Embassy Boot evaluation with host-tested §4.7.2 layout constants, while swap/revert/power-loss behavior is hardware-gated (M4-H2, M4-H3) and recorded in [firmware/stm32-bootloader/README.md](../firmware/stm32-bootloader/README.md). Compiling the codec for Cortex-M does not validate STM32 firmware. |
