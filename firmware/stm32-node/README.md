# STM32 node

The first sensor node is an STM32 NUCLEO-F103RB with a BME280 breakout on
I2C1. Use Embassy for the sensor loop and reuse `wire-protocol` for telemetry.
Use the [LabWired reference scenario](../../third_party/labwired/examples/nucleo-f103rb-bme280/README.md)
as a starting point for the board and sensor wiring.

## Run the firmware smoke test

From the Nixy Edge root:

```sh
cargo xtask firmware-check
```

This builds the firmware and the in-tree LabWired CLI before running the
scenario. See the [development guide](../../docs/development.md#running-the-headless-circuit-lab-reference)
for artifact paths.

The test sets the modeled BME280 to 31.5 °C before boot and checks the
exact version-one telemetry bytes on USART2, printed as hex for the test
console. This uses the full STM32F103RB model because the narrower chip-ID
fixture lacks the debug control registers Embassy touches on startup.
The firmware uses the Embassy blocking HAL: BME280 is initialised once, then
sampled every configured interval (1 s for the reference device; the test's CONFIG line
requests 10 ms). Each frame is `TELEMETRY <hex>\r\n` with an incrementing
record id, and the boot frame is byte-identical to the golden packet in
`docs/m2-hardware-recovery.md`.
A field-link UART protocol runs on the same USART2: `CONFIG <hex>\r\n`
installs a higher-revision `DesiredConfig` for this node, which the node
acknowledges with `APPLIED <hex>` and applies (new reporting interval takes
effect immediately). The receiver runs from its interrupt and has a 512-byte
buffer, because the F103 USART itself holds one byte. There is no executor dependency and no debug text on
USART2.

The node ID and the interval before the first `CONFIG` come from a
[device description](../../docs/sim-slice.md#device-description-v0) at build
time.

## Boot-prefix identity

Two 32-byte boot-prefix slots start two 1 KiB flash pages: `0x0801_FC00` (A) and
`0x0801_F400` (B). `memory.x` keeps the firmware below both. Each slot holds
a 20-byte record: magic `NIXYBOOT` (8 bytes ASCII), the boot prefix as a
little-endian `u64` (8 bytes), and the IEEE CRC-32 of magic+prefix
(little-endian, 4 bytes). The layout, encoding, validation, and boot
selection are pure logic in `src/identity.rs`; `src/flash.rs` holds the
STM32F103 FPEC sequence (unlock `KEYR`, clear status flags, `PER`/`AR`/`STRT`
page erase when needed, 16-bit half-word programming with `PG`, lock).

At boot the firmware reads both slots. A slot is valid when the magic matches
and the CRC checks; `current` is the highest valid prefix (blank flash means
prefix 0), which becomes this boot's record prefix, and `next = current + 1`
is persisted by `src/flash.rs` before the first telemetry frame. It always goes
to the slot that does not hold `current`, whose page is erased first unless the
slot is blank. The F1 erases whole pages, so the slots have a page each: an erase
or write that loses power leaves `current` readable, and the next boot plans the
same prefix again. No telemetry was emitted with it, because the failed boot did
not get past its write. Blank flash programs `1` into slot A.

After programming, the slot is read back and verified for magic, CRC, and
prefix. A failed write or verification resets the node after a minute without
emitting any telemetry (fail closed), so a record id is never reused with a new
value. Each page is erased at most once per two boots (1 KiB, ~10k erase cycles on
the F1 datasheet order) — acceptable for a bench node and a wear risk to
revisit for long-lived deployments.

The LabWired script asserts slot A holds magic `NIXY` (`0x0801_FC00` =
`0x5958494E`) and prefix 1 (`0x0801_FC08` = 1) after first boot, while the
first telemetry frame stays the golden packet (prefix 0, sequence 1). Host
tests cover the slot logic without a board:

```sh
cargo test --locked -p stm32-node
```

Repeated-boot persistence and flash wear are covered by the host slot tests
and the physical two-boot check in M2-14.

While the sensor does not answer at startup, the node tries again every second.
The user LED (LD2, PA5) is on until the node starts reporting; the field link
stays silent, because it carries protocol lines only.

None of this has run on a board yet: LabWired queues injected bytes, so it cannot
show a lost byte, and it does not cut the power.

Physical UART validation on a real bench board (termios, link-loss timing,
physical field link) is pending (M2-14); this README covers LabWired scope
only.

Then run the same firmware on the physical board and verify telemetry reaches
the gateway on a Raspberry Pi after adding a field adapter.

## MCU OTA and bootloader

The signed MCU path from the [M4 signed OTA plan](../../docs/m4-signed-ota.md)
§4.7 (container slice M4-13; physical validation M4-H2/M4-H3):

- **Package and signature.** A `stm32-node` package (`target` `stm32f103rb`)
  carries the raw MCU image in a `NIXYOTA1` container. `crates/ota` verifies
  the container Ed25519 signature and the manifest `image_sha512` /
  `image_signature` (Ed25519 over the 64-byte SHA-512 digest, matching Embassy
  Boot 0.7's `ed25519-dalek` `verify_and_mark_updated` convention).
  `cargo xtask ota-image --image <bin> --version <n> --label <l> --target
  stm32f103rb --key-file <seed> --key-id <k> --out <file>` builds a signed
  package; see [`crates/ota/README.md`](../../crates/ota/README.md).
- **Bootloader layout.** [`firmware/stm32-bootloader`](../stm32-bootloader/README.md)
  is a compile/link-verified Embassy Boot evaluation for the STM32F103RB with
  host-tested layout constants: bootloader `0x0800_0000..0x0800_4000`
  (16 KiB), Active `0x0800_4000..0x0800_F000` (44 KiB), DFU
  `0x0800_F000..0x0801_A800` (46 KiB), Embassy Boot State
  `0x0801_F800..0x0801_FC00` (1 KiB), and the existing Boot-prefix identity
  page `0x0801_FC00..0x0802_0000` (1 KiB), disjoint from State. The default
  LabWired build and `cargo xtask firmware-check` stay at `0x0800_0000`;
  moving the OTA-enabled app to Active (`0x0800_4000`) is part of M4-H2.
- **Container checks.** `bash bench/check-ota-mcu.sh` runs the `crates/ota`
  MCU fixture tests, the bootloader host layout tests, and both
  `thumbv7m-none-eabi` release builds. It does not flash or run the board:
  signature enforcement in the app's `FirmwareUpdater`, swap, revert, and
  power-loss behavior are hardware-gated (M4-H2/M4-H3).

## Physical validation (M4-H2)

Not yet recorded — hardware-gated. The exact hardware, procedure, and values to
record are in the
[M4 signed OTA plan §6.2](../../docs/m4-signed-ota.md#62-stm32-signed-firmware-install-and-rollback-through-embassy-boot-m4-h2):
bootloader and baseline active image flashed, signed v2 image installed through
Embassy Boot, tampered/wrong-target/wrong-version images rejected, and a
failed-health v3 reverted on the next reset.

Append the M4-H2 run here with the board serial, `probe-rs` version,
bootloader/active/DFU addresses and sizes, package/image SHA-256s,
signature/key id, accepted-swap and rejected-image log excerpts, revert
behavior and boot times, and the exact firmware feature/build used. Keep
physical evidence separate from container results.

## Physical evidence (M4-H3)

Not yet recorded — hardware-gated. The power-loss procedure is in the
[M4 signed OTA plan §6.3](../../docs/m4-signed-ota.md#63-stm32-power-loss-during-swap-and-real-bootloader-behavior-m4-h3):
power cut during DFU write, during swap, and during revert, repeated at least
three times each.

Append each cycle's observed image version, bootloader state, boot result, and
log excerpt here and in
[`firmware/stm32-bootloader/README.md`](../stm32-bootloader/README.md). Do not
claim power-loss durability from container checks.
