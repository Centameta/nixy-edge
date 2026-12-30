# Raspberry Pi deployment (planned; hardware-gated)

Own the Pi gateway service definitions and, later, the offline NixOS image and
signed OS update configuration. The container-verifiable M4 slice
(M4-1..M4-14) is checked without hardware; the procedures below need a
Raspberry Pi and are hardware-gated.

First deploy the gateway as a restartable service with a persistent
[Turso spool](../../docs/decisions.md#7-select-rust-components-by-milestone)
on the bench Pi. Verify transaction and restart durability on that Pi before
counting the spool as ready.

## OTA deployment notes (M4)

The signed OTA path from the [M4 signed OTA plan](../../docs/m4-signed-ota.md)
installs a signed `pi-os` host bundle under a versioned root with an atomic
`current` symlink:

- `ota-agent --root /opt/nixy --state /opt/nixy/ota.db --device-id
  pi-gateway-01 --target pi-gateway --trusted-keys /etc/nixy/ota-keys.json`
  verifies packages against the operator trust list (public keys only; never
  copy a private seed to the Pi), stages releases under `/opt/nixy/releases/`,
  runs the manifest health check, and switches `/opt/nixy/current`.
- [`systemd/nixy-gateway.service`](systemd/nixy-gateway.service) runs
  `/opt/nixy/current/bin/edge-gateway` with the Pi spool. Give the agent
  `--restart-command` with
  [`systemd/restart-gateway.sh`](systemd/restart-gateway.sh), so that the
  gateway starts from the new release after an activation; the agent needs the
  right to restart that service. Both files are untested on a Pi. The agent
  exposes a
  loopback-only `GET /api/status` (default `127.0.0.1:8084`).
- Signed `pi-os` bundles are built on the signing host with `cargo xtask
  ota-package`; upload them to the fleet server with `POST /ota/packages` and
  roll them out with `POST /ota/rollouts`. See
  [`apps/ota-agent/README.md`](../../apps/ota-agent/README.md),
  [`apps/fleet-server/README.md`](../../apps/fleet-server/README.md#signed-ota),
  and [`crates/ota/README.md`](../../crates/ota/README.md).
- M4 proves a signed host software bundle, not a full OS image; full Pi OS
  image updates remain a follow-up.

## Physical validation (M4-H1)

Not yet recorded — hardware-gated. The exact hardware, procedure, and values to
record are in the
[M4 signed OTA plan §6.1](../../docs/m4-signed-ota.md#61-pi-oshost-bundle-install-rollback-and-power-loss-m4-h1):
operator key setup (public key/key id only), baseline v1 install, signed v2
update, failed-health v3 rollback, power cut during v4 activation and
recovery, and reboot persistence.

Append the M4-H1 run here with the date, commit SHA, Pi model/OS/kernel and
filesystem, `ota-agent` binary and package SHA-256s, trusted public keys/key
ids (never private keys), the systemd unit, state DB snapshots,
`ls -l current previous`, log excerpts for install, rollback, and recovery,
timings, and any filesystem/fsync or SD-card behavior observed. Do not claim
power-loss durability beyond what was observed.

## Physical evidence (M4-H2, M4-H3)

Not yet recorded — hardware-gated. The NUCLEO-F103RB MCU procedures are in the
[M4 signed OTA plan §6.2](../../docs/m4-signed-ota.md#62-stm32-signed-firmware-install-and-rollback-through-embassy-boot-m4-h2)
and [§6.3](../../docs/m4-signed-ota.md#63-stm32-power-loss-during-swap-and-real-bootloader-behavior-m4-h3).
Record the MCU evidence in
[`firmware/stm32-node/README.md`](../../firmware/stm32-node/README.md) and
[`firmware/stm32-bootloader/README.md`](../../firmware/stm32-bootloader/README.md);
record Pi-side UART/gateway observations here.

Physical evidence stays in these sections only and is never mixed into the
container results in the [M4 plan](../../docs/m4-signed-ota.md) or the bench
checks.
