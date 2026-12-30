# Storage

Durable fleet store on SQLite, owned by the fleet server. The crate owns the
`readings`, `faults`, config, signed-OTA, and `advisories` schemas and their
versioned SQL migrations in `migrations/`, applied on open with
`PRAGMA user_version`.

## What it owns

- `Storage::open(path)` opens or creates the database file (parent directory
  must exist), sets `journal_mode=WAL`, `synchronous=FULL`, `busy_timeout=5000`,
  and `foreign_keys=ON`, and applies pending migrations from `migrations/`.
  Each migration runs in one transaction that also advances
  `PRAGMA user_version`; a file whose `user_version` is newer than this binary
  supports is rejected with a clear error.
- `Storage::ingest(reading, received_at_ms)` inserts one reading keyed by the
  source-assigned `(node_id, record_id)` pair with
  `ON CONFLICT(node_id, record_id) DO NOTHING`, returning `Inserted` or
  `Duplicate`. A replayed record never creates a second row. It delegates to
  `Storage::ingest_capped(reading, received_at_ms, None)`.
- `Storage::ingest_capped(reading, received_at_ms, max_rows)` runs the same
  idempotent insert and optional oldest-first eviction in one
  `BEGIN IMMEDIATE` transaction: when the insert is new and `max_rows` is
  `Some(n)`, the oldest `readings` rows by `id` are deleted until
  `COUNT(*) <= n`. A duplicate returns `Duplicate` and evicts nothing.
- `Storage::recent(limit)` returns the most recent readings in ascending
  insertion order, matching the `/readings` order. `Storage::count()` and
  `Storage::schema_version()` expose the row count and applied schema version.
- `Storage::request_desired(node, base_revision, revision, interval_ms,
  now_ms)` runs one `BEGIN IMMEDIATE` transaction: it accepts the desired
  config only when `base_revision` (when `Some`) equals the current desired
  revision (0 when absent) **and** `revision` is greater than
  `max(current desired, current applied)`; the desired config is upserted and
  committed, and `DesiredResult::Accepted` is returned with the new desired
  row plus the applied snapshot. Otherwise it returns `DesiredResult::Rejected`
  with `RejectReason::BaseMismatch` or `RejectReason::RevisionNotNewer`, the
  current desired/applied snapshot, and no write.
- `Storage::record_applied(node, revision, interval_ms, now_ms)` upserts the
  applied config only when `revision` is newer than the stored applied
  revision (or no row exists); equal or older revisions are a no-op returning
  `false`.
- `Storage::desired_configs()`, `Storage::applied_configs()`,
  `Storage::desired_config(node)`, and `Storage::applied_config(node)` read
  the config tables, ordered by node id for startup loads.

## OTA state

Every OTA method runs in one transaction (`BEGIN IMMEDIATE` for writes) and
implements the rollout, canary, heartbeat, delivery-ack, and stale-sweep rules
of `docs/m4-signed-ota.md` §4.5.1:

- `Storage::store_ota_package(meta, bytes, now_ms)` inserts a package by
  `sha256`; a duplicate returns `false` and keeps the original row. `meta`
  (`OtaPackageMeta`) carries the package metadata and `manifest_json`;
  `meta.sha256` must be 64 characters, `meta.version` positive, and
  `meta.size` equal to `bytes.len()`. `Storage::ota_package(sha256)` returns
  metadata plus bytes and `Storage::ota_package_meta(sha256)` metadata only.
- `Storage::create_ota_rollout(kind, target, version, sha256, devices, now_ms)`
  requires 1..=32 unique non-empty device ids (the first is the canary) and a
  stored package matching `kind`/`target`/`version`. An identical
  `in_progress` or `paused` rollout (same package and ordered device list)
  returns `Err(RolloutError::Existing(rollout))`; any listed device already in
  an `in_progress` rollout returns `Err(RolloutError::DeviceBusy(device))`.
  Otherwise it inserts the rollout `in_progress` with every device row
  `pending` at its list index.
- `Storage::resume_ota_rollout(id, now_ms)` puts a `paused` rollout back
  `in_progress` and makes every device that is not `active` `pending` with the
  detail `resumed`. Until such a device is offered the package, its `failed` or
  `rolled_back` report is the old one and is ignored. It refuses with
  `WrongState`, `DeviceBusy`, `DeviceOffline` or `UnknownRollout`.
- `Storage::cancel_ota_rollout(id, now_ms)` ends an `in_progress` or `paused`
  rollout as `cancelled`.
