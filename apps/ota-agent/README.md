# `ota-agent` — signed OTA installation agent (nixy-edge M4-5/M4-6)

## Purpose

`ota-agent` runs on the device (e.g. the Pi gateway) and owns the local
update lifecycle end to end: it verifies signed `NIXYOTA1` packages against a
trusted key store, stages them into the release root, runs the manifest's
health check, atomically switches the `current` symlink, and supports rollback
and interrupted-update recovery. It exposes a loopback-only `GET /api/status`
API, polls the fleet over Zenoh (`bench/gateway/ota`: heartbeat + update offer
+ base64 chunks), and serves the `bench/device/ota` queryable so a phone can
deliver a cached package while the fleet uplink is down.

Designed per `docs/m4-signed-ota.md` §4.3.1, §4.3.2, §4.3.4, §4.4 and §7
(M4-5/M4-6). Package verification reuses `crates/ota` (M4-1/M4-2); the state
store mirrors the `ota_state`/`ota_releases` tables from `crates/storage`
migration `0004_ota` (M4-3).

## Layout

`<root>/`
- `ota.db` — SQLite state store (WAL, `synchronous = FULL`, 5 s busy
  timeout, schema v1)
- `releases/<version>/` — extracted, verified payloads
- `current` — symlink to `releases/<active version>`
- `previous` — symlink to `releases/<previous version>`
- `staging/<version>.tmp/` — staging area (removed at startup)
- `incoming/<sha256>.part` — in-progress phone-delivery temp file (removed at
  startup and after each commit)

## CLI

```
ota-agent [--root PATH] [--state PATH] [--device-id ID] [--target TARGET]
          [--trusted-keys PATH] [--max-package-bytes N]
          [--health-timeout-ms MS] [--heartbeat-interval-ms MS]
          [--restart-command PATH] [ADDR]
```

| Flag | Env var | Default |
|------|---------|---------|
| `--root` | `NIXY_OTA_ROOT` | `nixy-ota` |
| `--state` | `NIXY_OTA_STATE` | `<root>/ota.db` |
| `--device-id` | `NIXY_OTA_DEVICE_ID` | `pi-gateway-01` |
| `--target` | `NIXY_OTA_TARGET` | `pi-gateway` |
| `--trusted-keys` | `NIXY_OTA_TRUSTED_KEYS` | **required** |
| `--max-package-bytes` | `NIXY_OTA_MAX_PACKAGE_BYTES` | `67108864` (64 MiB) |
| `--health-timeout-ms` | `NIXY_OTA_HEALTH_TIMEOUT_MS` | `5000` |
| `--heartbeat-interval-ms` | `NIXY_OTA_HEARTBEAT_INTERVAL_MS` | `1000` |
| `--restart-command` | `NIXY_OTA_RESTART_COMMAND` | none: nothing is restarted |
| `ADDR` (positional) | — | `127.0.0.1:8084` |

Precedence: flag > environment variable > default. `--trusted-keys` must
point at a JSON list of `{key_id, public_key}` entries (1..=4, 64-hex Ed25519
keys); it is validated at startup and the agent exits with an error if it is
missing, empty, or invalid. `ADDR` must be a loopback address; non-loopback
addresses are rejected. The agent connects to Zenoh with
`zenoh::Config::from_env()` (`ZENOH_CONFIG` in the bench harness) and declares
the `bench/device/ota` queryable at startup, before serving HTTP or polling,
so phone delivery works regardless of fleet-server reachability.

## State machine

`idle | activating | active | rolled_back | failed` with these rules:

- `already_installed` — re-delivery of the active version: idempotent, no
  writes to releases.
- `failed_unchanged` — re-delivery of the failed version: rejected.
- `downgrade` — version below the floor `max(active, previous, failed)`:
  rejected.
- `version_conflict` — same version as the floor, different sha256: rejected.
- `wrong_target` — wrong package kind or target: rejected.
- `too_large` — declared/actual package exceeds `--max-package-bytes`:
  rejected.
