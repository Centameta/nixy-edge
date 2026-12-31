# Development guide

From the repo root, enter the pinned environment with
`nix develop --no-update-lock-file`, or use Rustup with the checked-in
[`rust-toolchain.toml`](../rust-toolchain.toml) and install [Trunk](https://trunkrs.dev/)
for the dashboard and mobile PWA builds.

[CI](../.github/workflows/ci.yml) runs these checks on Linux in parallel jobs.
Its `check` job gives the overall result. Pull requests that change only
Markdown skip the other jobs, and `circuit-web` runs only when one of its inputs
changes; pushes to `main` run everything. Before pushing, run the checks that
cover your change rather than the whole list:

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo check --locked -p wire-protocol --target thumbv7em-none-eabihf
cargo check --locked -p wire-protocol --target wasm32-unknown-unknown
cargo clippy --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release -- -D warnings
cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release
cargo clippy --locked -p stm32-bootloader --features firmware --target thumbv7m-none-eabi --release -- -D warnings
cargo build --locked -p stm32-bootloader --features firmware --target thumbv7m-none-eabi --release
cargo clippy --locked -p dashboard --target wasm32-unknown-unknown --features browser -- -D warnings
cargo clippy --locked -p mobile-ui --target wasm32-unknown-unknown --features browser -- -D warnings
(cd apps/dashboard && trunk build --locked)
(cd apps/mobile-ui && trunk build --locked)
cargo xtask circuit-check
cargo xtask firmware-check
cargo xtask circuit-web
bash bench/check.sh --dashboard
bash bench/check-controller.sh
bash bench/check-replay.sh
bash bench/check-field-link.sh
python3 bench/check-mcp.py
bash bench/check-swap.sh
bash bench/check-swap-part.sh
python3 bench/check-debug.py
bash bench/check-capacity.sh
bash bench/check-batch.sh
bash bench/check-restart.sh
bash bench/check-mobile-ui.sh
bash bench/check-mobile-gateway.sh
bash bench/check-mobile-dedupe.sh
bash bench/check-mobile-config.sh
bash bench/check-ota-agent.sh
bash bench/check-ota-rollout.sh
bash bench/check-ota-recovery.sh
bash bench/check-mobile-ota.sh
bash bench/check-ota-mcu.sh
bash bench/check-mobile-arm.sh
bash bench/check-advisory.sh
bash bench/check-scale.sh
```

The codec checks cover embedded and browser targets. The separate STM32 build
links a real firmware ELF; run the [LabWired smoke test](../firmware/stm32-node/README.md#run-the-firmware-smoke-test)
locally to check modeled sensor input, UART telemetry, and boot-prefix slot assertions (magic `NIXY`, prefix 1 after first boot; first frame stays the golden packet). `stm32-bootloader` links the Embassy Boot bootloader for the same chip against the §4.7.2 partition table; its README covers the [layout, build, and hardware gate](../firmware/stm32-bootloader/README.md). Trunk builds the
dashboard and mobile PWA separately from the native bench.

Rust formatting and lint rules are configured in
[`rustfmt.toml`](../rustfmt.toml) and the workspace Clippy lints in
[`Cargo.toml`](../Cargo.toml). The judgment-based rules those tools cannot
enforce are in [`rust-style.md`](rust-style.md); load it for Rust tasks.

## Running the headless Circuit Lab reference

From the Nixy Edge root:

```sh
cargo xtask circuit-check
cargo xtask firmware-check
```

These commands build the CLI from the in-tree LabWired workspace and build
the corresponding firmware with locked dependencies. Neither needs a
separate checkout, browser, gateway, or physical board. The LabWired
workspace retains its own lockfile; `xtask` uses the root toolchain and
writes build artifacts to `target/labwired-build`.

The circuit check verifies the 0.8–1.2 ms RC time-constant window and the
exported trace's ordered charge and discharge at 100 µs intervals. The
firmware check verifies our STM32 telemetry packet. Both print a fresh run
directory under `target/simulation-runs` containing `result.json` and
`uart.log`; the circuit check also writes `waveform.csv`. Pass a new output
directory as an optional final argument to choose its location explicitly.
Neither check establishes hardware accuracy.

## Running Circuit Lab in a browser

From the repository root, with Trunk available:

```sh
cargo xtask circuit-web
python3 -m http.server 8090 --bind 127.0.0.1 --directory target/circuit-web
```

Open [Circuit Lab](http://127.0.0.1:8090/). **Run** starts or resumes the
fixed STM32F401 RC scenario, **Pause** freezes the simulation, and **Reset**
rebuilds the machine and clears the trace. A run ends at 40 ms of simulated
time. Download the waveform CSV when paused or complete.

Trunk builds a standalone Rust/WASM page. After loading, simulation runs
in the browser without the fleet server, bench controller, or a hardware
connection. `circuit-web` and `circuit-check` build the same firmware, and
the browser embeds the same system and chip manifests. After a change to
LabWired, compare the completed browser CSV with the native `waveform.csv`
at matching timestamps: expect 401 browser samples at 100 µs intervals and
no more than 1 µV difference per sample over 0–40 ms.

### Updating the LabWired subtree

`third_party/labwired` holds LabWired `0.28.0`, commit
[`99de6d3`](https://github.com/Centameta/labwired/tree/99de6d33f70d955c938ddfaa5326261c7945d159)
(Dec 26, 2026). It always comes from our own copy,
[`Centameta/labwired`](https://github.com/Centameta/labwired), never straight
from the original, `w1ne/labwired-core`. That copy has three kinds of branches:

| Branch | What it is |
| --- | --- |
| `main` | An exact copy of the original's `main`. Nobody commits to it or opens a pull request against it. It changes only through GitHub's **Sync fork**. |
| `centameta` | Our own engine changes. It does not exist until the first one. |
| `centameta-notes` | The agent guide and commit hooks that were on `main` until Dec 31, 2026. Kept for reference. |

To update:

1. Pick a release of LabWired rather than the newest commit of `main`, and
   find its full commit in our copy. Our copy has no tags; the original's
   [releases](https://github.com/w1ne/labwired-core/releases) name the commit.
2. On an update branch, fetch our copy and run
   `git subtree merge --prefix=third_party/labwired --squash <full SHA>`, not
   `FETCH_HEAD`.
3. Check that `git rev-parse HEAD:third_party/labwired` equals
   `git rev-parse <full SHA>^{tree}`.
4. Run `cargo metadata --format-version 1 > /dev/null` to move the LabWired
   versions in `Cargo.lock`. Nothing else in that file should change.
5. Run both headless checks, the slice and `cargo xtask circuit-web`, and
   compare the waveforms as described above.
6. Change the version and commit in this section and in `CHANGELOG.md`.
7. Merge the pull request with **Create a merge commit**, not with squash.
   `git subtree` finds the last import through that history, and a squash would
   make the next update conflict with this one.

Keep Nixy Edge scenarios and UI outside the subtree. LabWired's optional
IO-Link gitlink is inherited from upstream; these checks do not initialize or
require it.

### Changing the LabWired engine

Look for a way without an engine change first. If there is none:

1. In `Centameta/labwired`, create `centameta` from the commit this repository
   uses, if the branch does not exist yet.
2. Make the change on a work branch cut from `centameta`, and open the pull
   request against `centameta`. `gh` offers the original as the target of a
   fork's pull request, so name ours:
   `gh pr create -R Centameta/labwired -B centameta`.
3. Then update the subtree here from a commit of `centameta`, as above.
4. For every later LabWired release, merge its commit into `centameta` first,
   resolve conflicts there, and update the subtree from the result.

Never edit `third_party/labwired` in this repository: the next update would
conflict with the edit or drop it.

## Running the local bench

`bash bench/check.sh` builds and launches all three processes, verifies the
first two readings via HTTP using `curl`, then stops the processes. It passes
a per-run temporary `--spool` path to the gateway and `--db` path to the fleet
server, so runs stay isolated and leave no spool or database file in the
repository root. Pass `--dashboard` after building the dashboard to check that
its HTML is served. Run one bench per machine at a time; the Zenoh router uses
TCP port `17447`.

`bash bench/check-config.sh` exercises the remote reporting-interval path,
including a node restart, after which the server sends the settings again.
The fleet server publishes desired configurations on the Zenoh key
`bench/nodes/config`; `node-sim` applies higher revisions and confirms them on
`bench/nodes/config-applied`. `POST /config` accepts
`{"node":[u8;16],"revision":u32,"interval_ms":u32}`, persists desired and
applied configs when `--db` is set, and is monotonic: a post whose revision is
not newer than the stored desired or applied revision is ignored with `200`
and publishes nothing. `GET /config` lists only node-confirmed applied
configurations; `GET /config/desired` lists the desired configurations. Native
config requests also use the Zenoh queryable `bench/gateway/config` with the
JSON `schema: 1` envelope described in
[`apps/fleet-server/README.md`](../apps/fleet-server/README.md#reporting-configuration).
The check verifies that a desired interval changes node cadence and that a
stale revision neither appears as applied nor changes cadence.

`bash bench/check-readiness.sh` holds the gateway and node up for three
seconds without a fleet server, checks that the gateway logged
`Relaying node telemetry` and stayed up, then starts the server and waits for
readings to reach `/readings`.

`bash bench/check-replay.sh` verifies outage buffering, gateway restart,
replay, and the lost-ack retry. It starts the gateway and node with the fleet
server until at least three readings are live, kills the fleet server and waits
for at least three more `Spooled` records, restarts the gateway with the same
`--spool`, then restarts the fleet server with the same `--db` and
`--drop-first-ack`. It waits for `/readings` to report `x-telemetry-status:
live` with one record per `Spooled` line across both gateway logs (failing if
the total exceeds the 128-reading window), then asserts distinct spooled IDs
(at least eight), no duplicate rows, an `Acked` line for every spooled record,
`outcome=new` for every record with `outcome=duplicate` only for the faulted
record, exactly one `Bench fault: dropped ack` with the restarted gateway
logging `Uplink unavailable` and then `Acked` for that record, at least three
outage records present in `/readings`, and the dashboard title at `/`. It
prints `Replay bench passed: N records committed, M during outage, 0 duplicates,
1 lost-ack retry`. All bench checks use a fresh `mktemp -d` directory for
`--spool` and `--db` and remove it on exit.

`bash bench/check-field-link.sh` exercises the optional UART field-link
adapter over two FIFOs. It starts the gateway with `--field-link` and
`--field-link-out` and drives the input FIFO as a fixture node: three
`TELEMETRY` lines must reach `/readings` live; `POST /config` must produce the
exact `CONFIG <hex>\r\n` line on the output FIFO and the fixture's `APPLIED`
reply must appear in `GET /config`; closing the writer must make `/readings`
stale after five seconds while the gateway stays up and the spool is
unchanged; reopening the writer resumes live readings; and stopping the fleet
server while the fixture keeps writing must spool records that replay once
with zero duplicates after the server restarts with the same `--db`. It prints
`Field-link bench passed: N records committed, config revision 1
round-tripped, stale window observed with spool unchanged, M records spooled
during uplink outage, 0 duplicates`. The FIFO bench covers framing, spooling,
config bridging, and reconnects; it does not exercise tty termios settings or
UART hardware.

`cargo xtask slice --clean` builds and checks the whole simulated chain, as
[the slice guide](sim-slice.md#run-the-slice) describes. It runs the next
three checks, which also work on their own. `python3 bench/check-mcp.py` runs it
through the [MCP server](sim-slice.md#connect-a-coding-agent) instead, as CI does.

`bash bench/check-sim-link.sh [device.yaml]` replaces the shell fixture with
real firmware: it builds the device, runs it in LabWired through
`labwired-node`, and joins it to the gateway's field link over two FIFOs. It
waits for three readings, sends `POST /config` with a 200 ms interval, waits
for the firmware's confirmation in `GET /config`, then requires ten more
readings within six seconds, no duplicate records, and an empty `GET /faults`.

`bash bench/check-dashboard.sh` serves the built dashboard with the API
responses in `bench/fixtures/dashboard`, renders it in headless Chrome or
Chromium, and requires the latest temperature and every fault ID in the
rendered page. It needs `python3` and a browser: it uses `$CHROME`, or the
first of `google-chrome` and `chromium` on the `PATH`.

`bash bench/check-mobile-arm.sh` repeats the gateway, dedupe and config checks
below with `mobile-gateway` built for 64-bit ARM and run under QEMU. It emulates
the processor, not Android. It needs `qemu-user`,
`gcc-aarch64-linux-gnu`, `rustup`, and both web apps built. To run
one of those checks with another build of the gateway, set `MOBILE_GATEWAY_BIN`
to a program that starts it.

`bash bench/check-mobile-ui.sh` serves the built mobile PWA with the API
responses in `bench/fixtures/mobile`, renders it in headless Chrome or
Chromium, and requires the latest temperature `24.15 °C`, a non-empty local
chart `polyline`, `Pending: 3`, the requested/desired/applied config revisions
(revision 2 `rejected_stale`, revision 3, revision 1), the manifest link
`/manifest.webmanifest`, and the `data-sw="registered"` service-worker marker.
It builds nothing itself: build `apps/mobile-ui/dist` first with
`(cd apps/mobile-ui && trunk build --locked)`. In containers without Chrome on
the `PATH`, set `CHROME` to the browser binary, for example
`CHROME=/path/to/chrome-linux64/chrome`.

`bash bench/check-mobile-gateway.sh` exercises the mobile gateway end to end
with `edge-gateway` hosting the bench router, `fleet-server`, `node-sim` at
200 ms, and `mobile-gateway` with its own `--store` and the built PWA
directory. It waits for at least three live phone readings with `pending=0`,
kills the fleet server, and requires at least three more phone `Spooled`
records, `pending >= 3`, and a growing phone `/api/readings` while the uplink
is down. It then kills the phone with `kill -9` and restarts it with the same
`--store`: the startup line must report the same `pending` count and history,
and `/api/readings` must still serve the pre-kill records. Restarting the
fleet server with the same `--db` must drain the phone to `pending=0`, give
every phone `Spooled` record an `Acked` line, leave `/readings` with one row
per distinct spooled record and zero duplicate IDs, and serve the PWA title
`Nixy Mobile Gateway` at the phone root. Like `check-mobile-ui.sh`, it needs
`apps/mobile-ui/dist/index.html` built first with
`(cd apps/mobile-ui && trunk build --locked)`.

`bash bench/check-mobile-dedupe.sh` runs `edge-gateway` (Pi, hosting the bench
router), `fleet-server`, `node-sim` at 200 ms, and `mobile-gateway` (phone, with
its own `--store` and the built PWA directory) together so both gateways
receive the same telemetry. While the server is up it requires both gateway logs
to spool the same record IDs, exactly one `outcome=new` and at least one
`outcome=duplicate` per record in the server log, one `/readings` row per
distinct `(node_id, record_id)` with zero duplicates, an `Acked` line on both
gateways for every spooled record, phone `pending=0`, and no duplicate IDs in
phone `/api/readings`. It then kills the fleet server, waits for at least three
more `Spooled` records on both gateways, restarts the server with the same
`--db`, and re-asserts the same invariants across both server runs, printing
`Mobile dedupe bench passed: N records, one row each across phone and Pi, D
duplicate outcomes, 0 duplicate rows`. Like `check-mobile-ui.sh`, it needs
`apps/mobile-ui/dist/index.html` built first with
`(cd apps/mobile-ui && trunk build --locked)`.

`bash bench/check-mobile-config.sh` runs `edge-gateway` (Pi, hosting the bench
router), `fleet-server`, `node-sim` at 1000 ms, and `mobile-gateway` (phone,
with its own `--store` and the built PWA directory) to exercise the config
request/apply conflict policy end to end. It requires a cloud `POST /config`
revision 2 at 500 ms to be applied by the node with phone `/api/config` showing
desired 2 / applied 2, then stops the fleet server and requires a phone
`POST /api/config/request` at 250 ms to return `202` `pending` with
`base_revision=2`, `revision=3` and a pending log line. It kills the phone with
`kill -9`, restarts the fleet server with the same `--db`, and requires
`GET /config` applied 2 and `GET /config/desired` revision 2 to survive. A cloud
`POST /config` revision 4 at 200 ms must be applied by the node; restarting the
phone with the same `--store` must resume the pending request, get a conflict,
mark it `rejected_stale` with the server detail, show desired 4 / applied 4, and
never publish revision 3 (the node stays at 4). A re-request at 250 ms must
derive base 4 / revision 5, be accepted, stay unapplied until the node confirms
it, and leave `/api/config` showing the accepted request with desired 5 /
applied 5. A stale cloud `POST /config` revision 3 at 999 ms must return `200`,
log `Ignored stale desired config`, publish nothing, and leave desired/applied
5 across a final fleet-server restart. It prints `Mobile config bench passed:
cloud revision 2 applied, offline request base 2 rev 3 rejected at cloud
revision 4, re-request rev 5 applied, stale cloud post ignored, 0 regressions`.
Like `check-mobile-ui.sh`, it needs `apps/mobile-ui/dist/index.html` built first
with `(cd apps/mobile-ui && trunk build --locked)`.

`bash bench/check-ota-agent.sh` exercises the signed OTA path end to end with
`edge-gateway` hosting the bench router, `fleet-server --db <path>
--ota-trusted-keys bench/fixtures/ota/test-trusted-keys.json
--heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200`, and `ota-agent --root
<path> --state <path> --device-id pi-gateway-01 --target pi-gateway
--trusted-keys bench/fixtures/ota/test-trusted-keys.json
--heartbeat-interval-ms 100`. It uses the deterministic fixtures in
`bench/fixtures/ota/` (test-only seed `test-seed.txt`, public keys in
`test-trusted-keys.json`, and the `pi-os-v*.nixyota` packages: v1/v2/v5/v7 good
health, `v2-tampered` one flipped payload byte, `v3-wrong-target` for
`pi-gateway-02`, `v4-bad-health` exit 1, `v5-other` same version different
bytes, `v6-slow-health` a 30 s sleep). The check uploads packages with
`POST /ota/packages` and creates single-device rollouts with
`POST /ota/rollouts`: v1 installs and activates (`current -> releases/1`,
`/api/status` active version 1, fleet rollout completed); tampered v2 is
rejected `400` and never stored; v3 wrong-target is stored for
`pi-gateway-02`, offered through a rollout with that target, and rejected
`wrong_target` without downloading chunks (rollout paused); v4 bad-health
switches and rolls back to v1 (`current -> releases/1`, state `rolled_back`,
rollout paused); v5 installs; v5-other is rejected `version_conflict`; v6
slow-health is killed with `kill -9` after `OTA activating version=6`,
restarted with the same `--root`/`--state`, and must log `OTA recovered
interrupted update version=6 previous=5` with `current -> releases/5`; replaying
v1 is rejected `downgrade`; re-delivering v5 is `already_installed`; v7
installs; and a fleet-server restart with the same `--db` keeps the packages,
rollouts, and device with active version 7 and agent status
`active_version=7`, `previous_version=5`. The version-floor rejections are
driven through the agent's `bench/device/ota` queryable (`op: "begin"`) using
the `ota-query` example (`cargo build --locked -p ota-agent --example
ota-query`), because the fleet never offers a version at or below the
device's reported version. It prints `OTA agent bench passed: v1-v7 lifecycle,
tamper/wrong-target/downgrade/version-conflict rejected, bad-health rolled
back, kill -9 activation recovered, restart durable, 0 bypasses`.

`bash bench/check-ota-recovery.sh` checks that a rollout survives what a healthy
device can go through. The agent stores a failed v4, is killed, and restarts
after a v8 rollout was created: its repeated v4 failure must not pause that
rollout. It is killed again during the v8 download and must be offered the
package again. The 4 MB download outlasts the 1 s heartbeat timeout and must not
mark the device stale.

`bash bench/check-ota-rollout.sh` exercises canary-gated rollouts end to end
with `edge-gateway` hosting the bench router, `fleet-server --db <path>
--ota-trusted-keys bench/fixtures/ota/test-trusted-keys.json --chunk-size 1024
--heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200`, and two `ota-agent`
devices on the same router (`pi-gateway-01` canary and `pi-gateway-02`, each
with its own `--root`/`--state` and `--heartbeat-interval-ms 100`). A rollout of
`pi-os-v1.nixyota` for both devices must offer the canary first and must not
offer `pi-gateway-02` until the canary reports active; the follower then
installs and the rollout completes. A rollout of `pi-os-v4-bad-health.nixyota`
for both devices offers the canary, fails its health check, rolls back to v1,
and pauses the rollout without ever offering v4 to `pi-gateway-02`. Stopping
`pi-gateway-02` and creating a rollout for it with `pi-os-v5.nixyota` must log
`OTA heartbeat stale device=pi-gateway-02 age_ms=<n>` and pause the rollout
with `reason=heartbeat_stale`; restarting the agent with the same root and
state must log `OTA heartbeat recovered device=pi-gateway-02` while the
rollout stays paused. A fleet-server restart with the same `--db` must keep the
packages, rollouts, and devices, with both agents still heartbeating. It prints
`OTA rollout bench passed: canary gated, rollout completed, failed health
paused, stale heartbeat alerted and paused, fleet restart durable, 0 bypasses`.

`bash bench/check-mobile-ota.sh` exercises mobile-assisted OTA delivery end to
end with `edge-gateway` hosting the bench router, `fleet-server --db <path>
--ota-trusted-keys bench/fixtures/ota/test-trusted-keys.json
--heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200`, `ota-agent` for
`pi-gateway-01` (`--root <path> --state <path> --trusted-keys
bench/fixtures/ota/test-trusted-keys.json --heartbeat-interval-ms 100`), and
`mobile-gateway --store <path> --ui-dir apps/mobile-ui/dist
--ota-trusted-keys bench/fixtures/ota/test-trusted-keys.json`. The phone
caches `pi-os-v1.nixyota` via `POST /api/ota/packages`; with the fleet server
stopped (`kill -9`), `POST /api/ota/deliver` queues a delivery the phone
performs over `bench/device/ota` (`begin`/chunks/`commit`) while the Pi
installs v1, and `GET /api/ota` shows the delivery `installed` with
`reported:false`. The phone records the outcome only after the Pi's `OTA
delivery commit` line is logged (ack-after-commit). Killing and restarting the
phone with the same `--store` keeps the cached package and the unreported
delivery; restarting the fleet server with the same `--db` makes the phone
report `delivery_ack`, `reported:true`, and fleet `/ota/status` shows
`pi-gateway-01` active at version 1. With the fleet server and agent stopped
again, a v4 delivery stays `pending` across another phone `kill -9` restart;
once the agent returns, `pi-os-v4-bad-health.nixyota` fails its health check
and rolls back to v1, the phone marks the delivery `rolled_back`/`unreported`,
and the fleet restart plus report shows the device `rolled_back` with
`installed_version` 1. `pi-os-v5.nixyota` then installs v5 and the fleet shows
the device active at version 5. A tampered upload to the phone returns `400`,
an unknown sha delivery returns `404`, and re-delivering v5 returns the
existing row; the phone ends with three packages, three delivery rows, and no
duplicates. It prints `Mobile OTA bench passed: phone cached v1, delivered
while uplink down, acked after Pi commit, report survived phone kill and fleet
restart, bad-health v4 rolled back to v1, v5 installed, 0 duplicates`. Like
`check-mobile-ui.sh`, it needs `apps/mobile-ui/dist/index.html` built first
with `(cd apps/mobile-ui && trunk build --locked)`.

`bash bench/check-ota-mcu.sh` covers the MCU path that can be checked in this
container: it runs `cargo test --locked -p ota` (the `mcu-v1.nixyota` fixture
and tamper tests), `cargo test --locked -p stm32-bootloader` (host layout
tests for the §4.7.2 partition table), and builds
`stm32-bootloader --features firmware` and `stm32-node --features firmware`
for `thumbv7m-none-eabi` in release mode. It asserts both ELFs exist and are
ELF files, then prints `OTA MCU check passed: MCU package fixtures verified,
embassy-boot bootloader and stm32-node build for thumbv7m-none-eabi`. The
bootloader is linked but not flashed or run; swap/revert and power-loss
behavior on a NUCLEO-F103RB is hardware-gated (M4-H2/M4-H3, see
[`firmware/stm32-bootloader/README.md`](../firmware/stm32-bootloader/README.md)).

`bash bench/check-faults.sh [device.yaml]` runs the same chain with the four
faults in `bench/faults.yaml` injected. Each injected fault ID must appear once
in `GET /faults` and once on the dashboard rendered from the running server,
with no extras, and the temperature shown must be one from `/readings`. It
takes about 25 seconds with the reference device and needs the same browser.
The time limits suit reporting intervals from 200 ms to 3 s.

`bash bench/check-advisory.sh` exercises signed advisory inference end to end
with `edge-gateway` hosting the bench router, `fleet-server --db <path>
--device devices/stm32-bme280/device.yaml --ota-trusted-keys
bench/fixtures/ota/test-trusted-keys.json --advisory-model-package
bench/fixtures/analytics/model-v1.nixyota`, and `node-sim --replay
bench/fixtures/analytics/advisory-replay-v1.jsonl --interval-ms 20`. It
requires the `Advisory model loaded` line with the fixture model id, version,
and SHA-256; a normal-prefix replay that commits no advisories; medium/high
`advisory` and low `needs_human_inspection` alerts; `GET /advisories` schema,
model, scope, entries, and deterministic advisory IDs matching the advisory
log; an empty `GET /faults` with `--device` watched; the rendered
`advisory-alerts` panel showing the model and `Needs Human Inspection`; a
`kill -9` restart with the same `--db` that keeps the advisories while
replaying the same records logs `outcome=duplicate` with no duplicate
advisories; a `--advisory-canary-node` server that scores only the canary node
and promotes the second node after a restart without the flag; and tampered,
bad-eval, wrong-target, and missing-trusted-keys packages rejected at startup
with `Advisory model rejected`. It needs the built dashboard (`(cd
apps/dashboard && trunk build --locked)`) and a browser (`$CHROME`,
`google-chrome`, or `chromium`). It prints `Advisory bench passed: signed
model verified, N advisories (medium/high advisory, low
needs_human_inspection), faults unchanged, dashboard rendered, restart
durable, canary scope gated, tampered/bad-eval/wrong-target rejected`.

`bash bench/check-scale.sh` measures storage and ingestion with the real
binaries and enforces the readings growth cap. It starts `edge-gateway` and
`fleet-server --db <path> --readings-max-rows 5000 --device
devices/stm32-bme280/device.yaml 127.0.0.1:0`, runs `node-sim` with
`NIXY_INTERVAL_MS=10` and `NIXY_RECORD_PREFIX=0` until at least 650 readings
commit (well above the 100-reading minimum, so the full-schema pages
amortize), and measures database bytes, WAL bytes, spool bytes, committed
rows, and elapsed time with Python's `sqlite3` and `os.path.getsize`. It
prints rows/second, bytes/row (asserted in 50..=300), and projected rows/day
and MiB/day at 1, 10, and 100 Hz for one and ten nodes. A fresh server with
`--readings-max-rows 50` then commits at least 120 records and must keep
exactly 50 rows in `SELECT COUNT(*) FROM readings`, serve only the newest 50
on `GET /readings` (oldest absent, newest present), log `Evicted readings
count=<n> (readings max_rows=50)` for every evicted row, and keep the spool
under a fixed 8 MiB bound. It needs the built dashboard (`(cd apps/dashboard
&& trunk build --locked)`). It prints `Scale bench passed: N rows in T s (R
rows/s), B bytes/row, 1 Hz: 86400 rows/day and M MiB/day per node (10 nodes:
...), 10 Hz: ..., 100 Hz: ..., 50-row cap enforced, spool bounded`.

`bash bench/check-swap.sh` runs [`cargo xtask swap-sensor`](sim-slice.md#swap-a-sensor)
twice: a BMP280 in place of the BME280 must read the same, and a sensor at the
wrong address must be reported as unreadable.

`bash bench/check-swap-part.sh` runs [`cargo xtask swap-part`](sim-slice.md#swap-a-circuit-part)
three times: a resistor 5 % off must pass, and two parts of another value must
not.

`python3 bench/check-debug.py` [debugs the node firmware](sim-slice.md#debug-the-firmware)
through the MCP server: it reads two readings at the line that sends them, asks
for a line that is never reached, and names places that do not exist. It needs a
GDB for ARM: `gdb-multiarch` on Ubuntu, or the Nix shell's `gdb` on Linux.

`bash bench/check-capacity.sh` exercises the spool capacity caps under an
uplink outage in two variants. With `--spool-max-bytes 288` (eight 36-byte
telemetry frames) the fleet server is stopped before `node-sim` publishes
twelve records, so the gateway logs `Evicted oldest` lines for the four oldest
records with `(spool max_bytes=288)`; the gateway is then restarted with the
same spool and its startup line must report `pending=8`, and after the fleet
server returns `/readings` must hold exactly the newest eight records once with
no duplicates and no evicted record. The row-cap variant repeats this with
`--spool-max-rows 4` and eight published records (`pending=4`, four evictions
with `(spool max_rows=4)`). Both variants check that the spool database and its
SQLite sidecars stay under a fixed-run 512 KiB bound (`wc -c`). It prints
`Capacity bench passed: byte cap kept 8 of 12 records (4 evicted, spool N
bytes), row cap kept 4 of 8 records (4 evicted, spool M bytes), 0 duplicates`.

`bash bench/check-batch.sh` exercises 16-record batching and the lost-ack
retry. It starts the gateway with `--spool-batch-max 16` and no fleet server
while `node-sim` publishes, waits for at least 20 `Spooled` records, stops the
node, then starts the fleet server with `--db` and `--drop-first-ack`. The
first 16-record batch is committed and its ack dropped, so the gateway retries
it and the server logs `outcome=duplicate` only for that batch's records; the
remaining records replay as a smaller batch. It asserts a `Batch query` and a
`Batch ack` with `records >= 2`, a matching multi-record `Bench fault: dropped
ack ... records=16` line, duplicate outcomes only for the faulted batch's
records, an `Acked` line for every spooled record, and every spooled record in
`/readings` exactly once with zero duplicates. It prints `Batch bench passed:
N records committed, 16-record batch faulted and retried (16 duplicate
outcomes), M batch acks, 0 duplicates`.

`bash bench/check-restart.sh` exercises record identity and durability across
restarts. It commits a baseline of at least twelve records from `node-sim`
with `NIXY_RECORD_PREFIX=0`, then restarts the node with the same prefix and
stops it after a few re-emitted records: the fleet server must log
`outcome=duplicate`, add no rows, and leave the `/readings` rows and
temperatures unchanged. Restarting the node with a fresh prefix must add new
rows, and a full reboot — killing the fleet server while a third prefix
publishes into the spool, then killing the node and gateway and restarting
them with the same `--spool` and `--db` — must keep the committed rows, replay
the pending records exactly once, and serve a fourth prefix live. It prints
`Restart bench passed: N baseline records committed, D duplicate outcomes with
reused prefix, F fresh-prefix records, P pending replayed once after reboot, L
live records, 0 duplicates`.

The field link uses line-delimited ASCII hex frames, `<KIND> <hex-payload>\r\n`:
`TELEMETRY` (node to gateway), `CONFIG` (gateway to node), `APPLIED` (node to
gateway), and the reserved `ACK` (version-2 payload). Lowercase hex is emitted
and either case is accepted; kinds are exact uppercase. The payload is the
Postcard frame from `crates/wire-protocol`, so the field link does not change
the message wire versions. On a character device, set the line outside the
gateway with `stty -F <port> 115200 cs8 -cstopb -parenb raw -echo`; the gateway
opens the path as a raw byte stream.

Build from the repository root:

```sh
cargo build --locked --bins
(cd apps/dashboard && trunk build --locked)
(cd apps/mobile-ui && trunk build --locked)
```

These builds keep line numbers for backtraces, but no variables for a debugger.
For one, add `--profile debugging`; the programs are then in `target/debugging`.

Then run these from the repository root in separate terminals:

1. `ZENOH_CONFIG=bench/gateway.json5 ./target/debug/edge-gateway --spool /tmp/nixy-spool.db`
2. `ZENOH_CONFIG=bench/client.json5 ./target/debug/fleet-server --db /tmp/nixy-fleet.db`
3. `ZENOH_CONFIG=bench/client.json5 ./target/debug/node-sim`

The gateway spools every valid node frame in embedded Turso and sends it on
`bench/gateway/telemetry` as a Zenoh `get` query. The fleet server's queryable
commits the reading and replies with a version-2 `Ack` only after the commit
succeeds; the gateway deletes the spool row only after it decodes that ack.
Unacknowledged rows stay pending and retry with backoff, so stopping the fleet
server leaves records in the spool and starting it again replays them oldest
first without duplicate rows. With `--spool-batch-max` above 1 the gateway
sends up to that many lowest-`seq` pending frames for the oldest row's node in
one query, logging `Batch query` and `Batch ack` lines and deleting every row
listed in the matching version-2 ack; unlisted rows stay pending.

| Flag | Environment | Default |
| --- | --- | --- |
| `--spool <path>` / `--spool=<path>` (gateway) | `NIXY_SPOOL_PATH` | `nixy-gateway-spool.db` |
| `--spool-max-rows <n>` / `--spool-max-rows=<n>` (gateway) | `NIXY_SPOOL_MAX_ROWS` | `10000` |
| `--spool-max-bytes <n>` / `--spool-max-bytes=<n>` (gateway) | `NIXY_SPOOL_MAX_BYTES` | `16777216` |
| `--spool-batch-max <n>` / `--spool-batch-max=<n>` (gateway) | `NIXY_SPOOL_BATCH_MAX` | `1` (allowed `1..=16`) |
| `--field-link <path>` / `--field-link=<path>` (gateway) | `NIXY_FIELD_LINK` | unset: no field link |
| `--field-link-out <path>` / `--field-link-out=<path>` (gateway) | `NIXY_FIELD_LINK_OUT` | the `--field-link` path |
| `--db <path>` / `--db=<path>` (fleet server) | `NIXY_DB_PATH` | unset: in-process 128-reading window and in-memory config state |
| `--device <path>` (fleet server, repeatable) | — | no node is watched |
| `--drop-first-ack` (fleet server) | — | off |
| `--ota-trusted-keys <path>` / `--ota-trusted-keys=<path>` (fleet server) | — | unset: OTA disabled |
| `--ota-max-package-bytes <n>` / `--ota-max-package-bytes=<n>` (fleet server) | — | `67108864` |
| `--chunk-size <n>` / `--chunk-size=<n>` (fleet server) | — | `16384` (allowed `1..=65536`) |
| `--heartbeat-timeout-ms <n>` / `--heartbeat-timeout-ms=<n>` (fleet server) | — | `15000` |
| `--heartbeat-sweep-ms <n>` / `--heartbeat-sweep-ms=<n>` (fleet server) | — | `1000` |
| `--advisory-model-package <path>` / `--advisory-model-package=<path>` (fleet server) | — | unset: advisory inference disabled |
| `--advisory-canary-node <32 hex>` / `--advisory-canary-node=<32 hex>` (fleet server) | — | unset: all nodes scored; requires `--advisory-model-package` |
| `--readings-max-rows <n>` / `--readings-max-rows=<n>` (fleet server) | `NIXY_READINGS_MAX_ROWS` | `10000000` (must be > 0) |
| `--advisories-max-rows <n>` / `--advisories-max-rows=<n>` (fleet server) | `NIXY_ADVISORIES_MAX_ROWS` | `100000` (must be > 0) |
| `--store <path>` / `--store=<path>` (mobile gateway) | `NIXY_MOBILE_STORE` | `nixy-mobile.db` |
| `--store-max-rows <n>` / `--store-max-rows=<n>` (mobile gateway) | `NIXY_MOBILE_STORE_MAX_ROWS` | `10000` (pending rows) |
| `--store-max-bytes <n>` / `--store-max-bytes=<n>` (mobile gateway) | `NIXY_MOBILE_STORE_MAX_BYTES` | `16777216` (pending payload bytes) |
| `--history-max-rows <n>` / `--history-max-rows=<n>` (mobile gateway) | `NIXY_MOBILE_HISTORY_MAX_ROWS` | `2000` (acked history rows) |
| `--history-max-bytes <n>` / `--history-max-bytes=<n>` (mobile gateway) | `NIXY_MOBILE_HISTORY_MAX_BYTES` | `4194304` (acked payload bytes) |
| `--batch-max <n>` / `--batch-max=<n>` (mobile gateway) | `NIXY_MOBILE_BATCH_MAX` | `1` (allowed `1..=16`) |
| `--ui-dir <path>` / `--ui-dir=<path>` (mobile gateway) | `NIXY_MOBILE_UI_DIR` | `apps/mobile-ui/dist` |
| `--ota-trusted-keys <path>` / `--ota-trusted-keys=<path>` (mobile gateway) | `NIXY_MOBILE_OTA_TRUSTED_KEYS` | unset: OTA disabled |
| `--ota-max-bytes <n>` / `--ota-max-bytes=<n>` (mobile gateway) | `NIXY_MOBILE_OTA_MAX_BYTES` | `67108864` (cached package bytes and upload body cap) |
| `--ota-chunk-size <n>` / `--ota-chunk-size=<n>` (mobile gateway) | `NIXY_MOBILE_OTA_CHUNK_SIZE` | `16384` (allowed `1..=65536`) |
| `--root <path>` / `--root=<path>` (ota-agent) | `NIXY_OTA_ROOT` | `nixy-ota` |
| `--state <path>` / `--state=<path>` (ota-agent) | `NIXY_OTA_STATE` | `<root>/ota.db` |
| `--device-id <id>` / `--device-id=<id>` (ota-agent) | `NIXY_OTA_DEVICE_ID` | `pi-gateway-01` |
| `--target <target>` / `--target=<target>` (ota-agent) | `NIXY_OTA_TARGET` | `pi-gateway` |
| `--trusted-keys <path>` / `--trusted-keys=<path>` (ota-agent) | `NIXY_OTA_TRUSTED_KEYS` | **required** |
| `--max-package-bytes <n>` / `--max-package-bytes=<n>` (ota-agent) | `NIXY_OTA_MAX_PACKAGE_BYTES` | `67108864` |
| `--health-timeout-ms <n>` / `--health-timeout-ms=<n>` (ota-agent) | `NIXY_OTA_HEALTH_TIMEOUT_MS` | `5000` |
| `--heartbeat-interval-ms <n>` / `--heartbeat-interval-ms=<n>` (ota-agent) | `NIXY_OTA_HEARTBEAT_INTERVAL_MS` | `1000` |
| positional `ADDR` (ota-agent) | — | `127.0.0.1:8084` (loopback only) |
| `--replay <dataset.jsonl>` / `--replay=<dataset.jsonl>` (node-sim) | — | unset: publish the repeatable temperature sequence |
| `--interval-ms <n>` / `--interval-ms=<n>` (node-sim) | `NIXY_INTERVAL_MS` | `1000` (must be > 0; overrides `NIXY_INTERVAL_MS`) |

Flags win over environment variables; empty flag values, zero `max_rows` or
`max_bytes`, batch sizes outside `1..=16` (zero, above 16, or non-integer),
unknown flags, and `--field-link-out` without `--field-link` are rejected, and
empty environment values are treated as unset. A new insert
evicts the oldest rows by `seq` in the same transaction until both
`--spool-max-rows` and `--spool-max-bytes` hold, logging each eviction with the
cap that caused it (`(spool max_rows=<n>)` or `(spool max_bytes=<m>)`). A
duplicate insert evicts nothing, and a single payload larger than
`--spool-max-bytes` is rejected without being stored. At startup the gateway
compacts a wasteful spool (`VACUUM`) when the file length exceeds
`4 * live_payload_bytes + 65536`, logging `Compacted spool <path> from <before>
to <after> bytes`. `--drop-first-ack` is bench-only fault injection: the first
telemetry query after startup is committed and then its ack reply is dropped,
exercising the idempotent retry; leave it off outside the bench. The `/tmp`
paths above persist between runs; use fresh paths or remove the files for a
clean bench. The mobile gateway parses its flags the same way, rejects every
cap that is not positive and a `--batch-max` outside `1..=16`, takes its
positional `host:port` default `127.0.0.1:8083` (loopback only), and fails
startup when `--ui-dir` has no `index.html`. `ota-agent` uses the same parsing
rules: `--trusted-keys` is required and validated at startup, every cap and
timeout must be positive, and its positional `ADDR` must be a loopback address.
The fleet-server OTA flags are described in
[`apps/fleet-server/README.md`](../apps/fleet-server/README.md#signed-ota).
The fleet-server advisory and growth-cap flags are described in
[`apps/fleet-server/README.md`](../apps/fleet-server/README.md#advisory-inference):
`--advisory-canary-node` requires `--advisory-model-package`,
`--advisory-model-package` requires `--ota-trusted-keys` at startup, and both
`--readings-max-rows` and `--advisories-max-rows` must be positive. `node-sim`
rejects unknown flags and a non-positive `--interval-ms`.

To reproduce the outage and replay path by hand with the three terminals
above:

1. Let a few readings reach the dashboard, then stop `fleet-server` (Ctrl+C).
   The gateway keeps logging `Spooled` and `Uplink unavailable` while pending
   rows grow.
2. Kill and restart `edge-gateway` with the same `--spool /tmp/nixy-spool.db`.
   Its startup line reports `pending=N` and it resumes from the oldest pending
   row.
3. Start `fleet-server` again with the same `--db /tmp/nixy-fleet.db`. Add
   `--drop-first-ack` to drop the first acknowledgment after startup and
   exercise the lost-ack retry: the server logs `Bench fault: dropped ack`, the
   gateway logs `Uplink unavailable` and then `Acked` for that record, and the
   server logs `outcome=duplicate` on the retry.
4. Check `curl --fail http://127.0.0.1:8080/readings` and the dashboard at
   `http://127.0.0.1:8080/`: every spooled record appears once and no record
   is duplicated.

Open `http://127.0.0.1:8080/` for the live dashboard. Stop `node-sim` to
see the stale warning after five seconds, then restart it to resume the
live display. Use
`curl --fail http://127.0.0.1:8080/readings` for the raw API, which returns the
original 16-byte `node` and `record` IDs and `temperature_centi_c`. The
simulator starts its sequence again when restarted; `/readings` serves only
the latest 128 readings (from SQLite when `--db` is set, otherwise from the
in-process window). With `--advisory-model-package` configured,
`curl --fail http://127.0.0.1:8080/advisories` returns the advisory alerts
(see [Advisory analytics](#advisory-analytics-m5)). The bundled configurations
bind to loopback and are for local testing, not deployment.

If the browser refuses the connection after a successful smoke check, start
the manual bench above: the check uses a temporary HTTP port and stops its
processes at exit. Rust binaries do not reload on source changes. Rebuild and
restart the changed service; rebuild browser assets with Trunk and refresh
the browser for dashboard changes.

### Mobile gateway and PWA

`mobile-gateway` is the phone-side service from the
[M3 plan](m3-mobile-gateway.md). Build the native binaries and the PWA as
above, then run it against its own Turso store and the Pi's Zenoh router:

```sh
ZENOH_CONFIG=bench/client.json5 ./target/debug/mobile-gateway --store /tmp/nixy-mobile.db --ui-dir apps/mobile-ui/dist 127.0.0.1:8083
```

It subscribes to `bench/nodes/telemetry`, commits each valid version-1
`Telemetry` frame to its local store, uploads pending rows oldest-first to
`bench/gateway/telemetry` (1..=16 frames per query with `--batch-max`, a
version-2 `Ack` after commit, retry with 500 ms to 5 s backoff), caches
desired/applied config from `bench/nodes/config` and
`bench/nodes/config-applied`, submits queued config requests on
`bench/gateway/config`, and serves the loopback HTTP API plus the PWA from
`--ui-dir`:

- `GET /api/status` — `schema`, `uplink` (`online`/`offline`), `pending`,
  `uploaded`, `history`, `nodes`, `last_ack_at_ms`, `last_received_at_ms`,
  and the configured `caps`.
- `GET /api/readings` — the last 128 retained readings in ascending `seq`
  order, with `x-local-status: waiting|live|stale`.
- `GET /api/config` — per-node `desired`, `applied`, and `requests` with
  state `pending`, `accepted`, `rejected_stale`, or `invalid`.
- `POST /api/config/request` — `{"node":[16 ints],"interval_ms":u32,`
  `"revision":u32|null,"base_revision":u32|null}`. When omitted,
  `base_revision` is the cached desired revision (0 if none) and `revision`
  is `max(base_revision, cached applied revision) + 1`. Stores a `pending`
  request and returns `202` with the row; pending requests survive restarts,
  a `conflict` reply becomes `rejected_stale`, and a rejected request is
  never auto-retried.
- `GET /` — the built PWA from `--ui-dir` with the local plot and the
  Requested / Desired / Applied config view.

All JSON API responses carry `Cache-Control: no-store` and `schema: 1`, and
the listen address must be loopback. Startup logs
`Mobile gateway relaying node telemetry through store <path> (pending=<n>, history=<m>, batch_max=<k>)`
and `Mobile gateway HTTP API listening on <addr>`. Pending caps
(`--store-max-rows`, `--store-max-bytes`) evict the oldest pending rows in
the insert transaction, a single payload larger than `--store-max-bytes` is
rejected, acked rows are trimmed to the `--history-max-rows` /
`--history-max-bytes` bounds, and startup compacts a wasteful store. The full
contract is in
[`apps/mobile-gateway/README.md`](../apps/mobile-gateway/README.md).

### Signed OTA

The M4 container slice ([M4 signed OTA plan](m4-signed-ota.md),
[decision 14](decisions.md#14-m4-signed-ota-package-format-separate-pi-os-and-mcu-paths-rollbackheartbeats-and-mobile-assisted-delivery))
adds the signed update path:

- `fleet-server` enables OTA only with both `--db` and `--ota-trusted-keys
  <path>` (a JSON array of 1..=4 `{"key_id":n,"public_key":"<64 hex>"}`
  entries). It serves `POST /ota/packages` (raw `NIXYOTA1` bytes),
  `POST /ota/rollouts` (ordered `devices` list, first is the canary), and
  `GET /ota/status`, and declares the `bench/gateway/ota` Zenoh queryable
  (`op: "heartbeat"|"chunk"|"delivery_ack"`). Without both flags the HTTP OTA
  routes return `503 ota_disabled`, `GET /ota/status` reports `enabled:false`,
  and the queryable is not declared.
- `ota-agent` runs on the device (`--root`, `--state`, `--device-id`,
  `--target`, `--trusted-keys`, `--max-package-bytes`, `--health-timeout-ms`,
  `--heartbeat-interval-ms`, positional loopback `ADDR`, default
  `127.0.0.1:8084`). It verifies packages against `crates/ota`, stages under
  `<root>/releases/<version>`, runs the manifest health check, switches the
  `current` symlink atomically, rolls back on failure or an interrupted
  `activating` state, polls `bench/gateway/ota`, and declares the
  `bench/device/ota` queryable (`op: "begin"|"chunk"|"commit"`) for phone
  delivery. `GET /api/status` is loopback-only.
- `mobile-gateway` with `--ota-trusted-keys` caches verified packages
  (`POST /api/ota/packages`), queues deliveries (`POST /api/ota/deliver`),
  lists them on `GET /api/ota`, and pushes them over `bench/device/ota`; it
  marks a delivery terminal only after the Pi's `commit` reply
  (ack-after-commit) and reports `op:"delivery_ack"` on `bench/gateway/ota`
  until the fleet accepts it. `--ota-max-bytes` caps cached package bytes and
  `--ota-chunk-size` sets the delivery chunk size.
- The `apps/mobile-ui` PWA renders the Updates section (`id="ota-packages"`,
  `id="ota-deliveries"`), and `apps/dashboard` renders a read-only
  `id="ota-status"` panel from `GET /ota/status` (no rollout trigger while
  command authorization is open).
- `cargo xtask ota-package` builds a signed `pi-os` package from a payload
  directory, `cargo xtask ota-image` builds a signed `stm32-node` package
  from a raw MCU image, and `cargo xtask model-package` builds a signed
  `model` package (see [Advisory analytics](#advisory-analytics-m5)); see
  [`crates/ota/README.md`](../crates/ota/README.md#signing-cli-cargo-xtask-ota-package--ota-image--model-package).
- `bench/fixtures/ota/` holds the deterministic, non-sensitive test fixtures
  used by the checks: `test-seed.txt` (explicit test-only 32-byte seed, never
  valid for deployment), `test-trusted-keys.json` (key ids 1–3), tiny
  `payload-v*/` bundles with good/failing/slow health checks, `pi-os-v*.nixyota`
  (valid, tampered, wrong-target, bad-health, same-version-different-bytes,
  slow-health), and `mcu-v1*.nixyota`. `bench/fixtures/mobile/ota.json` and
  `bench/fixtures/dashboard/ota.json` feed the PWA and dashboard checks.
- Full contracts:
  [`apps/fleet-server/README.md`](../apps/fleet-server/README.md#signed-ota),
  [`apps/ota-agent/README.md`](../apps/ota-agent/README.md),
  [`apps/mobile-gateway/README.md`](../apps/mobile-gateway/README.md#ota-package-cache-and-mobile-assisted-delivery-srcotars),
  [`crates/storage/README.md`](../crates/storage/README.md#ota-state), and
  [`firmware/stm32-bootloader/README.md`](../firmware/stm32-bootloader/README.md).

### Advisory analytics (M5)

The M5 container slice ([M5 scale and analytics plan](m5-scale-analytics.md),
[decision 15](decisions.md#15-m5-scale-and-analytics-fixed-point-ewma-baseline-signed-model-packages-advisory-alerts-and-growth-caps))
adds the fixed-point EWMA baseline and server-side advisory alerts:

- `crates/features` holds the shared schema-1 temperature feature contract
  (`ALGORITHM = "ewma_control"`, `temperature_centi_c` → milli-Celsius) and
  the integer `EwmaState` update. It is `no_std`/`core`-only; check it with
  `cargo check --locked -p features --target thumbv7em-none-eabihf`.
- `crates/inference` parses and validates canonical `model.json` and
  `model-eval.json` schema-1 artifacts and scores readings per node into
  `high`/`medium`/`low` confidence bands and `advisory` or
  `needs_human_inspection` routing. It does not link the training stack.
- `model-trainer` exports fleet readings and trains/evaluates the baseline:

  ```sh
  model-trainer export --db <fleet.db> [--node <32 hex>] --out <dataset.jsonl>
  model-trainer train --dataset <dataset.jsonl> --model-id <id> --model-version <n> \
    --out <model.json> [--allow-unlabeled]
  model-trainer eval --model <model.json> --dataset <file.jsonl> \
    --out <model-eval.json> [--gate]
  ```

  Datasets are schema-1 JSONL rows (`node`, `record`, `received_at_ms`,
  `temperature_centi_c`, `label`, `source`); `train` fits only `normal` rows
  (plus `unlabeled` with `--allow-unlabeled`), and `eval --gate` exits
  non-zero when the §4.4 thresholds are not met. `model-trainer export` writes
  `label: "unlabeled"`, `source: "recorded"` rows.
- `cargo xtask model-package` builds a signed `model` package from the exact
  `model.json` and `model-eval.json` bytes (default target `fleet-server`;
  `pi-gateway` is reserved for the hardware-gated edge decision):

  ```sh
  cargo xtask model-package --model <model.json> --eval <model-eval.json> \
    [--target fleet-server] --version <n> --label <label> \
    --key-file <seed> --key-id <k> --out <file.nixyota>
  ```

  The CLI refuses a missing, failing, or mismatched evaluation report; see
  [`crates/ota/README.md`](../crates/ota/README.md#model-m5-5-docsm5-scale-analyticsmd-45).
- `fleet-server` enables advisory inference only with
  `--advisory-model-package <path>` and `--ota-trusted-keys <path>`; startup
  verifies the signed `model` package for target `fleet-server`, logs
  `Advisory model loaded ...`, and rejects tampered, bad-eval, wrong-target,
  or unknown-key packages with `Advisory model rejected`. Only inserted
  readings are scored; advisories log `Advisory alert ...` and are stored in
  `advisories` (never in `/faults`). `--advisory-canary-node <32 hex>`
  restricts scoring to that node until a restart without the flag.
- `GET /advisories` returns schema-1 JSON: `enabled`, the loaded `model`
  (`model_id`, `model_version`, `model_sha256`, `algorithm`), `scope` (`all`
  or `canary` with the node), and the latest 128 advisories oldest first.
  Each advisory carries `advisory_id`, `model_id`, `model_version`,
  `model_sha256`, `node`, `record`, `detected_at_ms`, `score_milli_sigma`,
  `confidence`, `routing`, and `detail`. With `--db`,
  `--readings-max-rows` (default `10000000`) and `--advisories-max-rows`
  (default `100000`) cap the SQLite tables with oldest-first eviction and
  `Evicted readings`/`Evicted advisories` log lines.
- `node-sim --replay <dataset.jsonl> [--interval-ms <n>]` publishes each
  dataset row once as an ordinary v1 `Telemetry` frame in file order, logs
  `Replayed N readings`, and exits; `--interval-ms` (default `1000`)
  overrides `NIXY_INTERVAL_MS`.
- `apps/dashboard` polls `GET /advisories` and renders the read-only
  `id="advisory-alerts"` panel (model/version/scope, confidence, routing,
  `Needs Human Inspection`, `Advisory analytics unavailable`).
- `bench/fixtures/analytics/` holds the deterministic synthetic fixtures:
  `dataset-normal-v1.jsonl`, `dataset-eval-v1.jsonl`,
  `dataset-eval-fail-v1.jsonl`, golden `model-v1.json`, `model-eval-v1.json`,
  `model-eval-fail-v1.json`, `advisory-replay-v1.jsonl` for `node-sim
  --replay`, and the signed `model-v1*.nixyota` packages built with the
  test-only seed in `bench/fixtures/ota/`.
  `bench/fixtures/dashboard/advisories.json` feeds the dashboard check.
- `bash bench/check-advisory.sh` and `bash bench/check-scale.sh` exercise the
  advisory path and the storage/ingestion measurements described above.
- Full contracts:
  [`crates/features/README.md`](../crates/features/README.md),
  [`crates/inference/README.md`](../crates/inference/README.md),
  [`apps/model-trainer/README.md`](../apps/model-trainer/README.md),
  [`apps/fleet-server/README.md`](../apps/fleet-server/README.md#advisory-inference),
  [`apps/dashboard/README.md`](../apps/dashboard/README.md#advisory-alerts),
  [`apps/node-sim/README.md`](../apps/node-sim/README.md#replay-mode), and
  [`crates/storage/README.md`](../crates/storage/README.md#advisories-and-caps).

## Running the browser-controlled bench

After building the native binaries and dashboard as above, run
`./target/debug/bench-controller` from the repo root. Open
[Simulator](http://127.0.0.1:8081/simulator). All three managed processes start
OFF. Switch them ON and open the [managed dashboard](http://127.0.0.1:8081/dashboard).
This link redirects to the fleet server on port `8082`, which must be ON.
The manual bench still uses port `8080`; only the controller's own processes
appear in the simulator.

The controller creates a per-run temporary directory and passes `--spool` and
`--db` paths inside it to the managed gateway and server (it logs `Bench data
directory: <path>` at startup). The same paths are reused across restarts
within a run, so a managed server that is turned OFF and ON keeps its committed
readings; a new controller run starts with an empty spool and database.

Try turning the fleet server OFF with the managed dashboard open. The
dashboard reports that the API is unavailable; the simulator remains
available. Turn the server ON and data resumes without restarting the other
two components. Turning the STM32 or gateway OFF leaves the dashboard up,
but telemetry becomes stale after five seconds without readings. The
dashboard reports telemetry freshness and API reachability; the simulator
reports local process state, not hardware health. OFF is abrupt process
termination.

The Gateway card controls the native gateway process, not an emulated
Raspberry Pi. Raspberry Pi is the first hardware target. The loopback bench
tests Zenoh forwarding, not hardware interfaces or radio behavior. It cannot
validate BLE, Zigbee, LoRa, or wired bus support.

Use Ctrl+C in the controller terminal to stop the controller and its managed
processes. `bash bench/check-controller.sh` uses the same managed ports
(`8081`, `8082`, and `17448`); stop the controller before running that test.
The check verifies that stopping the node or gateway makes telemetry stale
without clearing recent readings, and that restarting it restores live data.

## Adding a component

1. Use the component directory in the [monorepo layout](../README.md#monorepo-layout).
   Start with the first working behavior described in its README.
2. Add a `Cargo.toml` and register the component in the
   [root workspace](../Cargo.toml) when it has buildable code. Host definitions
   and empty source placeholders stay outside Cargo.
3. Keep target-specific dependencies in the packages that use them. Keep
   native workspace checks passing and add package-specific target checks
   when firmware or WASM packages land.

The gateway spool and fleet SQLite store from the M1 slice are documented
under [Running the local bench](#running-the-local-bench). Use the
[M1 acceptance criteria](architecture.md#milestones) to verify the whole path.

## Adding a sensor or gateway link

Follow the [link boundaries](architecture.md#sensor-links-and-gateway-uplinks).
For the first supported device on a new link:

1. Document the link's role, required hardware, framing and identity mapping,
   authentication or commissioning, and supported commands. Record limits
   that affect behavior, such as packet size, link rate, or sleep cycles.
2. Keep decoding in the adapter. Test known frames, malformed input, and
   retries or reconnects using captured non-sensitive frames or fixtures.
3. Keep the existing Zenoh bench passing. On hardware, cut the sensor link
   and gateway uplink separately: sensor-link loss stops new input; uplink
   loss should still allow collection, durable buffering, and replay after
   recovery. Record which behavior was simulated and which
   was verified on the device.

## Preparing a field deployment

Complete the [deployment profile and evidence review](deployment-profiles.md#release-evidence)
before a field pilot or release. Record environmental limits, sensor workload
budgets, intended use, applicable requirements, and how each claim will be
verified. Do not treat bench or simulator results as hardware qualification.
