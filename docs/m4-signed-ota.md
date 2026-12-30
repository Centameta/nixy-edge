# M4 signed OTA: signed packages, health-checked activation, rollback, rollout status, and mobile-assisted delivery

Status: **active plan for the M4 signed OTA slice** · Last checked: 2026-12-28

This document fixes the next milestone from
[`docs/architecture.md` §Milestones](architecture.md#milestones) and serves
**company roadmap Phase 4** (Hardware Track A: edge telemetry collector —
Operational Governance "Signed OTA Updates & Heartbeats": signed containers
with automatic rollback on failed health checks and device-heartbeat alerts).
It closes the **M4 outcome**: prove verified installation, failed-update
recovery and rollback, rollout status, and mobile-assisted delivery. Treat Pi
OS and MCU firmware updates separately.

That roadmap is background only: the built stack replaces its component choices
([decision 16](decisions.md#16-the-built-stack-replaces-older-roadmaps)).

The slice splits in two:

- **Container-verifiable (M4-1 .. M4-14):** a signed update package format and
  Ed25519 verification tooling (`crates/ota`, `xtask`), a Linux gateway/host
  update agent (`apps/ota-agent`) with staged install, health-checked
  activation, automatic rollback and interrupted-update recovery, a durable
  fleet-server rollout/heartbeat store and API (`crates/storage`,
  `apps/fleet-server`), mobile-assisted delivery through the M3
  `mobile-gateway` store/API and PWA (`apps/mobile-ui`), read-only rollout
  status in `apps/dashboard`, and MCU image signature/verification tooling
  plus an Embassy Boot evaluation and buildable bootloader skeleton
  (`firmware/stm32-bootloader`). All of it runs with `cargo`, `trunk`, `bash`,
  and headless Chrome in this container.
- **Hardware-gated (M4-H1, M4-H2, M4-H3):** installing and rolling back the
  signed `pi-os` host bundle on a real Raspberry Pi (including a power cut
  during activation), installing and rolling back signed STM32 firmware
  through Embassy Boot on a real NUCLEO-F103RB, and interrupting power during
  the STM32 swap/revert. These need hardware the owner must provide; their
  procedures and the evidence to record are in
  [§6](#6-physical-hardware-validation-hardware-gated).

Simulation and container results (loopback Zenoh benches, fixture packages,
headless Chrome, cross-target builds) and physical measurements stay separate,
per [`AGENTS.md`](../AGENTS.md): container checks never qualify a Pi's
filesystem durability, a real power cut, or a real STM32 bootloader, and
physical evidence is recorded only in `hosts/rpi/README.md` and
`firmware/stm32-node/README.md`.

## 1. Current state (verified at `af8e448a`)

- **M1, M2, M3, and S1 are merged.** `crates/storage` is at schema version 3
  (`0001_readings`, `0002_faults`, `0003_configs`) and backs the fleet
  readings, faults, desired configs, and node-confirmed applied configs.
  `fleet-server` commits readings through it and replies with a version-2
  `Ack` after commit; `edge-gateway` spools telemetry in embedded Turso and
  deletes a row only after a matching v2 `Ack`; `apps/mobile-gateway` keeps
  its own Turso store (schema version 1: `records`, `config_requests`,
  `config_state`), uploads with ack-after-commit, queues config requests, and
  serves the loopback API and the `apps/mobile-ui` PWA.
- **Fleet server today:** Zenoh queryables `bench/gateway/telemetry` (v1
  frames in, v2 `Ack` out) and `bench/gateway/config` (JSON `schema: 1`
  config control); loopback-only HTTP on `127.0.0.1:8080` (positional
  `host:port`) serving `GET /readings`, `GET /faults`, `GET /config`,
  `GET /config/desired`, `POST /config`, and the built dashboard from
  `apps/dashboard/dist`. Desired/applied configs are durable with `--db` and
  in-memory without it. There is no OTA package storage, rollout state,
  heartbeat state, or OTA API.
- **Wire protocol and field link:** `crates/wire-protocol` has v1
  `Telemetry`, `DesiredConfig`, `AppliedConfig` and v2 `Ack` (up to 16
  records); `encode_uart_line`/`decode_uart_line` carry line-delimited ASCII
  hex frames (`TELEMETRY`, `CONFIG`, `APPLIED`, reserved `ACK`). There is no
  OTA message, package format, signing crate, or bootloader.
- **Mobile gateway and PWA:** `apps/mobile-gateway` (default
  `127.0.0.1:8083`, store `nixy-mobile.db`, schema version 1) serves
  `GET /api/status`, `GET /api/readings`, `GET /api/config`,
  `POST /api/config/request`, and the PWA from `--ui-dir`. The PWA
  (`apps/mobile-ui`, Leptos/WASM built with `trunk build --locked`) polls the
  three GET endpoints once a second and renders the local plot and
  Requested / Desired / Applied config view. There is no package cache,
  delivery queue, or update view.
- **Dashboard:** `apps/dashboard` is a Leptos/WASM CSR app that polls
  `/readings` and `/faults`; `bench/check-dashboard.sh` renders it in headless
  Chrome from `bench/fixtures/dashboard/`. There is no OTA status panel.
- **Firmware:** `firmware/stm32-node` is Embassy blocking firmware for the
  NUCLEO-F103RB (`thumbv7m-none-eabi`, 128 KiB flash, 20 KiB RAM) with a
  BME280 sensor loop, UART config protocol, and a two-slot boot-prefix record
  in the last 1 KiB flash page (since moved to a page for each slot). It has no
  bootloader, DFU partition, signed-image verification, or update receiver.
- **Bench checks in CI:** `check.sh --dashboard`, `check-controller.sh`,
  `check-replay.sh`, `check-field-link.sh`, `check-capacity.sh`,
  `check-batch.sh`, `check-restart.sh`, `check-mobile-ui.sh`,
  `check-mobile-gateway.sh`, `check-mobile-dedupe.sh`,
  `check-mobile-config.sh`; `check-dashboard.sh` runs in the `slice` job.
- **Hardware cards pending:** M2-13..M2-16 and M3-H1/M3-H2 remain blocked
  `needs_input` pending owner hardware. M4 hardware cards join that set.

## 2. Container facts and feasibility (verified 2026-12-28)

| Fact | Verified result |
| --- | --- |
| OS and disk | Debian GNU/Linux 13 (trixie), x86_64 container; 47 GB free on `/workspace`. |
| Rust | `rustc`/`cargo` 1.98.1 (1.95.0 also installed). Installed targets include `x86_64-unknown-linux-gnu`, `wasm32-unknown-unknown`, `thumbv7m-none-eabi`, `thumbv7em-none-eabi`, `thumbv7em-none-eabihf`, `thumbv6m-none-eabi`, `thumbv8m.main-none-eabi`, and `riscv32*`. **No** `aarch64-unknown-linux-gnu` target is installed; the Pi hardware run builds on the Pi or adds the target. |
| Signing/hash tools on `PATH` | `openssl` 3.5.10, `ssh-keygen`, `sha256sum`, `objcopy`, `arm-none-eabi-objcopy`, `readelf`, `objdump`, `gzip`, `tar`, `jq`, `sqlite3`, `python3` 3.14.9. **Missing:** `minisign`, `signify`, `gpg`, `gpgv`, `age`, `sbsigntool`, `sbverify`, `zstd`, `b3sum`, `xxd`, `probe-rs`. |
| Crate availability | `Cargo.lock` has 682 packages and already pins `sha2` 0.10.9, `sha3` 0.10.9, `signature` 2.2.0, `hex` 0.4.3, `base64` 0.22.1/0.23.1, `serde` 1.0.228, `serde_json` 1.0.157, `postcard` 1.2.0, `flate2` 1.1.11, `subtle` 2.6.1, `zeroize` 1.9.2, `rusqlite` 0.44.0, `turso` 0.8.4, `axum` 0.8.9, `zenoh` 1.10.2, `tokio` 1.54.1. `ecdsa` 0.16.9 / `p256` 0.13.2 exist only transitively through vendored `labwired-core`. **No** `ed25519-dalek`, `curve25519-dalek`, `ed25519`, `ring`, `minisign-verify`, `tar`, `zip`, `embassy-boot`, or `embassy-boot-stm32` in `Cargo.lock`. |
| Network and crates.io | `index.crates.io` and `github.com` reachable (HTTP 200). `ed25519-dalek` 2.2.0 (BSD-3-Clause, rust 1.81), `embassy-boot` 0.7.0 and `embassy-boot-stm32` 0.8.0 (MIT OR Apache-2.0) are fetchable; `deny.toml` allows BSD-3-Clause, Apache-2.0, and MIT. |
| Signing crate probe | A scratch project with `ed25519-dalek = { version = "2.2.0", default-features = false, features = ["digest"] }` compiled and ran sign/verify from a 32-byte seed for the host **and** `cargo check --target thumbv7m-none-eabi`; resolved `curve25519-dalek` 4.1.4, `ed25519` 2.2.3, `signature` 2.2.0, `sha2` 0.10.9. No repo files were changed by the probe. |
| Embassy Boot probe | A scratch project with `embassy-boot` 0.7.0 (`ed25519-dalek` feature), `embassy-boot-stm32` 0.8.0, `embassy-stm32` 0.6.0 (`stm32f103rb`, `unstable-pac`), and `embassy-sync` 0.8.0 passed `cargo check --target thumbv7m-none-eabi` using `BootLoaderConfig::from_linkerfile_blocking` and `BootLoader::try_prepare::<_, _, _, 4096>`. This is a compile check only, not a link or runtime test. |
| Firmware size | The existing `stm32-node` release ELF reports 30,352 bytes of text (0 data, 72 bss); flash is 128 KiB with 1 KiB pages and RAM is 20 KiB. |
| Hardware | No `/dev/ttyUSB*`, `/dev/ttyACM*`, `/dev/mmcblk*`, phone, Pi, or STM32 device is visible; `probe-rs` is not installed. Hardware gates stand. |

### 2.1 Signing stack decision

**Chosen: Ed25519 with `ed25519-dalek` 2.2.0 (`default-features = false`,
features `["digest"]`), keyed by a `key_id` in the signed manifest.**

- **Why:** Embassy Boot 0.7's own `ed25519-dalek` feature verifies Ed25519
  signatures over the SHA-512 digest of the firmware image, so host signing
  and the STM32 bootloader share one algorithm and one verification
  convention. The crate is pure Rust, `no_std`-compatible (probe passed for
  host and `thumbv7m-none-eabi`), deterministic (RFC 8032 signatures make
  golden fixtures stable), and BSD-3-Clause is already allowed by
  `deny.toml`. No external signing binary is needed.
- **Cost:** M4-1 adds `ed25519-dalek` 2.2.0, `curve25519-dalek` 4.1.4, and
  `ed25519` 2.2.3 to `Cargo.lock` (`signature` 2.2.0, `sha2` 0.10.9, and
  `zeroize` 1.9.2 are already pinned). The `Quality` workflow's cargo-deny
  gate must pass on the PR that adds them; `cargo-deny` is not installed in
  this container, so local checks run fmt/clippy/tests and CI runs the
  dependency gate.

Rejected alternatives:

| Alternative | Why rejected |
| --- | --- |
| `minisign` / `signify` | No `minisign` or `signify` binary in the container and no crate in `Cargo.lock`; `minisign-verify` verifies a second format that Embassy Boot does not use, and signing would still need an Ed25519 library. |
| `ring` | Not in `Cargo.lock`; C/assembly build adds target friction for the Cortex-M bootloader, and Embassy Boot does not use it. |
| `p256` / `ecdsa` | Already in `Cargo.lock` only transitively via vendored `labwired-core`; ties OTA verification to a dependency that exists for the simulator, and Embassy Boot's `ed25519-dalek` feature is the target bootloader path. |
| OpenSSL CLI / GPG / sbsign | System tools only (GPG/sbsign absent); not usable inside the STM32 bootloader, harder to bind key ids and target metadata, and adds a shell dependency to device verification. |

## 3. Scope and update paths

M4 has **two separate update paths** that share the Ed25519 algorithm, the
`key_id` trust model, and the `NIXYOTA1` container envelope but nothing else:

| Path | Package kind / target | What is installed | Device verifier | Rollback mechanism | Container proof | Hardware proof |
| --- | --- | --- | --- | --- | --- | --- |
| Pi OS / Linux gateway host | `pi-os` / `pi-gateway` | Signed host software bundle (the roadmap's "Core Engine" container): gateway binary, service unit/config, health-check command | `apps/ota-agent`: signature + manifest + target + version floor + file hashes, then signed health-check command | Versioned release dirs + atomic `current` symlink switch; health-check failure or interrupted activation switches back to `previous`; state DB records `rolled_back`/`failed_version` | M4-1..M4-12 (temp root, real processes, loopback Zenoh, headless Chrome) | M4-H1 (real Pi install, rollback, power cut) |
| MCU firmware | `stm32-node` / `stm32f103rb` | Raw STM32F103RB firmware image (`.bin`) | Firmware app: Embassy Boot `FirmwareUpdater::verify_and_mark_updated` (Ed25519 over SHA-512(image)); bootloader verifies swap state only | Embassy Boot active/DFU/state partitions: trial boot, `mark_booted()` after health check, automatic revert on next reset; app version slots reject downgrades | M4-1, M4-2, M4-13 (signature tooling, fixtures, bootloader build/layout) | M4-H2, M4-H3 (real NUCLEO install/swap/revert, power loss) |

**Pi OS path boundary.** M4's `pi-os` package carries the Linux gateway/host
software bundle into versioned release directories under `--root`; that is the
signed container the roadmap asks for. A full NixOS sd-image or A/B rootfs
update is **not** part of M4: the repository has no OS image build yet
(`hosts/rpi/README.md` is a placeholder), and the package format is designed
so a rootfs payload can be added as a later kind/slice. The hardware card
M4-H1 installs and rolls back the signed bundle on the Pi and records what it
actually proved.

**MCU path boundary.** M4 proves the MCU package format, Ed25519
signature/verification tooling, and an Embassy Boot evaluation with a
buildable bootloader skeleton and flash-layout math in the container. The
actual STM32 install, swap, health check (`mark_booted`), rollback, and power
loss require the NUCLEO-F103RB and `probe-rs`; they are M4-H2 and M4-H3.
The MCU path does not reuse `wire-protocol` v1 Postcard messages or change
their golden packets; any UART OTA framing added for the hardware run is a
separate field-link extension validated on hardware.

## 4. Design

### 4.1 Components and data flow

```text
operator (loopback HTTP)
  POST /ota/packages (signed package bytes)   POST /ota/rollouts   GET /ota/status
        |                                           |                   ^
        v                                           v                   |
  fleet-server (SQLite migration 0004)  <--- dashboard /ota/status ----+
        |  Zenoh queryable bench/gateway/ota
        |    heartbeat+poll -> update | chunk | delivery_ack
        v
  ota-agent (Pi, --root)  --- local HTTP 127.0.0.1:8084 GET /api/status
        ^  Zenoh queryable bench/device/ota
        |    begin -> chunk* -> commit (commit reply = Pi commit ack)
        |
  mobile-gateway (phone, Turso store v2)  <--- PWA apps/mobile-ui /api/ota
        |  packages cached, deliveries pending until Pi commit ack,
        |  delivery_ack reported to fleet until accepted
        v
  fleet-server bench/gateway/ota delivery_ack

  MCU path (separate):
  xtask ota-image -> NIXYOTA1 stm32-node package -> (hardware) firmware app
  writes DFU via Embassy Boot -> verify_and_mark_updated -> bootloader swaps ->
  app health check -> mark_booted() (else next reset reverts)
```

New/changed components:

- **`crates/ota`** (new workspace member, library): `NIXYOTA1` container
  build/parse/verify, manifest schema 1, trusted-key lookup, version/target
  rules, `pi-os` file-list validation, and MCU image signature computation
  (Ed25519 over SHA-512(image)).
- **`apps/ota-agent`** (new workspace member, binary `ota-agent`): Pi OS/host
  update agent with a durable SQLite state store, staged install,
  health-checked activation, rollback, interrupted-update recovery, local
  status API, fleet poll/heartbeat/chunk client, and `bench/device/ota`
  queryable for phone delivery.
- **`apps/fleet-server`**: durable OTA packages, devices, rollouts, and
  heartbeats in `crates/storage` migration `0004_ota.sql`; HTTP
  `POST /ota/packages`, `POST /ota/rollouts`, `GET /ota/status`; Zenoh
  `bench/gateway/ota`; stale-heartbeat sweep task.
- **`crates/storage`**: migration `0004_ota.sql` and atomic OTA methods
  (package store, rollout create, heartbeat/ack ingest with canary/pause
  rules, status read, stale sweep).
- **`apps/mobile-gateway`**: store schema version 2 with `ota_packages` and
  `ota_deliveries`; `GET /api/ota`, `POST /api/ota/packages`,
  `POST /api/ota/deliver`; delivery task (begin/chunk/commit, ack-after-commit,
  fleet report retry).
- **`apps/mobile-ui`**: read-only Updates section for cached packages and
  deliveries, plus package upload and delivery form.
- **`apps/dashboard`**: read-only OTA rollout/heartbeat panel.
- **`xtask`**: `ota-package` and `ota-image` signing/packaging commands used
  for fixtures and bench packages.
- **`firmware/stm32-bootloader`** (new workspace member, hardware-gated
  execution): Embassy Boot bootloader skeleton and flash-layout constants
  evaluated in-container, flashed and tested in M4-H2/M4-H3.
- `wire-protocol` v1/v2 Postcard messages are **unchanged**; OTA control
  protocols are JSON `schema: 1` on Zenoh (native-to-native, like
  `bench/gateway/config`), and the `NIXYOTA1` package format is a separate
  signed container.

### 4.2 Package format, manifest, and trust model

#### 4.2.1 `NIXYOTA1` container

All integers are little-endian. A package file is exactly:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | Magic ASCII `NIXYOTA1` |
| 8 | 2 | Format version `u16` = 1 |
| 10 | 4 | `manifest_len` `u32` (1..=65,536) |
| 14 | 4 | `payload_len` `u32` (1..=max package bytes) |
| 18 | `manifest_len` | Manifest JSON (UTF-8) |
| 18 + `manifest_len` | `payload_len` | Payload bytes |
| 18 + `manifest_len` + `payload_len` | 64 | Ed25519 signature |

- The total file length must equal `18 + manifest_len + payload_len + 64`.
  Any truncation, trailing bytes, or length mismatch is rejected before
  allocation beyond the configured cap.
- Default package cap: 64 MiB (`67,108,864` bytes) on fleet-server,
  ota-agent, and mobile-gateway. It is configurable per component; the
  blueprint's 8 GB OS image budget is a hardware/follow-up measurement, not
  an M4 claim.
- The signature is Ed25519 over
  `b"nixy-edge-ota-package-v1\0" || manifest_bytes` (the manifest commits to
  `payload_sha256` and `payload_size`; the verifier checks the payload hash
  and size after verifying the signature). `key_id` in the manifest selects
  the trusted public key.

#### 4.2.2 Manifest schema 1

Common fields (all required):

| Field | Type | Rule |
| --- | --- | --- |
| `schema` | integer | Must be `1`; unknown schemas rejected. |
| `kind` | string | `"pi-os"` or `"stm32-node"`. |
| `target` | string | 1..=64 chars `[a-z0-9-]`; `pi-os` uses `"pi-gateway"`, `stm32-node` uses `"stm32f103rb"`. Device compares exact string. |
| `version` | integer | `u32`, `> 0`; monotonic release number. |
| `label` | string | 1..=64 printable ASCII chars (no control characters), e.g. `"0.3.0"`. |
| `key_id` | integer | `u32`, `> 0`; selects the trusted key. |
| `payload_sha256` | string | 64 lowercase hex chars; must equal SHA-256(payload). |
| `payload_size` | integer | `u32`, `> 0`; must equal `payload_len` and actual payload length. |

`pi-os` additional fields:

| Field | Rule |
| --- | --- |
| `files` | 1..=256 entries in payload order: `{"path": "...", "size": n, "sha256": "<64 hex>", "mode": 420 | 493}`. Paths are relative, non-empty, contain no leading `/`, no `.` or `..` component, no `\` or NUL; `mode` is `0644` (`420`) or `0755` (`493`). Concatenated file sizes equal `payload_size`; each file's bytes match its hash. |
| `health_check` | `{"argv": ["bin/health-check", ...]}`: 1..=16 argv strings, each a relative path or argument with no `..` component and no leading `/`; argv[0] must name a file present in `files`. Executed directly (no shell) with `cwd = releases/<version>`. Timeout is the agent's `--health-timeout-ms` (default 5000 ms). |

`stm32-node` additional fields:

| Field | Rule |
| --- | --- |
| `image_sha512` | 128 lowercase hex chars; must equal SHA-512(payload). |
| `image_signature` | 128 lowercase hex chars; Ed25519 signature over the 64-byte `SHA-512(payload)` digest, matching Embassy Boot 0.7's `ed25519-dalek` `verify_and_mark_updated` convention. Verified with the `key_id` key. |

No `pi-os` file may escape the release directory when extracted: staging
rejects path traversal before writing any file, and every file is opened
relative to the staging directory.

#### 4.2.3 Trust anchor, key storage, and rotation

- **Trusted keys:** an ordered list of 1..=4 entries
  `{"key_id": N, "public_key": "<64 hex>"}`. `ota-agent` and `mobile-gateway`
  load it from `--trusted-keys <path>` (JSON file, device/operator-owned,
  root-owned on hardware); `fleet-server` loads it from
  `--ota-trusted-keys <path>`. The STM32 firmware compiles a 2-entry table
  (current + next key) into the bootloader/app; changing it requires a signed
  update or reflash (hardware-gated).
- **Private keys:** a 32-byte Ed25519 seed file supplied to `xtask ota-package`
  / `xtask ota-image` via `--key-file <path>`. Private keys are never
  committed. Production signing uses an offline operator key; the repository
  contains only an explicit **test-only** ASCII seed for fixtures
  (`bench/fixtures/ota/test-seed.txt`, 32 bytes
  `nixy-edge-test-only-seed-0000001`) whose public key is clearly labelled
  non-secret and never valid for a field deployment.
- **Rotation:** add the new `key_id`/public key to the trusted list (via a
  signed update or operator config), sign new packages with the new key, then
  remove the old key in a later update. **Revocation:** removing a key id
  makes packages signed by it fail `unknown_key`; a compromised key requires
  reflashing the trust anchor on hardware (out of M4 scope; documented
  follow-up). Key ids in fixtures: `1` = pi-os test key, `2` = stm32-node test
  key, `3` = rotation test key.
- **What each verifier checks and when:**

| Verifier | When | Checks |
| --- | --- | --- |
| `fleet-server` | On `POST /ota/packages` | Container bounds, signature with `--ota-trusted-keys`, manifest schema/fields, payload hash/size, kind-specific fields; stores only valid packages. |
| `mobile-gateway` | On `POST /api/ota/packages` | Same signature/manifest/hash checks before caching bytes; never re-signs and never verifies on behalf of the Pi. |
| `ota-agent` | Before staging (`begin` checks metadata; `commit` verifies full package) | Signature + `key_id`, kind/target, version rules (below), payload/file hashes and sizes, path safety; after switching `current`, runs the signed health check and confirms exit 0 within timeout. |
| STM32 app/bootloader | Before marking a DFU image updated | App writes DFU, calls `verify_and_mark_updated` (Ed25519 over SHA-512(image)) before `mark_updated`; bootloader swaps/reverts from the state partition; app calls `mark_booted()` only after sensor init + first telemetry. |

#### 4.2.4 Threat model and version/anti-rollback rules

| Adversary / fault | Capability | Mitigation | Residual / out of scope |
| --- | --- | --- | --- |
| Network attacker / rogue Zenoh peer | Inject, tamper, replay, reorder, or drop OTA JSON/chunks/rollout traffic | Package signature + payload hash + target/kind binding + device-side version floor; device verifies every package itself; bad packages rejected before staging | Can withhold or flood traffic (DoS); caller authentication is not provided (M2 §9 remains open; field pilot needs uplink auth/TLS). |
| Compromised phone/PWA | Cache or deliver arbitrary bytes, forge delivery reports | Pi verifies package signature and commits only valid packages; phone delivery is marked acked only after Pi's `commit` reply; Pi's direct heartbeat is authoritative when reachable | A phone can lie in `delivery_ack` while the Pi is unreachable; fleet status converges when the Pi reports directly. Caller auth/TLS is the follow-up. |
| Replay / downgrade | Re-send an older validly signed package or a same-version package with different bytes | Device rules: active same version+hash → `already_installed`; failed same version+hash → `failed_unchanged`; version below floor → `downgrade`; same version different hash → `version_conflict`; fleet rollout version must be newer than the device's reported version | A key compromise or a device flash wipe can bypass the floor; hardware secure boot is out of scope. |
| Corrupt/truncated download, partial chunk, process crash | Truncated package, corrupt chunk, `kill -9` during activation | Bounds + hash checks before staging; stage rename atomic; state DB `activating` committed before symlink switch; startup recovery rolls back an interrupted activation; same-package re-delivery is idempotent | Real power loss on SD/flash is hardware-gated (M4-H1/M4-H3). |
| Stolen signing key | Sign arbitrary packages | Rotation/revocation procedure; separate key ids for pi-os vs stm32-node | No HSM/key custody or automated revocation in M4; reflash trust anchor on hardware. |
| Physical attacker | Read/modify flash, replace binaries | Out of scope for M4; note for hardware follow-up | Needs secure boot/readout protection/bootloader locking. |
| Operator error | Wrong target/kind, wrong version, canary failure | Fleet verifies uploads; device rejects wrong target/kind and downgrades; canary-first rollout and pause-on-failure rules | No automatic rollout abort/resume API in M4; operator inspects status and creates a new rollout. |

Version rule order in `ota-agent` (after signature + kind/target checks, before
staging):

1. `version == active_version` and `sha256 == active_sha256` →
   `already_installed` (success ack, no file writes).
2. `version == failed_version` and `sha256 == failed_sha256` →
   `failed_unchanged` (rejected, no retry loop).
3. `version < max(active_version, previous_version, failed_version)` →
   `downgrade` (rejected).
4. `version == max(active_version, previous_version, failed_version)` with a
   different `sha256` → `version_conflict` (rejected).
5. Otherwise accept (subject to size/hash/path/health checks).

The device is the final authority on the version floor; fleet-server gating
never bypasses device verification.

Only an activation that failed raises `failed_version`. By then the package has
passed the signature, kind, and target checks. A rejected offer never raises it:
`begin` and fleet offers are checked before any signature is, so an unsigned
message naming a high version could otherwise block every later update.

### 4.3 Transport and protocols

All OTA control messages are JSON `schema: 1` on Zenoh (native-to-native,
same pattern as `bench/gateway/config`), with a 2 s query timeout. Chunk
payloads are base64 inside JSON so every message stays schema-versioned and
inspectable; default chunk size is 16,384 bytes (allowed `1..=65536`).
Retries use the M3 backoff `500 ms → 1 s → 2 s → 4 s → 5 s` capped, logging
at most once per second.

#### 4.3.1 Fleet Zenoh queryable `bench/gateway/ota`

Declared only when fleet-server has both `--db` and `--ota-trusted-keys`.

**`op: "heartbeat"`** (device → fleet; heartbeat plus poll in one query):

```json
{"schema":1,"op":"heartbeat","device_id":"pi-gateway-01","kind":"pi-os",
 "target":"pi-gateway","installed_version":1,"installed_sha256":"<64 hex>",
 "state":"active","detail":"healthy","attempt_sha256":null}
```

`attempt_sha256` names the package a `failed`, `rolled_back`, or `activating`
state is about. The fleet ignores such a state for a rollout of another package,
because an agent reports its last failure again after a restart. Without the
field, the state counts for the device's current rollout.

While the agent downloads and installs an offer it keeps sending heartbeats with
`state = "activating"` and `detail = "updating"`, so a download longer than
`--heartbeat-timeout-ms` does not look like a lost device. A failed chunk is
retried from the last good offset. After 10 unanswered chunk queries in a row the
agent returns to polling; after 10 error replies in a row it reports the offer
as `rejected:download_failed`.

Reply:

```json
{"schema":1,"outcome":"accepted","heartbeat":"online","update":null}
```

`update` is non-null only when a rollout is eligible for this device:

```json
{"schema":1,"outcome":"accepted","heartbeat":"online",
 "update":{"sha256":"<64 hex>","kind":"pi-os","target":"pi-gateway",
           "version":2,"label":"0.3.0","size":12345,"chunk_size":16384}}
```

`outcome` is `accepted`, `invalid` (bad schema/fields), or `error` (storage
failure). The server commits the heartbeat before replying. `installed_version`
is `0` and `installed_sha256` is `null` when no release is active.

**`op: "chunk"`** (device or phone → fleet):

```json
{"schema":1,"op":"chunk","sha256":"<64 hex>","offset":0}
```

Reply:

```json
{"schema":1,"outcome":"chunk","sha256":"<64 hex>","offset":0,
 "total_size":12345,"data":"<base64>"}
```

`data` is the raw bytes `[offset, min(offset + chunk_size, total_size))`.
`outcome` is `invalid` (bad schema/offset), `not_found` (unknown sha256), or
`error` (storage failure).

**`op: "delivery_ack"`** (phone → fleet, for deliveries committed by the Pi
while its uplink was unavailable):

```json
{"schema":1,"op":"delivery_ack","device_id":"pi-gateway-01","kind":"pi-os",
 "target":"pi-gateway","version":2,"sha256":"<64 hex>",
 "outcome":"installed","active_version":2,"active_sha256":"<64 hex>",
 "detail":"health check passed"}
```

Reply `{"schema":1,"outcome":"accepted"}` after the device/rollout state is
committed, or `invalid`/`error`. `outcome` is `installed`, `rolled_back`, or
`failed`; the server records `installed_version = active_version` and
`installed_sha256 = active_sha256` from the report and applies the same
rollout pause/completion rules as a direct heartbeat.

#### 4.3.2 Device Zenoh queryable `bench/device/ota`

Declared by `ota-agent` regardless of fleet-server reachability (so mobile
delivery works while the uplink is down). Requests naming a different
`device_id` are ignored (no reply), so only the target agent answers.

**`op: "begin"`**:

```json
{"schema":1,"op":"begin","device_id":"pi-gateway-01","sha256":"<64 hex>",
 "kind":"pi-os","target":"pi-gateway","version":2,"label":"0.3.0","size":12345}
```

Reply:

```json
{"schema":1,"outcome":"ready","reason":"","detail":"",
 "version":2,"active_version":1,"active_sha256":"<64 hex>"}
```

`outcome` is `ready` (temp file reset and ready for chunks), `have` (same
version+sha256 is already active; no chunks needed; idempotent ack), or
`rejected` with `reason` `wrong_target`, `downgrade`, `version_conflict`,
`failed_unchanged`, `too_large`, or `busy` (another delivery/update is in
progress). `begin` does not verify the signature yet (the bytes are not
present); it checks metadata against device state and reserves
`incoming/<sha256>.part`.

**`op: "chunk"`**:

```json
{"schema":1,"op":"chunk","sha256":"<64 hex>","offset":0,"data":"<base64>"}
```

Reply `{"schema":1,"outcome":"chunk_ok","received":16384}` when
`offset == bytes_received` and the decoded chunk is `1..=65536` bytes and
fits the declared `size`; otherwise `{"schema":1,"outcome":"rejected",
"reason":"chunk_offset|chunk_too_large|no_begin","detail":"..."}`. A phone
restarts from `begin` after a chunk error.

**`op: "commit"`**:

```json
{"schema":1,"op":"commit","sha256":"<64 hex>"}
```

Reply:

```json
{"schema":1,"outcome":"installed","reason":"","detail":"health check passed",
 "version":2,"active_version":2,"active_sha256":"<64 hex>"}
```

`outcome` is `installed` (new version active), `rolled_back` (health check
failed and previous restored), or `rejected` (invalid package/version/target;
active unchanged). This reply is the **Pi commit ack**: the agent sends it
only after the state DB commit (and, on rollback, after the `current` symlink
is back on the previous release).

#### 4.3.3 Fleet HTTP API (loopback only, `Cache-Control: no-store`)

- **`POST /ota/packages`** — body is the raw `NIXYOTA1` package bytes
  (`application/octet-stream`, `DefaultBodyLimit::max(--ota-max-package-bytes)`).
  Verifies with `--ota-trusted-keys`. Returns `201` with
  `{"schema":1,"sha256":"...","kind":"pi-os","target":"pi-gateway","version":2,"label":"0.3.0","size":12345}`,
  `200` for a duplicate sha256, `400 {"schema":1,"error":"invalid","detail":"..."}`,
  `413 {"schema":1,"error":"too_large","detail":"..."}`, or
  `503 {"schema":1,"error":"ota_disabled","detail":"..."}` when `--db` or
  `--ota-trusted-keys` is unset.
- **`POST /ota/rollouts`** — body
  `{"schema":1,"kind":"pi-os","target":"pi-gateway","version":2,"sha256":"<64 hex>","devices":["pi-gateway-01","pi-gateway-02"]}`.
  `devices` is 1..=32 unique non-empty ids; the first is the canary. Returns
  `201` with the rollout JSON, `200` for an identical existing in-progress or
  paused rollout, `400` invalid/package mismatch, `404` unknown package,
  `409` a device already has an `in_progress` rollout, `503` OTA disabled.
- **`POST /ota/rollouts/<id>/resume`** and **`POST /ota/rollouts/<id>/cancel`** —
  continue a `paused` rollout, or end one that has not completed. The rules are
  in the [fleet server README](../apps/fleet-server/README.md#signed-ota).
- **`GET /ota/status`** — returns
  `{"schema":1,"enabled":true|false,"packages":[{"sha256","kind","target","version","label","size"}],"devices":[{"device_id","kind","target","installed_version","installed_sha256","state","detail","last_heartbeat_at_ms","heartbeat":"online"|"stale"}],"rollouts":[{"id","kind","target","version","sha256","state":"in_progress"|"paused"|"completed"|"cancelled","canary","created_at_ms","updated_at_ms","devices":[{"device_id","position","state":"pending"|"in_progress"|"active"|"rolled_back"|"failed","detail","updated_at_ms"}]}]}`.
  When OTA is disabled, `enabled` is `false` and the arrays are empty.

#### 4.3.4 `ota-agent` HTTP API and CLI

`ota-agent` serves a loopback-only status API (positional `host:port`,
default `127.0.0.1:8084`; non-loopback rejected; `Cache-Control: no-store`):

- `GET /api/status` →
  `{"schema":1,"device_id":"pi-gateway-01","kind":"pi-os","target":"pi-gateway","state":"idle|activating|active|rolled_back|failed","active_version":1,"active_sha256":"<64 hex>|null","previous_version":null|1,"failed_version":null|4,"last_update":{"version":4,"sha256":"<64 hex>","outcome":"rolled_back","detail":"health_check_failed","updated_at_ms":...}|null,"releases":[{"version":1,"sha256":"<64 hex>","state":"active"}]}`.

| Flag | Environment | Default |
| --- | --- | --- |
| `--root <path>` / `--root=<path>` | `NIXY_OTA_ROOT` | `nixy-ota` |
| `--state <path>` / `--state=<path>` | `NIXY_OTA_STATE` | `<root>/ota.db` |
| `--device-id <id>` | `NIXY_OTA_DEVICE_ID` | `pi-gateway-01` |
| `--target <target>` | `NIXY_OTA_TARGET` | `pi-gateway` |
| `--trusted-keys <path>` | `NIXY_OTA_TRUSTED_KEYS` | required (startup error if missing/empty/invalid) |
| `--max-package-bytes <n>` | `NIXY_OTA_MAX_PACKAGE_BYTES` | `67108864` |
| `--health-timeout-ms <n>` | `NIXY_OTA_HEALTH_TIMEOUT_MS` | `5000` |
| `--heartbeat-interval-ms <n>` | `NIXY_OTA_HEARTBEAT_INTERVAL_MS` | `1000` |
| `--restart-command <path>` | `NIXY_OTA_RESTART_COMMAND` | none: nothing is restarted after an activation |
| positional `host:port` | — | `127.0.0.1:8084` (loopback only) |

Flags win over environment; empty values, unknown flags, zero/overflow
values, non-loopback API addresses, and a missing/invalid trusted-key file
are rejected. Startup logs:

- `OTA agent device=<id> target=<target> root=<root> state=<state> active_version=<v|none>`
- `OTA agent HTTP API listening on <addr>`

#### 4.3.5 Mobile gateway HTTP API and CLI

`mobile-gateway` keeps its M3 flags and adds:

| Flag | Environment | Default |
| --- | --- | --- |
| `--ota-trusted-keys <path>` | `NIXY_MOBILE_OTA_TRUSTED_KEYS` | unset: OTA endpoints return `503 ota_disabled`, `/api/ota` has `enabled:false` |
| `--ota-max-bytes <n>` | `NIXY_MOBILE_OTA_MAX_BYTES` | `67108864` |
| `--ota-chunk-size <n>` | `NIXY_MOBILE_OTA_CHUNK_SIZE` | `16384` (allowed `1..=65536`) |

- `GET /api/ota` →
  `{"schema":1,"enabled":true|false,"packages":[{"sha256","kind","target","version","label","size","stored_at_ms"}],"deliveries":[{"id","device_id","sha256","version","state":"pending"|"installed"|"rolled_back"|"failed","detail","active_version":1|null,"created_at_ms","updated_at_ms","reported":true|false}]}`.
- `POST /api/ota/packages` — raw signed package bytes (cap `--ota-max-bytes`,
  `DefaultBodyLimit::max`); verifies signature + manifest with
  `--ota-trusted-keys`; stores bytes in `ota_packages`; `201`/`200` metadata,
  `400` invalid, `413` too large / store full, `503` ota disabled.
- `POST /api/ota/deliver` — body
  `{"device_id":"pi-gateway-01","sha256":"<64 hex>"}`; `404` unknown package,
  `400` non-`pi-os` package or invalid id, `202` new `pending` delivery or a
  `failed` one queued again, `200` other existing delivery for the same
  `(device_id, sha256)`; `503` ota disabled.
- `DELETE /api/ota/deliveries/<id>` — `204` drops a `pending` delivery, `409`
  finished delivery, `404` unknown id.

### 4.4 Pi OS/host update agent design

#### 4.4.1 Release root and state store

```text
<root>/
  releases/<version>/...           extracted pi-os bundle (files from manifest)
  current -> releases/<version>    atomic symlink switched on activation
  previous -> releases/<version>   rollback target
  staging/<version>.tmp/           extraction directory (removed at startup)
  incoming/                        phone-delivery temp files (removed at startup)
  ota.db                           SQLite state store (rusqlite bundled)
```

`ota-agent` creates `releases/`, `staging/`, `incoming/` if missing. Startup
removes leftover `staging/*.tmp` and `incoming/*` files (uncommitted work) and
then runs interrupted-update recovery (§4.4.3).

State DB `ota.db` (`PRAGMA user_version = 2`, `journal_mode=WAL`,
`synchronous=FULL`, `busy_timeout=5000`):

```sql
CREATE TABLE ota_state (
    id               INTEGER PRIMARY KEY CHECK (id = 1),
    device_id        TEXT    NOT NULL,
    active_version   INTEGER,
    active_sha256    TEXT,
    previous_version INTEGER,
    previous_sha256  TEXT,
    failed_version   INTEGER,
    failed_sha256    TEXT,
    attempt_version  INTEGER,
    attempt_sha256   TEXT,
    state            TEXT    NOT NULL CHECK (state IN ('idle','activating','active','rolled_back','failed')),
    detail           TEXT    NOT NULL,
    updated_at_ms    INTEGER NOT NULL
);

CREATE TABLE ota_releases (
    version        INTEGER PRIMARY KEY,
    sha256         TEXT    NOT NULL CHECK (length(sha256) = 64),
    label          TEXT    NOT NULL,
    dir            TEXT    NOT NULL,
    state          TEXT    NOT NULL CHECK (state IN ('staged','active','previous','rolled_back','failed')),
    installed_at_ms INTEGER NOT NULL,
    updated_at_ms  INTEGER NOT NULL
);
```

One row in `ota_state` holds the active/previous/failed versions and the
current state; `ota_releases` keeps every extracted release for diagnostics
and status. `attempt_version`/`attempt_sha256` name the package behind the
latest `activating`, `rolled_back`, or `failed` state and take no part in the
version rules. Opening a version 1 database adds them and removes a floor that
version 1 recorded for a rejected offer.

#### 4.4.2 Activation state machine and health check

States: `idle` (no active release), `activating` (switch in progress, health
check pending), `active`, `rolled_back`, `failed`. An update attempt:

1. **Verify:** parse container bounds; verify signature with trusted
   `key_id`; validate manifest schema/fields; check `kind == "pi-os"` and
   `target == --target`; apply version rules (§4.2.4); check `payload_size <=
   --max-package-bytes`, payload SHA-256/size, per-file sizes/hashes/path
   safety, and `health_check.argv[0]` present in `files`.
2. **Stage:** extract files to `staging/<version>.tmp/` with their manifest
   modes, fsync files and directory, then `rename` to `releases/<version>`.
   If `releases/<version>` already exists for a different package, remove the
   old failed/staged dir only after verification (or reject
   `version_conflict` per §4.2.4).
3. **Record activating:** in one SQLite transaction set `state = 'activating'`,
   `previous_version = active_version`, `previous_sha256 = active_sha256`,
   `failed_version = NULL`, `failed_sha256 = NULL`, upsert the `ota_releases`
   row for the attempted version with `state = 'staged'`, and commit. Log
   `OTA activating version=<v> previous=<p|none>`.
4. **Switch:** create `current.next` symlink to `releases/<version>` and
   `rename("current.next", "current")` (atomic on the same filesystem); if a
   `previous` symlink is not already pointing at the old release, point
   `previous` at the old release directory.
5. **Health check:** execute `health_check.argv` directly (`std::process::Command`,
   no shell) with `cwd = releases/<version>` and environment
   `NIXY_OTA_ROOT`, `NIXY_OTA_VERSION`, `NIXY_OTA_RELEASE_DIR`,
   `NIXY_OTA_DEVICE_ID`, `NIXY_OTA_TARGET`. Exit 0 within
   `--health-timeout-ms` is healthy; non-zero exit, signal, spawn failure, or
   timeout is a failure (the child is killed on timeout).
6. **Confirm or roll back:**
   - **Pass:** in one transaction set `state = 'active'`, `active_version = v`,
     `active_sha256 = h`, `previous_version`/`previous_sha256` = old active
     (or keep `previous` symlink), mark release `active` (old release
     `previous`), commit. Log `OTA health check passed version=<v>` and
     `OTA activated version=<v> previous=<p|none>`.
   - **Fail:** create `current.next` pointing at the previous release (or
     remove `current` if there was no previous release), rename over
     `current`, then in one transaction set `state = 'rolled_back'`,
     `active_version`/`active_sha256` back to the previous release (or NULL),
     `failed_version = v`, `failed_sha256 = h`, mark release `rolled_back`,
     commit. Log `OTA health check failed version=<v> exit=<code|timeout|spawn>`
     and `OTA rolled back version=<v> previous=<p|none> reason=health_check_failed`.

Rejected packages (before staging) never change `current` or `active_version`:
the agent sets `state = 'failed'` with `detail = "rejected:<reason>"`, logs
`OTA package rejected version=<v> sha256=<hex> reason=<reason>`, and
reports the reason. The refused package is recorded as the attempt, never as
`failed_version`, so the version floor does not move (§4.2.4). Nothing retries it
in a loop: the fleet pauses the rollout and a phone marks its delivery `failed`.
This includes `wrong_target`, `downgrade`, `version_conflict`,
`failed_unchanged`, `invalid_signature`, `unknown_key`, `hash_mismatch`,
`too_large`, `bad_manifest`, and `stage_failed`. After a `stage_failed`, such as
a full disk, the same package can be installed again.

A phone `begin` that is refused is logged and answered only; it changes no
state, because its metadata is unverified.

Idempotent re-delivery: `already_installed` (active same version+hash) logs
`OTA already installed version=<v> sha256=<hex>`, sets `state = 'active'`
with `detail = 'already_installed'`, replies `have` (phone) or `installed`
with the current active version (fleet poll), and changes no files.

#### 4.4.3 Interrupted-update recovery

At startup, before serving or polling:

- If `ota_state.state == 'activating'`: the previous run crashed after
  committing `activating` and before committing `active` or `rolled_back`.
  Treat the attempt as failed: point `current` back at the previous release
  (or remove `current` if `previous_version` is NULL), then set
  `state = 'rolled_back'`, `active_version`/`active_sha256` to the previous
  release (or NULL), `failed_version` = the attempted release version (the
  release row in `ota_releases` with `state='staged'`/newest), mark it
  `rolled_back`, and commit. Log
  `OTA recovered interrupted update version=<v> previous=<p|none>`.
- If `ota_state.state` is `active`, `rolled_back`, `failed`, or `idle`, keep
  it; `current` is reconciled to `active_version` if the symlink is missing
  (log `OTA reconciled current symlink version=<v>`), or left absent for
  `idle`.
- Remove `staging/*.tmp` and `incoming/*`; uncommitted chunks are discarded
  and a re-delivery starts from `begin`.

This proves failed-update recovery after `kill -9` during activation in the
container; real power loss is M4-H1.

#### 4.4.4 Agent log lines

Used by the bench checks:

- `OTA agent device=<id> target=<target> root=<root> state=<state> active_version=<v|none>`
- `OTA agent HTTP API listening on <addr>`
- `OTA package verified version=<v> sha256=<hex> kind=<k> target=<t>`
- `OTA staged version=<v> path=<dir>`
- `OTA activating version=<v> previous=<p|none>`
- `OTA health check passed version=<v>`
- `OTA health check failed version=<v> exit=<code|timeout|spawn>`
- `OTA activated version=<v> previous=<p|none>`
- `OTA rolled back version=<v> previous=<p|none> reason=<reason>`
- `OTA recovered interrupted update version=<v> previous=<p|none>`
- `OTA package rejected version=<v> sha256=<hex> reason=<reason>`
- `OTA already installed version=<v> sha256=<hex>`
- `OTA heartbeat device=<id> version=<v> state=<state> detail=<detail>`
- `OTA update offered version=<v> sha256=<hex>`
- `OTA delivery begin device=<id> version=<v> sha256=<hex> outcome=<ready|have|rejected> reason=<reason>`
- `OTA delivery commit device=<id> version=<v> sha256=<hex> outcome=<installed|rolled_back|rejected> reason=<reason>`
- `OTA uplink unavailable; retrying in <n> ms` (rate-limited to once per second)

### 4.5 Fleet server rollout status, canary rules, and heartbeats

#### 4.5.1 Storage migration `0004_ota.sql`

`crates/storage` advances to `PRAGMA user_version = 4`:

```sql
CREATE TABLE ota_packages (
    sha256         TEXT    PRIMARY KEY CHECK (length(sha256) = 64),
    kind           TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target         TEXT    NOT NULL,
    version        INTEGER NOT NULL CHECK (version > 0),
    label          TEXT    NOT NULL,
    size           INTEGER NOT NULL CHECK (size > 0),
    manifest_json  TEXT    NOT NULL,
    package        BLOB    NOT NULL,
    uploaded_at_ms INTEGER NOT NULL
);

CREATE TABLE ota_devices (
    device_id            TEXT    PRIMARY KEY,
    kind                 TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target               TEXT    NOT NULL,
    installed_version    INTEGER NOT NULL CHECK (installed_version >= 0),
    installed_sha256     TEXT,
    state                TEXT    NOT NULL CHECK (state IN ('idle','activating','active','rolled_back','failed')),
    detail               TEXT    NOT NULL,
    last_heartbeat_at_ms INTEGER NOT NULL,
    heartbeat_stale      INTEGER NOT NULL CHECK (heartbeat_stale IN (0,1)),
    updated_at_ms        INTEGER NOT NULL
);

CREATE TABLE ota_rollouts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    kind          TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target        TEXT    NOT NULL,
    version       INTEGER NOT NULL CHECK (version > 0),
    sha256        TEXT    NOT NULL REFERENCES ota_packages(sha256),
    state         TEXT    NOT NULL CHECK (state IN ('in_progress','paused','completed')),
    canary_device TEXT    NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE ota_rollout_devices (
    rollout_id    INTEGER NOT NULL REFERENCES ota_rollouts(id),
    device_id     TEXT    NOT NULL,
    position      INTEGER NOT NULL CHECK (position >= 0),
    state         TEXT    NOT NULL CHECK (state IN ('pending','in_progress','active','rolled_back','failed')),
    detail        TEXT    NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (rollout_id, device_id)
);
```

Atomic storage methods (each one `IMMEDIATE` transaction):

- `store_ota_package(meta, bytes, now_ms) -> bool` — insert by `sha256`;
  duplicate sha256 is a no-op returning `false`; same sha256 is the same
  bytes by definition.
- `ota_package(sha256) -> Option<OtaPackage>` (metadata + bytes) and
  `ota_package_meta(sha256) -> Option<OtaPackageMeta>` for chunks and status.
- `create_ota_rollout(kind, target, version, sha256, devices, now_ms) -> Result<Rollout, RolloutError>`:
  validate package exists and matches `kind`/`target`/`version`; `devices`
  1..=32 unique non-empty; canary = first; reject `DeviceBusy` when any
  listed device is in an `in_progress` rollout; identical existing
  `in_progress`/`paused` rollout (same sha256 and device list) returns
  `Existing`; otherwise insert rollout `in_progress` and device rows all
  `pending` (position = index).
- `record_ota_heartbeat(...) -> HeartbeatResult`: upsert `ota_devices`
  (`last_heartbeat_at_ms = now_ms`, `heartbeat_stale = 0`, state/version from
  report); update the device's newest `in_progress` rollout row:
  `active` at rollout version → `active`; `rolled_back` → `rolled_back`;
  `failed` → `failed`; `activating` → `in_progress`; a report whose
  `attempt_sha256` names another package changes nothing, and `active` at the
  rollout version with another `installed_sha256` → `failed` with detail
  `version_conflict`; recompute rollout state
  (any device `rolled_back`/`failed` → `paused`; all `active` → `completed`;
  else `in_progress`). Offer `update` only when the device is not
  `activating`, has a `pending` or `in_progress` row in an `in_progress`
  rollout (a device that polls while its row is `in_progress` lost the offer),
  `installed_version < rollout.version`, and either the device is the canary or the canary device
  row is `active`; on offer mark the device row `in_progress`. If the device
  was previously `heartbeat_stale`, clear the flag and return
  `recovered: true`.
- `record_ota_delivery_ack(...)`: same device/rollout update from a phone
  report (`installed` → device `active` with `installed_version =
  active_version`; `rolled_back`/`failed` → device state and rollout pause;
  no `update` offer in the reply).
- `sweep_stale_heartbeats(now_ms, timeout_ms) -> Vec<String>`: mark devices
  with `heartbeat_stale = 0` and `now_ms - last_heartbeat_at_ms > timeout_ms`
  as stale and return the newly stale device ids for logging; for every
  stale device (newly or already marked) with a `pending`/`in_progress` row
  in an `in_progress` rollout, pause that rollout with detail
  `heartbeat_stale`.
- `ota_status(now_ms, timeout_ms) -> OtaStatus`: packages metadata, devices
  with `heartbeat = "online"` when `now_ms - last_heartbeat_at_ms <=
  timeout_ms` else `"stale"`, and rollouts with per-device states.

#### 4.5.2 Canary/staged rollout rules in scope

1. **Explicit ordered list; first device is the canary.** Non-canary devices
   are offered the package only after the canary reports `active` at the
   rollout version (device row `active`). A pending rollout never offers the
   package to a non-canary device before the canary confirms.
2. **Pause on failure.** Any `rolled_back` or `failed` device report pauses
   the rollout (`state = "paused"`); no further devices are offered. A stale
   heartbeat on a device in an `in_progress` rollout also pauses it with
   detail `heartbeat_stale`.
3. **One in-progress rollout per device.** Creating a rollout for a busy
   device is rejected `409`; `paused`/`completed` rollouts do not block a new
   rollout (the operator can create a new higher-version rollout after a
   failure).
4. **Completion.** A rollout becomes `completed` only when every listed
   device reports `active` at the rollout version.
5. **Device floor wins.** Fleet gating is advisory; the device rejects
   downgrades, same-version conflicts, and failed packages regardless of what
   the server offers.
6. **Heartbeat alerts.** A device silent for longer than
   `--heartbeat-timeout-ms` is flagged `heartbeat:"stale"` in
   `GET /ota/status`, logged once as `OTA heartbeat stale device=<id>
   age_ms=<n>`, and paused if it was in an in-progress rollout. The next
   heartbeat clears the flag and logs `OTA heartbeat recovered device=<id>`.

No rollout abort/resume API is in M4; paused rollouts stay visible and the
operator creates a new rollout for a higher version.

#### 4.5.3 Fleet server flags, logs, and HTTP/Zenoh wiring

| Flag | Default |
| --- | --- |
| `--ota-trusted-keys <path>` | unset: OTA disabled (HTTP `503 ota_disabled`, no `bench/gateway/ota` queryable) |
| `--ota-max-package-bytes <n>` | `67108864` |
| `--chunk-size <n>` | `16384` (allowed `1..=65536`) |
| `--heartbeat-timeout-ms <n>` | `15000` |
| `--heartbeat-sweep-ms <n>` | `1000` |

OTA also requires `--db`; without either `--db` or `--ota-trusted-keys`, OTA
endpoints return `503 ota_disabled` and existing checks are unchanged.

Logs:

- `OTA package stored sha256=<hex> kind=<k> target=<t> version=<v> label=<l> size=<n>`
- `OTA package duplicate sha256=<hex>`
- `OTA rollout created id=<id> version=<v> sha256=<hex> devices=<n> canary=<id>`
- `OTA rollout paused id=<id> device=<id> reason=<rolled_back|failed|heartbeat_stale>`
- `OTA rollout completed id=<id> version=<v>`
- `OTA heartbeat device=<id> version=<v> state=<state>`
- `OTA heartbeat stale device=<id> age_ms=<n>`
- `OTA heartbeat recovered device=<id>`
- `OTA delivery ack device=<id> version=<v> outcome=<installed|rolled_back|failed>`
- `OTA update offered device=<id> version=<v> sha256=<hex>`

The `bench/gateway/ota` queryable and the HTTP routes share the same
`Storage` mutex so concurrent heartbeats, rollout creation, and delivery
reports serialize; `ota_status` reads a consistent snapshot. The heartbeat
sweep task runs every `--heartbeat-sweep-ms` and logs transitions only.

### 4.6 Mobile-assisted delivery

Mobile-assisted delivery reuses the M3 phone gateway and PWA: the phone is a
courier that caches a signed package and delivers it to the Pi's `ota-agent`
over `bench/device/ota` when the Pi cannot reach the fleet server (or the
uplink is down). The phone never signs, re-signs, or bypasses Pi
verification.

#### 4.6.1 Mobile store schema version 2

`apps/mobile-gateway/src/store.rs` advances `SCHEMA_VERSION` to 2 and creates
the new tables on open when `user_version < 2` (existing v1 rows preserved):

```sql
CREATE TABLE IF NOT EXISTS ota_packages (
    sha256       TEXT    PRIMARY KEY CHECK (length(sha256) = 64),
    kind         TEXT    NOT NULL,
    target       TEXT    NOT NULL,
    version      INTEGER NOT NULL CHECK (version > 0),
    label        TEXT    NOT NULL,
    size         INTEGER NOT NULL CHECK (size > 0),
    package      BLOB    NOT NULL,
    stored_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ota_deliveries (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id      TEXT    NOT NULL,
    sha256         TEXT    NOT NULL,
    version        INTEGER NOT NULL CHECK (version > 0),
    state          TEXT    NOT NULL CHECK (state IN ('pending','installed','rolled_back','failed')),
    detail         TEXT    NOT NULL,
    active_version INTEGER,
    active_sha256  TEXT,
    created_at_ms  INTEGER NOT NULL,
    updated_at_ms  INTEGER NOT NULL,
    reported_at_ms INTEGER,
    UNIQUE (device_id, sha256)
);
```

- **Package cache:** `POST /api/ota/packages` verifies signature + manifest
  with `--ota-trusted-keys`, then inserts into `ota_packages` in one
  transaction. Total package bytes are capped by `--ota-max-bytes` (default
  64 MiB); when an insert would exceed the cap, evict the oldest packages by
  `stored_at_ms` that have no `pending` delivery, logging `Evicted cached OTA
  package sha256=<hex> (ota max_bytes=<n>)`; if still over, reject with `413
  store_full`. A duplicate sha256 keeps the original row.
- **Deliveries:** `POST /api/ota/deliver` inserts a `pending` row (or returns
  the existing row for `(device_id, sha256)`); `pending` rows survive
  restarts. Terminal states (`installed`, `rolled_back`, `failed`) are set
  only from the Pi's `commit` reply, together with `active_version`/
  `active_sha256` from that reply (or the `have` reply). `reported_at_ms` is
  NULL until the fleet server accepts `delivery_ack`.

#### 4.6.2 Delivery task and ack-after-commit

The delivery task wakes on a new pending row or on startup and processes
pending rows oldest-first (and unreported terminal rows for fleet reporting):

1. **`begin`** query to `bench/device/ota` with the package metadata.
   - `have` → mark `installed` with the reply's `active_version`/
     `active_sha256` (stored on the delivery row) and log `OTA delivery
     device=<id> version=<v> outcome=installed`.
   - `rejected` → mark `failed` with `detail = reason` and log
     `OTA delivery device=<id> version=<v> outcome=failed`. The reasons `busy`,
     `io_error`, `state_error`, and `install_failed` say nothing about the
     package and leave the row `pending`; the same holds on `commit`.
   - `ready` → proceed to chunks; timeout/no reply leaves `pending` and
     retries with backoff.
2. **`chunk`** queries for offsets `0..size` in `--ota-chunk-size` steps with
   base64 data; require `chunk_ok` with `received == offset + len`. A chunk
   error restarts the delivery from `begin`; timeouts leave `pending` and
   retry with backoff, logging `OTA delivery pending device=<id> version=<v>;
   retrying in <n> ms` at most once per second.
3. **`commit`** query. Only a reply with `installed`, `rolled_back`, or
   `failed` moves the row out of `pending`; it records `detail`,
   `active_version`, and `active_sha256` from the reply on the delivery row
   and logs `OTA delivery device=<id> version=<v> outcome=<state>`. This is
   the **ack-after-commit contract**: a timeout or malformed reply leaves the
   delivery `pending`, and the phone never reports `installed` without the
   Pi's commit reply.
4. **Fleet report:** for terminal deliveries with `reported_at_ms IS NULL`,
   send `op:"delivery_ack"` on `bench/gateway/ota` using the stored
   `active_version`/`active_sha256`, when the fleet server is reachable. Only
   `{"outcome":"accepted"}` (committed to SQLite) sets `reported_at_ms`;
   timeouts/errors keep it unreported and retry with backoff, logging
   `OTA report pending device=<id> version=<v>` and
   `OTA report accepted device=<id> version=<v>`. Unreported rows survive a
   phone restart and are re-reported on startup.

#### 4.6.3 PWA Updates view

`apps/mobile-ui` polls `GET /api/ota` once a second alongside the M3
endpoints and adds an Updates section:

- `id="ota-packages"`: cached packages (`sha256` prefix, kind, target,
  version, label, size) and a file input that POSTs raw package bytes to
  `POST /api/ota/packages`.
- `id="ota-deliveries"`: each delivery shows `device_id`, `version <n>`,
  state (`pending` / `installed` / `rolled_back` / `failed`), and
  `reported` / `unreported`; a form posts `device_id` + `sha256` to
  `POST /api/ota/deliver`.
- When `enabled` is false, the section shows `OTA disabled` and hides the
  forms.

Fixture `bench/fixtures/mobile/ota.json` and `bench/serve-mobile-fixture.py`
add `/api/ota`; `bench/check-mobile-ui.sh` requires `id="ota-deliveries"` to
contain `pi-gateway-01`, `version 2`, `installed`, `reported`,
`version 3`, `rolled_back`, and `unreported`.

### 4.7 MCU firmware path and Embassy Boot evaluation

#### 4.7.1 MCU package and signature convention

An `stm32-node` `NIXYOTA1` package carries the raw firmware image (`.bin`
from the release ELF, e.g. `arm-none-eabi-objcopy -O binary`) as payload and
a manifest with `kind: "stm32-node"`, `target: "stm32f103rb"`, `version`,
`label`, `key_id`, `payload_sha256`, `payload_size`, `image_sha512`, and
`image_signature`. `image_signature` is the 64-byte Ed25519 signature over
the **64-byte SHA-512 digest** of the image bytes, exactly what Embassy Boot
0.7's `ed25519-dalek` `verify_and_mark_updated` recomputes over the DFU
partition (`hash::<Sha512>(update_len, ...)` then `public_key.verify(&message,
&signature)`). The outer `NIXYOTA1` signature covers the manifest bytes so
host tooling and the phone/fleet can verify the whole package before
delivery; the bootloader only needs `image_signature`, the compiled-in
public key, and the image length.

`xtask ota-image --image <bin> --version <n> --label <l> --target
stm32f103rb --key-file <seed> --key-id <k> --out <package>` builds this
package. Fixtures `bench/fixtures/ota/mcu-v1.nixyota` and
`mcu-v1-tampered.nixyota` cover valid and tampered cases.

`crates/ota` and `apps/ota-agent`/`apps/fleet-server`/`apps/mobile-gateway`
dependencies: `ed25519-dalek` 2.2.0 (`default-features = false`,
features `["digest"]`) plus already-pinned `sha2`, `serde`, `serde_json`,
`hex`, `base64`, and `rusqlite`; no new HTTP client crate is added.

#### 4.7.2 Embassy Boot evaluation and flash layout

**Decision: evaluate and build on Embassy Boot (`embassy-boot` 0.7.0,
`embassy-boot-stm32` 0.8.0, `embassy-stm32` 0.6.0 `stm32f103rb`, and the
`ed25519-dalek` verification feature) before committing to it on hardware**
(per [decision 7](decisions.md#7-select-rust-components-by-milestone)).
The container probe verified that these crates compile for
`thumbv7m-none-eabi` with `BootLoaderConfig::from_linkerfile_blocking` and
`BootLoader::try_prepare`; M4-13 turns that into a buildable
`firmware/stm32-bootloader` workspace member with host-tested layout math.

Candidate STM32F103RB (128 KiB, 1 KiB pages, 2-byte program writes) layout:

| Partition | Range | Size | Notes |
| --- | --- | --- | --- |
| Bootloader | `0x0800_0000..0x0800_4000` | 16 KiB | Embassy Boot base is ~8 KiB; 16 KiB target, measure on hardware. |
| Active | `0x0800_4000..0x0800_F000` | 44 KiB | Current `stm32-node` text is 30,352 bytes; leaves headroom. |
| DFU | `0x0800_F000..0x0801_A800` | 46 KiB | Must be at least Active + 1 page (45 KiB); 46 KiB satisfies it. |
| Boot-prefix identity (B) | `0x0801_F400..0x0801_F800` | 1 KiB | Slot B of the `NIXYBOOT` record. |
| State | `0x0801_F800..0x0801_FC00` | 1 KiB | Embassy Boot state words = `2 + 4 * (Active/1024) = 178` words × 2 bytes = 356 bytes ≤ 1 KiB. |
| Boot-prefix identity (A) | `0x0801_FC00..0x0802_0000` | 1 KiB | Slot A of the `NIXYBOOT` record; disjoint from State. |

- `BootLoaderConfig::from_linkerfile_blocking` requires the linker symbols
  `__bootloader_{active,dfu,state}_{start,end}`; the bootloader `memory.x`
  must define them at the partition addresses and the OTA-enabled app
  `memory.x` must start Active at `0x0800_4000` (M4-13 tests the constants
  and builds the bootloader; M4-H2 links/flashes the app and adjusts the
  layout if the bootloader exceeds 16 KiB or the symbols mismatch).
- `firmware/stm32-bootloader` follows the existing firmware crate pattern:
  a host-testable `layout` module, target-only `main.rs` behind a
  `firmware` feature, `unsafe_code = "deny"` with one documented
  `#[allow(unsafe_code)]` boot-jump helper calling `BootLoader::load`
  (the existing `flash.rs` precedent). The quality workflow's `unsafe`
  ratchet baseline is 2; M4-13 must flag the one-site baseline change
  (2 → 3) for owner review in its PR rather than weakening the check.
- The default `firmware-check` LabWired scenario stays on the existing
  non-bootloader build; M4-13 must not break `cargo xtask firmware-check`.

#### 4.7.3 MCU update flow (hardware-gated execution)

On hardware (M4-H2/M4-H3), the STM32 app receives a signed image (over the
UART field link or via `probe-rs` for bring-up), writes it to the DFU
partition with Embassy Boot's `BlockingFirmwareUpdater`, calls
`verify_and_mark_updated(public_key, image_signature, image_len)` (which
recomputes SHA-512 over DFU and verifies Ed25519 before `mark_updated`), then
resets. On the next boot the bootloader swaps Active/DFU using its
power-fail-safe swap index and boots the new image. The app runs its health
check (BME280 init + first telemetry frame) and calls `mark_booted()`; if it
does not (crash, sensor failure, or fault injection), the next reset triggers
Embassy Boot's revert algorithm and the previous image boots. The app stores
the highest accepted/attempted version in flash (two CRC-protected slots,
host-tested like `identity.rs`) and rejects lower versions or same-version
different images. M4-H2 proves the valid swap and a forced revert; M4-H3
proves power loss during DFU write, swap, and revert.

### 4.8 Failure modes kept separate

| Fault | What is cut / done | Device behavior | Fleet / phone behavior | Proved by |
| --- | --- | --- | --- | --- |
| Tampered package / wrong signature / unknown key | Bytes modified or signed with an unknown key | Rejected before staging; active release unchanged; `state=failed`, `detail=rejected:<reason>` | Fleet upload `400`; rollout paused on device `failed`; phone marks delivery `failed` only after Pi commit reply | `cargo test -p ota`, `bench/check-ota-agent.sh`, `bench/check-mobile-ota.sh` |
| Wrong target/kind | Valid package for another target | Rejected `wrong_target`; no files written | Rollout paused; status shows detail | `bench/check-ota-agent.sh` |
| Downgrade / version conflict / re-delivery | Old or same-version package replayed | `downgrade`/`version_conflict` rejected; same active package `already_installed`; failed same package `failed_unchanged` | Rollout paused or completed idempotently; no re-install | `bench/check-ota-agent.sh` |
| Health-check failure | New release fails signed health check | `current` switched back to previous; `state=rolled_back`, `failed_version=v` | Heartbeat reports `rolled_back`; rollout paused | `bench/check-ota-agent.sh`, `bench/check-mobile-ota.sh` |
| Agent crash during activation | `kill -9` after `OTA activating` log, before health result | Startup recovery switches `current` back and records `rolled_back`; log `OTA recovered interrupted update` | Next heartbeat reports `rolled_back`; rollout paused | `bench/check-ota-agent.sh` |
| Fleet server restart | `kill -9` with `--db` | Agent/phone retry with backoff | Packages, devices, rollouts survive; heartbeats/deliveries converge | `bench/check-ota-rollout.sh`, `bench/check-mobile-ota.sh` |
| Phone/uplink offline | Fleet server unreachable; Pi reachable on LAN | Pi installs from phone delivery; `bench/device/ota` works without fleet | Phone keeps delivery pending until Pi commit; report pending until fleet returns | `bench/check-mobile-ota.sh` |
| Phone crash before fleet report | `kill -9` phone after Pi commit | — | Delivery stays `installed`/`unreported`; restart re-reports and fleet accepts | `bench/check-mobile-ota.sh` |
| Stale heartbeat | Device silent past timeout | — | `heartbeat:"stale"`, log once; in-progress rollout paused; recovered on next heartbeat | `bench/check-ota-rollout.sh` |
| Partial/corrupt chunk | Truncated or altered chunk | Chunk rejected; commit hash check fails; active unchanged | Phone restarts delivery from `begin`; remains pending | `cargo test -p ota`, `bench/check-ota-agent.sh` |
| MCU power loss during swap | Real power cut on NUCLEO | Embassy Boot swap/revert index resumes or reverts; app version slots avoid reusing a failed version | — | M4-H3 (hardware) |

## 5. Verification in this container

All checks are bash scripts in `bench/` using `bench/lib.sh` (fresh
`mktemp -d`, one bench per machine, `CHROME` for headless Chrome) plus
`cargo test --locked -p <crate>` unit tests. They print one summary line and
fail loudly on a missing log line, wrong state, wrong version, duplicate
delivery, or missing HTTP field.

### 5.1 Fixtures

`bench/fixtures/ota/` holds deterministic, non-sensitive fixtures:

- `test-seed.txt` — 32-byte ASCII test-only seed
  `nixy-edge-test-only-seed-0000001` (NOT a secret; never valid for a field
  deployment).
- `test-trusted-keys.json` — `[{"key_id":1,"public_key":"<hex>"},{"key_id":2,"public_key":"<hex>"},{"key_id":3,"public_key":"<hex>"}]`
  for the pi-os, stm32-node, and rotation test keys.
- `payload-v1/`, `payload-v2/`, ... — tiny pi-os bundles (`bin/health-check`
  exits 0; `bin/health-check-fail` exits 1; `bin/health-check-slow` sleeps
  30 s; `etc/nixy.conf`); the manifest's `health_check.argv` selects the
  behavior per fixture.
- `pi-os-v1.nixyota` — version 1, target `pi-gateway`, good health check.
- `pi-os-v2.nixyota` — version 2, good health check.
- `pi-os-v2-tampered.nixyota` — one payload byte flipped, signature
  unchanged; fleet upload must return `400`.
- `pi-os-v3-wrong-target.nixyota` — version 3, target `pi-gateway-02`.
- `pi-os-v4-bad-health.nixyota` — version 4, health check exits 1.
- `pi-os-v5.nixyota` — version 5, good health check.
- `pi-os-v5-other.nixyota` — version 5, different payload/label (same
  version conflict test).
- `pi-os-v6-slow-health.nixyota` — version 6, health check sleeps 30 s
  (bench kills the agent during `activating`).
- `pi-os-v7.nixyota` — version 7, good health check (post-recovery update).
- `mcu-v1.nixyota` — `stm32-node` package over a small deterministic raw
  image with `image_sha512`/`image_signature`.
- `mcu-v1-tampered.nixyota` — one image byte flipped, signature unchanged.

`bench/fixtures/mobile/ota.json` holds packages and deliveries for the PWA
fixture (one `installed`/`reported` and one `rolled_back`/`unreported`);
`bench/fixtures/dashboard/ota.json` holds packages, devices (one `online`,
one `stale`), and rollouts for the dashboard fixture.

### 5.2 Checks

- `cargo test --locked -p ota` — container parse/build/verify round-trip;
  tampered manifest/payload/signature rejected; unknown `key_id` rejected;
  wrong domain/kind/target rejected; path traversal/absolute path/`..`/bad
  mode rejected; oversize manifest/payload rejected; `pi-os` file hashes and
  health-check argv validation; `stm32-node` `image_sha512`/`image_signature`
  verify and reject a one-byte change; fixture package bytes and signature
  are deterministic (golden hex).
- `cargo test --locked -p xtask` — `ota-package` and `ota-image` CLI
  generation, deterministic fixtures, invalid inputs rejected.
- `cargo test --locked -p storage` — migration 0004, schema version 4,
  package store idempotent, rollout create/busy/existing/package mismatch,
  heartbeat state transitions, canary gating, pause on `rolled_back`/`failed`,
  completion, delivery ack, stale heartbeat sweep, reopen persistence.
- `cargo test --locked -p fleet-server` — `POST /ota/packages` valid/duplicate/
  invalid/too_large/disabled, `POST /ota/rollouts` valid/existing/busy/unknown,
  `GET /ota/status` shapes/heartbeat `online`/`stale`, Zenoh
  `bench/gateway/ota` heartbeat/chunk/delivery_ack accepted/invalid/error,
  publish/commit ordering, restart durability with `--db`, OTA disabled
  without `--db` or keys.
- `cargo test --locked -p ota-agent` — state store, CLI parsing, version
  rules, stage/hash/path checks, health check pass/fail/timeout, rollback,
  startup recovery from `activating`, idempotent `already_installed`,
  `failed_unchanged`, `downgrade`, `version_conflict`, `wrong_target`, HTTP
  status shape, Zenoh `bench/device/ota` begin/chunk/commit and fleet
  heartbeat/poll/chunk with fake transports.
- `cargo test --locked -p mobile-gateway` — store schema v2 migration from
  v1, package cache/eviction/cap, delivery states, ack-after-commit,
  unreported retry, HTTP `/api/ota` validation, delivery task retries.
- `cargo test --locked -p mobile-ui` (or `cargo clippy --locked -p mobile-ui
  --target wasm32-unknown-unknown --features browser -- -D warnings`) —
  Updates view compiles; `(cd apps/mobile-ui && trunk build --locked)`
  succeeds.
- `bash bench/check-ota-agent.sh` — starts `edge-gateway` (bench router),
  `fleet-server --db fleet.db --ota-trusted-keys bench/fixtures/ota/test-trusted-keys.json --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 127.0.0.1:0`,
  and `ota-agent --root $logs/root --state $logs/root/ota.db --device-id
  pi-gateway-01 --target pi-gateway --trusted-keys
  bench/fixtures/ota/test-trusted-keys.json --heartbeat-interval-ms 100
  127.0.0.1:0`. Asserts: v1 installs and activates (`current -> releases/1`,
  `GET /api/status` `active_version:1`, fleet `/ota/status` rollout
  completed); tampered v2 upload is rejected `400` and never stored; v3
  wrong-target is stored with target `pi-gateway-02` and offered through a
  rollout whose target is `pi-gateway-02` and devices `["pi-gateway-01"]`,
  then rejected by the agent (`reason=wrong_target`, active stays 1, rollout
  paused); v4 bad-health switches and rolls back to 1
  (`state=rolled_back`, `current -> releases/1`, fleet rollout paused); v5
  installs; v5-other (same version, different bytes) is rejected
  `version_conflict`; v6 slow-health is killed with `kill -9` after `OTA
  activating version=6`, restarted with the same `--root`/`--state`, and logs
  `OTA recovered interrupted update version=6 previous=5` with `current ->
  releases/5` and state `rolled_back`; replaying v1 is rejected `downgrade`;
  re-delivering v5 is `already_installed`; v7 installs; fleet-server restarts
  with the same `--db` and `/ota/status` keeps packages/rollouts/devices with
  device active version 7; agent status shows `state=active`,
  `active_version=7`, `previous_version=5`. Prints `OTA agent bench passed:
  v1-v7 lifecycle, tamper/wrong-target/downgrade/version-conflict rejected,
  bad-health rolled back, kill -9 activation recovered, restart durable, 0
  bypasses`.
- `bash bench/check-ota-rollout.sh` — starts `edge-gateway`, fleet-server
  with `--chunk-size 1024 --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms
  200`, and two `ota-agent` processes (`pi-gateway-01` canary and
  `pi-gateway-02`, separate `--root`/`--state`, both on the bench router).
  Asserts: rollout v1 with devices `["pi-gateway-01","pi-gateway-02"]` offers
  to the canary first and does not offer to `pi-gateway-02` until the canary
  reports `active`; after canary active, `pi-gateway-02` installs and the
  rollout completes; rollout v4-bad-health offers to the canary, rolls back,
  pauses the rollout, and never offers to `pi-gateway-02`; stopping
  `pi-gateway-02` and creating a rollout for it (package v5) yields
  `OTA heartbeat stale device=pi-gateway-02` and a paused rollout
  `reason=heartbeat_stale`; restarting it logs `OTA heartbeat recovered`;
  fleet-server restart with the same `--db` keeps devices/rollouts/packages
  and agents continue. Prints `OTA rollout bench passed: canary gated,
  rollout completed, failed health paused, stale heartbeat alerted and
  paused, fleet restart durable, 0 bypasses`.
- `bash bench/check-mobile-ota.sh` — starts `edge-gateway` (bench router),
  `fleet-server --db`, `ota-agent` (`pi-gateway-01`), and `mobile-gateway`
  (`--store phone.db --ui-dir apps/mobile-ui/dist --ota-trusted-keys
  bench/fixtures/ota/test-trusted-keys.json 127.0.0.1:0`). Uploads
  `pi-os-v1.nixyota` to the phone via `POST /api/ota/packages`; stops the
  fleet server (`kill -9`); `POST /api/ota/deliver` to `pi-gateway-01`; the
  phone delivers over `bench/device/ota` (begin/chunks/commit) and the Pi
  installs v1; `GET /api/ota` shows delivery `installed` with
  `reported:false`; kills and restarts the phone with the same `--store`
  (delivery survives); restarts fleet-server with the same `--db`; phone
  reports `delivery_ack`, `reported:true`, and fleet `/ota/status` shows
  device `pi-gateway-01` active version 1; delivers
  `pi-os-v4-bad-health.nixyota` from the phone while the fleet server is
  stopped again, Pi rolls back to v1 and replies `rolled_back`, phone marks
  `rolled_back`/`unreported`, fleet restart + report shows device
  `rolled_back` installed_version 1; delivers `pi-os-v5.nixyota` from the
  phone, Pi installs v5, fleet status active version 5; tampered upload to
  phone returns `400`, unknown sha delivery `404`. Prints `Mobile OTA bench
  passed: phone cached v1, delivered while uplink down, acked after Pi
  commit, report survived phone kill and fleet restart, bad-health v4 rolled
  back to v1, v5 installed, 0 duplicates`.
- `bash bench/check-ota-mcu.sh` — runs `cargo test --locked -p ota` (MCU
  fixture signature/tamper tests), builds
  `cargo build --locked -p stm32-bootloader --features firmware --target
  thumbv7m-none-eabi --release` and `cargo build --locked -p stm32-node
  --features firmware --target thumbv7m-none-eabi --release`; asserts the
  bootloader and firmware ELFs exist and layout unit tests pass. Prints
  `OTA MCU check passed: MCU package fixtures verified, embassy-boot
  bootloader and stm32-node build for thumbv7m-none-eabi`.
- `bash bench/check-mobile-ui.sh` — updated to require the Updates section
  assertions from §4.6.3 (`ota-deliveries` shows `pi-gateway-01`,
  `version 2`, `installed`, `reported`, `version 3`, `rolled_back`,
  `unreported`); still requires all M3 assertions.
- `bash bench/check-dashboard.sh` — updated to require `id="ota-status"` with
  `pi-gateway-01`, `version 2`, `online`, and the rollout state from
  `bench/fixtures/dashboard/ota.json`; still requires the latest temperature
  and every fault ID.
- Existing checks stay green: `bash bench/check.sh --dashboard`,
  `bash bench/check-controller.sh`, `bash bench/check-config.sh`,
  `bash bench/check-replay.sh`, `bash bench/check-field-link.sh`,
  `bash bench/check-capacity.sh`, `bash bench/check-batch.sh`,
  `bash bench/check-restart.sh`, `bash bench/check-mobile-ui.sh`,
  `bash bench/check-mobile-gateway.sh`, `bash bench/check-mobile-dedupe.sh`,
  `bash bench/check-mobile-config.sh`, `cargo xtask slice --clean`,
  `cargo xtask firmware-check`, `cargo test --workspace --locked`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`, and the cross-target checks in
  `.github/workflows/ci.yml`.

Container note: `CHROME` must point at an installed browser; in this
container use
`CHROME=/path/to/chrome-linux64/chrome`. CI's
`ubuntu-latest` runners already provide `google-chrome`, which `find_chrome`
finds.

### 5.3 CI impact

- This plan PR changes only Markdown (`docs/m4-signed-ota.md`,
  `docs/decisions.md`, `docs/architecture.md`, `README.md`);
  `.github/ci-changes.sh` reports `code=false circuit=false`, so only the
  `check` job runs and it must be green.
- Implementation cards add to `.github/workflows/ci.yml`:
  - `rust` job: `cargo clippy --locked -p stm32-bootloader --features
    firmware --target thumbv7m-none-eabi --release -- -D warnings` and the
    matching build after the `stm32-node` lines (M4-13).
  - `bench` job: `bash bench/check-ota-agent.sh`,
    `bash bench/check-ota-rollout.sh`, `bash bench/check-mobile-ota.sh`,
    and `bash bench/check-ota-mcu.sh` after the existing bench checks.
  - `ci-changes.sh` needs no edit: `crates/ota/*`, `apps/ota-agent/*`,
    `firmware/stm32-bootloader/*` fall through to `code=true`; only `*.md`
    is skipped.
- Companion task-tracker card adds the four new bench steps to
  `helpers/scripts/ci_local.sh` in `ci.yml` order so local CI parity mirrors
  the workflow.
- Time budget: the new bench checks are ~10–25 s each (tiny packages, 100 ms
  heartbeats); the MCU check adds two thumbv7m builds; one bench per machine.

## 6. Physical hardware validation (hardware-gated)

These steps need hardware the owner must attach. They are not runnable in
this container (no Pi, NUCLEO, serial device, or `probe-rs`). Record every
physical run in `hosts/rpi/README.md` (and
`firmware/stm32-node/README.md` for the MCU runs) with the date, commit SHA,
exact hardware revisions/serials, commands, measured values, and log
excerpts. Keep those sections clearly labelled as physical measurements and
never mix them into the container results above.

### 6.1 Pi OS/host bundle install, rollback, and power loss (M4-H1)

**Exact hardware needed:** a Raspberry Pi (bench Pi, 64-bit; Pi 4 or Pi 5
recommended), power supply, microSD/SSD with a 64-bit OS and the pinned Rust
1.98.1 toolchain (or an aarch64 cross-build), Ethernet or Wi-Fi link, the
Ubuntu fleet server host from M2-13, and a switchable power source or
accessible plug for the power-cut step.

**Procedure:**

1. **Build and key setup.** On the signing host generate an operator
   Ed25519 seed file (32 random bytes, permissions `0600`, never committed);
   record its `key_id` and public key hex. Build `ota-agent`, `edge-gateway`,
   and `fleet-server` (`cargo build --locked --release` on the Pi/host), and
   sign a baseline `pi-os-v1` bundle and a `pi-os-v2` bundle with `xtask
   ota-package`. Record commit SHA, binary/package SHA-256, and public keys.
2. **Install baseline on the Pi.** Run `ota-agent --root /opt/nixy --state
   /opt/nixy/ota.db --device-id pi-gateway-01 --target pi-gateway
   --trusted-keys /etc/nixy/ota-keys.json` with a systemd unit that runs
   `/opt/nixy/current/bin/edge-gateway` with the Pi spool; install `pi-os-v1`
   (via a fleet rollout or a local phone delivery) and confirm
   `GET /api/status` shows `active_version:1`, `state:active`, and telemetry
   reaches the fleet server from `current`.
3. **Signed update and health check.** Upload `pi-os-v2` to the fleet server,
   create a rollout for `pi-gateway-01`, and confirm the Pi verifies,
   stages, switches `current` to `releases/2`, runs the signed health check,
   reports `active` version 2, and restarts the gateway service from the new
   release.
4. **Rollback on failed health check.** Upload a `pi-os-v3` bundle whose
   health check fails; confirm the agent switches back to `releases/2`,
   logs `OTA rolled back version=3 previous=2 reason=health_check_failed`,
   `current` points to `releases/2`, `/ota/status` shows `rolled_back` and the
   rollout paused, and telemetry keeps flowing from v2.
5. **Power cut during activation.** Upload a `pi-os-v4` bundle with a slow
   health check; cut power after the log shows `OTA activating version=4`
   (before the health check completes). Power the Pi back on and confirm the
   agent logs `OTA recovered interrupted update version=4 previous=2` (or
   equivalent recovery), `current` points to `releases/2`, state is
   `rolled_back`, and telemetry resumes. Also test a normal reboot with the
   same root/state: the active release and state survive.
6. **Record evidence** in `hosts/rpi/README.md`: Pi model/OS/kernel/
   filesystem, commit SHA, `ota-agent` binary and package SHA-256s, trusted
   public keys/key ids (never private keys), the systemd unit, state DB
   snapshots, `ls -l current previous`, log excerpts for install, rollback,
   and recovery, timings, and any filesystem/fsync or SD-card behavior
   observed. Do not claim power-loss durability beyond what was observed.

### 6.2 STM32 signed firmware install and rollback through Embassy Boot (M4-H2)

**Exact hardware needed:** NUCLEO-F103RB (STM32F103RBT6), Adafruit BME280
breakout (PID 2652, I2C `0x77`), jumpers per the [LabWired example](../third_party/labwired/examples/nucleo-f103rb-bme280/README.md),
USB cable, `probe-rs` on the flashing host (not installed in this container),
the Pi gateway + UART wiring from M2-14, and an operator signing key.

**Procedure:**

1. **Flash bootloader and baseline.** Build `stm32-bootloader` and an
   OTA-capable `stm32-node` image for `thumbv7m-none-eabi`, flash the
   bootloader at `0x0800_0000` and the baseline active image at
   `0x0800_4000` with `probe-rs`; record `probe-rs` version, ELF/package
   SHA-256s, and flash map. Confirm the baseline node emits the golden
   telemetry frame and `mark_booted()` succeeds after BME280 init + first
   telemetry.
2. **Signed update.** Build `mcu-v2` with `xtask ota-image`, deliver it to
   the node over the UART field link (or write DFU with `probe-rs` for
   bring-up), and confirm the app writes DFU, `verify_and_mark_updated`
   accepts the signature, the bootloader swaps on reset, and the new app
   reports its version and emits telemetry.
3. **Rejected images.** Deliver a tampered `mcu-v2-tampered` package and a
   `mcu-v2` signed for the wrong target/version; confirm
   `verify_and_mark_updated` or the app's version rules reject them, the
   active image keeps running, and no swap is marked.
4. **Rollback on failed health check.** Deliver a `mcu-v3` image that boots
   but withholds `mark_booted()` (for example a build with a failing sensor
   init or a test hook); reset the board and confirm Embassy Boot reverts to
   the previous active image on the next reset and telemetry resumes from
   v2. Record the observed `State` (swap/revert) and log lines.
5. **Record evidence** in `firmware/stm32-node/README.md` and
   `hosts/rpi/README.md`: board serial, `probe-rs` version, bootloader/active/
   DFU addresses and sizes, package/image SHA-256s, signature/key id,
   accepted-swap and rejected-image log excerpts, revert behavior and boot
   times, and the exact firmware feature/build used.

### 6.3 STM32 power loss during swap and real bootloader behavior (M4-H3)

**Exact hardware needed:** the M4-H2 bench plus a switchable power source or
accessible USB/power disconnect for repeated power cuts.

**Procedure:**

1. **Power loss during DFU write.** Start a signed update, cut power while
   the app is writing DFU (before `mark_updated`); power on and confirm the
   bootloader boots the previous active image and the update can be retried.
2. **Power loss during swap.** Cut power at several points during the
   bootloader swap (immediately after `mark_updated` before reset, during
   page copies, and after the swap before the app calls `mark_booted()`);
   power on each time and confirm the bootloader either finishes the swap
   (when the swap index is committed) or reverts to a valid image, never
   bricking the board. Record the observed image version after each cycle.
3. **Power loss during revert.** With a health-check-failing image, cut
   power during the revert copy; power on and confirm the bootloader finishes
   the revert and the previous image boots.
4. **Repeatability.** Repeat each interruption at least three times; record
   the number of cycles, the image version that booted after each, the
   observed bootloader `State`, and any failures. Record evidence in
   `firmware/stm32-node/README.md` and `firmware/stm32-bootloader/README.md`
   (the bootloader README is created in M4-13; hardware results are appended
   only here).

## 7. Milestone breakdown

Each card is one ~20–30 minute run, chained with `--parent` so it starts
only after the previous card is done (M4-1's parent is the plan card). Every
card keeps `main` green and updates `Cargo.lock` in the same commit when a
workspace member or dependency changes; the only new external crate family is
`ed25519-dalek` (M4-1) and `embassy-boot*` (M4-13), both verified in the
container probe. Cards M4-1..M4-14 are **container-verifiable**. M4-H1,
M4-H2, and M4-H3 are **hardware-gated** and are created blocked
`needs_input`; they stay held until the owner confirms the hardware.

### M4-1 — `crates/ota`: signed package format, manifest, Ed25519 verification, and MCU image signature (container-verifiable)

- Outcome: new workspace member `crates/ota` implementing §4.2: `NIXYOTA1`
  container build/parse/verify, manifest schema 1 for `pi-os` and
  `stm32-node`, trusted-key lookup by `key_id` (1..=4 keys), payload/file
  hashes, path/mode validation, version/target rules, and Ed25519
  signing/verification with `ed25519-dalek` 2.2.0
  (`default-features = false`, features `["digest"]`); MCU image signature
  over the 64-byte SHA-512 digest matching Embassy Boot's `ed25519-dalek`
  convention.
- Files: `crates/ota/Cargo.toml`, `crates/ota/src/lib.rs`,
  `crates/ota/README.md`, root `Cargo.toml`, `Cargo.lock`.
- Acceptance: unit tests cover round-trip build/parse/verify; tampered
  manifest/payload/signature rejected; unknown `key_id` rejected; wrong
  kind/target rejected; path traversal/absolute path/`..`/bad mode rejected;
  oversize manifest/payload rejected; MCU `image_sha512`/`image_signature`
  valid and one-byte tamper rejected; deterministic golden package bytes;
  `cargo test --locked -p ota`, workspace clippy, and fmt pass; the new
  dependency licenses are on `deny.toml`'s allowlist.
- Commands: `cargo test --locked -p ota`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M4-2 — `xtask`: `ota-package` / `ota-image` signing CLI and committed OTA fixtures (container-verifiable)

- Outcome: `cargo xtask ota-package --kind pi-os --target pi-gateway
  --version <n> --label <l> --key-file <32-byte seed> --key-id <k>
  --payload-dir <dir> --health-check <relative argv0> [--health-arg <arg> ...]
  --out <file>` builds a signed `pi-os` package from a payload directory,
  manifest options, and a 32-byte seed file; `cargo xtask ota-image --image
  <bin> --version <n> --label <l> --target stm32f103rb --key-file <seed>
  --key-id <k> --out <file>` builds a signed `stm32-node` package from a raw
  image; committed deterministic fixtures in `bench/fixtures/ota/` per §5.1
  using the explicit test-only seed, including the trusted-key JSON and all
  pi-os/mcu packages listed in §5.1; `crates/ota` fixture tests verify them.
- Files: `xtask/Cargo.toml`, `xtask/src/main.rs`, `xtask/src/ota.rs`,
  `crates/ota/tests/fixtures.rs` (or equivalent), `bench/fixtures/ota/*`,
  `crates/ota/README.md`.
- Acceptance: `cargo test --locked -p xtask` and `-p ota` pass; every fixture
  package parses and verifies with `bench/fixtures/ota/test-trusted-keys.json`;
  tampered fixtures fail verification; fixture payloads contain only
  non-sensitive test scripts/config; `cargo fmt --all --check` passes.
- Commands: `cargo test --locked -p xtask`, `cargo test --locked -p ota`,
  `cargo fmt --all --check`.

### M4-3 — `crates/storage`: migration `0004_ota.sql` and atomic OTA state methods (container-verifiable)

- Outcome: migration `0004_ota.sql` adds `ota_packages`, `ota_devices`,
  `ota_rollouts`, `ota_rollout_devices` (§4.5.1); `Storage` adds
  `store_ota_package`, `ota_package`, `ota_package_meta`,
  `create_ota_rollout`, `record_ota_heartbeat`, `record_ota_delivery_ack`,
  `sweep_stale_heartbeats`, and `ota_status` with the §4.5 rules; schema
  version 4.
- Files: `crates/storage/migrations/0004_ota.sql`,
  `crates/storage/src/lib.rs`, `crates/storage/README.md`.
- Acceptance: unit tests cover package store duplicate/read, rollout
  create/identical/busy/unknown package/version mismatch, heartbeat upsert
  and state transitions, canary gating, pause on rolled_back/failed, rollout
  completion, delivery ack updates, stale sweep marking/pausing/recovery,
  status heartbeat `online`/`stale`, reopen persistence, schema version 4,
  unknown newer schema rejection, and existing readings/faults/config tests
  unchanged.
- Commands: `cargo test --locked -p storage`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M4-4 — `apps/fleet-server`: OTA packages, rollouts, heartbeats, HTTP API, and Zenoh queryable (container-verifiable)

- Outcome: fleet-server loads `--ota-trusted-keys`, enables OTA only with
  `--db` + keys, serves `POST /ota/packages`, `POST /ota/rollouts`,
  `GET /ota/status` (§4.3.3), declares the `bench/gateway/ota` queryable
  (`heartbeat`, `chunk`, `delivery_ack`, §4.3.1), runs the heartbeat stale
  sweep task, and logs the §4.5.3 lines.
- Files: `apps/fleet-server/Cargo.toml`, `apps/fleet-server/src/main.rs`,
  `apps/fleet-server/README.md`, `Cargo.lock`.
- Acceptance: unit tests cover upload valid/duplicate/invalid/too_large/
  disabled, rollout create/existing/busy/unknown, status shape, Zenoh
  handlers and commit-before-reply, canary/pause rules through the server,
  stale sweep log transitions, restart durability with `--db`, OTA disabled
  without keys or `--db`; existing `check-config.sh` and `check-replay.sh`
  pass unchanged.
- Commands: `cargo test --locked -p fleet-server`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-config.sh`, `bash bench/check-replay.sh`,
  `cargo fmt --all --check`.

### M4-5 — `apps/ota-agent`: state store, CLI, verify/stage/health/activate/rollback, and local status API (container-verifiable)

- Outcome: new workspace member `apps/ota-agent` implementing §4.4:
  `--root`/`--state`/`--device-id`/`--target`/`--trusted-keys`/
  `--max-package-bytes`/`--health-timeout-ms`/`--heartbeat-interval-ms` and
  loopback `GET /api/status`; SQLite `ota.db` schema; package verification,
  staging, `activating` commit, atomic `current` symlink switch, signed
  health-check command execution with timeout, confirmation/rollback,
  interrupted-update recovery, and version/idempotency rules.
- Files: `apps/ota-agent/Cargo.toml`, `apps/ota-agent/src/main.rs`,
  `apps/ota-agent/src/store.rs`, `apps/ota-agent/src/install.rs` (or
  equivalent), `apps/ota-agent/src/http.rs`, `apps/ota-agent/README.md`,
  root `Cargo.toml`, `Cargo.lock`.
- Acceptance: unit tests cover CLI parsing/validation, state store reopen,
  verify/reject reasons, stage/path safety, health pass/fail/timeout, rollback
  restores `current` and active version, `activating` startup recovery,
  `already_installed`/`failed_unchanged`/`downgrade`/`version_conflict`/
  `wrong_target`, and `GET /api/status` JSON; clippy/fmt/tests pass.
- Commands: `cargo test --locked -p ota-agent`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M4-6 — `apps/ota-agent`: Zenoh fleet poll/heartbeat/chunk and `bench/device/ota` delivery queryable (container-verifiable)

- Outcome: `ota-agent` connects to Zenoh; every `--heartbeat-interval-ms`
  queries `bench/gateway/ota` with `op:"heartbeat"`, downloads offered
  packages via `op:"chunk"`, installs them through the M4-5 state machine,
  and reports the resulting state on the next heartbeat; it declares the
  `bench/device/ota` queryable (`begin`/`chunk`/`commit`, §4.3.2) regardless
  of fleet reachability and logs the §4.4.4 lines.
- Files: `apps/ota-agent/src/main.rs`, `apps/ota-agent/src/fleet.rs` (new or
  equivalent), `apps/ota-agent/src/delivery.rs` (new or equivalent),
  `apps/ota-agent/README.md`.
- Acceptance: unit tests with fake transports cover heartbeat reply parsing,
  update offer → chunk assembly → install, chunk error/timeout retries,
  delivery `begin`/`chunk`/`commit` state transitions, non-matching
  `device_id` ignored, `have`/`rejected` replies, and log lines; clippy/fmt/
  tests pass; `bench/check-ota-agent.sh` (M4-7) is the end-to-end check.
- Commands: `cargo test --locked -p ota-agent`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M4-7 — `bench/check-ota-agent.sh`: end-to-end direct update, rollback, and kill -9 recovery (container-verifiable)

- Outcome: the §5.2 `check-ota-agent.sh` script and the fixtures it needs
  (from M4-2) wired into `.github/workflows/ci.yml` and
  `docs/development.md`.
- Files: `bench/check-ota-agent.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; script passes and fails on a missing log line,
  wrong active version, missing rollback, failed tamper/downgrade/
  version-conflict rejection, missing kill -9 recovery, or lost fleet state
  after restart; existing checks pass.
- Commands: `bash bench/check-ota-agent.sh`, `bash bench/check-config.sh`,
  `bash bench/check-mobile-gateway.sh`.

### M4-8 — `bench/check-ota-rollout.sh`: canary gating, pause on failure, stale heartbeats, and restart durability (container-verifiable)

- Outcome: the §5.2 `check-ota-rollout.sh` script with two `ota-agent`
  devices, wired into `.github/workflows/ci.yml` and `docs/development.md`.
- Files: `bench/check-ota-rollout.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; script passes and fails if a non-canary device
  is offered before the canary is active, if a failed health check does not
  pause the rollout, if stale heartbeat is not logged/paused, or if
  fleet-server restart loses state; existing checks pass.
- Commands: `bash bench/check-ota-rollout.sh`, `bash bench/check-ota-agent.sh`,
  `bash bench/check-config.sh`.

### M4-9 — `apps/mobile-gateway`: OTA package cache, deliveries, HTTP API, and delivery task (container-verifiable)

- Outcome: store schema version 2 (`ota_packages`, `ota_deliveries`,
  §4.6.1); `GET /api/ota`, `POST /api/ota/packages`, `POST /api/ota/deliver`
  (§4.3.5); delivery task (`begin`/`chunk`/`commit`, ack-after-commit,
  fleet `delivery_ack` report retry, §4.6.2); new CLI flags; logs.
- Files: `apps/mobile-gateway/Cargo.toml`,
  `apps/mobile-gateway/src/store.rs`, `apps/mobile-gateway/src/http.rs`,
  `apps/mobile-gateway/src/ota.rs` (new), `apps/mobile-gateway/src/main.rs`,
  `apps/mobile-gateway/README.md`, `Cargo.lock`.
- Acceptance: unit tests cover v1→v2 migration preserving records/config,
  package verify/cap/eviction/duplicate, delivery insert/idempotency,
  begin/chunk/commit state transitions, ack-after-commit on timeout vs
  commit reply, unreported retry after reopen, HTTP validation (400/404/413/
  503), CLI parsing, and existing mobile tests unchanged; clippy/fmt/tests.
- Commands: `cargo test --locked -p mobile-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-mobile-gateway.sh`, `bash bench/check-mobile-config.sh`,
  `cargo fmt --all --check`.

### M4-10 — `apps/mobile-ui`: Updates section, fixture, and `check-mobile-ui.sh` assertions (container-verifiable)

- Outcome: PWA Updates section per §4.6.3 (`id="ota-packages"`,
  `id="ota-deliveries"`, upload and deliver forms, `OTA disabled` state),
  `bench/fixtures/mobile/ota.json`, `bench/serve-mobile-fixture.py` serving
  `/api/ota`, and `bench/check-mobile-ui.sh` requiring the new strings while
  keeping M3 assertions.
- Files: `apps/mobile-ui/src/main.rs`, `apps/mobile-ui/README.md`,
  `bench/fixtures/mobile/ota.json`, `bench/serve-mobile-fixture.py`,
  `bench/check-mobile-ui.sh`.
- Acceptance: `(cd apps/mobile-ui && trunk build --locked)` succeeds;
  `cargo clippy --locked -p mobile-ui --target wasm32-unknown-unknown
  --features browser -- -D warnings` passes; `CHROME=... bash
  bench/check-mobile-ui.sh` passes with the new assertions and still passes
  all M3 assertions.
- Commands: `cargo clippy --locked -p mobile-ui --target
  wasm32-unknown-unknown --features browser -- -D warnings`,
  `(cd apps/mobile-ui && trunk build --locked)`,
  `CHROME=/path/to/chrome-linux64/chrome bash bench/check-mobile-ui.sh`.

### M4-11 — `bench/check-mobile-ota.sh`: mobile-assisted delivery with ack-after-commit (container-verifiable)

- Outcome: the §5.2 `check-mobile-ota.sh` script wired into
  `.github/workflows/ci.yml` and `docs/development.md`.
- Files: `bench/check-mobile-ota.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; script passes and fails on a delivery marked
  installed before the Pi commit reply, lost pending delivery across phone
  restart, lost report after fleet restart, failed rollback on bad health,
  or duplicate delivery row; existing mobile checks pass.
- Commands: `bash bench/check-mobile-ota.sh`,
  `bash bench/check-mobile-gateway.sh`, `bash bench/check-mobile-config.sh`.

### M4-12 — `apps/dashboard`: read-only OTA rollout/heartbeat status panel (container-verifiable)

- Outcome: dashboard polls `/ota/status` and renders a read-only
  `id="ota-status"` section (packages, device version/heartbeat, rollout and
  per-device states; `OTA updates unavailable` when disabled); fixture
  `bench/fixtures/dashboard/ota.json`, `bench/serve-dashboard-fixture.py`
  serves `/ota/status`, `bench/check-dashboard.sh` asserts the new strings;
  README updated. No rollout trigger button (command authorization remains
  open).
- Files: `apps/dashboard/src/main.rs`, `apps/dashboard/README.md`,
  `bench/fixtures/dashboard/ota.json`, `bench/serve-dashboard-fixture.py`,
  `bench/check-dashboard.sh`.
- Acceptance: `(cd apps/dashboard && trunk build --locked)` succeeds;
  `cargo clippy --locked -p dashboard --target wasm32-unknown-unknown
  --features browser -- -D warnings` passes; `CHROME=... bash
  bench/check-dashboard.sh` passes with `ota-status` assertions and still
  passes the temperature/faults checks.
- Commands: `cargo clippy --locked -p dashboard --target
  wasm32-unknown-unknown --features browser -- -D warnings`,
  `(cd apps/dashboard && trunk build --locked)`,
  `CHROME=/path/to/chrome-linux64/chrome bash bench/check-dashboard.sh`.

### M4-13 — `firmware/stm32-bootloader`: Embassy Boot evaluation, layout tests, and `bench/check-ota-mcu.sh` (container-verifiable)

- Outcome: new workspace member `firmware/stm32-bootloader` with
  `embassy-boot` 0.7.0 (`ed25519-dalek` feature), `embassy-boot-stm32` 0.8.0,
  `embassy-stm32` 0.6.0 (`stm32f103rb`), and `embassy-sync` 0.8.0; host-tested
  `layout` module for the §4.7.2 partition table (alignment, DFU ≥ Active +
  page, state words ≤ 1 KiB, boot-prefix page disjoint); a target-only
  bootloader `main.rs` behind a `firmware` feature using
  `BootLoaderConfig::from_linkerfile_blocking` and `BootLoader::load` with
  one documented `#[allow(unsafe_code)]` helper; `memory.x`/symbols per
  §4.7.2; `bench/check-ota-mcu.sh`; CI rust/bench entries; README with the
  evaluation and the hardware gate. Flag the `quality/baseline.json` unsafe
  baseline change (2 → 3) for owner review in the PR.
- Files: `firmware/stm32-bootloader/Cargo.toml`,
  `firmware/stm32-bootloader/build.rs`,
  `firmware/stm32-bootloader/memory.x`,
  `firmware/stm32-bootloader/src/main.rs`,
  `firmware/stm32-bootloader/src/layout.rs` (or lib.rs),
  `firmware/stm32-bootloader/README.md`, `bench/check-ota-mcu.sh`,
  `.github/workflows/ci.yml`, `docs/development.md`,
  `quality/baseline.json` (if approved), root `Cargo.toml`, `Cargo.lock`.
- Acceptance: `cargo test --locked -p stm32-bootloader` (host layout tests)
  passes; `cargo build --locked -p stm32-bootloader --features firmware
  --target thumbv7m-none-eabi --release` and clippy pass;
  `bash bench/check-ota-mcu.sh` passes; `cargo xtask firmware-check` still
  passes unchanged; `quality.py` unsafe baseline update is flagged in the PR.
- Commands: `cargo test --locked -p stm32-bootloader`,
  `cargo clippy --locked -p stm32-bootloader --features firmware --target
  thumbv7m-none-eabi --release -- -D warnings`,
  `cargo build --locked -p stm32-bootloader --features firmware --target
  thumbv7m-none-eabi --release`,
  `bash bench/check-ota-mcu.sh`, `cargo xtask firmware-check`.

### M4-14 — docs close-out for the M4 container slices (container-verifiable)

- Outcome: clear the §10 drift for the container slices: `README.md` status
  and monorepo layout (`crates/ota`, `apps/ota-agent`,
  `firmware/stm32-bootloader`, new bench checks); `docs/development.md` flags,
  APIs, new bench checks, MCU check, OTA fixture notes; `docs/architecture.md`
  M4 row status pointer and blueprint alignment status; component READMEs
  (`crates/ota`, `apps/ota-agent`, `apps/fleet-server`,
  `apps/mobile-gateway`, `apps/mobile-ui`, `apps/dashboard`,
  `firmware/stm32-bootloader`, `firmware/stm32-node`, `crates/storage`,
  `hosts/rpi/README.md` placeholder with §6 pointers). `AGENTS.md` is a
  protected instruction file: flag its status/key-files/bench-checks refresh
  for the owner session instead of editing it unattended.
- Files: `README.md`, `docs/development.md`, `docs/architecture.md`,
  `hosts/rpi/README.md`, `crates/ota/README.md`, `crates/storage/README.md`,
  `apps/ota-agent/README.md`, `apps/fleet-server/README.md`,
  `apps/mobile-gateway/README.md`, `apps/mobile-ui/README.md`,
  `apps/dashboard/README.md`, `firmware/stm32-bootloader/README.md`,
  `firmware/stm32-node/README.md`.
- Acceptance: no doc still says OTA is unimplemented or lacks the new
  flags/APIs/checks; every M4 container check is documented and passes;
  docs-only diff keeps checks green; owner follow-up for `AGENTS.md` is
  present.
- Commands: `cargo fmt --all --check`, `cargo test --workspace --locked`,
  `(cd apps/mobile-ui && trunk build --locked)`,
  `(cd apps/dashboard && trunk build --locked)`,
  `bash bench/check-ota-agent.sh`, `bash bench/check-ota-mcu.sh`.

Companion card (task tracker, parent M4-13): add
`"bench-ota-agent|bash bench/check-ota-agent.sh"`,
`"bench-ota-rollout|bash bench/check-ota-rollout.sh"`,
`"bench-mobile-ota|bash bench/check-mobile-ota.sh"`, and
`"bench-ota-mcu|bash bench/check-ota-mcu.sh"` to `STEPS` in
`helpers/scripts/ci_local.sh` in the same order as `ci.yml`, and verify with
`bash -n`, shellcheck, `--list`, and
`python3 -m pytest helpers/scripts/tests -q`.

### M4-H1 — Pi OS/host bundle install, rollback, and power loss on a real Pi (hardware-gated)

- Hardware: Raspberry Pi (64-bit, Pi 4/5 recommended), power supply,
  SD/SSD, network link, Ubuntu fleet-server host from M2-13, switchable
  power source for the power-cut step.
- Outcome: §6.1 procedure executed and recorded in `hosts/rpi/README.md`:
  operator key setup (public key/key id only), baseline v1 install, signed v2
  update, failed-health v3 rollback, power cut during v4 activation and
  recovery, reboot persistence, systemd unit running `current`, evidence
  recorded.
- Files: `hosts/rpi/README.md`.
- Acceptance: Pi installs and activates the signed bundle; a failing health
  check rolls back to the previous release with the fleet rollout paused; a
  power cut during activation recovers to the previous release on reboot;
  `current`/state survive a normal reboot; physical evidence is clearly
  separated from container results; no private key material is recorded.
- Commands: on the Pi `cargo build --locked --release --bin ota-agent --bin
  edge-gateway`, `./target/release/ota-agent --root /opt/nixy --state
  /opt/nixy/ota.db --device-id pi-gateway-01 --target pi-gateway
  --trusted-keys /etc/nixy/ota-keys.json 127.0.0.1:8084`; on the Ubuntu host
  `./target/release/fleet-server --db <path> --ota-trusted-keys <path>`;
  `curl --fail http://127.0.0.1:8080/ota/status`; `xtask ota-package` for
  signed bundles.

### M4-H2 — STM32 signed firmware install and rollback through Embassy Boot on NUCLEO-F103RB (hardware-gated)

- Hardware: NUCLEO-F103RB, BME280 breakout, jumpers, USB cable, `probe-rs`
  on the flashing host, Pi gateway + UART wiring from M2-14, operator
  signing key.
- Outcome: §6.2 procedure executed and recorded in
  `firmware/stm32-node/README.md` and `hosts/rpi/README.md`: bootloader +
  baseline active image flashed, signed v2 image installed through Embassy
  Boot, tampered/wrong-target/wrong-version images rejected, failed-health
  v3 reverted on next reset, evidence recorded.
- Files: `firmware/stm32-node/README.md`, `firmware/stm32-bootloader/README.md`
  (if the bootloader layout changes), `hosts/rpi/README.md`.
- Acceptance: bootloader boots baseline and swapped images; valid signed
  image swaps and emits telemetry; tampered/wrong-target/wrong-version
  images are rejected with the active image still running; a withheld
  `mark_booted` causes revert to the previous image; flash addresses/sizes
  and hashes recorded; physical evidence separated from container results.
- Commands: `cargo build --locked -p stm32-bootloader --features firmware
  --target thumbv7m-none-eabi --release`, `cargo build --locked -p stm32-node
  --features firmware --target thumbv7m-none-eabi --release`, `cargo xtask
  ota-image --image <bin> --version <n> --key-file <seed> --key-id <k> --out
  <package>`, `probe-rs download <elf>` / `probe-rs run <elf>`, `stty -F
  /dev/ttyUSB0 115200 cs8 -cstopb -parenb raw -echo`.

### M4-H3 — STM32 power loss during swap and real bootloader behavior (hardware-gated)

- Hardware: M4-H2 bench plus a switchable power source or accessible
  USB/power disconnect.
- Outcome: §6.3 procedure executed and recorded in
  `firmware/stm32-node/README.md` and `firmware/stm32-bootloader/README.md`:
  power cut during DFU write, during swap, and during revert, repeated at
  least three times each, with observed image version, bootloader state, and
  boot results.
- Files: `firmware/stm32-node/README.md`, `firmware/stm32-bootloader/README.md`.
- Acceptance: after every interruption the board boots a valid image
  (previous or new) with no brick; swap/revert resumes or reverts as
  observed; at least three interruptions per phase recorded with exact
  outcomes and log excerpts; physical evidence separated from container
  results.
- Commands: as recorded in the two READMEs (`probe-rs`, UART field-link
  update command, power-cut procedure).

## 8. Out of scope

- Implementing M4 code in the plan PR; follow-up cards do that.
- M2-13..M2-16 and M3-H1/M3-H2 physical hardware runs (owner-gated); M5
  analytics, training, and inference.
- Full NixOS sd-image or A/B rootfs OS update and the 8 GB image/update-size
  budget measurement; M4's `pi-os` package carries the host software bundle.
- Uplink auth/TLS, dashboard command authorization, and non-loopback
  `fleet-server`/`ota-agent`/`mobile-gateway` HTTP (M2 §9 remains open). M4
  authenticates artifacts, not callers; the dashboard OTA panel is read-only
  and the rollout trigger stays on the loopback operator API until
  authorization exists.
- Secure boot, readout protection, physical-attack resistance, HSM/key
  custody, automated key rotation/revocation, and bootloader self-update.
- MCU firmware delivery over UART from the phone (phone courier covers
  `pi-os` only in M4; MCU transport is hardware-gated), BLE/LoRa/CAN/Modbus
  links, iOS, and phone-as-source.
- Rollout scheduling windows, percentage canaries beyond the explicit ordered
  device list, rollout abort/resume APIs, and multi-server/HA fleet state.
- Changes under `third_party/labwired/`; incompatible changes to the
  `wire-protocol` v1 bench schema; `AGENTS.md` edits (owner session).

## 9. Risks and follow-ups

- **New signing dependency.** M4-1 adds `ed25519-dalek` 2.2.0,
  `curve25519-dalek` 4.1.4, and `ed25519` 2.2.3 to `Cargo.lock`; the
  container probe verified host and `thumbv7m-none-eabi` compilation, and
  the licenses are allowed by `deny.toml`, but `cargo-deny` is not installed
  here so the `Quality` workflow must confirm the dependency gate on the
  first implementation PR.
- **Embassy Boot is compile-verified only.** The probe did not link or run
  the bootloader; the flash layout in §4.7.2 is a candidate that M4-H2 must
  verify (bootloader size ≤ 16 KiB, linker symbols, state words, app
  `memory.x`, boot-prefix page disjoint). If the bootloader exceeds 16 KiB
  or Embassy Boot's F1 support differs, adjust the layout in the hardware
  card and record it; do not silently shrink Active below the firmware size.
- **Unsafe boot jump.** `BootLoader::load` requires one `unsafe` call site
  in `firmware/stm32-bootloader`; the quality workflow's `unsafe` baseline is
  2, so M4-13 must flag the 2 → 3 baseline update for owner review rather
  than weakening the check. The existing firmware `flash.rs` precedent keeps
  the `SAFETY` comment requirement.
- **Host bundle is not a full OS image.** M4 proves the signed `pi-os`
  software bundle (Core Engine) with versioned release dirs; full Pi OS image
  updates and their A/B or NixOS-generation mechanics remain a hardware/OS
  follow-up. Do not describe M4 as proving OS image updates.
- **Unauthenticated control surface.** `bench/gateway/ota`, `bench/device/ota`,
  `bench/gateway/config`, and the Zenoh telemetry uplink have no auth/TLS;
  any peer could send heartbeats, delivery acks, or DoS traffic. Artifact
  signatures and the version floor prevent unauthorized *installation*, but
  caller authentication is required before a field pilot; tracked with M2 §9.
  A phone's `delivery_ack` is only as trustworthy as the phone; the Pi's
  direct heartbeat is authoritative when reachable.
- **Key management.** The fixture seed is non-secret; production keys are
  operator files, and rotation is a manual trust-list update. A stolen key
  can sign packages for its `key_id` until the key is removed from the trust
  list (and, on STM32, reflashed). No HSM or automated revocation in M4.
- **Power-loss claims are hardware-gated.** Container checks prove process
  crash recovery (`activating` + startup rollback) and atomic rename/symlink
  behavior on this filesystem; SD-card fsync/rename durability, Pi power
  cuts, and STM32 flash/swap power loss are proven only in M4-H1/M4-H3 and
  recorded honestly.
- **Store growth and caps.** Fleet SQLite and phone Turso store package
  blobs (default 64 MiB cap); phone evicts only unreferenced packages and
  rejects when full. A real 8 GB OS image would need streaming/chunked
  storage and retention policy; M4 uses tiny fixtures.
- **Rollout recovery UX.** Paused rollouts have no resume/abort API; the
  operator creates a new rollout for a higher version. Dashboard is read-only
  until command authorization exists.
- **CI time and ports.** Three new bench checks plus the MCU check add
  roughly 60–120 s and two thumbv7m builds; `ota-agent` uses loopback
  `127.0.0.1:8084` by default and benches use `127.0.0.1:0`; keep one bench
  per machine and package fixtures tiny.
- **`AGENTS.md` is protected.** M4-14 flags its status/key-files/bench-checks
  refresh for the owner session rather than editing it unattended.

## 10. Documentation drift

| Document | Drift after M4 (or already stale) | Updated by |
| --- | --- | --- |
| `README.md` | Status paragraph says S1 + M2 + M3 container slices; monorepo layout lacks `crates/ota`, `apps/ota-agent`, `firmware/stm32-bootloader`, new bench checks; Documentation lacks this plan | this plan PR adds the Documentation bullet; M4-14 refreshes status and layout |
| `AGENTS.md` | Current status, key files, and bench checks lack the OTA crates/apps, bootloader, and new checks | owner-approved session (protected file; flagged by M4-14, not edited unattended) |
| `docs/development.md` | New flags (`ota-agent`, `fleet-server` OTA, `mobile-gateway` OTA), OTA APIs/Zenoh keys, new bench checks, MCU check, OTA fixture note | M4-4, M4-6, M4-7, M4-8, M4-9, M4-10, M4-11, M4-12, M4-13, M4-14 |
| `docs/architecture.md` | M4 row links this plan (done in this PR) and needs a status pointer after close-out; blueprint alignment rows 2/4 and roadmap item 3 status | this plan PR, M4-14 |
| `docs/decisions.md` | New §14 records the M4 package/signing decision, Pi OS vs MCU paths, rollback/heartbeat rules, mobile-assisted delivery, and the open auth/TLS boundary | this plan PR |
| `crates/storage/README.md` | Lacks migration `0004_ota.sql` and the OTA package/device/rollout/heartbeat API | M4-3 |
| `apps/fleet-server/README.md` | Lacks `/ota/packages`, `/ota/rollouts`, `/ota/status`, `bench/gateway/ota`, OTA flags, and heartbeat sweep | M4-4 |
| `crates/ota/README.md` | New crate README (container format, manifest, keys, MCU signature convention) | M4-1, M4-2 |
| `apps/ota-agent/README.md` | New component README (flags, root layout, state machine, recovery, HTTP/Zenoh APIs) | M4-5, M4-6 |
| `apps/mobile-gateway/README.md` | Lacks store schema v2, `/api/ota`, delivery task, ack-after-commit, and OTA flags | M4-9 |
| `apps/mobile-ui/README.md` | Lacks the Updates section and package/delivery view | M4-10 |
| `apps/dashboard/README.md` | Lacks the read-only OTA status panel | M4-12 |
| `hosts/rpi/README.md` | Placeholder; needs OTA root/systemd deployment notes and the M4-H1 physical evidence section | M4-14 (placeholder/pointers), M4-H1 (physical) |
| `firmware/stm32-bootloader/README.md` | New component README (Embassy Boot evaluation, layout, build, hardware gate) | M4-13, M4-H2, M4-H3 |
| `firmware/stm32-node/README.md` | Lacks the MCU OTA package/signature path, bootloader layout, and M4-H2/M4-H3 physical evidence sections | M4-13, M4-H2, M4-H3 |
| `.github/workflows/ci.yml` + the task tracker's `ci_local.sh` | Four new bench checks and the `stm32-bootloader` build/clippy need CI and local-parity entries | M4-7, M4-8, M4-11, M4-13; companion task-tracker card |
