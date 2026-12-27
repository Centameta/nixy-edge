# M1 durable replay: Turso gateway spool and idempotent fleet ingestion

Status: **active plan for the M1 durable replay slice** · Last checked: 2026-12-27

This document fixes the next bench slice from
[decision 3](decisions.md#3-prove-persistence-and-replay-before-expanding-the-platform)
and the gateway spool selection in
[decision 7](decisions.md#7-select-rust-components-by-milestone). The edge
gateway buffers telemetry durably in embedded Turso; the fleet server stores
readings durably under an idempotent `(node, record)` key; the server
acknowledges a record only after its write is committed; the gateway removes a
buffered record only after that acknowledgment.

The slice is bench-only: it runs the real `edge-gateway` and `fleet-server`
executables over loopback Zenoh (`node-sim -> edge-gateway -> fleet-server`)
and proves outage buffering, gateway restart, replay, and zero duplicate rows.
It does not expand the platform (see [Out of scope](#7-out-of-scope)).

## 1. Current state (verified at `6e7de754`)

- `crates/wire-protocol` already defines `Message::Ack(Ack { node, records })`
  under `VERSION_V2` (up to `MAX_ACK_RECORDS = 16` record IDs, golden packet
  tests; `decode()` rejects version-2 frames with `UnsupportedVersion`,
  `decode_v2()` decodes them). No wire-protocol change is needed for M1.
- `apps/node-sim` gives each record a 16-byte ID: an 8-byte boot prefix
  (`NIXY_RECORD_PREFIX` when set, otherwise process start time in
  microseconds) plus an 8-byte sequence starting at 1. Restarting the node with
  a pinned prefix reuses IDs; the outage check below never restarts the node.
- `apps/edge-gateway` relays raw payload bytes from `bench/nodes/telemetry` to
  `bench/gateway/telemetry` with no persistence. When no subscriber matches it
  logs once and drops samples.
- `apps/fleet-server` subscribes to `bench/gateway/telemetry`, keeps a
  128-reading `VecDeque` with an in-memory `seen` set pruned with the window,
  and has an optional `--history-file` append-only text file (reload seeds
  `seen` only from the last 128 rows). `/readings` returns the window plus
  `x-telemetry-status`; `/config` handles desired/applied configurations; the
  dashboard is served from `apps/dashboard/dist`.
- `crates/storage` is a README plus an empty `src/lib.rs`; it is not a
  workspace member.
- `bench/check.sh` asserts the first two readings exactly,
  `bench/check-readiness.sh` greps `Relaying node telemetry` in the gateway
  log and expects readings once the server starts, `bench/check-config.sh`
  exercises the 200 ms cadence, and `bench/check-controller.sh` toggles the
  managed processes on ports 8081/8082/17448.

## 2. Dependency feasibility (verified in this container)

Container: Linux, `cargo`/`rustc` 1.98.1, `CARGO_HOME=/usr/local/cargo`, C
compiler at `/usr/bin/cc`, `https://index.crates.io` reachable. Probes ran in
scratch crates outside the repository (`/opt/data/cache/scratch/dep-probe*`)
and are not part of any commit.

| Crate | Release / license | Build result | Functional probe |
| --- | --- | --- | --- |
| `turso` (gateway spool) | 0.8.4 (2026-11-20), MIT; 0.9.0-pre.10 is a prerelease and is not used | `default-features = false`: built in 2m01s (dev); combined with `rusqlite` 0.44 in 2m35s; `cargo build --locked` succeeds | File DB, `INTEGER PRIMARY KEY AUTOINCREMENT`, `UNIQUE (node_id, record_id)`, `CHECK (length(...) = 16)`, `INSERT OR IGNORE` (rows affected 1 then 0), transaction commit, `DELETE ... WHERE seq IN (SELECT seq ... ORDER BY seq LIMIT n)`, `DELETE` by key, `PRAGMA user_version` read/write, close + reopen, and SIGKILL + reopen recovered 3/3 committed rows (WAL `-wal` sidecar) |
| `rusqlite` (fleet store) | 0.44.0 with `bundled` (SQLite 3.55.0), MIT, `rust-version` 1.89 | Built in the same probe crate | `journal_mode=wal`, `synchronous=FULL`, `INSERT OR IGNORE` (1 then 0), transaction commit, reopen count 1 |

Both crates need a C compiler at build time: `turso` pulls `cc` build
dependencies (`aegis`, `simsimd`) even with `default-features = false` and also
`libmimalloc-sys`/`zstd-sys` with default features; `rusqlite` `bundled`
compiles SQLite. `cc` is present in this container, in the `flake.nix` dev
shell (stdenv), and on the GitHub ubuntu/macos runners. The workspace
`unsafe_code = "forbid"` lint applies to workspace crates, not dependencies.

Fallbacks (not triggered): if `turso` stopped building or failed restart
durability, the gateway spool falls back to `rusqlite` bundled with the same
schema and state machine; if `rusqlite` could not be built, `turso` (already
verified) is the fleet-store fallback. Neither fallback is needed.

## 3. Design

### 3.1 Record identity

The durable key everywhere is the source-assigned pair
`(node_id, record_id)`, both 16-byte values from the version-1 `Telemetry`
frame. The gateway never rewrites, derives, or replaces them: no wall clock,
gateway ID, or local sequence participates in identity. The spool, the ack, and
the fleet `readings` table all use this pair, so a retry from any gateway path
deduplicates on the server without a clock.

`record_id` is the source's own ID (node-sim: boot prefix + per-boot sequence).
A node restart with a pinned prefix reuses IDs; that is a node-side identity
question for M2, not an M1 deduplication failure. The outage check never
restarts the node.

### 3.2 Gateway spool

Engine: `turso = { version = "0.8.4", default-features = false }` in
`apps/edge-gateway/Cargo.toml` (decision 7; `default-features = false` avoids
the FTS/tantivy and mimalloc extras). `Cargo.lock` is updated in the same
commit.

CLI and environment (flag wins over environment, empty values rejected,
unknown flags rejected, same parsing style as `fleet-server`):

| Flag | Environment | Default |
| --- | --- | --- |
| `--spool <path>` / `--spool=<path>` | `NIXY_SPOOL_PATH` | `nixy-gateway-spool.db` (current directory) |
| `--spool-max-rows <n>` / `--spool-max-rows=<n>` | `NIXY_SPOOL_MAX_ROWS` | `10000` |

Schema (created idempotently on open; `PRAGMA user_version = 1`; a file whose
`user_version` is greater than 1 fails startup with a clear error):

```sql
CREATE TABLE IF NOT EXISTS spool (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id         BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id       BLOB    NOT NULL CHECK (length(record_id) = 16),
    payload         BLOB    NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    committed_at_ms INTEGER NOT NULL,
    UNIQUE (node_id, record_id)
);
```

- `node_id`, `record_id`: decoded from the version-1 `Telemetry` frame.
- `payload`: the exact bytes received on `bench/nodes/telemetry`, including
  the version byte. Replay sends these bytes unchanged; the gateway never
  re-encodes a stored record.
- `received_at_ms`: gateway UTC wall clock in milliseconds since the Unix
  epoch, taken when the sample arrives.
- `committed_at_ms`: same clock, taken just before the insert commits. Both
  timestamps are gateway-local diagnostics and are not sent on the wire.
- `seq`: insertion order and eviction order. `UNIQUE (node_id, record_id)`
  makes `INSERT OR IGNORE` idempotent: a duplicate sample keeps the original
  row, payload, and timestamps (rows affected 0) and is logged as ignored.

Limits and eviction: a row cap (`--spool-max-rows`, default 10,000). Before a
new row is inserted, in the same transaction, if `COUNT(*) >= max_rows` the
gateway deletes the oldest rows by `seq`
(`DELETE FROM spool WHERE seq IN (SELECT seq FROM spool ORDER BY seq LIMIT n)`)
and logs each evicted `(node_id, record_id)`. A duplicate insert does not
evict. Eviction is the only path that drops a record without an ack; it is
always logged. At bench payload size 10,000 rows is roughly 1.5 MB. A byte cap
and vacuum/compaction policy are deferred to the M2 capacity work; the row cap
bounds the file for this slice.

### 3.3 Gateway state machine

Each received record moves through these states; only `Pending` is persisted:

1. **Received** — a version-1 frame arrives on `bench/nodes/telemetry` and
   decodes as `Message::Telemetry(reading)`. Invalid frames are logged and
   dropped, never spooled.
2. **Pending (committed)** — one transaction inserts the row (and evicts the
   oldest rows if full). Only after `commit` returns does the gateway log
   `Spooled ...` and consider the record durable. A duplicate sample stays
   `Pending` with its original row.
3. **In flight** (memory only) — the gateway takes the pending row with the
   lowest `seq`, sends its stored `payload` as a Zenoh `get` query on
   `bench/gateway/telemetry` with a 2 s timeout, and waits for the reply. At
   most one query is in flight in M1; per-node order is preserved.
4. **Acked → deleted** — the reply decodes with `decode_v2()` as
   `Message::Ack(ack)` with `ack.node == row.node_id` and `ack.records`
   containing `row.record_id`. The gateway deletes the row by
   `(node_id, record_id)` in a transaction, logs `Acked ...`, resets the retry
   backoff, and immediately tries the next pending row (drain).
5. **Retry** — timeout, zero replies, transport error, `reply_err`, malformed
   reply, wrong node, or an ack without this record leaves the row `Pending`.
   Backoff is 500 ms, 1 s, 2 s, 4 s, then 5 s capped, logged at most once per
   second as `Uplink unavailable ...`. Any successful ack resets the backoff.
6. **Crash / restart** — on startup every row in the spool is `Pending`
   (in-flight state is never persisted) and the gateway resumes from the
   lowest `seq`. A row is never deleted before an ack is decoded; a lost ack
   after a committed server write is therefore retried and deduplicated by the
   server.
7. **Evicted** — when the spool is at `max_rows` and a new record commits, the
   oldest rows by `seq` are deleted in the same transaction (ring-buffer
   semantics) and logged.

An ack for a row that is no longer present is ignored. The gateway does not
acknowledge anything to the node; the node has no spool in M1.

Implementation shape: one task owns the Turso database and connection and runs
a `tokio::select!` over node samples and a retry/drain timer, so the connection
is never shared across tasks and collection continues while the uplink is
down.

### 3.4 Fleet storage

Choice: **SQLite 3 (3.55.0, bundled) through `rusqlite` 0.44.0**, owned by a
promoted `crates/storage` workspace member. Rationale:

- Mature, well-understood embedded SQL with WAL, fsync-at-commit, and
  `UNIQUE` constraints for idempotent inserts; `crates/storage` already states
  its purpose as cloud database access and versioned SQL migrations.
- The loopback bench and Ubuntu deployment must run without a database service
  for this slice; bundled SQLite needs no system library.
- Decision 7 kept Turso as the gateway spool choice and left fleet storage
  open; this plan decides it. Betting the fleet database on the same 0.x
  engine is not required, and the store sits behind `crates/storage` so a
  PostgreSQL backend can replace it later if the Ubuntu deployment needs a
  server database.

`crates/storage` API (documented, workspace lints apply):

- `Storage::open(path) -> Result<Storage, StorageError>` — opens or creates
  the file (parent directory must exist), sets `journal_mode=WAL`,
  `synchronous=FULL`, `busy_timeout=5000`, `foreign_keys=ON`, and applies
  pending migrations. Errors name the path.
- `Storage::ingest(&mut self, reading: Reading, received_at_ms: i64) -> Result<IngestOutcome, StorageError>`
  with `IngestOutcome { Inserted, Duplicate }`. One autocommit statement:
  `INSERT INTO readings (...) VALUES (...) ON CONFLICT(node_id, record_id) DO NOTHING`;
  rows affected 1 is `Inserted`, 0 is `Duplicate`. With `synchronous=FULL` the
  commit is durable before `Ok` returns.
- `Storage::recent(&self, limit: usize) -> Result<Vec<Reading>, StorageError>` —
  the most recent `limit` readings in ascending insertion order (same order
  `/readings` serves today).
- `Storage::count(&self) -> Result<u64, StorageError>` and
  `Storage::schema_version(&self) -> Result<u32, StorageError>`.

Migration `crates/storage/migrations/0001_readings.sql`:

```sql
CREATE TABLE readings (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id             BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id           BLOB    NOT NULL CHECK (length(record_id) = 16),
    temperature_centi_c INTEGER NOT NULL,
    received_at_ms      INTEGER NOT NULL,
    UNIQUE (node_id, record_id)
);

CREATE INDEX readings_received_at ON readings (received_at_ms);
```

Migration runner: an ordered list of `(name, sql)` entries loaded with
`include_str!`; `PRAGMA user_version` holds the applied count. Each pending
migration runs in one transaction and then sets `user_version` to its 1-based
index. A file with a newer `user_version` than this binary knows fails with a
clear error. `received_at_ms` is the server's UTC wall clock at commit; the
dashboard's freshness still comes from the in-memory `Instant` of the last
accepted new reading.

Fleet-server integration:

- `--db <path>` / `--db=<path>` / `NIXY_DB_PATH` selects the SQLite store;
  when unset the server keeps today's in-memory 128-reading window (dashboard
  quickstart and existing checks stay lightweight). The server holds
  `Arc<std::sync::Mutex<Storage>>` and calls it through
  `tokio::task::spawn_blocking`.
- `history_store.rs`, `--history-file`, and `NIXY_HISTORY_PATH` are removed;
  the file store's own module comment says it is a placeholder for the fleet
  database.
- `last_received` is refreshed only when `ingest` returns `Inserted`; a
  duplicate (lost-ack retry) is acknowledged but never counts as a new reading,
  preserving the decision-4 freshness rule.
- `/readings` keeps its JSON shape (array of `Reading`), `Cache-Control:
  no-store`, and `x-telemetry-status` (`waiting`/`live`/`stale` at 5 s).
- The dashboard polls `/readings` unchanged; only its footer copy changes from
  "readings in server memory" to "readings in recent history".

### 3.5 Acknowledgment contract (gateway <-> server)

The uplink stays Zenoh (decision 2 keeps HTTP for the dashboard/operator API),
so the acknowledgment is a Zenoh query/reply on the existing key
`bench/gateway/telemetry`:

- **Gateway request:** `session.get("bench/gateway/telemetry")` with the stored
  version-1 telemetry frame as payload and a 2 s timeout. One record per
  query in M1 (`AckRecords` can carry up to 16 IDs; batching is a later
  optimization and needs no wire change).
- **Server queryable:** `session.declare_queryable("bench/gateway/telemetry")`.
  For each query: decode the payload with `decode()` and require
  `Message::Telemetry(reading)` (otherwise `query.reply_err(b"invalid telemetry")`);
  commit through `Storage::ingest` (storage failure replies
  `query.reply_err(b"storage error")` and never acknowledges); after `ingest`
  returns `Ok`, reply with `encode(&Message::Ack(Ack { node: reading.node, records: [reading.record] }))`
  on the same key. A `Duplicate` outcome still replies with the ack because
  the record is durably stored.
- **Gateway handling:** decode the reply with `decode_v2()`, require
  `Message::Ack`, check `node` and that `records` contains the record ID, then
  delete the spool row. Anything else leaves the row pending and retries.
- **Bench-only fault injection:** `--drop-first-ack` on `fleet-server` skips
  the reply for the first committed query after startup and logs
  `Bench fault: dropped ack ...`. It is off by default and exists so
  `bench/check-replay.sh` can prove idempotent retry after a committed write
  whose acknowledgment was lost.

Server log lines used by checks: `Committed node=<32 hex> record=<32 hex>
outcome=new|duplicate` after each successful ingest, and the bench fault line
above.

Why not HTTP for ingest: decision 2 fixes Zenoh on both traffic legs and HTTP
for the Leptos dashboard; query/reply provides per-record acknowledgment on
the same transport without a second server listener, and the HTTP API stays
loopback-only.

### 3.6 Wire protocol and compatibility

- No wire-protocol change. Telemetry stays version 1 and is replayed
  byte-for-byte from the spool. The acknowledgment uses the existing version-2
  `Message::Ack`; version-1 decoders keep rejecting version-2 frames by design.
- `node-sim` is unchanged. The dashboard is unchanged apart from one footer
  string. The config path (`bench/nodes/config`, `bench/nodes/config-applied`)
  is unchanged.
- The gateway-to-server leg changes from pub/sub (`put`/subscriber) to
  query/reply (`get`/queryable) on the same key. During M1-2 and M1-3 the
  server keeps its existing pub/sub subscriber so an old gateway still
  delivers (without acks) and every intermediate `main` stays green; M1-4
  removes that legacy subscriber once the gateway uses query/reply. Gateway
  and server still ship the switch in the same slice; mixed old/new binaries
  are not a supported deployment.
- The gateway's startup log keeps the substring `Relaying node telemetry`
  (now followed by the spool path and limits) so
  `bench/check-readiness.sh` keeps matching it.

### 3.7 Gateway log lines used by `bench/check-replay.sh`

- Startup: `Relaying node telemetry through durable spool <path> (max_rows=N, pending=M)`.
- Commit: `Spooled node=<32 hex> record=<32 hex>`; duplicate:
  `Duplicate node=<32 hex> record=<32 hex> ignored`.
- Ack/delete: `Acked node=<32 hex> record=<32 hex> pending=<M>`.
- Uplink failure (at most once per second):
  `Uplink unavailable for node=<32 hex> record=<32 hex>; retrying in <ms> ms (pending=<M>)`.
- Eviction: `Evicted oldest node=<32 hex> record=<32 hex> (spool max_rows=N)`.

## 4. Outage and replay verification

`bench/check-replay.sh` is the automated procedure; it uses only bash, curl,
grep, sed, sort, uniq, and comm (no python dependency in the nix dev shell).

Setup: run from the repo root with one bench per machine (router port 17447).
`bench/lib.sh` provides a fresh temp directory (`$logs`) and cleanup.

1. `cargo build --locked --bins`; `bin_dir` as in the other checks.
2. Start `edge-gateway` with `--spool "$logs/spool.db"` (`bench/gateway.json5`).
   Start `fleet-server` with `--db "$logs/fleet.db"` (`bench/client.json5`,
   `127.0.0.1:0`), wait for `Fleet HTTP API listening on`, sleep 0.5 s. Start
   `node-sim` with `NIXY_RECORD_PREFIX=0` and `NIXY_INTERVAL_MS=250`.
3. Wait until `GET /readings` returns at least 3 records with
   `x-telemetry-status: live`. Count `Spooled` lines in the first gateway log:
   `N1`.
4. **Cut the upstream path while collection continues.** Kill the fleet server
   (`kill -9`; in the manual bench stop the `fleet-server` process). The
   node-to-gateway leg stays up because the gateway hosts the bench router in
   `bench/gateway.json5`, and in the managed bench the controller owns the
   router. Wait (timeout 10 s) until the first gateway log has at least three
   more `Spooled` lines than `N1`, proving records kept committing to the
   spool with no server reachable.
5. **Restart the gateway.** Kill the gateway with `kill -9` (abrupt crash, not
   a clean close); wait 0.5 s; start the gateway again with the same
   `--spool "$logs/spool.db"` into a second log file. The server is still
   down, so the restarted gateway cannot deliver yet.
6. **Restore upstream.** Start `fleet-server` with the same
   `--db "$logs/fleet.db"` and `--drop-first-ack`. The gateway replays pending
   rows oldest-first; the first replayed row is committed, its ack is dropped,
   the gateway times out (2 s) and retries, the server sees a duplicate,
   acknowledges, and the gateway deletes the row.
7. Wait (timeout 30 s) until `GET /readings` reports `x-telemetry-status: live`
   and its record count equals the total `Spooled` lines across both gateway
   logs (fail with a clear message if the count exceeds the 128-reading window,
   which would mean the test timing changed).
8. Assertions:
   - The `Spooled` record IDs from both gateway logs are all distinct and at
     least 8 in total.
   - `/readings` has exactly as many records as there are `Spooled` lines, and
     `grep -o '"record":\[[0-9,]*\]' | sort | uniq -d` is empty: zero duplicate
     rows.
   - Every `Spooled` record has an `Acked` line in the gateway logs; the
     server log has `outcome=new` for every record and `outcome=duplicate`
     only for the faulted record (at least once).
   - The server log has exactly one `Bench fault: dropped ack`; the restarted
     gateway log shows `Uplink unavailable` for that record and then `Acked`
     for it.
   - At least three records were committed between the server kill and the
     gateway kill (outage window non-empty), and all of them are in
     `/readings`.
   - `GET /` serves `<title>Nixy Edge Dashboard</title>` (the dashboard reads
     the same `/readings` API and shows the replayed readings).
   - Prints `Replay bench passed: N records committed, M during outage, 0 duplicates, 1 lost-ack retry`.

Manual reproduction (added to `docs/development.md` in M1-5): run the three
manual-bench terminals with `--spool /tmp/nixy-spool.db` and
`--db /tmp/nixy-fleet.db`; stop `fleet-server`; watch the gateway log show
pending rows growing; kill and restart the gateway; start `fleet-server`; check
`curl --fail http://127.0.0.1:8080/readings` and the dashboard at
`http://127.0.0.1:8080/`.

The loopback bench cuts the uplink by stopping the server process. A real
network cut (interface down, firewall) and Pi restart durability remain
hardware validation for M2; the container probe and this check cover the
software path only.

## 5. Milestone breakdown

Each card is one 20-30 minute run, chained with `--parent` so it starts only
after the previous card is done. Every card keeps `main` green and updates
`Cargo.lock` in the same commit when a dependency is added.

### M1-1 — `crates/storage`: SQLite reading store and migrations

- Outcome: `crates/storage` becomes a workspace member with the schema, the
  migration runner, and the idempotent `ingest` API from §3.4.
- Files: `Cargo.toml` (workspace member), `Cargo.lock`,
  `crates/storage/Cargo.toml`, `crates/storage/src/lib.rs`,
  `crates/storage/migrations/0001_readings.sql`, `crates/storage/README.md`.
- Acceptance: `Storage::open` creates or reopens the file and applies
  migration 0001 idempotently; `ingest` returns `Inserted` then `Duplicate`
  for the same `(node, record)` and leaves one row; `recent` returns readings
  in ascending insertion order; data survives close and reopen; errors name
  the path; a newer `user_version` fails cleanly; `missing_docs` and
  `unsafe_code = "forbid"` satisfied; unit tests cover all of the above.
- Commands: `cargo test --locked -p storage`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`, `cargo build --locked`.

### M1-2 — `fleet-server`: queryable ingest, ack after commit, SQLite-backed `/readings`

- Outcome: the server declares the `bench/gateway/telemetry` queryable, commits
  each version-1 reading through `crates/storage` (or the in-memory window when
  `--db` is unset), and replies with the version-2 `Ack` only after commit.
  `--db`/`NIXY_DB_PATH` added; `history_store.rs`, `--history-file`,
  `NIXY_HISTORY_PATH` removed; `--drop-first-ack` bench flag added; the legacy
  pub/sub subscriber stays for this card and M1-3. `/readings` and `/config`
  contracts unchanged; dashboard footer copy updated.
- Files: `apps/fleet-server/Cargo.toml`, `apps/fleet-server/src/main.rs`
  (delete `src/history_store.rs`), `apps/fleet-server/README.md`,
  `apps/dashboard/src/main.rs`, `Cargo.lock`.
- Acceptance: unit tests cover config parsing (`--db` flag/env/precedence,
  unknown flag), ack encoding and commit-before-ack ordering (handler-level
  test with the storage crate), duplicate ack without freshness refresh, and
  `--drop-first-ack`; `/readings` JSON and headers unchanged; `--db` restart
  keeps readings and `--db` unset keeps the in-memory window.
- Commands: `cargo test --locked -p fleet-server`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `(cd apps/dashboard && trunk build --locked)`, `bash bench/check.sh --dashboard`,
  `bash bench/check-config.sh`.

### M1-3 — `edge-gateway`: Turso spool, commit -> send -> ack -> delete, bench paths

- Outcome: `edge-gateway` spools every valid node frame in Turso per §3.2,
  runs the §3.3 state machine over a Zenoh `get` with timeout, retries with
  backoff, deletes only on a matching version-2 ack, and enforces the
  oldest-first row cap. `bench/check.sh`, `check-readiness.sh`, and
  `check-config.sh` pass fresh `--spool`/`--db` paths (temp dirs) so runs stay
  isolated; `bench-controller` gives its managed gateway and server a per-run
  temp directory for `--spool` and `--db` (same paths across restarts within a
  run); the gateway startup line keeps `Relaying node telemetry`;
  `/nixy-gateway-spool.db*` is ignored so a manual run does not dirty the tree.
- Files: `apps/edge-gateway/Cargo.toml`, `apps/edge-gateway/src/main.rs`,
  `apps/edge-gateway/src/spool.rs`, `apps/edge-gateway/README.md`,
  `apps/bench-controller/src/main.rs`, `bench/check.sh`,
  `bench/check-readiness.sh`, `bench/check-config.sh`, `.gitignore`,
  `Cargo.lock`.
- Acceptance: spool unit tests (commit, duplicate keeps original row and
  timestamps, oldest-first pending order, delete by key, eviction oldest-first
  and bounded length, reopen persistence, newer schema version rejected);
  state-machine tests (ack deletes, wrong node or missing record keeps the
  row, timeout/error reply keeps and retries, ack for unknown row ignored);
  `bash bench/check.sh --dashboard`, `bash bench/check-config.sh`,
  `bash bench/check-readiness.sh`, `bash bench/check-controller.sh` pass and
  leave no spool or database file in the repository root;
  `cargo test --workspace --locked` passes.
- Commands: `cargo test --locked -p edge-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check.sh --dashboard`, `bash bench/check-config.sh`,
  `bash bench/check-readiness.sh`, `bash bench/check-controller.sh`.

### M1-4 — remove legacy subscriber; document the new bench flags

- Outcome: `fleet-server` drops the pub/sub subscriber on
  `bench/gateway/telemetry` (the queryable is the only ingest path);
  `docs/development.md` and the fleet-server README describe `--spool`/`--db`,
  the queryable ack contract, and the managed bench temp paths.
- Files: `apps/fleet-server/src/main.rs`, `apps/fleet-server/README.md`,
  `docs/development.md`.
- Acceptance: no subscriber on `bench/gateway/telemetry` remains in
  `apps/fleet-server/src/main.rs`; `bash bench/check.sh --dashboard`,
  `bash bench/check-config.sh`, `bash bench/check-readiness.sh`,
  `bash bench/check-controller.sh` pass; `cargo test --workspace --locked`
  passes.
- Commands: `cargo test --workspace --locked`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-controller.sh`.

### M1-5 — `bench/check-replay.sh`: outage, restart, replay, lost-ack retry

- Outcome: the §4 script exists and runs in CI; `docs/development.md`
  documents the manual procedure; `.github/workflows/ci.yml` runs
  `bash bench/check-replay.sh` after `bash bench/check-controller.sh`.
- Files: `bench/check-replay.sh`, `.github/workflows/ci.yml`,
  `docs/development.md`, `bench/lib.sh` (only if a helper is needed).
- Acceptance: `bash bench/check-replay.sh` passes and prints the summary line;
  `bash -n bench/check-replay.sh` clean; the script fails if a duplicate row,
  a missing spooled record, an empty outage window, or a missing lost-ack retry
  is detected (verify by temporarily breaking one assertion locally, then
  restore).
- Commands: `bash bench/check-replay.sh`,
  `bash bench/check.sh --dashboard`, `bash bench/check-controller.sh`.

Companion card (agent_tracker, parent M1-5): add
`"bench-replay|bash bench/check-replay.sh"` to `helpers/scripts/ci_local.sh`
so local CI parity mirrors the new `ci.yml` step; verify with `bash -n` and
`/opt/dev-venv/bin/python -m pytest helpers/scripts/tests -q`.

## 6. Out of scope

- Model training, inference, and analytics (M5).
- Signed OTA and firmware/Pi updates (M4).
- Physical Pi validation, hardware runs, network-level outage injection, and
  Pi restart durability measurements (M2). The container probes and loopback
  bench prove the software path only.
- Node-side persistence or deduplicating a node that restarts with a reused
  record prefix (M2).
- Remote configuration changes beyond the existing `/config` check, dashboard
  commands, authorization, and uplink authentication or encryption.
- A PostgreSQL fleet backend, spool byte-size cap/compaction, and batched acks
  beyond the existing 16-record `AckRecords` capacity.
- `third_party/labwired/` changes and deployment/provisioning definitions
  under `hosts/`.

## 7. Risks and follow-ups

- `turso` is a 0.x engine; the spool is isolated in `spool.rs` behind a small
  commit/pending/delete API so the verified `rusqlite` fallback is a driver
  swap. Pi restart durability still needs the M2 hardware check.
- Each ingest fsyncs (gateway spool commit and server commit). The 250 ms and
  200 ms bench cadences are far below what a local fsync allows; if a slower
  Pi disk cannot keep up, batching up to 16 records per ack is the first lever
  and needs no wire change.
- `/readings` still serves the last 128 readings; `bench/check-replay.sh`
  keeps its total below that window and fails clearly if it does not.
- `crates/storage` exposes a synchronous SQLite API used through
  `spawn_blocking`; a future PostgreSQL backend can keep the same `ingest` /
  `recent` contract.
