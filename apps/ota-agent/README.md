# `ota-agent` — signed OTA installation agent (nixy-edge M4-5)

## Purpose

`ota-agent` runs on the device (e.g. the Pi gateway) and owns the local
update lifecycle end to end: it verifies signed `NIXYOTA1` packages against a
trusted key store, stages them into the release root, runs the manifest's
health check, atomically switches the `current` symlink, and supports rollback
and interrupted-update recovery. It exposes a loopback-only
`GET /api/status` API so container health checks and the fleet can observe
state.

Designed per `docs/m4-signed-ota.md` §4.3.4, §4.4 and §7 (M4-5). Package
verification reuses `crates/ota` (M4-1/M4-2); the state store mirrors the
`ota_state`/`ota_releases` tables from `crates/storage` migration `0004_ota`
(M4-3). Zenoh fleet poll/heartbeat/chunk (`bench/device/ota`) is M4-6 and is
not implemented here.

## Layout

`<root>/`
- `ota.db` — SQLite state store (WAL, `synchronous = FULL`, 5 s busy
  timeout, schema v1)
- `releases/<version>/` — extracted, verified payloads
- `current` — symlink to `releases/<active version>`
- `previous` — symlink to `releases/<previous version>`
- `staging/<version>.tmp/` — staging area (removed at startup)
- `incoming/` — removed at startup

## CLI

```
ota-agent [--root PATH] [--state PATH] [--device-id ID] [--target TARGET]
          [--trusted-keys PATH] [--max-package-bytes N]
          [--health-timeout-ms MS] [--heartbeat-interval-ms MS]
          [ADDR]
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
| `ADDR` (positional) | — | `127.0.0.1:8084` |

Precedence: flag > environment variable > default. `--trusted-keys` must
point at a JSON list of `{key_id, public_key}` entries (1..=4, 64-hex Ed25519
keys); it is validated at startup and the agent exits with an error if it is
missing, empty, or invalid. `ADDR` must be a loopback address; non-loopback
addresses are rejected.

## State machine

`idle | activating | active | rolled_back | failed` with these rules:

- `already_installed` — re-delivery of the active version: idempotent, no
  writes.
- `failed_unchanged` — re-delivery of the failed version: rejected.
- `downgrade` — version at or below the floor: rejected.
- `version_conflict` — same version, different payload sha256: rejected.
- `wrong_target` — wrong package kind or target: rejected.
- `too_large` — payload exceeds `--max-package-bytes`: rejected.
- `unknown_key` / `invalid_signature` — package fails trust or signature
  verification: rejected.
- `bad_manifest` — container, manifest, file, or path violations: rejected.

Rejected packages never change `current` or `active_version`; they set
`state = 'failed'` with `detail = "rejected:<reason>"`. `failed_version` is
only replaced when the rejected version is newer than the floor
`max(active, previous, failed)`, so a rejected downgrade never lowers the
floor and the same rejected version is not retried in a loop.

Starting an activation commits `state = 'activating'`, moves the current
release to `previous_version`/`previous_sha256`, and clears
`failed_version`/`failed_sha256` in one transaction. While `activating`,
`active_version`/`active_sha256` are null (no release is confirmed active
yet), so `/api/status` and future M4-6 heartbeats report no installed
version until the health check passes. Confirmation marks the release and
state `active` in one transaction.

Health check: `argv[0]` executed directly (no shell) with `cwd` set to
`releases/<version>`, bounded by `--health-timeout-ms`. On failure the
`current` symlink is restored to the previous release and the state becomes
`rolled_back` with reason `health_check_failed`. On success the release is
confirmed `active`.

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

## Log lines

`OTA package verified`, `OTA package rejected`, `OTA already installed`,
`OTA staged`, `OTA activating`, `OTA health check passed/failed`,
`OTA activated`, `OTA rolled back`, `OTA recovered interrupted update`,
`OTA reconciled current symlink`, `OTA agent device=<id> target=<target>
root=<root> state=<state> active_version=<v|none>`, and `OTA agent HTTP API
listening on <addr>`.

## Verification

```
cargo test --locked -p ota-agent
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```

No `unwrap`/`expect`/`panic` outside tests (`#![deny(clippy::unwrap_used,
clippy::expect_used, clippy::panic)]`).

## Out of scope

Zenoh delivery, `check-ota-agent.sh` bench (M4-6/M4-7).
