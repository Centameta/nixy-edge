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
effect immediately). There is no executor dependency and no debug text on
USART2.

The node ID and the interval before the first `CONFIG` come from a
[device description](../../docs/sim-slice.md#device-description-v0) at build
time.

## Boot-prefix identity

The last 1 KiB flash page (`0x0801_FC00..0x0801_FFFF`) holds two 32-byte
boot-prefix slots at `0x0801_FC00` (A) and `0x0801_FC20` (B). Each slot holds
a 20-byte record: magic `NIXYBOOT` (8 bytes ASCII), the boot prefix as a
little-endian `u64` (8 bytes), and the IEEE CRC-32 of magic+prefix
(little-endian, 4 bytes). The layout, encoding, validation, and boot
selection are pure logic in `src/identity.rs`; `src/flash.rs` holds the
STM32F103 FPEC sequence (unlock `KEYR`, clear status flags, `PER`/`AR`/`STRT`
page erase when needed, 16-bit half-word programming with `PG`, lock).

At boot the firmware reads both slots. A slot is valid when the magic matches
and the CRC checks; `current` is the highest valid prefix (blank flash means
prefix 0), which becomes this boot's record prefix, and `next = current + 1`
is persisted by `src/flash.rs` before the first telemetry frame. With one
valid slot, `next` is programmed into the other slot when it is blank. With
two valid slots, the page is erased and slot A is programmed. Blank flash
programs `1` into slot A. A torn (non-blank, invalid) slot cannot be
programmed over on the F1 FPEC, so it is reclaimed by erasing the page and
programming slot A while the valid slot's prefix stays this boot's `current`;
the next boot then alternates from a clean page.

After programming, the slot is read back and verified for magic, CRC, and
prefix. A failed write or verification halts the node without emitting any
telemetry (fail closed), so a record id is never reused with a new value. The
page is erased at most once per two boots (1 KiB page, ~10k erase cycles on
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

Physical UART validation on a real bench board (termios, link-loss timing,
physical field link) is pending (M2-14); this README covers LabWired scope
only.

Then run the same firmware on the physical board and verify telemetry reaches
the gateway on a Raspberry Pi after adding a field adapter. Signed firmware
updates and rollback are a later milestone.
