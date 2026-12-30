# Raspberry Pi deployment (planned; hardware-gated)

Own the Pi gateway service definitions and, later, the offline NixOS image and
signed OS update configuration. The container-verifiable M4 (M4-1..M4-14) and
M5 (M5-1..M5-11) slices are checked without hardware; the procedures below
need a Raspberry Pi and are hardware-gated.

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

## Advisory inference notes (M5)

The [M5 scale and analytics plan](../../docs/m5-scale-analytics.md) selects
server-side inference in `fleet-server` for M5; the Pi deployment stays the
`edge-gateway` spool plus `ota-agent`, and no Pi runtime or new Zenoh message
is required. Signed `model` packages are built on the signing host with
`cargo xtask model-package` (target `fleet-server`, or `pi-gateway` if the
edge decision selects it) and loaded with:

```sh
fleet-server --db <path> --ota-trusted-keys <keys> \
  --advisory-model-package <model-v1.nixyota> 127.0.0.1:0
curl --fail http://127.0.0.1:8080/advisories
```

Startup verifies the package against the operator trust list (public keys
only; never copy a private seed to the Pi); `--advisory-canary-node <32 hex>`
restricts scoring to one node. Offline training and evaluation run on the host
with `model-trainer` (`export`, `train`, `eval --gate`); see
[`apps/model-trainer/README.md`](../../apps/model-trainer/README.md) and the
[plan §4.2 and §4.4](../../docs/m5-scale-analytics.md#42-training-data-dataset-schema-and-storageingestion-measurement).
Edge inference on the Pi is only selected after M5-H1 measures it.

## Physical validation (M5-H1)

Not yet recorded — hardware-gated. The exact hardware, procedure, and values
to record are in the
[M5 scale and analytics plan §6.1](../../docs/m5-scale-analytics.md#61-pi-inference-latency-memory-cpu-and-storage-measurement-m5-h1):
release `model-trainer`/`fleet-server`/`edge-gateway` wall/CPU/RSS,
per-reading scoring latency, and binary size; the server path on the Pi with
`--advisory-model-package` and `GET /advisories`; storage bytes/row and
WAL/spool measurements on the Pi filesystem; the comparison against the budget
(model load ≤100 ms, per-reading score ≤1 ms, incremental RSS ≤16 MiB,
binary-size increase ≤5 MiB); and an explicit edge-vs-server eligibility
decision.

Append the M5-H1 run here with the date, commit SHA, Pi model/OS/kernel and
filesystem, target triple, binary and artifact SHA-256s, dataset SHA-256,
trusted public keys/key ids (never private keys), raw measurements, budget
comparison, and decision.

## Physical evidence (M5-H2)

Not yet recorded — hardware-gated. The real field telemetry capture, labeling,
and baseline accuracy procedure is in the
[M5 scale and analytics plan §6.2](../../docs/m5-scale-analytics.md#62-real-field-telemetry-capture-and-baseline-accuracy-evaluation-m5-h2):
capture window and hardware, `model-trainer export --db <fleet.db> --out
field-v1.jsonl`, the technician-labeled dataset with SHA-256 and label counts,
and the `model-trainer eval --model <model.json> --dataset field-v1.jsonl --out
field-eval-v1.json --gate` report with limitations. Record MCU-side
observations in [`firmware/stm32-node/README.md`](../../firmware/stm32-node/README.md);
keep synthetic fixture metrics separate from field metrics.

## Physical evidence (M5-H3)

Not yet recorded — hardware-gated. The real fleet canary model rollout and
technician feedback procedure is in the
[M5 scale and analytics plan §6.3](../../docs/m5-scale-analytics.md#63-real-fleet-canary-model-rollout-and-technician-feedback-m5-h3):
pre-rollout historical-label evaluation reports, signed package hashes, public
keys/key ids (never private keys), canary scope (`--advisory-canary-node` or an
M4 ordered-device rollout with the Pi first), advisory alerts shown,
technician feedback outcomes (`Confirmed Fault`, `False Positive`, `Actual
Root Cause / Part Replaced`), the promotion decision (restart without
`--advisory-canary-node` or complete the M4 rollout), and any discrepancies.

Physical evidence stays in these sections only and is never mixed into the
container results in the [M5 plan](../../docs/m5-scale-analytics.md) or the
bench checks.