- `Storage::record_ota_heartbeat(report, now_ms)` upserts `ota_devices` with
  `last_heartbeat_at_ms = now_ms` and `heartbeat_stale = 0`, updates the
  device's newest `in_progress` rollout row (`active` at the rollout version →
  `active`, `activating` → `in_progress`, `rolled_back` → `rolled_back`,
  `failed` → `failed`), and recomputes the rollout state (any
  `rolled_back`/`failed` → `paused`; all `active` → `completed`; else
  `in_progress`). It offers the package only when the device's row is
  `pending` in an `in_progress` rollout, `installed_version` is below the
  rollout version, and the device is the canary or the canary row is `active`;
  an offer marks the device row `in_progress`. `HeartbeatResult` carries the
  offer, `recovered` (the device was previously `heartbeat_stale` and the
  heartbeat cleared the flag), and the rollout transition, if any.
- `Storage::record_ota_delivery_ack(ack, now_ms)` applies a phone
  `delivery_ack` report: `installed` sets the device `active` with
  `installed_version = active_version`, `rolled_back`/`failed` set the device
  state, and the rollout row update and pause/completion rules match a direct
  heartbeat with no update offer. An existing device row's heartbeat timestamp
  and stale flag are left unchanged. Returns the rollout transition, if any.
- `Storage::sweep_stale_heartbeats(now_ms, timeout_ms)` marks devices with
  `heartbeat_stale = 0` and `now_ms - last_heartbeat_at_ms > timeout_ms` stale
  and returns those newly stale device ids (ordered by id) for logging. Every
  stale device (newly marked or already marked) with a `pending`/`in_progress`
  row in an `in_progress` rollout pauses that rollout and sets the device's
  rollout row detail to `heartbeat_stale`.
- `Storage::ota_status(now_ms, timeout_ms)` returns a consistent snapshot:
  package metadata, devices with `heartbeat = online` when
  `now_ms - last_heartbeat_at_ms <= timeout_ms` else `stale`, and rollouts
  with their per-device states.

`migrations/0001_readings.sql` creates the `readings` table (`id` insertion
order, 16-byte `node_id` and `record_id` blobs, `temperature_centi_c`,
`received_at_ms`, `UNIQUE (node_id, record_id)`) and the `readings_received_at`
index.

`migrations/0002_faults.sql` creates the `faults` table (`id` insertion order,
`fault_id` unique text, `kind`, 16-byte `node_id` and `record_id` blobs,
`detected_at_ms`, `detail`).

`migrations/0003_configs.sql` creates `desired_configs` and `applied_configs`
(node_id primary key, 16-byte blob check, positive `revision` and
`interval_ms`, request/applied timestamps).

`migrations/0004_ota.sql` creates `ota_packages`, `ota_devices`, `ota_rollouts`,
and `ota_rollout_devices` (64-character `sha256` primary key, kind/state check
constraints, positive versions and sizes, package and rollout foreign keys) and
advances `PRAGMA user_version` to 4.

`migrations/0005_advisories.sql` creates the `advisories` table (`id` insertion
order, unique `advisory_id`, positive `model_version`, 64-character
`model_sha256`, 16-byte `node_id` and `record_id` blobs, `detected_at_ms`,
non-negative `score_milli_sigma`, `confidence` in `high`/`medium`/`low`,
`routing` in `advisory`/`needs_human_inspection`, `detail`) and the
`advisories_detected_at` index, advancing `PRAGMA user_version` to 5.

`migrations/0006_rollout_cancel.sql` rebuilds the two rollout tables so that a
rollout can be `cancelled`, advancing `PRAGMA user_version` to 6.

## Advisories and caps

- `AdvisoryRecord` carries `advisory_id`, `model_id`, `model_version`,
  `model_sha256`, `node`, `record`, `detected_at_ms`, `score_milli_sigma`,
  `ConfidenceBand` (`High`/`Medium`/`Low`), `AdvisoryRouting`
  (`Advisory`/`NeedsHumanInspection`), and `detail`. The crate owns these
  DB-facing types; `fleet-server` converts from `crates/inference::Advisory`.
- `Storage::record_advisory_capped(advisory, max_rows)` inserts with
  `ON CONFLICT(advisory_id) DO NOTHING` and returns whether the row is new.
  When the insert is new and `max_rows` is `Some(n)`, the oldest `advisories`
  rows by `id` are deleted until `COUNT(*) <= n` in the same `BEGIN IMMEDIATE`
  transaction. A duplicate returns `false` and evicts nothing.
  `Storage::record_advisory(advisory)` delegates with `None`.
- `Storage::recent_advisories(limit)` returns the latest `limit` advisories
  oldest first (matching the `GET /advisories` order), and
  `Storage::count_advisories()` returns the stored advisory count.
- `Storage::ingest` and `Storage::record_advisory` pass `None` as the cap, so
  existing callers keep their unbounded behavior; the fleet server passes its
  `--readings-max-rows` and `--advisories-max-rows` values through the capped
  methods.

## Checks

```sh
cargo test --locked -p storage
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```