- `unknown_key` / `invalid_signature` — package fails trust or signature
  verification: rejected.
- `bad_manifest` / `hash_mismatch` — container, manifest, file, path, or
  payload hash violations: rejected.

The release identity (`ota_releases.sha256`, `/api/status` `active_sha256`,
heartbeat `installed_sha256`, delivery reply `active_sha256`) is the SHA-256
of the whole `NIXYOTA1` package bytes, matching the fleet's
`ota_packages.sha256` and the phone's cached package sha256. The manifest
`payload_sha256` is still verified against the payload by `Package::verify`.

Rejected packages never change `current` or `active_version`; they set
`state = 'failed'` with `detail = "rejected:<reason>"`. They never
change `failed_version` either: only a failed activation, which starts after
signature verification, raises the floor `max(active, previous, failed)`.
Otherwise one unsigned offer with a high version number could block every later
update.

Starting an activation commits `state = 'activating'`, moves the current
release to `previous_version`/`previous_sha256`, and clears
`failed_version`/`failed_sha256` in one transaction. While `activating`,
`active_version`/`active_sha256` are null (no release is confirmed active
yet), so `/api/status` and heartbeats report no installed version until the
health check passes. Confirmation marks the release and state `active` in one
transaction.

Health check: `argv[0]` executed directly (no shell) with `cwd` set to
`releases/<version>`, bounded by `--health-timeout-ms`. On failure the
`current` symlink is restored to the previous release and the state becomes
`rolled_back` with reason `health_check_failed`. On success the release is
confirmed `active`.

After an activation the agent deletes every release folder except the active one
and the one before it, and runs the program given with `--restart-command`, so
that the services start from the new `current`. The program gets no arguments,
no shell and `NIXY_OTA_ROOT` in its environment, and is stopped after 30 s. If it
fails, the release stays active and the state's `detail` is `restart_failed`,
because the old program may still be running. Without the option nothing is
restarted. The agent runs the program again at startup when it was interrupted,
or when recovery points `current` at another release.

Startup recovery rolls back any `activating` state: `current` is pointed at
the previous release (removed when none exists), the attempted version is
recorded as `failed`, and leftover `staging/*.tmp` / `incoming` entries are
removed.

## HTTP API

`GET /api/status` (loopback only, `Cache-Control: no-store`) returns schema 1
JSON: `device_id`, `kind`, `target`, `state`, `active_version`,
`active_sha256`, `previous_version`, `failed_version`, `last_update`
(`{version, sha256, outcome, detail, updated_at_ms}`), and `releases`
(`{version, sha256, state}`).

## Zenoh protocol (JSON schema 1, 2 s query timeout)

All control messages are JSON objects with `"schema": 1`. Chunk payloads are
base64 inside JSON; the largest legal chunk is 65,536 bytes.

### Fleet client `bench/gateway/ota`

Every `--heartbeat-interval-ms` the agent queries `bench/gateway/ota` with
`op:"heartbeat"` (heartbeat plus poll in one query):

```json
{"schema":1,"op":"heartbeat","device_id":"pi-gateway-01","kind":"pi-os",
 "target":"pi-gateway","installed_version":1,"installed_sha256":"<64 hex>",
 "state":"active","detail":"activated","attempt_sha256":null}
```

`installed_version` is `0` and `installed_sha256` is `null` when no release is
active (including while `activating`).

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

`outcome` is `accepted`, `invalid`, or `error`; anything other than a valid
`accepted` reply is treated as an unavailable uplink.

**Heartbeat state reporting.** `activating` is reported while an activation
is in progress. A `failed` or `rolled_back` attempt outcome is reported once
(until the fleet accepts the heartbeat carrying it) so the fleet pauses the
affected rollout; later heartbeats report the steady state — `active` at the
installed release, or `idle` — so a later rollout can still be offered. After
a restart, a persisted `rolled_back`/`failed` state (e.g. interrupted-update
recovery) is reported once on the first accepted heartbeat. `attempt_sha256`
names the package such a state is about, so the fleet does not hold an old
failure against a new rollout.

