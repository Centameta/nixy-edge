# M3 mobile gateway: local store, PWA client, sync, and config conflict policy

Status: **active plan for the M3 mobile gateway slice** · Last checked: 2026-12-28

This document fixes the next milestone from
[`docs/architecture.md` §Milestones](architecture.md#milestones) and serves
**company roadmap Phase 4** (Hardware Track A: edge telemetry collector —
local buffering, local decoding, secure upload). It closes the **M3 outcome**:
collect and plot data locally, upload it when connected, deduplicate across
phone and Pi, and manage local configuration without silently overriding cloud
changes.

That roadmap is background only: the built stack replaces its component choices
([decision 16](decisions.md#16-the-built-stack-replaces-older-roadmaps)).

The slice splits in two:

- **Container-verifiable (M3-1 .. M3-13):** a second gateway peer
  (`apps/mobile-gateway`) with a durable local store, a Leptos/WASM PWA local
  plotting and config view (`apps/mobile-ui`), offline-to-online upload and
  retry, dedupe across phone and Pi receivers, a durable fleet-server config
  store with a base-revision conflict policy, restart/failure tests, and
  headless-browser checks. All of it runs with `cargo`, `trunk`, `bash`, and
  headless Chrome in this container.
- **Hardware-gated (M3-H1, M3-H2):** installing and running the phone-side
  binary and PWA on a physical Android phone, real Wi-Fi/radio sync and
  background/battery behaviour, and measurements of BLE/GPS/battery
  availability. These need hardware the owner must provide; their procedures
  and the evidence to record are in
  [§6](#6-physical-phone-validation-hardware-gated).

Simulation results (loopback Zenoh benches, headless Chrome) and physical
measurements stay separate, per [`AGENTS.md`](../AGENTS.md): simulated checks
never qualify a phone, its radio, its battery, or mobile OS background
behaviour, and physical evidence is recorded only in
`hosts/mobile/README.md`.

## 1. Current state (verified at `bacc0aba`)

- **M1, M2, and S1 are merged.** `crates/storage` (SQLite, migrations
  `0001_readings` and `0002_faults`, `PRAGMA user_version = 2`) backs the
  fleet store; `fleet-server` commits readings through it and replies with a
  version-2 `Ack` after commit; `edge-gateway` spools every valid version-1
  `Telemetry` frame in embedded Turso (`--spool`, `--spool-max-rows` 10,000,
  `--spool-max-bytes` 16 MiB, `--spool-batch-max` 1..=16) and deletes a row
  only after decoding a matching v2 `Ack`; `bench/check-replay.sh`,
  `check-field-link.sh`, `check-capacity.sh`, `check-batch.sh`, and
  `check-restart.sh` cover outage, replay, field-link, capacity, batching, and
  restart identity. `cargo xtask slice --clean` runs the S1 simulated slice.
- **Fleet server today:** Zenoh queryable `bench/gateway/telemetry` accepts
  1..=16 concatenated version-1 `Telemetry` frames for one node, commits each
  through `crates/storage`, and replies with one v2 `Ack`; HTTP on loopback
  only (non-loopback addresses are rejected) serves `GET /readings` (128-row
  window, `x-telemetry-status`), `GET /faults`, `POST /config` (publishes a v1
  `DesiredConfig` on `bench/nodes/config` and returns the submitted payload),
  `GET /config` (node-confirmed applied configs, in memory), and the built
  dashboard from `apps/dashboard/dist`. `POST /config` does not persist
  desired state, does not check revisions, and `GET /config` loses applied
  configs on restart.
- **Wire protocol:** `crates/wire-protocol` has v1 `Telemetry`,
  `DesiredConfig`, `AppliedConfig` and v2 `Ack` (up to 16 record IDs);
  `encode_uart_line`/`decode_uart_line` carry the M2 UART field link. Record
  identity is `(node_id, record_id)`, both 16 bytes; the source owns the
  record ID (node-sim: 8-byte boot prefix + 8-byte sequence; firmware:
  flash-persisted prefix + sequence). No wall clock or gateway ID participates
  in identity.
- **Dashboard today:** `apps/dashboard` is a Leptos 0.8 CSR app built with
  Trunk (`(cd apps/dashboard && trunk build --locked)`); `bench/lib.sh`'s
  `find_chrome`/`render` renders a page in headless Chrome or Chromium
  (`$CHROME`, `google-chrome`, `chromium`, `chromium-browser`), and
  `bench/serve-dashboard-fixture.py` serves fixture JSON for
  `bench/check-dashboard.sh`.
- **Config path today:** `POST /config` accepts
  `{"node":[u8;16],"revision":u32,"interval_ms":u32}` (positive revision and
  interval); `fleet-server` publishes v1 `DesiredConfig` on
  `bench/nodes/config`; nodes apply a strictly higher revision and publish
  `AppliedConfig` on `bench/nodes/config-applied`; `GET /config` lists only
  node-confirmed applied configs. `bench/check-config.sh` verifies a desired
  revision 2 at 200 ms is applied and that a later stale revision 1 is
  ignored.
- **Bench topology:** `bench/gateway.json5` is a Zenoh router *and* gateway
  on `tcp/127.0.0.1:17447`; `bench/client.json5` connects to it. Killing the
  `edge-gateway` process kills the bench router, so in the loopback bench a
  second gateway is a client of the Pi-hosted router (or of the
  `bench-controller`'s independent router on 17448). M2 §9 records that
  uplink auth/TLS and dashboard command authorization remain open.
- **M2 hardware cards:** M2-13..M2-16 are blocked `needs_input` pending the
  owner providing the Pi, NUCLEO-F103RB/BME280, USB-TTL/RS-485 adapters, a
  Modbus RTU sensor, and a host with `probe-rs`.

## 2. Container facts and feasibility (verified 2026-12-28)

| Fact | Verified result |
| --- | --- |
| OS and disk | Debian GNU/Linux 13 (trixie), x86_64 container; 47 GB free on `/workspace`. |
| Rust | `rustc`/`cargo` 1.98.1 (1.95.0 also installed). Installed targets: `wasm32-unknown-unknown`, `thumbv7em-none-eabi`, `thumbv7em-none-eabihf`, `thumbv7m-none-eabi`, `riscv32*`, `x86_64-unknown-linux-gnu`. **No** `aarch64-linux-android`, `x86_64-linux-android`, `aarch64-apple-ios`, or other mobile target is installed. |
| WASM/browser toolchain | `trunk` 0.22.2, `wasm-bindgen` 0.2.130, `wasm-pack` 0.13.1, `node` 26.15.1 and `npm` are on `PATH`. `cd apps/dashboard && trunk build --locked` succeeded in this container (1m01s). |
| Headless browser | Google Chrome for Testing 158.0.8127.88 at `/path/to/chrome-linux64/chrome` (not on `PATH`; set `CHROME` to it). `--headless --no-sandbox --disable-gpu --dump-dom` executed page JavaScript in a probe. |
| Android/iOS tooling | No `java`, `javac`, `kotlinc`, `gradle`, `adb`, `emulator`, `sdkmanager`, or `avdmanager`; no `ANDROID_HOME`/`ANDROID_SDK_ROOT`/NDK; no `/opt/android*` or `~/Android` directory. Xcode/iOS is impossible (Linux container). |
| Crate availability | `Cargo.lock` already pins `axum` 0.8.9, `leptos` 0.8.23, `gloo-net` 0.6, `gloo-timers` 0.3, `turso` 0.8.4, `rusqlite` 0.44.0, `zenoh` 1.10.2, `tokio` 1.54.1, `serde_json` 1.0.157, `tower-http` 0.6. No HTTP client crate (`reqwest`, `ureq`) is in the lockfile. |
| Network | `index.crates.io`, `static.crates.io`, `registry.npmjs.org`, `static.rust-lang.org`, and `github.com` were reachable from this container, but the plan below depends on no new toolchain and no new external crate. |
| Serial/hardware | No phone, radio, Bluetooth, GPS, battery, or Android device is visible in the container; those remain M3-H1/M3-H2. |

## 3. Client stack decision

**Chosen: a native Rust `apps/mobile-gateway` service plus a Leptos + Rust +
WASM PWA (`apps/mobile-ui`) served by that service on loopback.**

- The **mobile gateway service** is a normal root-workspace member and a
  normal native binary. In this container it runs on Linux like
  `edge-gateway`; on an Android phone it runs the same source under Termux
  (a Linux userland with `rust`/`clang` packages) — or, later, inside a thin
  Android wrapper that starts the same binary. It owns the durable local
  store, the Zenoh ingest/uplink, the config-request queue, and the loopback
  HTTP API.
- The **client UI** is a Leptos/WASM PWA built with Trunk and served by
  `mobile-gateway` at `http://127.0.0.1:<port>/`; on the phone it is opened in
  Chrome and installed with *Add to Home Screen*. Loopback is a secure
  context, so the service worker and install prompt work without HTTPS.
- **Why this stack:** it reuses the repository's in-use stack
  ([decision 7](decisions.md#7-select-rust-components-by-milestone): Leptos
  for browser WASM UI, Rust for runtime components), the pinned toolchain
  (`wasm32-unknown-unknown`, `trunk` 0.22.2, `wasm-bindgen` 0.2.130), the
  existing headless-Chrome check pattern, and the existing crate set. The
  entire container slice is buildable and testable here today; only physical
  phone installation and radio/OS behaviour are hardware-gated.

Rejected alternatives:

| Alternative | Why rejected |
| --- | --- |
| Tauri (Rust shell + webview) | Mobile Tauri needs the Android SDK/NDK + Gradle/JDK (or Xcode/iOS), none of which exist in this container; desktop Tauri also adds GTK/WebKit native dependencies. Cannot be built or tested here. |
| Native Android / Kotlin | No JDK, `kotlinc`, Gradle, Android SDK, `adb`, or emulator in the container; adds a second language and toolchain to a Rust-first repo. |
| Rust native mobile targets (`aarch64-linux-android`, iOS) | Targets are not installed, no Android NDK/linker exists, and iOS needs Xcode/macOS; even with targets there is no emulator or device to test on. Building on the phone under Termux is the hardware-gated path. |
| Plain server-rendered HTML/JS from `mobile-gateway` | Simpler, but duplicates a browser UI outside the repo's Leptos/WASM decision and loses the dashboard's existing component/skill reuse and fixture-render check pattern. |
| React/Node PWA | `node`/`npm` exist, but the repo is Rust-first (decision 7) and the dashboard already proves Leptos/WASM; a Node app adds a second frontend toolchain and lockfile. |

Scope of the claim: the PWA is an installable viewer/control surface for the
local gateway; it is **not** a background collector itself. The Rust
`mobile-gateway` daemon does the collection, store, upload, and sync. iOS
cannot run a background daemon and is out of scope; the phone gateway target
is Android-first.

## 4. Design

### 4.1 Components and data flow

```text
node-sim / node (Zenoh bench/nodes/telemetry)
        |                             |
        v                             v
  edge-gateway (Pi)            mobile-gateway (phone)
  Turso spool, delete after ack   Turso local store (pending + acked history),
        |                         config request queue, local HTTP API
        |                             |            ^
        |  Zenoh get                  |  Zenoh get |  HTTP 127.0.0.1:<port>
        v                             v            |  (PWA + /api/*)
  fleet-server (HTTP loopback + Zenoh queryables)  mobile-ui (Leptos/WASM PWA)
  bench/gateway/telemetry (v1 telemetry in, v2 ack out)
  bench/gateway/config    (JSON config control, schema 1)
```

- New workspace member **`apps/mobile-gateway`** (binary `mobile-gateway`):
  subscribes to `bench/nodes/telemetry`, commits valid v1 `Telemetry` frames
  to its local store, uploads pending rows to `fleet-server` on
  `bench/gateway/telemetry`, caches desired/applied config from
  `bench/nodes/config` and `bench/nodes/config-applied`, submits queued config
  requests to `bench/gateway/config`, and serves the local API plus the PWA
  static files.
- New workspace member **`apps/mobile-ui`** (bin `mobile-ui`, feature
  `browser`, required-features like `apps/dashboard`): Leptos CSR PWA with a
  local plot, upload-queue status, and requested/desired/applied config view.
- `apps/edge-gateway` is **unchanged** in M3. Its spool deletes rows after
  ack; the phone store keeps acked rows as a bounded local history for
  plotting, so the phone store is its own module rather than a refactor of
  the Pi spool. The shared contract is the wire ack and the
  `(node_id, record_id)` key, not the SQL.
- `fleet-server` gains durable desired/applied config state and a config
  control queryable; `crates/storage` gains migration `0003_configs.sql`.

### 4.2 Mobile gateway local store

`apps/mobile-gateway/src/store.rs` opens one embedded Turso database
(`turso` 0.8.4, `default-features = false`, `experimental_vacuum(true)`),
schema version 1:

```sql
CREATE TABLE IF NOT EXISTS records (
    seq                  INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id              BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id            BLOB    NOT NULL CHECK (length(record_id) = 16),
    payload              BLOB    NOT NULL,
    temperature_centi_c  INTEGER NOT NULL,
    received_at_ms       INTEGER NOT NULL,
    committed_at_ms      INTEGER NOT NULL,
    acked_at_ms          INTEGER,
    UNIQUE (node_id, record_id)
);

CREATE TABLE IF NOT EXISTS config_requests (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id       BLOB    NOT NULL CHECK (length(node_id) = 16),
    base_revision INTEGER NOT NULL CHECK (base_revision >= 0),
    revision      INTEGER NOT NULL CHECK (revision > 0),
    interval_ms   INTEGER NOT NULL CHECK (interval_ms > 0),
    state         TEXT    NOT NULL CHECK (state IN ('pending','accepted','rejected_stale','invalid')),
    detail        TEXT    NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS config_state (
    node_id             BLOB    PRIMARY KEY CHECK (length(node_id) = 16),
    desired_revision    INTEGER,
    desired_interval_ms INTEGER,
    applied_revision    INTEGER,
    applied_interval_ms INTEGER,
    updated_at_ms       INTEGER NOT NULL
);
```

- **Commit:** one transaction inserts the row (`payload` = exact received v1
  frame bytes, `temperature_centi_c` decoded from the frame, `acked_at_ms`
  NULL). `INSERT OR IGNORE` on `UNIQUE (node_id, record_id)` makes a duplicate
  keep the original row, payload, value, and timestamps; a duplicate evicts
  nothing. The row is durable only after commit.
- **Pending queue caps:** in the same commit transaction as a new insert,
  evict the oldest rows with `acked_at_ms IS NULL` by `seq` until
  `COUNT(pending) <= --store-max-rows` (default 10,000) and
  `SUM(length(payload))` over pending rows `<= --store-max-bytes` (default
  16 MiB). Each eviction is logged with the cap that caused it. A single new
  payload larger than `--store-max-bytes` is deleted in the same transaction
  and rejected, not stored. These mirror the Pi spool's cap rules and log
  shape.
- **Ack:** an ack sets `acked_at_ms` on the matching pending row in a
  transaction (the row stays as local history). An ack for an unknown or
  already-acked row is a no-op.
- **Local history caps:** after an ack and at startup, delete the oldest rows
  with `acked_at_ms IS NOT NULL` by `(acked_at_ms, seq)` until
  `COUNT(acked) <= --history-max-rows` (default 2,000) and
  `SUM(length(payload))` over acked rows `<= --history-max-bytes` (default
  4 MiB). Trimming never deletes a pending row; when it deletes rows it logs
  one `Trimmed local history rows=<k> bytes=<b>` line.
- **Compaction:** at startup, if the store file length exceeds
  `4 * live_payload_bytes + 65536`, run `VACUUM` and log
  `Compacted store <path> from <before> to <after> bytes` (same rule as
  `edge-gateway`).
- **Config requests:** `POST /api/config/request` inserts a `pending` row;
  the uplink task updates it to `accepted`, `rejected_stale`, or `invalid`
  with the server's detail. Pending rows survive restarts and are retried;
  accepted/rejected/invalid rows are terminal and are shown in the UI.
- **Config cache:** `config_state` holds the latest known desired and applied
  revision/interval per node so the UI still shows the last known state while
  offline. It is updated only when an incoming revision is greater than or
  equal to the cached one (Zenoh `DesiredConfig`/`AppliedConfig` samples and
  config query replies).

### 4.3 Mobile gateway CLI, HTTP API, and local plot

CLI (same parsing style as `edge-gateway`/`fleet-server`: flags win over
environment, empty values and unknown flags rejected, non-loopback HTTP
addresses rejected):

| Flag | Environment | Default |
| --- | --- | --- |
| `--store <path>` / `--store=<path>` | `NIXY_MOBILE_STORE` | `nixy-mobile.db` |
| `--store-max-rows <n>` | `NIXY_MOBILE_STORE_MAX_ROWS` | `10000` (pending rows) |
| `--store-max-bytes <n>` | `NIXY_MOBILE_STORE_MAX_BYTES` | `16777216` (pending payload bytes) |
| `--history-max-rows <n>` | `NIXY_MOBILE_HISTORY_MAX_ROWS` | `2000` (acked history rows) |
| `--history-max-bytes <n>` | `NIXY_MOBILE_HISTORY_MAX_BYTES` | `4194304` (acked payload bytes) |
| `--batch-max <n>` | `NIXY_MOBILE_BATCH_MAX` | `1` (allowed `1..=16`) |
| `--ui-dir <path>` | `NIXY_MOBILE_UI_DIR` | `apps/mobile-ui/dist` |
| positional `host:port` | — | `127.0.0.1:8083` (loopback only) |

Startup log lines (used by checks):

- `Mobile gateway relaying node telemetry through store <path> (pending=<n>, history=<m>, batch_max=<k>)`
- `Mobile gateway HTTP API listening on <addr>` (parse like `fleet_addr`)

HTTP API (all JSON responses `Cache-Control: no-store`; API `schema` is 1):

- `GET /api/status` →
  `{"schema":1,"uplink":"online"|"offline","pending":N,"uploaded":N,"history":N,"nodes":["<32 hex>",...],"last_ack_at_ms":null|int,"last_received_at_ms":null|int,"caps":{"store_max_rows":...,"store_max_bytes":...,"history_max_rows":...,"history_max_bytes":...}}`.
  `pending` = rows with `acked_at_ms IS NULL`; `uploaded` = acked rows
  retained; `history` = all retained rows; `uplink` = `online` when the last
  successful server reply (telemetry ack or config reply) is under 5 s old,
  otherwise `offline` (starts `offline`).
- `GET /api/readings` → JSON array of `Reading` (`node`, `record`,
  `temperature_centi_c`), last 128 rows in ascending `seq` order, with
  `x-local-status: waiting|live|stale` (5 s since the last new local commit,
  same freshness rule as the fleet API).
- `GET /api/config` →
  `{"schema":1,"nodes":[{"node":[16 ints],"desired":{"revision":N,"interval_ms":M}|null,"applied":{"revision":N,"interval_ms":M}|null,"requests":[{"revision":N,"base_revision":B,"interval_ms":M,"state":"pending|accepted|rejected_stale|invalid","detail":"...","created_at_ms":...,"updated_at_ms":...}]}]}`.
  Nodes are the union of store nodes, config cache nodes, and request nodes.
- `POST /api/config/request` → body
  `{"node":[16 ints],"interval_ms":u32,"revision":u32|null,"base_revision":u32|null}`;
  validates `interval_ms > 0`, optional `revision > 0`, optional
  `base_revision >= 0` (400 otherwise); when omitted, `base_revision` is the
  cached desired revision for the node (0 if none) and `revision` is
  `max(base_revision, cached applied revision) + 1` (400 on overflow). Stores
  a `pending` request and returns `202` with the request row. The uplink task
  submits pending requests oldest-first when the server is reachable.
- `GET /` and static assets → `ServeDir::new(--ui-dir)` (the PWA dist). A
  missing `index.html` fails startup with a clear path error, like
  `fleet-server`'s dashboard directory check.

The PWA (`apps/mobile-ui`) polls `/api/readings`, `/api/status`, and
`/api/config` once a second (same pattern as `apps/dashboard`):

- header: title `Nixy Mobile Gateway`, uplink badge, `Pending: N` /
  `Uploaded: N` / `History: N`;
- local plot: latest temperature (`id="latest-temperature"`), an SVG
  `polyline` chart (`id="local-chart"`) of the local readings, count and
  range;
- config per node: **Requested** (`id="config-requested"`: latest request
  revision, interval, state `pending`/`accepted`/`rejected_stale`/`invalid`,
  and detail), **Desired** (`id="config-desired"`: cloud/phone accepted
  revision and interval), **Applied** (`id="config-applied"`: node-confirmed
  revision and interval, or "not confirmed"). Requested is never labelled
  applied; applied comes only from node-confirmed `AppliedConfig` state.
  A form posts a new interval to `/api/config/request`.
- PWA assets: `manifest.webmanifest` (name `Nixy Mobile Gateway`,
  `display: "standalone"`, `start_url: "/"`, 192×192 and 512×512 PNG icons),
  `sw.js` (service worker: caches the app shell and same-origin static assets
  for offline load; never caches `/api/*`), linked from `index.html`; the
  page sets `data-sw="registered"` on `<html>` after
  `navigator.serviceWorker.ready` so the headless check can assert it.

### 4.4 Sync protocol with `fleet-server` and wire versioning

**Telemetry upload — unchanged contract, new client.**

- Endpoint: Zenoh query/reply on `bench/gateway/telemetry` (the existing
  `fleet-server` queryable). Request payload: 1..=16 concatenated version-1
  `Telemetry` frames for the node of the oldest pending row (batch size
  `--batch-max`, default 1). Reply: the existing version-2 `Message::Ack`
  carrying up to 16 record IDs.
- Ack-after-commit: `fleet-server` commits each reading through
  `crates/storage` and replies only after the commit returns; a duplicate is
  still acknowledged. The mobile gateway marks a row acked only after
  decoding an ack whose `node` matches and whose `records` contains the
  record ID; timeout (2 s), error reply, malformed/wrong-node/partial ack
  leaves the row pending and retries with backoff 500 ms, 1 s, 2 s, 4 s,
  5 s capped, logging `Uplink unavailable ...` at most once per second.
  Every pending row is retried after a restart.
- No wire-protocol change: `VERSION = 1` telemetry/config messages and
  `VERSION_V2` ack stay byte-identical; the golden packets are untouched.

**Config control — new Zenoh query key with its own JSON schema.**

- Endpoint: Zenoh query/reply on `bench/gateway/config` (new queryable on
  `fleet-server`).
- Request (JSON, schema 1):
  `{"schema":1,"node":[16 ints],"base_revision":u32,"revision":u32,"interval_ms":u32}`.
- Reply (JSON, schema 1):
  `{"schema":1,"outcome":"accepted"|"conflict"|"invalid"|"error","desired":{"revision":N,"interval_ms":M}|null,"applied":{"revision":N,"interval_ms":M}|null,"detail":"..."}`.
  `accepted` is sent only after the desired config is committed to storage
  and the v1 `DesiredConfig` has been published on `bench/nodes/config`
  (the node-facing wire message stays v1). `conflict` returns the current
  desired and applied state and changes nothing. `invalid` is for a bad
  schema, wrong node length, or zero revision/interval. `error` means a
  storage failure; the phone leaves the request pending and retries.
- Why JSON on Zenoh instead of a Postcard message: config control is
  native-to-native (phone ↔ fleet-server) and already JSON on the operator
  API; adding a Postcard message would introduce a wire v3 for no firmware
  benefit. `wire-protocol` v1/v2 are untouched; the JSON envelope carries
  `schema: 1` and unknown schemas are rejected as `invalid`. If an embedded
  component ever needs to issue config requests, promote it to a versioned
  Postcard message then.
- HTTP operator API (loopback only, unchanged restriction):
  `GET /readings`, `GET /faults`, `GET /config` (applied list, existing
  shape) stay as they are; new `GET /config/desired` returns the desired
  list in the same `ConfigPayload` shape; `POST /config` keeps its request
  and response shape but is now monotonic and durable (see §4.6).

### 4.5 Dedupe across phone and Pi receivers

- **Key:** `(node_id, record_id)` everywhere. The source assigns both 16-byte
  values; the phone and the Pi preserve them unchanged. No wall clock,
  gateway ID, or local sequence participates in identity.
- **Boot-prefix semantics:** a source's `record_id` is an 8-byte boot prefix
  plus an 8-byte sequence starting at 1 each boot. `node-sim` uses
  `NIXY_RECORD_PREFIX` or its start time; the firmware persists the prefix in
  flash. The phone never rewrites an ID. If a future phone-as-source mode is
  added, it must persist an 8-byte boot prefix in its store before emitting
  and increment it per service start (fail closed if it cannot persist); that
  mode is not part of M3.
- **Two receivers, one cloud row:** in the container, `edge-gateway` (Pi)
  and `mobile-gateway` (phone) both subscribe to `bench/nodes/telemetry` on
  the same bench router: `edge-gateway` runs with `bench/gateway.json5`
  (router + gateway) and the phone process runs with `bench/client.json5`,
  the same way a second LAN peer joins the Pi router on hardware. Each
  commits to its own durable store and uploads independently on
  `bench/gateway/telemetry`. `fleet-server`'s `readings` table is
  `UNIQUE (node_id, record_id)` and inserts with `ON CONFLICT DO NOTHING`:
  the first receiver's row is kept, the second receiver's copy logs
  `outcome=duplicate`, is still acknowledged, and never overwrites the first
  value. Both gateways drain their spools.
- **Local view:** the phone store's `UNIQUE (node_id, record_id)` key and the
  `/api/readings` query return each record once; a duplicate commit is
  logged `Duplicate ... ignored` and evicts nothing. The phone shows local
  pending/uploaded/history counts, not a second copy of the same record.
- **Topology note:** in the loopback bench the Pi gateway hosts the router,
  so killing the Pi also disconnects the phone. The container checks prove
  dedupe with both receivers up and prove uplink loss by stopping the fleet
  server; a Pi-down/phone-only upload path needs an independent router (the
  browser-controlled bench's router or a LAN router) and is covered on
  hardware by M3-H1.

### 4.6 Local configuration conflict policy

The policy is **compare-and-swap on the cloud desired revision plus a
monotonic revision rule; never last-writer-wins.**

Fleet-server state per node (durable in SQLite when `--db` is set; an
equivalent in-memory map when it is not):

```sql
-- crates/storage/migrations/0003_configs.sql
CREATE TABLE desired_configs (
    node_id         BLOB    PRIMARY KEY CHECK (length(node_id) = 16),
    revision        INTEGER NOT NULL CHECK (revision > 0),
    interval_ms     INTEGER NOT NULL CHECK (interval_ms > 0),
    requested_at_ms INTEGER NOT NULL
);

CREATE TABLE applied_configs (
    node_id        BLOB    PRIMARY KEY CHECK (length(node_id) = 16),
    revision       INTEGER NOT NULL CHECK (revision > 0),
    interval_ms    INTEGER NOT NULL CHECK (interval_ms > 0),
    applied_at_ms  INTEGER NOT NULL
);
```

`crates/storage` adds atomic operations (one `IMMEDIATE` transaction each):

- `request_desired(node, base_revision: Option<u32>, revision, interval_ms, now_ms) -> DesiredResult`:
  read current desired (`None` = revision 0) and applied (`None` = 0);
  `max_current = max(desired.revision, applied.revision)`.
  - if `base_revision` is `Some(base)` and `base != desired.revision` (0
    when absent) → `Rejected { reason: BaseMismatch, desired, applied }`, no
    write;
  - else if `revision <= max_current` → `Rejected { reason: RevisionNotNewer, desired, applied }`,
    no write;
  - else upsert desired `(node, revision, interval_ms, now_ms)`, commit, and
    return `Accepted { desired, applied }`.
- `record_applied(node, revision, interval_ms, now_ms) -> bool`: upsert
  applied only when the node's revision is newer than the stored applied
  revision (or no row exists); equal/older is a duplicate no-op.
- `desired_configs()`, `applied_configs()`, `desired_config(node)`,
  `applied_config(node)` for reads/startup loading.

Rules in words:

1. **Desired vs applied are distinct.** Desired is what the cloud (or an
   accepted phone request) asked for; applied is only what the node
   confirmed with an `AppliedConfig` v1 message. Sending desired is never
   proof of application.
2. **Phone request:** the phone sends `base_revision` (the desired revision
   it last observed; 0 if it never saw one) and `revision`. The server
   accepts only when `base_revision` equals the current desired revision
   **and** `revision` is greater than both the current desired and current
   applied revisions. Otherwise it returns `conflict` with the current
   desired/applied snapshot and publishes nothing.
3. **Cloud operator `POST /config`:** keeps its existing JSON request and
   response shape and 400 validation. It is accepted only when `revision` is
   greater than both current desired and applied; a stale post returns 200
   with the current desired state (or the current applied state if no
   desired exists), logs `Ignored stale desired config ...`, and publishes
   nothing. `bench/check-config.sh` keeps passing unchanged (its stale
   revision 1 post after revision 2 is a no-op).
4. **Node application:** unchanged — a node applies only a strictly higher
   revision and confirms with `AppliedConfig`; stale desired revisions are
   ignored by the node as well.
5. **Phone offline request:** stored `pending` in `config_requests` with its
   original `base_revision` and `revision` (persisted across restarts). When
   the phone reconnects, the server's CAS decides:
   - `accepted`: the request becomes `accepted`; the desired state advances
     and the node is asked to apply; the UI waits for node-confirmed applied.
   - `conflict`: the request becomes `rejected_stale` with the server's
     current desired/applied detail. The phone does **not** auto-increment
     or resubmit; a stale local change never silently overrides a newer
     cloud revision. The user must issue a new request from the new base
     (the UI shows the current desired revision and offers to re-request).
6. **Race:** two requests serialize in the storage transaction. If the
   phone's request commits first and a cloud post with a higher revision
   follows, the cloud post is accepted and supersedes it; if the cloud post
   commits first, the phone's older base conflicts. No interleaving can
   move desired backwards or publish a stale revision.
7. **Restart:** desired and applied are durable with `--db`, so a
   fleet-server restart cannot reset the revision to zero and let a stale
   phone request through. The phone's pending requests are durable in its
   store. `GET /config` and `GET /config/desired` are loaded from storage at
   startup.

UI contract: for each node the phone shows **Requested** (local request
revision, interval, and state/detail), **Desired** (cloud/phone accepted
revision and interval), and **Applied** (node-confirmed revision and
interval). A rejected request shows `rejected_stale` and the current cloud
revision; a pending request shows `pending`; a requested change is never
shown as applied until the node confirms it.

Auth/TLS boundary: M3 keeps the phone's HTTP API loopback-only and uses the
existing Zenoh uplink for telemetry and the new `bench/gateway/config`
queryable for config control. Uplink auth/TLS and command authorization
remain open (M2 §9): any Zenoh peer on the network could call
`bench/gateway/config`. M3's CAS prevents stale overrides but does not
authenticate the caller; a field pilot needs auth/TLS and command
authorization first, and non-loopback fleet-server HTTP remains rejected.

### 4.7 Failure modes kept separate

| Fault | What is cut | Phone gateway | Fleet server | Local plot | Phone store | Proved by |
| --- | --- | --- | --- | --- | --- | --- |
| Uplink loss | Fleet server unreachable; Zenoh router and node up | Keeps committing; pending grows; retries with backoff | Down, then restarts with same `--db` | Keeps updating from local commits | Pending grows, then drains; history retained | `bench/check-mobile-gateway.sh`, `check-mobile-dedupe.sh` |
| Phone restart (abrupt) | `kill -9` phone process with pending rows and history | Restarts with same `--store`; startup line reports `pending=N` | Up | Previous readings still served from history | Pending survives, replays once, no duplicates | `bench/check-mobile-gateway.sh` |
| Phone + Pi duplicate | Same node frames reach both receivers | Both commit and upload the same `(node_id, record_id)` | One `outcome=new`, one `outcome=duplicate`; one row; first value kept | One entry per record | One entry per record | `bench/check-mobile-dedupe.sh` |
| Stale phone config request | Phone offline while cloud revision advances | Pending request survives; on reconnect gets `conflict` and marks `rejected_stale` | Desired/applied unchanged; no publish | — | Request state `rejected_stale` + current desired/applied | `bench/check-mobile-config.sh` |
| Fleet-server restart | Server restarts with same `--db` | Pending telemetry and config requests retry | Desired/applied and readings survive | Unaffected | Drains after reconnect | `bench/check-mobile-config.sh`, `check-mobile-gateway.sh` |
| Local store caps | Pending or history caps exceeded | Oldest pending evicted (logged) or oldest acked history trimmed (logged); never trims pending for history | — | Shows retained window | Bounded; newest records kept | `cargo test --locked -p mobile-gateway` (store tests) |
| Invalid/duplicate frames | Bad telemetry or duplicate ID | Invalid dropped/logged; duplicate ignored, evicts nothing | — | Unchanged | Original row kept | `cargo test --locked -p mobile-gateway` |

## 5. Verification in this container

All checks are bash scripts in `bench/` using `bench/lib.sh` (fresh
`mktemp -d`, no Python except the fixture server, one bench per machine,
`CHROME` for headless Chrome). They print one summary line and fail loudly on
a duplicate row, missing record, missing log line, lost pending request, or
wrong state.

### 5.1 Fixtures

`bench/fixtures/mobile/` holds deterministic, non-sensitive JSON:

- `readings.json`: five `Reading` objects for node `[1; 16]`, record IDs
  `[0..0, 1]`..`[0..0, 5]`, temperatures 2400..2415 centi-°C (latest 24.15 °C).
- `status.json`: `{"schema":1,"uplink":"offline","pending":3,"uploaded":2,"history":5,"nodes":["01010101010101010101010101010101"],"last_ack_at_ms":null,"last_received_at_ms":1798428000000,"caps":{"store_max_rows":10000,"store_max_bytes":16777216,"history_max_rows":2000,"history_max_bytes":4194304}}`.
- `config.json`: one node with `desired` revision 3 at 200 ms, `applied`
  revision 1 at 1000 ms, and one request revision 2 / base 1 / 500 ms in
  state `rejected_stale` with detail `cloud revision 3 is newer`.

`bench/serve-mobile-fixture.py` mirrors `serve-dashboard-fixture.py`: serves
`apps/mobile-ui/dist` plus `/api/readings` (with `x-local-status: live`),
`/api/status`, and `/api/config` from the fixture directory on an ephemeral
loopback port.

### 5.2 Checks

- `cargo test --locked -p storage` — migration 0003, `request_desired`
  accepted/base-mismatch/revision-not-newer/no-write-on-reject,
  `record_applied` newer/older/equal, reopen persistence, schema version 3.
- `cargo test --locked -p fleet-server` — `POST /config` accepted and stale
  no-op, `GET /config`/`GET /config/desired` shapes, Zenoh
  `bench/gateway/config` handler accepted/conflict/invalid/error and publish
  after commit, restart durability with `--db`.
- `cargo test --locked -p mobile-gateway` — store commit/duplicate/caps/
  oversize/history trim/ack/reopen/compaction, CLI parsing (flags, env,
  precedence, bounds, loopback), batch selection and partial acks, config
  request state transitions and restart resume, HTTP API shapes/validation.
- `(cd apps/mobile-ui && trunk build --locked)` — PWA builds with the pinned
  toolchain; `cargo clippy --locked -p mobile-ui --target
  wasm32-unknown-unknown --features browser -- -D warnings` passes.
- `bash bench/check-mobile-ui.sh` — serves the fixture API and renders the
  built PWA in headless Chrome. Pass: `id="latest-temperature"` shows
  `24.15 °C`; `id="local-chart"` has a non-empty `polyline`; `Pending: 3`
  appears; `id="config-requested"` shows revision 2 and `rejected_stale`;
  `id="config-desired"` shows revision 3; `id="config-applied"` shows
  revision 1; the manifest link `/manifest.webmanifest` and
  `data-sw="registered"` are present. Fails if any is missing. Needs
  `apps/mobile-ui/dist/index.html` built first (same rule as
  `check-dashboard.sh`).
- `bash bench/check-mobile-gateway.sh` — node-sim → Pi router →
  `mobile-gateway` with fleet server up: `/api/readings` shows at least three
  records with the node-sim IDs and `x-local-status: live`; `/api/status`
  drains to `pending=0`. Stop `fleet-server` (`kill -9`): phone logs at
  least three more `Spooled` lines, `/api/status` `pending >= 3`, and
  `/api/readings` keeps growing while the server is down. `kill -9` the phone
  and restart with the same `--store`: startup line reports the same
  `pending=N`, and `/api/readings` still serves the pre-kill history. Restart
  the fleet server with the same `--db`: phone drains to `pending=0`, every
  phone `Spooled` record has an `Acked` line, `/readings` count equals the
  distinct spooled count, zero duplicate record IDs, and `GET /` serves
  `<title>Nixy Mobile Gateway</title>`. Prints
  `Mobile gateway bench passed: N records committed, M spooled during outage,
  P pending across kill -9 restart, 0 duplicates`.
- `bash bench/check-mobile-dedupe.sh` — `edge-gateway` (Pi) and
  `mobile-gateway` (phone) both subscribe to the same node-sim stream on one
  router. With the server up: both gateways log `Spooled` for the same IDs;
  the server logs exactly one `outcome=new` per record and at least one
  `outcome=duplicate` per record; `/readings` has one row per distinct
  `(node_id, record_id)` and zero duplicates; both gateway logs have `Acked`
  for every spooled record; phone `/api/status` `pending=0` and phone
  `/api/readings` has no duplicate IDs. Repeat the drain across a server
  outage (both spool, server restarts, both replay): still one row per
  record, duplicates only as `outcome=duplicate`. Prints
  `Mobile dedupe bench passed: N records, one row each across phone and Pi,
  D duplicate outcomes, 0 duplicate rows`.
- `bash bench/check-mobile-config.sh` — end-to-end conflict policy: cloud
  `POST /config` revision 2 at 500 ms → node applies 2, phone `/api/config`
  shows desired 2 and applied 2. Stop the fleet server; phone
  `POST /api/config/request {"node":...,"interval_ms":250}` → `202` with
  `pending`, `base_revision=2`, `revision=3`; phone log shows the pending
  request. Kill the phone (`kill -9`) so it cannot submit when the server
  returns; restart the fleet server with the same `--db`: `GET /config`
  still shows applied 2 and `GET /config/desired` still shows revision 2.
  Cloud `POST /config` revision 4 at 200 ms → node applies 4. Restart the
  phone with the same `--store`: the pending request resumes, gets
  `conflict`, becomes `rejected_stale`, `/api/config` shows desired 4 /
  applied 4 and the rejected request, and the server never publishes
  revision 3 (node stays at revision 4). Re-request
  `{"node":...,"interval_ms":250}` → base 4, revision 5, `accepted`; node
  applies 5; `/api/config` shows request accepted, desired 5, applied 5.
  Stale cloud `POST /config` revision 3 at 999 ms → `200`, no publish,
  desired/applied stay 5. Restart the fleet server again: `GET /config`
  applied 5 and `GET /config/desired` desired 5. Prints
  `Mobile config bench passed: cloud revision 2 applied, offline request
  base 2 rev 3 rejected at cloud revision 4, re-request rev 5 applied, stale
  cloud post ignored, 0 regressions`.
- Existing checks stay green: `bash bench/check.sh --dashboard`,
  `bash bench/check-config.sh` (unchanged), `bash bench/check-replay.sh`,
  `bash bench/check-field-link.sh`, `bash bench/check-capacity.sh`,
  `bash bench/check-batch.sh`, `bash bench/check-restart.sh`,
  `cargo xtask slice --clean`, `cargo test --workspace --locked`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`, and the cross-target checks in
  `.github/workflows/ci.yml`.

Container note: `CHROME` must point at an installed browser; in this
container use
`CHROME=/path/to/chrome-linux64/chrome`. CI's
`ubuntu-latest` runners already provide `google-chrome`, which `find_chrome`
finds.

### 5.3 CI impact

- This plan PR changes only Markdown (`docs/m3-mobile-gateway.md`,
  `docs/decisions.md`, `docs/architecture.md`, `README.md`); `.github/ci-changes.sh`
  reports `code=false circuit=false`, so only the `check` job runs and it
  must be green.
- Implementation cards add to `.github/workflows/ci.yml`:
  - `rust` job: `cargo clippy --locked -p mobile-ui --target
    wasm32-unknown-unknown --features browser -- -D warnings` after the
    dashboard clippy line.
  - `bench` job: `(cd apps/mobile-ui && trunk build --locked)` after the
    dashboard build, then `bash bench/check-mobile-ui.sh`,
    `bash bench/check-mobile-gateway.sh`, `bash bench/check-mobile-dedupe.sh`,
    and `bash bench/check-mobile-config.sh` after the existing bench checks.
  - `ci-changes.sh` needs no edit: `apps/mobile-gateway/*` and
    `apps/mobile-ui/*` fall through to `code=true` (only `*.md` is skipped).
- Companion task-tracker card adds the four new bench steps to
  `helpers/scripts/ci_local.sh` so local CI parity mirrors `ci.yml`.
- Time budget: each new bench check is ~10–20 s at 100–200 ms intervals;
  keep record totals under the 128-reading `/readings` window and use
  `mktemp` paths.

## 6. Physical phone validation (hardware-gated)

These steps need hardware the owner must attach. They are not runnable in
this container (no phone, radio, Android tooling, or battery). Record every
physical run in `hosts/mobile/README.md` with the date, commit SHA, exact
phone/OS/Termux versions, commands, measured values, and log excerpts. Keep
those sections clearly labelled as physical measurements and never mix them
into the container results above.

### 6.1 Phone install, PWA, LAN sync, background limits, battery (M3-H1)

Card M3-H1 is split: [M3-H1a](#m3-h1a--phone-and-ubuntu-computer-hardware-gated)
runs these steps with an Ubuntu computer in the Pi's place, and
[M3-H1b](#m3-h1b--the-same-phone-with-the-raspberry-pi-gateway-hardware-gated)
repeats step 3 with the Pi. The build, install, and most steps are scripted; see
the [runbook](../hosts/mobile/README.md#arrival-day).

**Exact hardware needed:** an Android phone (Android 12 or newer
recommended, aarch64) with Termux (F-Droid) and Chrome, a USB cable and/or
Wi-Fi LAN, a charger, the Raspberry Pi gateway + Ubuntu fleet server from
M2-13 on the same LAN, and a running node (NUCLEO or node-sim on the Pi).

**Procedure:**

1. **Build/install the daemon.** On the phone in Termux install the Rust and
   clang toolchain (`pkg install rust clang` or equivalent), copy the repo at
   the target commit, and build `cargo build --locked --release --bin
   mobile-gateway`. Record the phone model, Android version, kernel, Termux
   version, `rustc --version`, commit SHA, and binary SHA-256. (If building
   on the phone is too slow, cross-compiling for `aarch64-linux-android`
   with the NDK on a host is acceptable; record the exact method.)
2. **Install the PWA.** Copy `apps/mobile-ui/dist/` next to the binary, run
   `mobile-gateway --store /path/phone.db --ui-dir /path/dist
   --batch-max 16 127.0.0.1:8083`, open `http://127.0.0.1:8083/` in Chrome,
   verify the local plot and config view render, then *Add to Home Screen*
   and reopen from the icon with the browser closed; record whether the
   shell loads and whether `data-sw="registered"` appears.
3. **LAN sync and dedupe.** Configure the phone's Zenoh client config to
   connect to the Pi's LAN router (same pattern as the Ubuntu client in
   M2-13); confirm the node's readings appear on the phone's local plot
   while the Pi gateway also receives them; confirm the fleet server logs
   one `outcome=new` and one `outcome=duplicate` per record and `/readings`
   holds one row per `(node_id, record_id)`.
4. **Offline/online.** Put the phone in airplane mode (or stop the fleet
   server / block the Pi router): confirm the phone's local plot keeps
   showing what it received and `pending` behaves as expected; restore the
   link and confirm the phone drains to `pending=0` with zero duplicate
   rows. Kill and restart `mobile-gateway` with the same `--store`: the
   startup line reports the same pending count and history survives.
5. **Config conflict on the phone.** With the phone UI, queue an interval
   request while the uplink is cut; advance the cloud desired revision from
   the Ubuntu host (`POST /config`); restore the link and confirm the phone
   shows the request `rejected_stale` with the current cloud revision, then
   re-request and confirm the node applies the new revision and the UI shows
   `Applied` only after confirmation.
6. **Background limits and battery.** Background the PWA and lock the screen
   for 15 minutes, then exercise a Doze window; record whether Termux/the
   daemon survives, whether a wake-lock/foreground notification is required,
   and any Android process-kill messages. Measure battery drain over 30
   minutes with the daemon running (battery percentage and `dumpsys battery`
   or system battery stats), plus process RSS/CPU from `/proc/<pid>/status`.
   Record the observed OS behaviour honestly; do not claim background
   reliability if Android kills the process.
7. **Evidence:** append a "Physical validation (M3-H1)" section to
   `hosts/mobile/README.md` with all recorded values, commands, log excerpts,
   and screenshots/notes; keep it separate from container results.

### 6.2 Real radio, BLE/GPS/battery measurements (M3-H2)

**Exact hardware needed:** the phone from M3-H1, the Pi/fleet bench on the
same LAN, and (for BLE/GPS checks) a BLE peripheral and a location-capable
phone.

**Procedure:**

1. **Radio/link measurement.** With the phone on Wi-Fi and the Pi gateway
   reachable, record link up/down behaviour (airplane mode toggle, Wi-Fi
   off/on), observed upload retry latency after reconnect, and whether the
   phone keeps receiving node frames when the Pi router is restarted. Record
   exact timings and log excerpts.
2. **BLE availability (no claim).** Record whether the phone/Termux stack can
   scan for BLE peripherals (`termux-api` or Android settings), the Android
   permissions required, and whether any BLE field link is feasible without a
   native app. M3 makes no BLE claim and does not add a BLE link.
3. **GPS/battery (no wire change).** Record whether GPS location is available
   to the phone stack and the battery temperature/power readings available
   from Android (`dumpsys battery`, `/sys/class/power_supply/battery/temp`).
   `wire-protocol` v1 carries only a temperature reading; GPS or other
   quantities would need a new wire version and are out of M3 scope. Record
   the measurements and the "no claim" conclusion.
4. **Evidence:** append a "Physical measurements (M3-H2)" section to
   `hosts/mobile/README.md` with device details, commands, measurements, and
   the explicit list of behaviours not claimed by M3.

## 7. Milestone breakdown

Each card is one ~20–30 minute run, chained with `--parent` so it starts
only after the previous card is done (M3-1's parent is the plan card). Every
card keeps `main` green and updates `Cargo.lock` in the same commit when a
workspace member or dependency changes; no new external crate is expected
(all needed crates are already in `Cargo.lock`). Cards M3-1..M3-13 are
**container-verifiable**. M3-H1a, M3-H1b, and M3-H2 are **hardware-gated** and are
created blocked `needs_input`; they stay held until the owner confirms the
phone hardware.

### M3-1 — `crates/storage`: config tables and atomic request/apply rules (container-verifiable)

- Outcome: migration `0003_configs.sql` adds `desired_configs` and
  `applied_configs`; `Storage` adds `request_desired`, `record_applied`,
  `desired_configs`, `applied_configs`, `desired_config`, `applied_config`
  with the §4.6 transaction rules (base mismatch, revision not newer,
  accepted; applied only when newer; durable across reopen).
- Files: `crates/storage/migrations/0003_configs.sql`,
  `crates/storage/src/lib.rs`, `crates/storage/README.md`.
- Acceptance: unit tests cover accepted when `revision > max(desired,
  applied)`, base mismatch rejected with snapshot and no write, revision not
  newer rejected, applied newer updates and older/equal is a no-op, reopen
  keeps both, schema version 3, newer unknown schema fails.
- Commands: `cargo test --locked -p storage`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M3-2 — `fleet-server`: durable desired/applied config and HTTP endpoints (container-verifiable)

- Outcome: `fleet-server` uses the storage config methods (memory backend
  gets the same semantics), loads desired/applied at startup with `--db`,
  keeps `GET /config` as node-confirmed applied, adds `GET /config/desired`,
  makes `POST /config` monotonic (accepted only when newer than both
  desired and applied; stale post returns 200 with current desired, logs
  `Ignored stale desired config ...`, publishes nothing), and persists
  `AppliedConfig` ingest (logging `outcome=new|duplicate`).
- Files: `apps/fleet-server/src/main.rs`, `apps/fleet-server/README.md`.
- Acceptance: unit tests for POST accepted/stale, GET shapes, restart
  durability with `--db`, memory fallback; existing
  `bash bench/check-config.sh` passes unchanged; existing replay check
  passes.
- Commands: `cargo test --locked -p fleet-server`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-config.sh`, `bash bench/check-replay.sh`,
  `cargo fmt --all --check`.

### M3-3 — `fleet-server`: Zenoh `bench/gateway/config` queryable (container-verifiable)

- Outcome: new queryable on `bench/gateway/config` implementing the §4.4
  JSON schema 1 envelope: `accepted` only after storage commit and v1
  `DesiredConfig` publish, `conflict` with current desired/applied snapshot
  and no change, `invalid` for bad schema/values, `error` on storage
  failure; logs for accepted/conflict/invalid/error; publish stays on
  `bench/nodes/config`.
- Files: `apps/fleet-server/src/main.rs`, `apps/fleet-server/README.md`.
- Acceptance: handler unit tests for accepted (publishes v1 DesiredConfig
  after commit), base mismatch, revision not newer, invalid schema/node/
  zero values, storage error; existing config/replay checks pass.
- Commands: `cargo test --locked -p fleet-server`,
  `bash bench/check-config.sh`, `bash bench/check-replay.sh`,
  `cargo fmt --all --check`.

### M3-4 — `apps/mobile-gateway`: local store (container-verifiable)

- Outcome: new workspace member `apps/mobile-gateway` with `src/store.rs`
  implementing the §4.2 Turso schema v1: `records` (pending + acked
  history), `config_requests`, `config_state`; commit/duplicate, pending
  row/byte caps with eviction and oversize rejection, ack marking, history
  row/byte trimming that never touches pending rows, compaction, reopen
  durability; unit tests.
- Files: `apps/mobile-gateway/Cargo.toml`,
  `apps/mobile-gateway/src/main.rs` (stub binary until M3-5),
  `apps/mobile-gateway/src/store.rs`, `apps/mobile-gateway/README.md`,
  root `Cargo.toml`, `Cargo.lock`.
- Acceptance: unit tests cover insert/duplicate keeps first value,
  pending caps (row and byte), history caps (never evicts pending), oversize
  reject, ack idempotent, oldest-pending ordering, config request states
  and reopen persistence, compaction shrinking a file with pending rows
  intact; schema version 1; clippy/fmt/tests pass.
- Commands: `cargo test --locked -p mobile-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M3-5 — `apps/mobile-gateway`: ingest, upload, ack-after-commit, retry (container-verifiable)

- Outcome: CLI parsing per §4.3; Zenoh subscriber `bench/nodes/telemetry`
  decoding v1 `Telemetry` into the store; oldest-first upload on
  `bench/gateway/telemetry` with `--batch-max` 1..=16, v2 `Ack` decoding,
  partial/wrong-node/missing ack handling, mark-acked only after ack,
  backoff 500 ms → 5 s with rate-limited `Uplink unavailable`, startup
  pending/history log line and HTTP bind line, `Uplink online/offline`
  freshness state.
- Files: `apps/mobile-gateway/src/main.rs`,
  `apps/mobile-gateway/src/uplink.rs` (new or equivalent),
  `apps/mobile-gateway/README.md`.
- Acceptance: unit tests for CLI parsing (flags/env/precedence, bounds,
  loopback), batch selection, ack matching/partial ack, retry backoff, and
  duplicate commit; clippy/fmt/tests pass.
- Commands: `cargo test --locked -p mobile-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M3-6 — `apps/mobile-gateway`: HTTP API and PWA static serving (container-verifiable)

- Outcome: loopback axum server per §4.3: `GET /api/status`,
  `GET /api/readings` (`x-local-status`), `GET /api/config`,
  `POST /api/config/request` (validation, base/revision derivation, pending
  row, 202), `ServeDir` for `--ui-dir` with startup check, `Cache-Control:
  no-store`, non-loopback bind rejected; Zenoh subscriptions to
  `bench/nodes/config` and `bench/nodes/config-applied` update
  `config_state`.
- Files: `apps/mobile-gateway/src/main.rs`,
  `apps/mobile-gateway/src/http.rs` (new or equivalent),
  `apps/mobile-gateway/README.md`.
- Acceptance: handler tests for JSON shapes, derivation, 400 validation
  (bad node length, zero interval/revision, overflow), non-loopback
  rejection, missing ui-dir startup error, cache headers; clippy/fmt/tests.
- Commands: `cargo test --locked -p mobile-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M3-7 — `apps/mobile-gateway`: config request queue and reconciliation (container-verifiable)

- Outcome: pending `config_requests` submitted oldest-first on
  `bench/gateway/config` when the server is reachable; reply parsing;
  `accepted`/`rejected_stale`/`invalid` transitions; conflict stores the
  server's current desired/applied detail and never auto-retries; timeout
  leaves pending and retries with backoff; pending requests resume after
  restart; log lines for pending/accepted/conflict/invalid.
- Files: `apps/mobile-gateway/src/main.rs`,
  `apps/mobile-gateway/src/config.rs` (new or equivalent),
  `apps/mobile-gateway/README.md`.
- Acceptance: unit tests for reply parsing, state transitions, conflict
  no-auto-retry, pending survives reopen and resumes, accepted updates the
  config cache; clippy/fmt/tests.
- Commands: `cargo test --locked -p mobile-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M3-8 — `apps/mobile-ui`: Leptos/WASM PWA (container-verifiable)

- Outcome: new workspace member `apps/mobile-ui` (bin `mobile-ui`, feature
  `browser`, required-features like `apps/dashboard`): polls the three local
  API endpoints, renders the local temperature/chart/queue counts and the
  Requested/Desired/Applied config view per §4.3, posts new interval
  requests, ships `manifest.webmanifest`, 192/512 PNG icons, `sw.js`, and
  the `data-sw="registered"` marker.
- Files: `apps/mobile-ui/Cargo.toml`, `apps/mobile-ui/index.html`,
  `apps/mobile-ui/manifest.webmanifest`, `apps/mobile-ui/sw.js`,
  `apps/mobile-ui/icons/icon-192.png`, `apps/mobile-ui/icons/icon-512.png`,
  `apps/mobile-ui/src/main.rs`, `apps/mobile-ui/style.css`,
  `apps/mobile-ui/README.md`, root `Cargo.toml`, `Cargo.lock`.
- Acceptance: `(cd apps/mobile-ui && trunk build --locked)` succeeds;
  `cargo clippy --locked -p mobile-ui --target wasm32-unknown-unknown
  --features browser -- -D warnings` passes; `cargo test --workspace
  --locked` passes (bin gated on `browser` like the dashboard); manifest,
  service worker, and DOM ids from §5.2 are present in the built output.
- Commands: `cargo clippy --locked -p mobile-ui --target
  wasm32-unknown-unknown --features browser -- -D warnings`,
  `(cd apps/mobile-ui && trunk build --locked)`,
  `cargo test --workspace --locked`, `cargo fmt --all --check`.

### M3-9 — `bench/check-mobile-ui.sh` and mobile fixtures (container-verifiable)

- Outcome: §5.1 fixtures, `bench/serve-mobile-fixture.py`, and
  `bench/check-mobile-ui.sh` (headless Chrome render assertions from §5.2);
  `apps/mobile-ui` trunk build and the check wired into
  `.github/workflows/ci.yml`; `docs/development.md` describes the check and
  the `CHROME` variable for containers.
- Files: `bench/check-mobile-ui.sh`, `bench/serve-mobile-fixture.py`,
  `bench/fixtures/mobile/readings.json`, `bench/fixtures/mobile/status.json`,
  `bench/fixtures/mobile/config.json`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n bench/check-mobile-ui.sh` clean; the script passes
  with `CHROME` set and fails if the latest temperature, chart, pending
  count, requested/desired/applied text, manifest link, or service-worker
  marker is missing; `bash bench/check-dashboard.sh` still passes.
- Commands: `(cd apps/mobile-ui && trunk build --locked)`,
  `CHROME=/path/to/chrome-linux64/chrome bash bench/check-mobile-ui.sh`,
  `bash bench/check-dashboard.sh`.

### M3-10 — `bench/check-mobile-gateway.sh`: offline upload, retry, kill -9 restart (container-verifiable)

- Outcome: the §5.2 end-to-end mobile gateway check: local plot data,
  offline pending growth while the local plot keeps updating, `kill -9`
  restart with the same store (pending and history survive), replay once
  after the fleet server returns, zero duplicates, PWA served at `/`; wired
  into `.github/workflows/ci.yml` and `docs/development.md`.
- Files: `bench/check-mobile-gateway.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; passes and fails on a duplicate row, missing
  `Spooled`/`Acked` line, wrong pending count after restart, lost history,
  or missing PWA title; existing checks pass.
- Commands: `bash bench/check-mobile-gateway.sh`,
  `bash bench/check-replay.sh`, `bash bench/check.sh --dashboard`.

### M3-11 — `bench/check-mobile-dedupe.sh`: phone and Pi dedupe (container-verifiable)

- Outcome: the §5.2 two-receiver check: both gateways subscribe to one node
  stream, one `outcome=new` and one `outcome=duplicate` per record, one row
  per `(node_id, record_id)`, both drain, phone history has no duplicates,
  including across a server outage; wired into `.github/workflows/ci.yml`
  and `docs/development.md`.
- Files: `bench/check-mobile-dedupe.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; passes and fails on a duplicate row, missing
  duplicate outcome, unacked record, or duplicate phone history ID; existing
  checks pass.
- Commands: `bash bench/check-mobile-dedupe.sh`,
  `bash bench/check-replay.sh`, `bash bench/check.sh --dashboard`.

### M3-12 — `bench/check-mobile-config.sh`: config request/apply conflict policy (container-verifiable)

- Outcome: the §5.2 conflict-policy check end to end: cloud revision 2
  applied; offline phone request (base 2, revision 3) survives phone kill
  and fleet-server restart; cloud revision 4 applied; phone resumes and gets
  `rejected_stale` without publishing revision 3; re-request revision 5
  applied; stale cloud post ignored; fleet-server restart keeps desired 5 /
  applied 5; wired into `.github/workflows/ci.yml` and
  `docs/development.md`.
- Files: `bench/check-mobile-config.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; passes and fails on a stale override,
  accepted base mismatch, lost pending request, missing `rejected_stale`
  state, applied shown without node confirmation, or lost desired state
  after restart; existing `bash bench/check-config.sh` passes.
- Commands: `bash bench/check-mobile-config.sh`,
  `bash bench/check-config.sh`, `bash bench/check-replay.sh`.

Companion card (task tracker, parent M3-12): add
`"bench-mobile-ui|bash bench/check-mobile-ui.sh"`,
`"bench-mobile-gateway|bash bench/check-mobile-gateway.sh"`,
`"bench-mobile-dedupe|bash bench/check-mobile-dedupe.sh"`, and
`"bench-mobile-config|bash bench/check-mobile-config.sh"` to `STEPS` in
`helpers/scripts/ci_local.sh` in the same order as `ci.yml`, and verify with
`bash -n`, shellcheck, `--list`, and
`python3 -m pytest helpers/scripts/tests -q`.

### M3-13 — docs close-out for the M3 container slices (container-verifiable)

- Outcome: clear the §10 drift for the container slices: `README.md` status
  and monorepo layout (`apps/mobile-gateway`, `apps/mobile-ui`, new bench
  checks); `docs/development.md` flags, local API, mobile checks, PWA build;
  `docs/architecture.md` M3 row status pointer and blueprint framing if
  needed; `hosts/mobile/README.md` placeholder with the physical validation
  section pointers; `crates/storage/README.md`, `apps/fleet-server/README.md`,
  `apps/mobile-gateway/README.md`, `apps/mobile-ui/README.md` final state.
  `AGENTS.md` is a protected instruction file: flag its status/key-files
  refresh for the owner session instead of editing it unattended.
- Files: `README.md`, `docs/development.md`, `docs/architecture.md`,
  `hosts/mobile/README.md`, `crates/storage/README.md`,
  `apps/fleet-server/README.md`, `apps/mobile-gateway/README.md`,
  `apps/mobile-ui/README.md`.
- Acceptance: no doc still says the fleet config is memory-only or lacks the
  new flags/endpoints/checks; every M3 container check is documented and
  passes; docs-only diff keeps checks green.
- Commands: `cargo fmt --all --check`, `cargo test --workspace --locked`,
  `(cd apps/mobile-ui && trunk build --locked)`,
  `bash bench/check-config.sh`, `bash bench/check-mobile-gateway.sh`.

### M3-H1a — Phone and Ubuntu computer (hardware-gated)

M3-H1 is split in two, so that the phone work does not wait for the Pi.

- Hardware: Android phone (64-bit ARM, Android 11 or newer) with Termux and
  Chrome, USB cable, and an Ubuntu computer on the same private Wi-Fi. The
  computer runs the gateway, fleet server, and `node-sim`. No Pi.
- Outcome: the [arrival-day runbook](../hosts/mobile/README.md#arrival-day)
  executed and its reports recorded in `hosts/mobile/README.md`. It covers §6.1
  except for the Pi, and opening the web app from its home-screen icon, which is
  done by hand.
- Files: `hosts/mobile/README.md`.
- Acceptance: `phone-check.py` passes on the phone; the web app opens from the
  home-screen icon; background and battery behaviour recorded honestly, with and
  without a wake lock; physical evidence clearly separated from container and
  emulator results.
- Commands: as in the runbook.

### M3-H1b — The same phone with the Raspberry Pi gateway (hardware-gated)

- Hardware: M3-H1a's, plus the Pi gateway from M2-13.
- Outcome: §6.1 step 3 repeated with the gateway on the Pi and recorded in
  `hosts/mobile/README.md`.
- Files: `hosts/mobile/README.md`.
- Acceptance: phone and Pi both receive the node stream, with one `outcome=new`
  and one `outcome=duplicate` per record and one `/readings` row.
- Commands: `phone-check.py` with `--pi <address>`, as in the runbook.

### M3-H2 — Real radio, BLE/GPS/battery measurements (hardware-gated)

- Hardware: phone and computer from M3-H1a, a BLE peripheral
  and a location-capable phone for availability checks.
- Outcome: §6.2 procedure executed and recorded in `hosts/mobile/README.md`:
  Wi-Fi/radio up/down and reconnect timings, BLE scan availability and
  permissions, GPS/battery reading availability, explicit "no claim"
  conclusions for BLE/GPS/phone-as-source.
- Files: `hosts/mobile/README.md`.
- Acceptance: measurements and log excerpts recorded; BLE/GPS availability
  and permissions documented; no M3 claim relies on BLE/GPS/phone-as-source;
  physical evidence kept separate from container results.
- Commands: as recorded in `hosts/mobile/README.md` (Termux/Android tools).

## 8. Out of scope

- Implementing M3 code in the plan PR; follow-up cards do that.
- M4 signed OTA and mobile-assisted delivery; M5 analytics, training, and
  inference.
- Native Android/iOS app packaging, signing, app-store distribution, and an
  iOS background daemon; the PWA + Termux/Android path is the M3 phone stack.
- BLE/LoRa/CAN/RS-485 field links on the phone, phone-as-source sensor
  collection (GPS/battery readings), and any change to `wire-protocol` v1
  (v1 carries temperature only).
- Uplink auth/TLS, dashboard command authorization, and non-loopback
  `fleet-server` HTTP (M2 §9 remains open; M3 keeps the CAS conflict policy
  and flags the unauthenticated Zenoh config queryable).
- Changes under `third_party/labwired/`; incompatible changes to the
  `wire-protocol` v1 bench schema; changes to the Pi `edge-gateway` spool
  schema or behavior.
- M2-13..M2-16 physical hardware runs (owner-gated).

## 9. Risks and follow-ups

- **Phone daemon is not a store-packaged app.** Termux + a PWA is buildable
  and testable now, but Android Doze/OEM background killers can stop the
  daemon; a wake-lock/foreground notification may be needed and battery
  drain is unmeasured until M3-H1. iOS cannot run a background daemon; the
  phone gateway target is Android-first.
- **Unauthenticated control surface.** `bench/gateway/config` and the Zenoh
  telemetry uplink have no auth/TLS; any peer on the Zenoh network could
  submit config requests. The CAS policy rejects stale overrides but does
  not authenticate callers. Required before a field pilot; tracked with
  M2 §9.
- **Config control is JSON on Zenoh, outside `wire-protocol`.** It is
  native-to-native and versioned by `schema: 1`; if a firmware/embedded
  component ever needs config requests, promote it to a versioned Postcard
  message (v3) and update the golden tests then.
- **Phone store is a second gateway store.** It mirrors the Pi spool's key,
  ack-after-commit, caps, and compaction, but keeps acked rows as local
  history; if a third gateway appears, extract a shared crate instead of a
  third copy. Turso's `experimental_vacuum` stays gated by a unit test with
  the byte-cap fallback, as in M2.
- **Duplicate semantics are source-ID-bound.** A node that reuses a boot
  prefix and emits a new value is a duplicate by decision §12 and the new
  value is dropped; a legacy polled sensor without source record IDs still
  cannot be deduplicated across receivers (M2 §6.3). The phone never
  rewrites IDs.
- **Local history is bounded.** `--history-max-rows`/`--history-max-bytes`
  trim the oldest acked rows; the phone plot shows only the retained window
  and is not an archive. Export/retention policy is out of scope.
- **Loopback bench topology.** The Pi gateway hosts the bench router, so
  killing the Pi disconnects the phone in the container; the checks prove
  dedupe with both receivers up and uplink loss by stopping the fleet
  server. A Pi-down/phone-only path needs an independent router (the
  browser-controlled bench router or a LAN router) and is covered on
  hardware.
- **CI time and window.** Four new bench checks add roughly 40–80 s to the
  bench job plus the `mobile-ui` Trunk build; keep record counts under the
  128-reading `/readings` window and one bench per machine.
- **`AGENTS.md` is protected.** The M3 docs close-out flags its status/key
  files refresh for the owner session rather than editing it unattended.

## 10. Documentation drift

| Document | Drift after M3 (or already stale) | Updated by |
| --- | --- | --- |
| `README.md` | Status paragraph still says S1 is the current state; monorepo layout lacks `apps/mobile-gateway` and `apps/mobile-ui`; Documentation lacks this plan | this plan PR adds the Documentation bullet; M3-13 refreshes status and layout |
| `AGENTS.md` | Current status, key files, and bench checks lack the mobile apps and checks | owner-approved session (protected file; flagged by M3-13, not edited unattended) |
| `docs/development.md` | New flags (`--store`, caps, `--batch-max`, `--ui-dir`), mobile local API, Zenoh `bench/gateway/config`, four new bench checks, `trunk build` for `apps/mobile-ui`, `CHROME` note | M3-9, M3-10, M3-11, M3-12, M3-13 |
| `docs/architecture.md` | M3 row can link this plan (done in this PR) and a status pointer after close-out; blueprint alignment can note the phone PWA stack | this plan PR, M3-13 |
| `docs/decisions.md` | New §13 records the PWA client stack, sync protocol, dedupe key, and config conflict policy | this plan PR |
| `crates/storage/README.md` | Lacks migration `0003_configs.sql` and the config request/apply API | M3-1 |
| `apps/fleet-server/README.md` | Lacks `/config/desired`, durable desired/applied state, monotonic `POST /config`, and the `bench/gateway/config` JSON envelope | M3-2, M3-3 |
| `hosts/mobile/README.md` | New placeholder; needs the M3-H1/M3-H2 physical procedures and evidence sections | M3-13 (placeholder), M3-H1, M3-H2 (physical) |
| `apps/mobile-gateway/README.md`, `apps/mobile-ui/README.md` | New component READMEs (flags, store, API, PWA) | M3-4..M3-8, M3-13 |
| `apps/edge-gateway/README.md` | No drift (Pi spool unchanged) | — |
| `.github/workflows/ci.yml` + the task tracker's `ci_local.sh` | Four new bench checks and the `mobile-ui` Trunk build/clippy need CI and local-parity entries | M3-9..M3-12; companion task-tracker card |
