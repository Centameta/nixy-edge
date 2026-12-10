# Architecture and roadmap

The first deployment is an internal bench: two simulated nodes and a Raspberry
Pi gateway on an existing Wi-Fi network. Zenoh is the intended transport from
nodes to the Pi and from the Pi to the cloud. The phone may become a second
gateway and a local service tool; the Pi can also become a source node.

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
| M2. Hardware and offline recovery | Exercise the Pi as a source, add a physical node, and test link loss, reboot, capacity limits, and recovery. Decide whether nodes retain readings with neither gateway available. |
| M3. Mobile gateway | Collect and plot data locally, upload it when connected, deduplicate across phone and Pi, and manage local configuration without silently overriding cloud changes. |
| M4. Signed OTA | Prove verified installation, failed-update recovery and rollback, rollout status, and mobile-assisted delivery. Treat Pi OS and MCU firmware updates separately. |
| M5. Firmware, scale, and analytics | Add a reference STM32/Embassy node, measure storage and ingestion needs, and introduce advisory analytics only when there's data to validate them. |

Build runnable components under `apps/`, shared libraries under `crates/`,
firmware under `firmware/`, and deployment definitions under `hosts/` as each
gains a working consumer. The gateway must save readings independently of
Zenoh and keep them until the cloud acknowledges durable storage. Before
remote management, define who may issue a config and how the target is
authenticated; artifact verification for OTA is a separate trust boundary.