While an offer is downloaded and installed, heartbeats go on with
`state = "activating"` and `detail = "updating"`.

**Update offer.** The offer metadata is checked first (kind/target, size cap,
and the §4.2.4 version rules). `wrong_target`, `too_large`, `downgrade`,
`version_conflict`, and `failed_unchanged` are rejected without downloading
chunks; `already_installed` logs `OTA already installed` and changes no
files. A ready offer is fetched with `op:"chunk"`:

```json
{"schema":1,"op":"chunk","sha256":"<64 hex>","offset":0}
```

Reply:

```json
{"schema":1,"outcome":"chunk","sha256":"<64 hex>","offset":0,
 "total_size":12345,"data":"<base64>"}
```

The agent requests offsets `0..size`, advances by the decoded chunk length,
validates the reply's schema/sha256/offset/total_size and base64 data
(`1..=65536` bytes that fit `total_size`), verifies the assembled package
SHA-256 equals the offered `sha256`, and installs through the M4-5 state
machine. The next heartbeat reports the resulting state. Error replies
(`invalid`, `not_found`, `error`), malformed replies, timeouts, and an
assembled hash mismatch are retried: chunk errors retry the same offset,
a hash mismatch restarts the download from offset 0. After 10 unanswered
queries in a row the agent stops the download and returns to polling, and the
fleet offers the package again. After 10 error replies in a row, or three hash
mismatches, it reports `rejected:download_failed`.

**Retry and backoff.** Failed heartbeat attempts (transport error, timeout,
no reply, `invalid`/`error` reply) and failed chunk fetches retry with the
exponential backoff `500 ms → 1 s → 2 s → 4 s → 5 s` (capped), logging
`OTA uplink unavailable; retrying in <n> ms` at most once per second. A
successful heartbeat or completed download resets the backoff and the log
throttle; a successful heartbeat waits `--heartbeat-interval-ms` before the
next poll.

### Device queryable `bench/device/ota`

Declared at startup regardless of fleet-server reachability. Requests naming
a `device_id` other than `--device-id` are ignored (no reply), so only the
target agent answers (this applies to any op that carries a `device_id`
field).

**`op:"begin"`** — checks metadata against device state and reserves
`incoming/<sha256>.part` (the signature is not verified yet; the bytes are not
present):

```json
{"schema":1,"op":"begin","device_id":"pi-gateway-01","sha256":"<64 hex>",
 "kind":"pi-os","target":"pi-gateway","version":2,"label":"0.3.0","size":12345}
```

Reply:

```json
{"schema":1,"outcome":"ready","reason":"","detail":"",
 "version":2,"active_version":1,"active_sha256":"<64 hex>"}
```

- `ready` — the temp file is reset (truncated) and the session is ready for
  chunks; `begin` for the same sha256 restarts an in-progress delivery.
- `have` — the same version+sha256 is already active (idempotent ack, no
  chunks needed); logs `OTA already installed` and sets
  `detail = "already_installed"`.
- `rejected` with `reason` `wrong_target`, `downgrade`, `version_conflict`,
  `failed_unchanged`, `too_large`, or `busy` (another install is in progress,
<<<<<<< HEAD
  or a delivery session for a different sha256 is open; a session without a
  `begin` or an accepted chunk for 30 s is abandoned and gives way). A refused
=======
  or a delivery session for a different sha256 is open). A refused
>>>>>>> origin/main
  `begin` is logged and answered; it never changes the device state, because
  its metadata is unverified.
- Malformed requests get `rejected` with `reason = "invalid"`; internal
  failures use `io_error` / `state_error`.

**`op:"chunk"`** — appends one base64 chunk:

```json
{"schema":1,"op":"chunk","sha256":"<64 hex>","offset":0,"data":"<base64>"}
```

