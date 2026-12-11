# Architecture decision log

This log records choices that would be easy to lose or reopen without context.
Use the [architecture roadmap](architecture.md#milestones) for acceptance
criteria and the [development guide](development.md) for commands. When a
decision changes, record what replaced it and why; don't turn this into a
session transcript or a second backlog.

## 1. Organize by what a component does, not by compiler target

Use one Cargo workspace with separate native, WASM, and Cortex-M checks.
`apps/` contains programs running on an OS or in a browser. `firmware/`
contains code running directly on the STM32. `crates/` is for shared Rust
libraries, and `hosts/` describes how to deploy and run software. A Pi
gateway is a Linux app even though the Pi is embedded hardware. The Pi and
Ubuntu server can share a compiler target without sharing a deployment
definition. Cargo's generated `target/` directory isn't source or deployment
configuration.

Keep planned entry points visible as source placeholders. Register a Cargo
package when it has working code and a clear purpose, not just to mirror
every box in the blueprint.

## 2. Simulate the node; run the real gateway and server

The local bench simulates telemetry from an STM32. It runs the actual gateway
and fleet server executables, not emulated Pi or Ubuntu images. The first
browser view is a fixed data-flow diagram, not an electrical circuit designer.
This keeps the path portable to a real Pi without replacing the transport.

The reference bench uses native Zenoh for both traffic legs and the fleet
server's HTTP API for the Leptos/WASM dashboard. Keep those boundaries even
if the bench runs on one laptop. Zenoh's native runtime does not support Tokio's
`current_thread` scheduler; the bench binaries use the multithread scheduler
with one worker rather than switching to `current_thread` to save threads.

## 3. Prove persistence and replay before expanding the platform

The live bench proved one simulator can send readings through the gateway
to the API and the dashboard. Its in-memory history is not durable, and the
simulator currently reuses its record sequence after restart. Neither is
proof that replay works.

The next bench slice is durable gateway buffering and idempotent server
ingestion. Start with SQLite on the gateway and PostgreSQL on the server;
these are planned, not deployed. Preserve source record identity, make the
server acknowledge only after a committed write, and remove buffered records
only after that acknowledgment. Verify an outage by cutting the upstream
path while collection continues, restarting the gateway, then checking that
the expected readings reach the server without duplicate rows. Keep model
training, signed OTA, and other later steps out of that slice.

## 4. Report what the telemetry actually proves

Topology is not health. The dashboard warns after five seconds without a
received reading in the one-second bench, keeps the last values visible, and
clears the warning when telemetry resumes. Freshness comes from the server's
receipt time, so polling an unchanged history never counts as a new reading.
Stale telemetry does not identify which hop failed. Similarly, a desired
configuration is not proof of application; show applied only after the
target acknowledges the revision.

The managed bench does not expose per-device Zenoh tokens in the dashboard.
The controller's shared router could see an STM32 token with the Pi gateway
off, even though no reading could reach the fleet server. For the first
hardware topology the Pi is the STM32's only upstream path; a Pi outage
must not be presented as evidence that the STM32 itself is off.

## 5. Separate simulator controls from fleet commands

The simulator page controls local bench processes and test inputs. It stays
available when the fleet server is off, and process state is separate from
telemetry health. In the managed bench the controller owns the local Zenoh
router, so switching the gateway process off does not disconnect the node and
server from the routing fabric. The dashboard can later request authorized
fleet operations such as config changes and signed OTA, but it does not stop
bench processes or write simulated registers. This keeps test controls out of the fleet API
and lets us test the real command path against simulated devices.

## 6. Keep field links separate from gateway uplinks

The Zenoh-to-Zenoh bench proves the reference data path; it is not a
requirement for third-party sensors. Translate field protocols at their
adapter boundary and keep buffering, replay, and the fleet API independent
of the input radio or bus. For example, a BLE sensor can report through an
Ethernet-connected gateway without either the sensor or the dashboard
knowing which uplink was used.
