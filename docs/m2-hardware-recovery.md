# M2 hardware and offline recovery: UART field link, firmware node, and capacity limits

Status: **active plan for the M2 hardware and offline recovery slice** · Last checked: 2026-12-27

This document fixes the next milestone from
[`docs/architecture.md` §Milestones](architecture.md#milestones) and the
deferred items listed in
[M1 durable replay](m1-durable-replay.md#6-out-of-scope). It serves the owner
goal in **company roadmap Phase 4** (Hardware Track A — CAN bus and telemetry
edge collector: local ring-buffering, local decoding, and batch/stream upload)
and the **M2 outcome** in [architecture](architecture.md#milestones): exercise
the Pi as a source, add the NUCLEO-F103RB/BME280 telemetry node, prove one
additional field link with a real device, test field-link loss separately from
uplink loss, plus reboot, capacity limits, and recovery, and decide whether
nodes retain readings with neither gateway available.

That roadmap is background only: the built stack replaces its component choices
([decision 16](decisions.md#16-the-built-stack-replaces-older-roadmaps)).

The slice splits in two:

- **Container-verifiable (M2-1 .. M2-12):** firmware periodic reporting and
  UART protocol behaviour in LabWired, the gateway UART field-link adapter,
  field-link loss versus uplink loss on loopback FIFOs, node-restart and
  reused-record-prefix idempotency, spool byte cap/compaction/eviction under
  load, recovery after abrupt process restarts, and the 16-record batching
  lever. All of it runs with `cargo` and `bash` in this container.
- **Hardware-gated (M2-13 .. M2-16):** the Raspberry Pi as gateway and source,
  a real NUCLEO-F103RB/BME280 node over UART, and one additional physical
  field link (recommended: an RS-485 Modbus RTU sensor). These need hardware
  the owner must attach; their procedures and evidence are in
  [§6](#6-physical-hardware-validation-hardware-gated).

Simulation results (LabWired, loopback benches) and physical measurements stay
separate, per [`AGENTS.md`](../AGENTS.md): simulated checks never qualify
hardware, and physical evidence is recorded only in the hardware sections of
`hosts/*/README.md` and `firmware/stm32-node/README.md`.

## 1. Current state (verified at `0bee89c4`)

- **M1 is merged.** `crates/storage` is a workspace member with SQLite
  migrations and idempotent `ingest` (PR #20); `fleet-server` commits through
  it and replies with a version-2 `Ack` only after commit, with `--db` and
  `--drop-first-ack` (PR #21); `edge-gateway` spools every valid version-1
  `Telemetry` frame in embedded Turso, sends oldest-first over a Zenoh `get`,
  and deletes a row only after decoding a matching v2 `Ack` (PR #22); the
  legacy pub/sub subscriber is removed and the bench flags documented (PR
  #23); `bench/check-replay.sh` proves outage buffering, abrupt gateway
  restart, replay, and lost-ack retry, and runs in CI (PR #24).
- **Gateway spool today:** `apps/edge-gateway/src/spool.rs` has
  `SCHEMA_VERSION = 1`, `UNIQUE (node_id, record_id)`, `INSERT OR IGNORE`, a
  `--spool-max-rows` cap (default 10,000) with oldest-first eviction in the
  same transaction, and no byte cap or compaction. A telemetry frame is 35-36
  bytes (36 with a two-byte temperature varint, as in the 31.5 °C golden
  frame), so 10,000 rows is roughly 360 KB of payload and about 1.5 MB on disk.
- **Gateway uplink:** one record per Zenoh `get` query (`QUERY_TIMEOUT` 2 s,
  backoff 500 ms → 5 s). `AckRecords` already carries up to
  `MAX_ACK_RECORDS = 16` record IDs; `Message::Ack` is variant 3 under
  `VERSION_V2` (35 bytes for one record, 275 bytes for 16). Batching is not
  implemented: `handle_telemetry_query` decodes exactly one frame and
  `deliver_next` takes one pending row.
- **Node simulator:** `apps/node-sim` builds a 16-byte record ID as an 8-byte
  boot prefix (`NIXY_RECORD_PREFIX` when set, otherwise process start time in
  microseconds) plus an 8-byte sequence starting at 1. A restart with a pinned
  prefix reuses IDs; `bench/check-replay.sh` never restarts the node. Default
  restarts get a disjoint prefix.
- **Firmware:** `firmware/stm32-node/src/main.rs` is a one-shot Embassy
  blocking-HAL smoke: initialise BME280 on I2C1, read once, print
  `TELEMETRY <hex>\r\n` on USART2 TX (PA2) with node `[2; 16]` and record
  `RecordId(1)`, then `wfi`. `bench/stm32-node.test.yaml` (schema `1.2`) sets
  the modeled BME280 to 31.5 °C at start and asserts that exact 36-byte
  golden frame plus `expected_stop_reason: max_steps` (1,000,000 steps).
  `cargo xtask firmware-check` passes (2/2 checks, 0.07 s). The firmware has
  no periodic loop, no record prefix, no UART receive path, and no flash use.
- **Bench checks on `0bee89c4`:** `bench/check.sh --dashboard`,
  `check-config.sh`, `check-readiness.sh`, `check-controller.sh`, and
  `check-replay.sh` all pass; the replay check reported `Replay bench passed:
  13 records committed, 3 during outage, 0 duplicates, 1 lost-ack retry` on
  this run.
- **Hosts and docs:** `hosts/rpi/README.md` and `hosts/ubuntu/README.md` are
  planned placeholders (the Ubuntu one still says the fleet database engine is
  open). `README.md` still says storage is in memory and `AGENTS.md` still
  calls `crates/storage` a placeholder, because the M1 docs close-out card is
  queued after this one.

## 2. Container facts and feasibility (verified 2026-12-27)

| Fact | Verified result |
| --- | --- |
| Serial devices | No `/dev/ttyACM*` or `/dev/ttyUSB*` in the container; no `probe-rs`; `arm-none-eabi-gcc` 14.2.1 and the `thumbv7m-none-eabi` target are installed; `rustc`/`cargo` 1.98.1. |
| LabWired test scripts | `third_party/labwired/crates/config/src/test_script.rs` supports schema `1.2`: `stimuli` (`at_start`, `!after_cycles { cycles: N }`), `uart_injections` (`uart`, `bytes`, `trigger`), `uart_contains`, `uart_regex`, `uart_ordered`, `memory_value` (`address`, `expected_value`, optional `size`/`mask`), `expected_stop_reason`, and `stop_when_assertions_pass`. `MAX_ALLOWED_STEPS` is 50,000,000. |
| LabWired STM32 model | `bench/stm32-node.system.yaml` uses the full `stm32f103rb` chip descriptor, which models `flash_ctrl` (FPEC at `0x40022000`), `uart2` with an RX queue, `i2c1`, and `systick`. The in-tree test `third_party/labwired/crates/core/src/tests/stm32f103_flash.rs` erases and reprograms the last 1 KiB page at `0x0801_FC00`. `uart_injections` pushes bytes into a named UART's RX queue; `stimuli` updates the BME280's `temperature` input so the next I2C read reflects it. |
| UART framing | `crates/wire-protocol` is `no_std`/allocation-free with host tests, `thumbv7em-none-eabihf` and `wasm32-unknown-unknown` checks; golden telemetry frames are already asserted by both `wire-protocol` tests (35 bytes at -5 °C) and the LabWired script (36 bytes at 31.5 °C). |
| Turso compaction | A scratch integration test (removed before commit) opened a local file with `turso::Builder::new_local(path).experimental_vacuum(true).build()` (turso 0.8.4, `default-features = false`), inserted 500 rows with 200-byte payloads (110,592-byte file), deleted 495 rows, and ran `VACUUM`: the file shrank to 20,480 bytes, the 5 remaining rows were intact, and the `-wal` sidecar was 0 bytes. |
| FIFO bench transport | `mkfifo` (coreutils) is available and is used by the container field-link bench; no Python, `socat`, or serial device is required. |

## 3. Node-retention decision

**Decision: nodes do not retain readings when no gateway is reachable in M2.**
The gateway remains the durability boundary. A node that cannot reach a
gateway drops the samples generated while the field link is down; the
gateway's spool covers gateway-to-server uplink outages only. This is recorded
in [`docs/decisions.md` §12](decisions.md#12-m2-hardware-and-offline-recovery-node-retention-uart-field-link-and-spool-limits)
because it closes the open question in the M2 outcome and constrains the
field-link protocol.

Rationale:

- The [component boundaries](architecture.md#component-boundaries) and
  [decision 3](decisions.md#3-prove-persistence-and-replay-before-expanding-the-platform)
  put local buffering and replay on the Pi gateway. Company roadmap Phase 4
  also puts ring-buffering on the local collector (Pi or rugged Linux
  gateway), not on the sensor.
- The STM32F103RB has 128 KiB flash, 20 KiB RAM, no filesystem, and no
  battery-backed clock by default. A node-side journal would need a
  reserved flash region with wear handling, torn-write recovery, a retention
  cap, boot-persistent record identity, and a gateway-to-node ack/drain
  protocol so the node knows when to free space. That is a separate slice,
  not a prerequisite for the first hardware bench where the Pi gateway is
  always the node's upstream path.
- Keeping the node stateless keeps the field link to telemetry and
  configuration: `Telemetry`, `DesiredConfig`, and `AppliedConfig` stay wire
  version 1, and the version-2 `Ack` stays on the gateway-to-server Zenoh leg.
  No new Postcard message variant or wire version is needed for M2.
- The [decision 4](decisions.md#4-report-what-the-telemetry-actually-proves)
  rule still holds: losing the field link stops new input; it is not proof
  that equipment is off or safe. The bench checks keep the two failure modes
  separate.

Consequences:

- **Field-link loss drops samples.** Samples the node emits while no gateway
  reads its UART are lost. The node does not buffer, retry, or expect an
  acknowledgment.
- **Record identity must still be unique across boots.** `(node, record)` is
  the idempotency key everywhere; a node that restarts and reuses a record ID
  with a new value is treated as a duplicate and the new value is dropped.
  The firmware therefore persists an 8-byte boot prefix (high 8 bytes of the
  record ID) in the last 1 KiB flash page and resets the sequence to 1 each
  boot (§4.2). Blank flash means prefix 0, so the first-boot packet is byte
  identical to today's golden frame.
- **Revisit trigger:** a deployment profile that needs store-and-forward at
  the node (gateway-less link, or samples too valuable to drop during a
  gateway outage) reopens retention and needs a node flash queue plus a
  downlink `ACK` line kind carrying the existing v2 `Ack` (or a new versioned
  message). That is out of scope for M2.

## 4. Design

### 4.1 UART field-link framing

The field link is a byte stream, so it needs framing. M2 uses **line-delimited
ASCII hex frames**:

```text
<KIND> <hex-payload>\r\n
```

| Kind | Direction | Payload | Wire version |
| --- | --- | --- | --- |
| `TELEMETRY` | node -> gateway | `Message::Telemetry` (35-36 bytes) | v1 |
| `CONFIG` | gateway -> node | `Message::DesiredConfig` (21 bytes typical) | v1 |
| `APPLIED` | node -> gateway | `Message::AppliedConfig` (21 bytes typical) | v1 |
| `ACK` | gateway -> node (reserved) | `Message::Ack` (up to 275 bytes) | v2 |

- Encoding lives in `crates/wire-protocol` (`encode_uart_line`,
  `decode_uart_line`, `MAX_UART_LINE_BYTES = 600`) so the firmware and the
  gateway share one `no_std` implementation with host tests. Lowercase hex is
  emitted; decoding accepts either hex case. Kinds are exact uppercase.
- A line must end in `\r\n` and carry exactly one encoded message; the decoder
  rejects unknown kinds, odd-length or non-hex digits, missing `\r\n`, lines
  longer than the limit, a kind that does not match the decoded variant, and
  payloads with trailing bytes.
- `ACK` is defined now so a future retaining node does not need a new kind,
  but no M2 binary writes it; the gateway-to-server ack stays on Zenoh.
- **Why not COBS/binary framing now:** the existing firmware already emits
  `TELEMETRY <hex>\r\n` and the golden LabWired assertion depends on it;
  line framing is human-readable on a USB-serial console, resynchronises on a
  newline, and needs no new crate. At 115200 8N1 an 80-byte line takes about
  7 ms, negligible at the 1 s default cadence. A future link that needs the
  bandwidth can switch to COBS-framed binary as a field-link framing change
  without changing the Postcard payload version; the
  [blueprint alignment](architecture.md#blueprint-alignment) note is updated
  accordingly.
- **Wire-protocol versioning impact:** none to the Postcard messages. The
  telemetry/config payloads remain version 1 and `Ack` remains version 2.
  Framing is transport-specific; a line is not a new wire version.

### 4.2 Firmware: periodic reporting, config, and boot-prefix identity

`firmware/stm32-node/src/main.rs` becomes a periodic loop over the existing
Embassy blocking HAL (no executor dependency):

1. Initialise the board, SysTick delay (8 MHz HSI), USART2 full-duplex on
   PA3 (RX) and PA2 (TX) at 115200 8N1, and BME280 on I2C1 once.
2. Read the two boot-prefix slots from their flash pages (`0x0801_FC00` and
   `0x0801_F400`); choose this boot's prefix and persist the next one (§4.2.1).
3. Loop:
   - take the bytes that the USART2 receive interrupt has stored (Embassy's
     `BufferedUart`) into a line buffer until `\n`, decode a complete line with
     `decode_uart_line`; a `DesiredConfig` for node `[2; 16]` with a revision
     strictly higher than the applied revision updates the interval, sets the
     applied revision, and emits `APPLIED <hex>\r\n`; stale revisions and
     other nodes are ignored;
   - when the interval has elapsed, sample the BME280, emit
     `TELEMETRY <hex>\r\n` with `record_id(prefix, sequence)`, and increment
     the sequence;
   - sleep in 10 ms slices with interrupts enabled, so a `CONFIG` line is
     applied promptly without blocking the sensor cadence. Reading the receiver
     only once per slice would lose most of the line: the F103 holds one byte,
     and at 115200 baud the next one arrives after 87 us. LabWired queues
     injected bytes, so only a board can show the difference (M2-14).
4. Sensor errors skip that sample; invalid or overlong lines are discarded and
   the line buffer resets. The firmware never writes debug text on USART2 —
   the field link carries only protocol lines.

The `bench/stm32-node.test.yaml` script stays on schema `1.2` and is extended
to prove the protocol in the model:

- `stimuli`: temperature 31.5 °C at start, then a second value (e.g. 33.5 °C)
  `!after_cycles` so a later telemetry line must carry the new centi-degree
  value;
- `uart_injections`: a `CONFIG 010102020202020202020202020202020202010a\r\n`
  line on `uart2` at start (node `[2; 16]`, revision 1, interval 10 ms — the
  version-1 `DesiredConfig` frame is 20 bytes, so 40 hex digits);
- `assertions`: `uart_ordered` for `APPLIED <same hex>` then at least three
  `TELEMETRY` lines with records 1, 2, 3, a `uart_regex`/`uart_contains` for
  the changed temperature, `expected_stop_reason: assertions_passed`, and
  `limits.stop_when_assertions_pass: true` with a small settle window; keep
  `max_steps` well under the 50,000,000 ceiling (10 ms at 8 MHz is 80,000
  cycles per sample).

`cargo xtask firmware-check` runs the script and keeps writing `result.json`
and `uart.log` under `target/simulation-runs/`. This proves modeled periodic
reporting, config application, and record sequencing only; it does not
establish physical sensor accuracy or UART electricals.

#### 4.2.1 Boot-prefix persistence (record identity across restarts)

- **Flash layout:** two 32-byte slots, each at the start of a 1 KiB page of its
  own: `0x0801_FC00` (A) and `0x0801_F400` (B). The page between them is the
  bootloader's state in the M4 layout. Each slot holds a 20-byte record: magic `NIXYBOOT` (8 bytes ASCII), prefix `u64` little-endian
  (8 bytes), CRC-32 (IEEE, little-endian, 4 bytes) over the 16-byte
  magic+prefix.
- **Boot algorithm:** read both slots; a slot is valid when the magic matches
  and the CRC checks. `current` is the highest valid prefix (blank or both
  invalid -> 0); this boot's record prefix is `current`; `next = current + 1`.
  Write `next` into the slot that does not hold `current`, erasing its page
  (`PER`/`AR`/`STRT`) first unless the slot is blank. If neither is valid, write
  `1` into slot A. Unlock
  `KEYR` (`0x4567_0123`, `0xCDEF_89AB`), clear status flags, program 16-bit
  halfwords with `PG`, wait for completion, lock.
- **Fail closed:** after programming, read the slot back and verify magic and
  CRC. If the write or verification fails, do not emit telemetry (the node
  must not reuse an old prefix and silently collide). An erase or write that
  loses power leaves the other slot valid, because it is in another page, so the
  next boot recovers. A host test cuts the power at every step.
- **Wear:** each page is erased once per two boots (1 KiB page, ~10k erase cycles is
  the F1 datasheet order) — acceptable for a bench node, noted as a risk for
  long-lived deployments.
- **Host tests:** pure slot logic lives in `firmware/stm32-node/src/identity.rs`
  behind a `[lib]` target (`stm32_node`), so `cargo test --locked -p
  stm32-node` covers blank flash, one valid slot, two valid slots, a torn
  slot, CRC vectors, and `next` selection without a board. The MMIO flash
  sequence lives in `firmware/stm32-node/src/flash.rs` and is exercised by
  LabWired.
- **LabWired proof:** a `memory_value` assertion on `0x0801_FC08` (size 4,
  expected `1`) and `0x0801_FC00` (size 4, expected `0x5958494E`, the
  little-endian word for `NIXY`) proves the first boot programmed slot A.
  The first telemetry frame stays the current golden packet (prefix 0,
  sequence 1). Repeated-boot flash persistence is covered by the host slot
  tests and the physical two-boot check in M2-14.

### 4.3 Gateway field-link adapter

`apps/edge-gateway` gains an optional field-link transport (off by default, so
the existing Zenoh-only bench is unchanged):

| Flag | Environment | Default |
| --- | --- | --- |
| `--field-link <path>` / `--field-link=<path>` | `NIXY_FIELD_LINK` | unset: no field link |
| `--field-link-out <path>` / `--field-link-out=<path>` | `NIXY_FIELD_LINK_OUT` | the `--field-link` path (a tty is bidirectional) |

- `<path>` is a character device (`/dev/ttyUSB0`, `/dev/ttyAMA0`) on
  hardware or a FIFO in the container bench. The gateway opens it as a raw
  byte stream; baud and line settings (115200 8N1, raw, no echo) are applied
  outside the process with `stty -F <path> 115200 cs8 -cstopb -parenb raw
  -echo`, documented in `hosts/rpi/README.md`. A serial crate that owns
  termios is a follow-up, not an M2 requirement.
- **Input:** read bytes, split on `\n`, strip a trailing `\r`, decode with
  `decode_uart_line`. `Telemetry` goes through the same `Gateway::spool_frame`
  path as Zenoh samples (durable commit before forwarding, identical
  `Spooled`/`Duplicate`/`Evicted` log lines). `AppliedConfig` is published on
  `bench/nodes/config-applied` and logged `Applied config from field link
  node=<32 hex> revision=<n>`. Invalid lines are logged `Ignoring invalid
  field-link line: <error>` and dropped.
- **Output:** the gateway subscribes to `bench/nodes/config`; each valid
  `DesiredConfig` is written to the output path as `CONFIG <hex>\r\n` and
  logged `Field link config node=<32 hex> revision=<n> interval_ms=<n>`.
- **Reconnect:** open failure or EOF logs `Field link unavailable: <path>:
  <reason>; retrying in 500 ms` and retries every 500 ms; opening logs
  `Field link open <path>`. The process never exits on link loss and keeps
  draining the spool to the uplink. The startup line keeps the substring
  `Relaying node telemetry` for `bench/check-readiness.sh`.
- **Bench transport:** `bench/check-field-link.sh` creates two FIFOs
  (`mkfifo`), passes one as `--field-link` and one as `--field-link-out`, and
  drives them with a bash fixture writer/reader. This exercises framing,
  spooling, config bridging, and reconnects; it does not exercise tty termios
  or UART hardware.

### 4.4 Spool capacity: byte cap, eviction, compaction

- Add `--spool-max-bytes <n>` / `--spool-max-bytes=<n>` /
  `NIXY_SPOOL_MAX_BYTES`, default `16777216` (16 MiB), must be greater than
  zero. The existing row cap stays (`--spool-max-rows`, default 10,000).
- **Enforcement:** in the same commit transaction as the insert, after a new
  row is inserted, evict the oldest rows by `seq` until both
  `COUNT(*) <= max_rows` and `SUM(length(payload)) <= max_bytes`. A duplicate
  insert evicts nothing. If a single new payload alone exceeds `max_bytes`,
  delete it and return a rejected outcome, logging `Spool rejected node=<32
  hex> record=<32 hex>: payload <n> bytes exceeds max_bytes=<m>`; the frame
  is not stored. Each evicted row is logged with the cap that caused it:
  `Evicted oldest node=<32 hex> record=<32 hex> (spool max_rows=<n>)` or
  `(spool max_bytes=<m>)`. `max_bytes` counts payload bytes; row overhead and
  database pages are documented as extra.
- **Compaction:** enable Turso's vacuum feature on the spool database
  (`Builder::new_local(path).experimental_vacuum(true)`), verified in this
  container: 500 rows x 200-byte payload (110,592-byte file) shrank to
  20,480 bytes after deleting 495 rows and running `VACUUM`, with the 5 rows
  intact and a 0-byte WAL. `Spool::compact()` runs `VACUUM`; at startup, if
  the file length exceeds `4 * live_payload_bytes + 65536`, the gateway
  compacts and logs `Compacted spool <path> from <before> to <after> bytes`.
  Freed pages are reused between compactions, so the file is bounded by the
  historical high-water mark plus the cap. If the experimental feature fails
  its unit test on a future turso update, the fallback is the byte cap alone
  with the same documented bound.
- **Schema:** no schema change, `SCHEMA_VERSION` stays 1, existing spool
  files open unchanged.

### 4.5 Batching up to 16 records per acknowledgment

- **Transport convention, no wire change:** the gateway sends up to 16 stored
  version-1 `Telemetry` frames concatenated in one Zenoh `get` payload. Each
  frame is self-delimiting (version byte plus Postcard value); a new
  `wire_protocol::decode_prefix(bytes) -> Result<(Message, &[u8]), WireError>`
  splits one version-1 message from the front of a slice without allocating.
  The reply is the existing version-2 `Message::Ack` with one `node` and up to
  `MAX_ACK_RECORDS = 16` record IDs.
- **Gateway:** `--spool-batch-max <n>` / `--spool-batch-max=<n>` /
  `NIXY_SPOOL_BATCH_MAX`, default `1`, allowed `1..=16` (zero, values above
  16, and non-integers rejected). With `n > 1`, the gateway takes up to `n`
  lowest-`seq` pending rows **for the node of the oldest pending row** (an ack
  names one node), logs `Batch query node=<32 hex> records=<k>`, sends one
  query, and deletes every selected row whose record ID appears in a matching
  v2 ack, logging the existing `Acked node=<32 hex> record=<32 hex>
  pending=<m>` line per deleted row and `Batch ack node=<32 hex>
  records=<k> pending=<m>` once. A missing or non-matching ack leaves all
  selected rows pending; an ack listing only some records deletes only those.
  With `n == 1` behaviour and log lines are exactly M1's.
- **Fleet server:** `handle_telemetry_query` decodes 1..=16 frames with
  `decode_prefix`; rejects an empty payload, more than 16 frames, trailing
  garbage, non-`Telemetry` frames, or frames for different nodes with
  `reply_err` and no ack. It commits each reading through `Storage::ingest`
  (logging `Committed ... outcome=...` per record) and replies with one v2
  `Ack` carrying every record ID only after all commits succeed. A storage
  error replies `reply_err` and acknowledges none; a retry deduplicates the
  records already committed. `--drop-first-ack` drops the whole batch reply
  and logs `Bench fault: dropped ack node=<32 hex> records=<k>` for `k > 1`
  (the existing single-record line is unchanged for `k == 1`).
- **Compatibility:** batch default is 1, so existing checks and mixed
  binaries keep M1 behaviour. An old server rejects a multi-frame query as
  invalid and never acks it, so the gateway keeps the rows pending until the
  server is upgraded; upgrade the server before enabling `--spool-batch-max`
  above 1.

### 4.6 Failure modes kept separate

| Fault | What is cut | Gateway | Fleet server | `/readings` | Spool | Proved by |
| --- | --- | --- | --- | --- | --- | --- |
| Uplink loss | Fleet server unreachable; field link and Zenoh router up | Keeps spooling (`Spooled`); retries with backoff; drains on recovery | Down, then restarts with same `--db` | Stale, then live after replay | Grows, then drains; zero duplicate rows | `bench/check-replay.sh` (Zenoh node) and `bench/check-field-link.sh` (FIFO field link) |
| Field-link loss | Node input stops; gateway, uplink, server up | Stays up; logs field link unavailable; spools nothing new | Up | Goes stale after 5 s, resumes when the link returns | Unchanged | `bench/check-field-link.sh` phase 2 |
| Node restart, reused prefix | Node restarts and re-sends `(node, record)` IDs | Spools or logs `Duplicate`; server acks | Logs `outcome=duplicate`; keeps the first value | Row count does not grow; original values kept | Drains after acks | `bench/check-restart.sh` |
| Node restart, new prefix | Node restarts with a fresh boot prefix | Spools new IDs | `outcome=new` | Grows with new records | Drains | `bench/check-restart.sh` |
| Full process reboot | Gateway, server, node killed abruptly and restarted with the same spool/db | Startup line reports `pending`; replays oldest-first | Keeps committed rows | Previous rows still served, new rows live, no duplicates | Survives and drains | `bench/check-restart.sh` |
| Capacity limit | Spool caps exceeded while uplink is down | Evicts oldest, logs each eviction, keeps newest within caps | Commits what replays | Newest capped records present, evicted ones absent | Bounded; startup compacts if wasteful | `bench/check-capacity.sh` |

## 5. Verification in this container

The container checks are bash scripts in `bench/` using the shared helpers in
`bench/lib.sh` (fresh `mktemp -d`, no Python, no serial devices; portable
`wc -c` instead of GNU `stat`). Each script prints one summary line and fails
loudly on a missing record, duplicate row, unexpected spool size, or missing
log line.

- `cargo xtask firmware-check` — LabWired script `bench/stm32-node.test.yaml`
  (after M2-2/M2-3): periodic telemetry, config apply, `APPLIED`, changed
  temperature, flash boot-prefix slot. Artifacts under
  `target/simulation-runs/firmware-check-*`.
- `bash bench/check-field-link.sh` (new, M2-5) — two FIFOs; fixture node sends
  three `TELEMETRY` lines; `POST /config` produces the exact `CONFIG` line on
  the output FIFO; the fixture replies `APPLIED` and `/config` shows it;
  closing the writer makes `/readings` stale while the gateway stays alive;
  reopening resumes; stopping the fleet server while the fixture keeps
  writing spools records that replay exactly once when the server restarts.
- `bash bench/check-capacity.sh` (new, M2-7) — small caps
  (`--spool-max-bytes 288`, eight 36-byte frames, and a row-cap variant);
  server stopped while the node publishes; eviction lines appear; the
  restarted gateway reports `pending=8` (or 4 for the row cap); after the
  server returns `/readings` holds only the newest capped records, zero
  duplicates, and the spool file size stays bounded.
- `bash bench/check-batch.sh` (new, M2-10) — `--spool-batch-max 16`; server
  stopped until at least 20 records spool, then restarted with
  `--drop-first-ack`; the gateway log shows a `Batch query` and `Batch ack`
  with `records >= 2`; the faulted batch is retried and deduplicated; every
  spooled record is in `/readings` once.
- `bash bench/check-restart.sh` (new, M2-11) — node-sim restarted with the
  same `NIXY_RECORD_PREFIX=0`: new records with reused IDs are acknowledged as
  duplicates and do not add rows or overwrite values; restart with a fresh
  prefix adds new records; killing and restarting gateway, server, and node
  with the same spool/db keeps committed rows, replays pending ones once, and
  serves new records live.
- Existing checks stay green: `bash bench/check.sh --dashboard`,
  `bash bench/check-config.sh`, `bash bench/check-readiness.sh`,
  `bash bench/check-controller.sh`, `bash bench/check-replay.sh`, plus
  `cargo test --workspace --locked`, `cargo clippy --workspace --locked
  --all-targets -- -D warnings`, `cargo fmt --all --check`, and the
  cross-target checks in `.github/workflows/ci.yml`.

The new bench scripts are added to `.github/workflows/ci.yml` in their own
cards and to `helpers/scripts/ci_local.sh` in the task tracker through a
companion card, mirroring the M1 pattern.

## 6. Physical hardware validation (hardware-gated)

These steps need hardware the owner must attach. They are not runnable in this
container (no serial devices, no probe-rs). Record every physical run in the
hardware section of the named host or firmware README with the date, commit
SHA, exact hardware revisions/serials, commands, measured values, and log
excerpts. Keep those sections clearly labelled as physical measurements and do
not mix them into the LabWired or loopback results above.

### 6.1 Raspberry Pi as gateway and source, and Pi reboot durability (M2-13)

**Exact hardware needed:** a Raspberry Pi (bench Pi, 64-bit; Pi 4 or Pi 5
recommended), power supply, microSD/SSD with a 64-bit OS and the pinned Rust
1.98.1 toolchain (or a cross-built binary), Ethernet or Wi-Fi link, a second
host for the fleet server (Ubuntu laptop/VM), and for the NUCLEO run a USB-TTL
3.3 V serial adapter or the Pi's UART pins.

**Procedure:**

1. Build `edge-gateway` on the Pi (or cross-compile `aarch64-unknown-linux-gnu`)
   and `fleet-server` on the Ubuntu host with `cargo build --locked --release`.
   Add `hosts/rpi/gateway.json5` (Zenoh router listening on the LAN endpoint)
   and a client config for the Ubuntu host connecting to `tcp/<pi-ip>:<port>`;
   the bundled `bench/*.json5` configs bind loopback and are local-only.
   `fleet-server` keeps its HTTP API on loopback (`127.0.0.1:8080`); reach the
   dashboard locally on the Ubuntu host or through an SSH tunnel.
2. Start `fleet-server --db /path/fleet.db` on Ubuntu and `edge-gateway
   --spool /path/spool.db` on the Pi.
3. **Pi as source:** run `node-sim` on the Pi with a distinct `NIXY_NODE_ID`
   and `NIXY_INTERVAL_MS=1000` against the Pi's local gateway; confirm
   readings with that node ID reach `/readings` and the dashboard.
4. **Uplink loss:** stop the fleet server (or cut the Pi's uplink with a
   firewall rule or unplugging Ethernet) while the Pi source keeps
   publishing; confirm `Spooled` grows and `Uplink unavailable` appears.
5. **Pi reboot durability:** `kill -9` the gateway, `sudo reboot` the Pi,
   restart the gateway with the same `--spool`; the startup line must report
   the expected `pending=N`. Restore the fleet server and confirm every
   spooled record reaches `/readings` exactly once.
6. Record in `hosts/rpi/README.md` (physical validation section) and
   `hosts/ubuntu/README.md`: Pi model/OS/kernel/filesystem, toolchain and
   commit SHA, spool path, `pending` before and after reboot, record counts,
   wall-clock replay time, spool and database file sizes, and whether the
   gateway started as a service after reboot.

### 6.2 Real NUCLEO-F103RB + BME280 node over UART (M2-14)

**Exact hardware needed:** NUCLEO-F103RB board (STM32F103RBT6), Adafruit
BME280 breakout (PID 2652, I2C address `0x77`), jumper wires for the wiring
table in the [LabWired NUCLEO-F103RB/BME280 example](../third_party/labwired/examples/nucleo-f103rb-bme280/README.md)
(VIN -> 3V3, GND -> GND, SCL -> PB8/D15, SDA -> PB9/D14, SDO left at the
breakout default), USB cable for ST-LINK power/VCP, a 3.3 V USB-TTL serial
adapter (or the Pi's UART GPIO14/15 with the serial console disabled),
`probe-rs` on the flashing host (not installed in this container), and a
reference thermometer for a sanity comparison.

**Procedure:**

1. Wire the BME280; flash the firmware with `probe-rs` (`probe-rs download` or
   `probe-rs run` against `target/thumbv7m-none-eabi/release/stm32-node`,
   built with `cargo build --locked -p stm32-node --features firmware
   --target thumbv7m-none-eabi --release`). Record the probe-rs version and
   the ELF SHA-256.
2. Connect USART2 PA2 (TX) to the adapter RX / Pi RX (GPIO15), PA3 (RX) to
   the adapter TX / Pi TX (GPIO14), and common GND. On the Pi run `stty -F
   /dev/ttyUSB0 115200 cs8 -cstopb -parenb raw -echo` (or `/dev/ttyAMA0`) and
   start the gateway with `--field-link <port>`.
3. Confirm `Spooled`/`Committed`/`/readings` show node `[2; 16]` telemetry at
   the default 1000 ms cadence with boot-prefix + sequence record IDs; compare
   the reported temperature with the reference thermometer and record both
   values (note the BME280's datasheet accuracy).
4. `POST /config` a new interval (for example 500 ms) and a higher revision:
   the node emits `APPLIED`, `/config` reports it, and the measured cadence
   changes; a stale revision is ignored.
5. **Field-link loss:** unplug the UART jumper or adapter. The gateway logs
   the field link unavailable, `/readings` goes stale after 5 s, the gateway
   stays up and the spool does not grow. Reconnect: readings resume live with
   no duplicates.
6. **Uplink loss:** cut the Pi's network link while the node keeps reporting;
   the gateway spools, and after restoring the link the records replay with
   zero duplicates.
7. **Node reboot:** reset or power-cycle the node; confirm a new boot prefix
   (record IDs disjoint from the previous boot, no duplicate/ignored lines),
   then reboot the Pi with the node attached and confirm the spool survives
   and the node resumes.
8. Record in `firmware/stm32-node/README.md` (physical validation section) and
   `hosts/rpi/README.md`: board and breakout identifiers, wiring, firmware
   commit and ELF hash, probe-rs version, port and baud, measured cadence over
   at least 60 samples, temperature versus reference, exact log excerpts for
   config, link loss, reboot, and any UART errors or retries.

### 6.3 Additional field link: RS-485 Modbus RTU sensor (M2-15, M2-16)

**Exact hardware needed:** a USB-to-RS485 adapter (for example a Waveshare
USB TO RS485 dongle or any FT232R/CH343 USB-RS485 adapter), one Modbus RTU
temperature/humidity sensor (for example a Waveshare RS485 Modbus RTU
temperature and humidity transmitter, 9600 8N1, 12-24 V DC), a 12 V DC supply,
twisted-pair wiring with a 120 ohm termination if the run is long, and the
Pi gateway from M2-13. Any Modbus RTU sensor is acceptable if its exact model,
datasheet register map, and captured request/response frames are recorded.

**Procedure:**

1. Wire A/B/GND from the sensor to the adapter, connect the adapter to the
   Pi, and capture the raw request/response frames at 9600 8N1 (`stty -F
   /dev/ttyUSB0 9600 cs8 -cstopb -parenb raw -echo` plus a short raw read or
   the vendor tool). Save non-sensitive captured frames as fixtures under
   `bench/fixtures/modbus-rtu/` and record the device model, slave address,
   function codes, register map, scaling, and poll cadence in
   `hosts/rpi/README.md`.
2. Implement the Modbus RTU adapter per
   [adding a sensor or gateway link](development.md#adding-a-sensor-or-gateway-link):
   document the link role, hardware, framing, identity mapping, and limits;
   decode request/response frames in the gateway adapter; test known frames,
   malformed input, CRC errors, timeouts, and reconnects using the captured
   fixtures and unit tests before the physical run.
3. **Identity mapping for a polled legacy device:** the adapter is the source
   of each reading. Use a provisioned 16-byte source/node ID and a 16-byte
   record ID built from an 8-byte random adapter epoch generated at adapter
   start plus an 8-byte monotonic poll sequence. No wall clock participates;
   a restarted adapter gets a new epoch so IDs never repeat; buffered records
   replay with their original IDs. Record in the link documentation that
   deduplication across two independent receivers of the same legacy device
   is not promised, because the device supplies no record ID.
4. On the Pi, run the gateway with the Modbus field link enabled and the
   fleet server on Ubuntu. Confirm sensor readings appear in `/readings` with
   the adapter's source ID; cut the RS-485 link (A/B) and confirm the gateway
   logs the link loss and `/readings` goes stale without spool growth; restore
   and confirm recovery; cut the uplink and confirm spooling and replay with
   zero duplicates.
5. Record the physical evidence (device model, wiring, captured frames,
   register map, cadence, readings, link-loss and uplink-loss results, log
   excerpts) in `hosts/rpi/README.md` and the adapter README.

## 7. Milestone breakdown

Each card is one ~20-30 minute run, chained with `--parent` so it starts only
after the previous card is done. Every card keeps `main` green and updates
`Cargo.lock` in the same commit when a dependency changes (no new dependency
is expected for M2). Cards M2-1..M2-12 are **container-verifiable**; M2-13..
M2-16 are **hardware-gated** and must not be dispatched into this container —
chain them in order (M2-13 -> M2-14 -> M2-15 -> M2-16) with M2-13 parented on
M2-12 so they become ready only after the software slices land, then hold them
until the owner confirms the hardware is attached.

### M2-1 — `wire-protocol`: UART field-link line framing (container-verifiable)

- Outcome: `encode_uart_line`, `decode_uart_line`, and `MAX_UART_LINE_BYTES`
  implement the §4.1 line protocol for `TELEMETRY`, `CONFIG`, `APPLIED`, and
  the reserved `ACK` kind, sharing the existing version-1/version-2 decoders.
- Files: `crates/wire-protocol/src/lib.rs` (or a new `src/uart.rs` module
  re-exported from `lib.rs`).
- Acceptance: unit tests cover the golden telemetry line
  (`TELEMETRY 010002020202020202020202020202020202000000000000000000000000000000019c31`),
  config and applied lines, a 16-record `ACK` line round trip, lowercase
  output, uppercase hex input, and rejection of unknown kinds, odd-length
  hex, non-hex digits, missing `\r\n`, overlong lines, kind/variant mismatch,
  and payloads with trailing bytes; existing golden packets are unchanged;
  `no_std` and allocation-free; host tests and thumb/WASM checks pass.
- Commands: `cargo test --locked -p wire-protocol`,
  `cargo check --locked -p wire-protocol --target thumbv7em-none-eabihf`,
  `cargo check --locked -p wire-protocol --target wasm32-unknown-unknown`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo fmt --all --check`.

### M2-2 — `stm32-node`: periodic reporting and UART protocol (container-verifiable)

- Outcome: the firmware initialises BME280 once and runs the §4.2 loop:
  full-duplex USART2 on PA3/PA2 at 115200 8N1, `TELEMETRY <hex>\r\n` every
  interval with incrementing sequence, non-blocking RX polling that applies a
  higher-revision `DesiredConfig` for node `[2; 16]`, emits `APPLIED <hex>`,
  and updates the interval; 10 ms sleep slices; no debug text on USART2.
  `bench/stm32-node.test.yaml` (schema 1.2) injects a `CONFIG` line at start
  and a second temperature `!after_cycles`, asserts `APPLIED` and at least
  three ordered `TELEMETRY` frames with the changed value, and stops on
  assertions passed.
- Files: `firmware/stm32-node/src/main.rs`, `bench/stm32-node.test.yaml`,
  `firmware/stm32-node/README.md`.
- Acceptance: `cargo xtask firmware-check` passes with the new assertions
  and keeps the first frame byte-identical to today's golden packet; the
  firmware still has no executor dependency; clippy/build/fmt pass.
- Commands: `cargo xtask firmware-check`,
  `cargo clippy --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release -- -D warnings`,
  `cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release`,
  `cargo fmt --all --check`.

### M2-3 — `stm32-node`: boot-prefix flash identity (container-verifiable)

- Outcome: the §4.2.1 two-slot boot-prefix record in the last 1 KiB flash page:
  `firmware/stm32-node/src/identity.rs` (pure slot/CRC/next-selection logic,
  host tests) plus `src/flash.rs` (FPEC unlock/erase/program/verify) wired
  into boot; this boot's record prefix is the persisted value (blank flash 0),
  the next prefix is programmed, and a failed write or verification halts
  telemetry (fail closed). `src/lib.rs` exposes `identity` so host tests run
  with `cargo test --locked -p stm32-node`.
- Files: `firmware/stm32-node/Cargo.toml` (add `[lib]`), `firmware/stm32-node/src/lib.rs`,
  `firmware/stm32-node/src/identity.rs`, `firmware/stm32-node/src/flash.rs`,
  `firmware/stm32-node/src/main.rs`, `bench/stm32-node.test.yaml` (add the
  `memory_value` assertions for slot A), `firmware/stm32-node/README.md`.
- Acceptance: host unit tests cover CRC-32 vector `123456789` -> `0xCBF43926`,
  blank slots, one valid slot (programs the other), two valid slots (erases
  and programs slot A), a torn/invalid slot, and `next` selection; LabWired
  asserts slot A holds magic `NIXY` and prefix 1 after first boot; the first
  telemetry frame is still the golden packet (prefix 0, sequence 1); clippy
  for host and firmware targets passes.
- Commands: `cargo test --locked -p stm32-node`, `cargo xtask firmware-check`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `cargo clippy --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release -- -D warnings`,
  `cargo fmt --all --check`.

### M2-4 — `edge-gateway`: UART field-link adapter (container-verifiable)

- Outcome: the §4.3 adapter: `--field-link` / `--field-link-out` (and
  `NIXY_FIELD_LINK` / `NIXY_FIELD_LINK_OUT`) with flag precedence and
  validation, field-link reader decoding lines into the existing spool
  commit path, `AppliedConfig` forwarded to `bench/nodes/config-applied`,
  `DesiredConfig` from `bench/nodes/config` written as `CONFIG <hex>\r\n`,
  reconnect every 500 ms on open failure or EOF, and the log lines named in
  §4.3. No field link configured keeps current behaviour.
- Files: `apps/edge-gateway/src/main.rs`,
  `apps/edge-gateway/src/field_link.rs` (new), `apps/edge-gateway/README.md`.
- Acceptance: unit tests cover CLI parsing (flags/env/precedence, empty
  values, unknown flags, `--field-link-out` without `--field-link`), line
  decoding into telemetry (spooled) and applied config, invalid line
  logging/drop, config encoding to the output, and EOF/reconnect; existing
  `check.sh`, `check-config.sh`, `check-readiness.sh`, and `check-replay.sh`
  pass unchanged; `cargo test --workspace --locked` passes.
- Commands: `cargo test --locked -p edge-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check.sh --dashboard`, `bash bench/check-replay.sh`,
  `cargo fmt --all --check`.

### M2-5 — `bench/check-field-link.sh`: field-link loss vs uplink loss (container-verifiable)

- Outcome: the §5 FIFO bench check: fixture node sends telemetry through
  `--field-link`, `/readings` shows it live; `POST /config` yields the exact
  `CONFIG` line on `--field-link-out` and the fixture's `APPLIED` line makes
  `/config` show it; closing the writer makes `/readings` stale while the
  gateway stays up and spool stays unchanged; reopening resumes live; with
  the field link up, stopping and restarting the fleet server spools and
  replays records once with zero duplicates. Wired into CI.
- Files: `bench/check-field-link.sh` (new), `.github/workflows/ci.yml`,
  `docs/development.md`, `bench/lib.sh` (only if a helper is needed).
- Acceptance: `bash -n bench/check-field-link.sh` clean; the script passes and
  prints its summary line; it fails if a record is duplicated, a stale window
  is missed, the config line differs, or the gateway exits on link loss;
  existing bench checks still pass.
- Commands: `bash bench/check-field-link.sh`,
  `bash bench/check.sh --dashboard`, `bash bench/check-replay.sh`.

### M2-6 — `edge-gateway`: spool byte cap and compaction (container-verifiable)

- Outcome: the §4.4 capacity rules: `--spool-max-bytes` /
  `NIXY_SPOOL_MAX_BYTES` (default 16 MiB), oldest-first eviction until both
  row and payload-byte caps hold in the same transaction, rejected oversized
  single payload, per-reason eviction log lines, `experimental_vacuum(true)`
  with `Spool::compact()` and the startup compaction trigger/log line.
- Files: `apps/edge-gateway/src/spool.rs`, `apps/edge-gateway/src/main.rs`,
  `apps/edge-gateway/README.md`.
- Acceptance: unit tests cover row cap unchanged, byte cap evicting oldest
  until fit, both caps together, duplicate insert not evicting, single
  payload over the cap rejected without insert, eviction log reasons,
  reopen persistence, `compact()` shrinking a file after deletes with pending
  rows intact (the verified 500-row/200-byte probe shape), and startup
  compaction logging; schema version stays 1; existing checks pass.
- Commands: `cargo test --locked -p edge-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-replay.sh`, `cargo fmt --all --check`.

### M2-7 — `bench/check-capacity.sh`: eviction and bounded spool (container-verifiable)

- Outcome: the §5 capacity check with small caps (byte cap and row cap
  variants): server stopped while the node publishes, eviction lines appear,
  the restarted gateway reports the capped `pending` count, and after the
  server returns `/readings` holds only the newest capped records with zero
  duplicates and a bounded spool file size (`wc -c`). Wired into CI.
- Files: `bench/check-capacity.sh` (new), `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; the script passes and fails on a duplicate
  row, a missing eviction line, a pending count above either cap, an evicted
  record present in `/readings`, or a file-size bound violation; existing
  checks pass.
- Commands: `bash bench/check-capacity.sh`, `bash bench/check-replay.sh`,
  `bash bench/check.sh --dashboard`.

### M2-8 — `wire-protocol` + `fleet-server`: batched query and single ack (container-verifiable)

- Outcome: the §4.5 server side: `decode_prefix` in `wire-protocol`; the
  fleet-server query handler accepts 1..=16 concatenated version-1
  `Telemetry` frames for one node, commits each, replies with one v2 `Ack`
  carrying all record IDs after all commits succeed, rejects empty/oversized/
  mixed-node/trailing-garbage payloads with `reply_err`, and logs the
  multi-record dropped-ack fault line when `--drop-first-ack` fires on a
  batch. Single-frame behaviour is unchanged.
- Files: `crates/wire-protocol/src/lib.rs`,
  `apps/fleet-server/src/main.rs`, `apps/fleet-server/README.md`.
- Acceptance: `decode_prefix` tests (1/2/16 frames, empty, truncated, v2
  frame rejected, trailing garbage); server tests for one and many frames,
  one ack with K record IDs, all-or-nothing on storage error, mixed nodes
  rejected, 17 frames rejected, duplicate batch ack; existing
  `bench/check-replay.sh` and `bench/check-config.sh` pass.
- Commands: `cargo test --locked -p wire-protocol -p fleet-server`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-replay.sh`, `cargo fmt --all --check`.

### M2-9 — `edge-gateway`: batched send and batch ack delete (container-verifiable)

- Outcome: the §4.5 gateway side: `--spool-batch-max` /
  `NIXY_SPOOL_BATCH_MAX` (default 1, 1..=16), taking up to n lowest-seq rows
  for the oldest row's node, concatenating their stored frames into one
  query, deleting every row listed in a matching v2 ack, leaving unlisted
  rows pending, and logging `Batch query`, `Batch ack`, and per-record
  `Acked` lines. Batch 1 behaviour is byte-for-byte M1's.
- Files: `apps/edge-gateway/src/main.rs`,
  `apps/edge-gateway/src/spool.rs` (batch query/delete helper if needed),
  `apps/edge-gateway/README.md`.
- Acceptance: unit tests cover flag parsing (1, 16, 0, 17, non-integer),
  same-node batch selection in seq order, batch ack deleting all listed
  rows, partial ack keeping the rest, wrong node/missing ack keeping all
  rows, and batch 1 unchanged; existing `bench/check-replay.sh` passes.
- Commands: `cargo test --locked -p edge-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check-replay.sh`, `cargo fmt --all --check`.

### M2-10 — `bench/check-batch.sh`: 16-record batch retry (container-verifiable)

- Outcome: the §5 batch check: `--spool-batch-max 16`, server stopped until
  at least 20 records spool, restarted with `--drop-first-ack`; asserts a
  `Batch query`/`Batch ack` with `records >= 2`, the faulted batch retried
  with duplicate outcomes only for its records, every spooled record in
  `/readings` exactly once. Wired into CI.
- Files: `bench/check-batch.sh` (new), `.github/workflows/ci.yml`,
  `docs/development.md`.
- Acceptance: `bash -n` clean; the script passes and fails on a missing
  batch ack, a duplicate row, a missing record, or a duplicate outcome
  outside the faulted batch; existing checks pass.
- Commands: `bash bench/check-batch.sh`, `bash bench/check-replay.sh`,
  `bash bench/check.sh --dashboard`.

### M2-11 — `bench/check-restart.sh`: node restart, reused prefix, full reboot (container-verifiable)

- Outcome: the §5 restart check: node-sim restarted with the same
  `NIXY_RECORD_PREFIX=0` produces duplicate outcomes, no new rows, and no
  overwritten values; a restart with a fresh prefix adds new records; killing
  and restarting gateway, server, and node with the same spool/db preserves
  committed rows, replays pending ones once, and serves new records live.
  Wired into CI; `apps/node-sim/README.md` documents prefix semantics.
- Files: `bench/check-restart.sh` (new), `.github/workflows/ci.yml`,
  `docs/development.md`, `apps/node-sim/README.md`.
- Acceptance: `bash -n` clean; the script passes and fails on a duplicate
  row, a reused-prefix restart that adds rows or changes values, a
  fresh-prefix restart that adds nothing, or a missing committed row after
  the full reboot; existing checks pass.
- Commands: `bash bench/check-restart.sh`, `bash bench/check-replay.sh`,
  `bash bench/check-controller.sh`.

### M2-12 — docs close-out for the M2 container slices (container-verifiable)

- Outcome: the documentation drift in §10 is cleared for the container
  slices: `README.md` status and monorepo layout; `AGENTS.md` current status
  (durable storage, not in-memory), workspace members (`crates/storage`
  implemented), key files and the new bench checks/test commands;
  `docs/development.md` flags, UART field-link protocol, LabWired test
  behaviour, and new checks; `docs/architecture.md` blueprint framing note
  (line framing chosen for the M2 UART link, COBS deferred) and M2 pointer;
  `firmware/stm32-node/README.md` periodic/UART/boot-prefix LabWired scope
  (physical validation still pending); component READMEs for flags and
  batching.
- Files: `README.md`, `AGENTS.md`, `docs/development.md`,
  `docs/architecture.md`, `firmware/stm32-node/README.md`,
  `apps/edge-gateway/README.md`, `apps/fleet-server/README.md`.
- Acceptance: no doc still says storage is in memory or calls
  `crates/storage` a placeholder; every new flag and bench check in the plan
  is documented; `docs/development.md` commands all run in this container;
  `docs/architecture.md` links to this plan; docs-only diff keeps all checks
  green.
- Commands: `cargo fmt --all --check`, `cargo test --workspace --locked`,
  `cargo xtask firmware-check`, `bash bench/check.sh --dashboard`,
  `bash bench/check-replay.sh`.

Companion card (task tracker, parent M2-11): add
`"bench-field-link|bash bench/check-field-link.sh"`,
`"bench-capacity|bash bench/check-capacity.sh"`,
`"bench-batch|bash bench/check-batch.sh"`, and
`"bench-restart|bash bench/check-restart.sh"` to `helpers/scripts/ci_local.sh`
so local CI parity mirrors the new `.github/workflows/ci.yml` steps; verify
with `bash -n` and `python3 -m pytest helpers/scripts/tests -q`.

### M2-13 — Pi gateway, Pi as source, Pi reboot durability (hardware-gated)

- Hardware: Raspberry Pi (bench Pi, 64-bit), power supply, SD/SSD, network
  link, Ubuntu host for the fleet server.
- Outcome: `hosts/rpi/gateway.json5` and the Ubuntu client config; Pi
  gateway service and Pi-as-source run; §6.1 procedure executed and recorded.
- Files: `hosts/rpi/gateway.json5` (new), `hosts/rpi/README.md`,
  `hosts/ubuntu/README.md`, `hosts/ubuntu/client.json5` (new, if used).
- Acceptance: Pi-as-source readings reach `/readings`; uplink loss spools and
  replays once; `kill -9` + `sudo reboot` + restart with the same spool
  replays pending records once with zero duplicates; physical evidence
  recorded in the host READMEs (hardware, OS, commit, counts, timings).
- Commands: on the Pi `cargo build --locked --release --bin edge-gateway`,
  `stty -F <port> 115200 cs8 -cstopb -parenb raw -echo`,
  `./target/release/edge-gateway --spool <path>`; on Ubuntu
  `cargo build --locked --release --bin fleet-server`,
  `./target/release/fleet-server --db <path>`; `curl --fail
  http://127.0.0.1:8080/readings`.

### M2-14 — NUCLEO-F103RB + BME280 physical run over UART (hardware-gated)

- Hardware: NUCLEO-F103RB, Adafruit BME280 breakout (`0x77`), jumpers, USB
  cable, 3.3 V USB-TTL adapter (or Pi UART GPIO14/15), `probe-rs` on the
  flashing host, reference thermometer.
- Outcome: §6.2 procedure executed and recorded: flash via probe-rs, UART
  wiring, readings on `/readings`, config round trip, field-link loss vs
  uplink loss, node and Pi reboot.
- Files: `firmware/stm32-node/README.md`, `hosts/rpi/README.md`.
- Acceptance: readings with node `[2; 16]` and boot-prefix/sequence IDs at
  the configured cadence; temperature compared with the reference;
  `APPLIED`/`/config` confirmed; unplugging the UART makes `/readings` stale
  with no spool growth and reconnecting resumes with no duplicates; uplink
  loss spools and replays once; a power-cycle produces a new boot prefix;
  physical evidence recorded (board/breakout IDs, wiring, ELF hash, probe-rs
  version, measurements, log excerpts).
- Commands: `cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release`,
  `probe-rs download <elf>`, `probe-rs run <elf>`,
  `stty -F /dev/ttyUSB0 115200 cs8 -cstopb -parenb raw -echo`,
  `./target/release/edge-gateway --field-link /dev/ttyUSB0 --spool <path>`.

### M2-15 — Additional field link: capture Modbus RTU frames (hardware-gated)

- Hardware: USB-to-RS485 adapter, Modbus RTU temperature/humidity sensor,
  12 V DC supply, wiring, Pi gateway from M2-13.
- Outcome: §6.3 step 1: device connected, raw request/response frames
  captured into `bench/fixtures/modbus-rtu/`, register map and link limits
  recorded in `hosts/rpi/README.md` (and the adapter README).
- Files: `bench/fixtures/modbus-rtu/*` (new), `hosts/rpi/README.md`.
- Acceptance: captured fixtures include at least one valid request/response
  pair and a malformed/CRC-error frame; device model, slave address, function
  codes, register map, scaling, and cadence documented; fixtures contain no
  sensitive data.
- Commands: `stty -F /dev/ttyUSB0 9600 cs8 -cstopb -parenb raw -echo`; the
  capture command recorded in `hosts/rpi/README.md`.

### M2-16 — Additional field link: Modbus RTU adapter and physical proof (hardware-gated)

- Hardware: same as M2-15.
- Outcome: §6.3 steps 2-5: Modbus RTU adapter in the gateway (fixture-based
  unit tests, malformed/CRC/timeout/reconnect handling, identity mapping
  from §6.3 step 3), physical run with the sensor, link-loss vs uplink-loss
  checks, evidence recorded.
- Files: `apps/edge-gateway/src/modbus.rs` (new or equivalent),
  `apps/edge-gateway/src/main.rs`, `apps/edge-gateway/README.md`,
  `bench/fixtures/modbus-rtu/*` (tests), `hosts/rpi/README.md`,
  `docs/development.md`.
- Acceptance: unit tests decode the captured valid frames, reject malformed
  and CRC-error frames, time out and reconnect; on hardware readings reach
  `/readings` with the adapter's source ID; cutting RS-485 makes `/readings`
  stale with no spool growth; restoring recovers; cutting the uplink spools
  and replays once; physical evidence recorded.
- Commands: `cargo test --locked -p edge-gateway`,
  `cargo clippy --workspace --locked --all-targets -- -D warnings`,
  `bash bench/check.sh --dashboard`; hardware commands as in §6.3.

## 8. Out of scope

- Signed OTA, firmware/Pi update installation, and rollback (M4).
- Analytics, model training, inference, and advisory alerts (M5).
- Mobile gateway and phone-side collection/deduplication (M3).
- Changes under `third_party/labwired/`; LabWired is used as-is, including
  its test-script schema and STM32/BME280 models.
- Ubuntu deployment provisioning beyond the minimal fleet-server steps needed
  for the hardware run, and any PostgreSQL backend work; `crates/storage` and
  SQLite stay the fleet store for M2.
- Node-side persistence/retention when no gateway is reachable (decided in
  §3; revisit trigger only), and a node drain/ack protocol.
- Uplink authentication or encryption, dashboard command authorization, and
  remote configuration beyond the existing `/config` path.
- CAN bus, BLE, LoRaWAN, and other field links beyond the single additional
  RS-485 Modbus RTU link in M2-15/M2-16; COBS/binary framing unless a link
  proves the line framing insufficient.

## 9. Risks and follow-ups

- **Turso `experimental_vacuum` is an experimental engine feature.** The
  unit test gates it; if a turso update breaks `VACUUM`, fall back to the byte
  cap alone (freed pages are reused, so the file stays bounded by the
  high-water mark) and record the change in `apps/edge-gateway/README.md`.
- **STM32F103RB flash wear:** one page erase per two boots on the last 1 KiB
  page is fine for a bench node (~10k erase cycles is the datasheet order) but
  not a wear-levelled design for a long-lived deployment; revisit if nodes
  reboot frequently. A failed flash write fails closed (no telemetry) so
  record IDs never repeat.
- **ASCII hex line framing** doubles bytes and depends on newline resync;
  fine at 1 Hz/115200 baud (~7 ms per frame), but a high-rate node would need
  COBS/binary framing (a field-link framing change, not a Postcard version
  bump).
- **Termios is external:** `--field-link` opens a raw path and expects `stty`
  (or the service unit) to set 115200 8N1. The FIFO bench proves framing and
  reconnect behaviour, not tty line settings, UART electricals, or USB-serial
  latency; M2-14 covers those physically.
- **Simulation vs hardware:** LabWired proves modeled firmware behaviour
  (flash controller, UART RX injection, BME280 stimulus) and the loopback
  checks prove the software path; neither qualifies the real board, sensor
  accuracy, power loss, or timing. Physical evidence stays in the hardware
  sections of `hosts/*/README.md` and `firmware/stm32-node/README.md`.
- **Field-link outages drop samples** by decision (§3); the revisit trigger is
  a deployment profile requiring store-and-forward at the node.
- **Batching compatibility:** default stays 1; the server must be upgraded
  before enabling `--spool-batch-max` above 1. `/readings` still serves the
  last 128 readings, so the new checks keep their totals below that window
  and fail clearly if exceeded.
- **Hardware-gated cards need owner input:** the Pi, NUCLEO-F103RB/BME280,
  USB-TTL/RS-485 adapters, Modbus sensor, and `probe-rs` on the flashing host
  must be provided; M2-15's exact device and register map are captured before
  M2-16 implements the adapter. Cross-receiver dedupe for a polled legacy
  sensor is not promised.
- **Pi deployment network:** the bundled `bench/*.json5` configs bind
  loopback; the hardware run needs LAN Zenoh configs and firewall rules, and
  `fleet-server` HTTP stays loopback (dashboard locally or via SSH tunnel).
  No uplink auth/TLS yet; flag for any field pilot.
- **CI time:** four new bench checks add roughly 30-60 s per matrix leg; keep
  caps small, cadences fast (50-100 ms), and record totals below 128.

## 10. Documentation drift

| Document | Drift after M2 (or already stale) | Updated by |
| --- | --- | --- |
| `README.md` | Status paragraph still says storage is in memory; monorepo layout says firmware is a one-shot smoke and gateway is a Zenoh relay only; Documentation lacks this plan | this plan PR adds the Documentation bullet; M2-12 refreshes status and layout (M1 close-out card also touches the status/layout hunks — rebase/merge cleanly) |
| `AGENTS.md` | Says storage is in memory, calls `crates/storage` a placeholder, lists only the pre-M2 bench checks and test commands | M2-12 |
| `docs/development.md` | New flags (`--field-link`, `--field-link-out`, `--spool-max-bytes`, `--spool-batch-max`), UART line protocol, LabWired config/temperature/boot-prefix assertions, four new bench checks, hardware procedure pointer | M2-5, M2-7, M2-10, M2-11 (checks/flags), M2-12 (overview) |
| `docs/architecture.md` | Blueprint alignment row 1 says to add COBS framing when a byte-stream transport needs it; M2 chooses line framing for the UART link; M2 milestone row can link this plan | M2-12 |
| `docs/decisions.md` | New §12 records node retention, boot-prefix identity, UART framing, spool caps/compaction, and batching | this plan PR |
| `hosts/rpi/README.md` | Placeholder; needs Pi gateway deployment, LAN Zenoh config, `stty`/UART wiring, Pi-as-source and reboot procedure, and physical evidence sections | M2-13, M2-14, M2-15, M2-16 |
| `hosts/ubuntu/README.md` | Placeholder and stale "database engine remains open"; needs the fleet-server deployment steps (SQLite `--db`, loopback HTTP, Zenoh client to the Pi, no PostgreSQL) | M2-13 |
| `firmware/stm32-node/README.md` | Says periodic reporting, stable record identity, and a gateway UART protocol are not established; needs the M2 protocol, boot-prefix and LabWired scope, and the physical validation section | M2-2, M2-3 (LabWired scope), M2-14 (physical) |
| `apps/edge-gateway/README.md` | Lacks `--field-link`, `--field-link-out`, `--spool-max-bytes`, `--spool-batch-max`, field-link adapter, compaction, and batching behaviour | M2-4, M2-6, M2-9 |
| `apps/fleet-server/README.md` | Lacks the batched query payload, single v2 ack for 1..=16 records, and the multi-record fault log line | M2-8 |
| `apps/node-sim/README.md` | Lacks record-prefix semantics (default start-time prefix vs pinned `NIXY_RECORD_PREFIX`, reused IDs are duplicates) | M2-11 |
| `.github/workflows/ci.yml` + the task tracker's `ci_local.sh` | Four new bench checks need CI and local-parity entries | M2-5, M2-7, M2-10, M2-11; companion task-tracker card |