Reply `{"schema":1,"outcome":"chunk_ok","received":16384}` when `offset ==
bytes_received` and the decoded chunk is `1..=65536` bytes and fits the
declared `size` (`received` is the total bytes received so far, i.e.
`offset + len`). Otherwise
`{"schema":1,"outcome":"rejected","reason":"<reason>","detail":"..."}` with
`chunk_offset` (offset mismatch), `chunk_too_large` (empty, > 65536 bytes, or
exceeds the declared size), `no_begin` (no session for this sha256), or
`invalid` (malformed request/base64). A phone restarts from `begin` after a
chunk error.

**`op:"commit"`** — verifies and installs the assembled package:

```json
{"schema":1,"op":"commit","sha256":"<64 hex>"}
```

Reply:

```json
{"schema":1,"outcome":"installed","reason":"","detail":"health check passed",
 "version":2,"active_version":2,"active_sha256":"<64 hex>"}
```

`outcome` is `installed` (new version active; `detail` is `health check
passed` or `already_installed` for an idempotent re-commit), `rolled_back`
(health check failed and the previous release was restored; `reason =
health_check_failed`), or `rejected` (`reason` is `no_begin`, `incomplete`,
`hash_mismatch`, `busy`, `install_failed`, or an install rejection reason
such as `invalid_signature`, `downgrade`, `version_conflict`,
`failed_unchanged`, `wrong_target`, `too_large`, `bad_manifest`). The reply is
sent only after the state DB commit (and, on rollback, after `current` points
back at the previous release). The delivery session and its temp file are
cleared after any install result; a `busy` commit keeps the session so the
phone can retry.

**Install serialization.** The fleet poller and the delivery queryable share
one agent mutex. A fleet update and a phone delivery cannot install
concurrently: a concurrent `begin`/`commit` gets `rejected` `busy`, while a
`begin` for the package that is already active gets `have` (and a `commit`
for it replies `installed` with `detail = "already_installed"`).

## Log lines

`OTA agent device=<id> target=<target> root=<root> state=<state>
active_version=<v|none>`, `OTA agent HTTP API listening on <addr>`,
`OTA package verified`, `OTA package rejected`, `OTA already installed`,
`OTA staged`, `OTA activating`, `OTA health check passed/failed`,
`OTA activated`, `OTA rolled back`, `OTA recovered interrupted update`,
`OTA reconciled current symlink`, `OTA heartbeat device=<id> version=<v>
state=<state> detail=<detail>`, `OTA update offered version=<v>
sha256=<hex>`, `OTA delivery begin device=<id> version=<v> sha256=<hex>
outcome=<ready|have|rejected> reason=<reason>`, `OTA delivery commit
device=<id> version=<v> sha256=<hex>
outcome=<installed|rolled_back|rejected> reason=<reason>`, and
`OTA uplink unavailable; retrying in <n> ms` (at most once per second).

## Verification

```
cargo test --locked -p ota-agent
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
bash bench/check-ota-agent.sh
bash bench/check-ota-rollout.sh
```

Unit tests use fake Zenoh transports (`FleetTransport` fakes with scripted
heartbeat/chunk replies and paused tokio time for the backoff tests) and call
`bench/device/ota` request handling directly. No `unwrap`/`expect`/`panic`
outside tests (`#![deny(clippy::unwrap_used, clippy::expect_used,
clippy::panic)]`).

## Related components and checks

`bench/check-ota-agent.sh` and `bench/check-ota-rollout.sh` exercise the
end-to-end update, rollback, canary, stale-heartbeat, and restart paths;
`bench/check-mobile-ota.sh` covers phone-assisted delivery. The fleet-server
OTA API and storage live in `apps/fleet-server` and `crates/storage`, the
package format in `crates/ota`, and the STM32 bootloader evaluation in
`firmware/stm32-bootloader`. Pi deployment notes and the M4-H1 hardware
checklist are in `hosts/rpi/README.md`; swap/revert/power loss on a
NUCLEO-F103RB is hardware-gated (M4-H2/M4-H3).
