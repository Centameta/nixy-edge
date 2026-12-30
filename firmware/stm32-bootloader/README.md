# STM32 bootloader (Embassy Boot)

The bootloader for the NUCLEO-F103RB (`stm32f103rb`) sensor node. It evaluates
and builds [Embassy Boot](https://github.com/embassy-rs/embassy/tree/main/embassy-boot)
for the MCU OTA path in [`docs/m4-signed-ota.md`](../../docs/m4-signed-ota.md)
§4.7.2, with the flash partition table as host-tested constants.

This crate is a **buildable evaluation**: it links for `thumbv7m-none-eabi`
and its layout math is unit-tested on the host, but it has not been flashed or
run on a board. Real swap, revert, and power-loss behavior is hardware-gated
(see [Hardware gate](#hardware-gate)).

## Embassy Boot evaluation

Crates (resolved versions in `Cargo.lock`):

- `embassy-boot` 0.7.0 with the `ed25519-dalek` feature (the signature
  verification path the app's `FirmwareUpdater::verify_and_mark_updated` uses)
- `embassy-boot-stm32` 0.8.0
- `embassy-stm32` 0.6.0 with `stm32f103rb` and `unstable-pac`
- `embassy-sync` 0.8.0
- `embedded-storage` 0.3.2

What the container verifies:

- `cargo test --locked -p stm32-bootloader` runs the host layout tests in
  `src/layout.rs` (alignment, DFU headroom, state words, disjoint regions,
  boot-prefix page, and a check that `memory.x` matches the constants).
- `cargo build --locked -p stm32-bootloader --features firmware --target
  thumbv7m-none-eabi --release` links the bootloader against `memory.x` and
  `cortex-m-rt`'s `link.x`. The linked ELF's loadable flash is 12,656 bytes
  (`.vector_table` + `.text` + `.rodata`), inside the 16 KiB bootloader
  partition with about 3.7 KiB headroom. The linker script would fail the
  build if it overflowed the 16 KiB `FLASH` region.
- `src/main.rs` (behind the `firmware` feature) calls
  `BootLoaderConfig::from_linkerfile_blocking(&flash, &flash, &flash)` and
  `BootLoader::try_prepare::<_, _, _, 1024>(config)`, then jumps with
  `BootLoader::load(layout::ACTIVE_START)` through one documented
  `#[allow(unsafe_code)]` helper (`jump_to_active`). A preparation error halts
  instead of panicking or jumping.
- `bench/check-ota-mcu.sh` runs the `crates/ota` MCU fixture tests, the layout
  tests, and both `thumbv7m-none-eabi` release builds.

Findings and differences from the plan's §4.7.2 estimates:

- **State word size is 4 bytes, not 2.** Embassy Boot sizes its state words by
  the flash driver's `NorFlash::WRITE_SIZE`. `embassy-stm32` 0.6.0's `Flash`
  driver for the STM32F103RB reports `WRITE_SIZE = 4` (two 16-bit half-words
  per write call; the FPEC itself programs 2-byte half-words). Embassy Boot's
  state words are therefore `2 + 4 * (44 KiB / 1 KiB) = 178` words × 4 bytes =
  **712 bytes**, not the 356 bytes counted with 2-byte words. Both fit the
  1 KiB state page; the layout is unchanged, and `src/main.rs` has a
  compile-time assertion that the driver's `ERASE_SIZE` and `WRITE_SIZE` match
  `layout::PAGE_SIZE` and `layout::DRIVER_WRITE_SIZE`.
- **Swap buffer.** `BootLoader::try_prepare` is called with `BUFFER_SIZE =
  1024`, one flash page (a multiple of the erase page and the 4-byte write
  size).
- **Verification feature.** `embassy-boot`'s `ed25519-dalek` feature is
  enabled here as planned; the bootloader's own path only reads the state
  partition and swaps/reverts. Signature verification happens in the
  application's `FirmwareUpdater` (M4-H2).
- **No hardware evidence yet.** Compile/link only: swap, revert, boot-prefix
  persistence, and power loss are unproven until M4-H2/M4-H3.

## Flash layout

STM32F103RB internal flash (128 KiB, 1 KiB pages, 2-byte FPEC half-word
programming), from `docs/m4-signed-ota.md` §4.7.2:

| Partition | Range | Size | Notes |
| --- | --- | --- | --- |
| Bootloader | `0x0800_0000..0x0800_4000` | 16 KiB | Linked ELF uses 12,656 bytes. |
| Active | `0x0800_4000..0x0800_F000` | 44 KiB | Running `stm32-node` application. |
| DFU | `0x0800_F000..0x0801_A800` | 46 KiB | Staged update; at least Active + 1 page (45 KiB). |
| Boot-prefix identity (B) | `0x0801_F400..0x0801_F800` | 1 KiB | Slot B of the `NIXYBOOT` record. |
| State | `0x0801_F800..0x0801_FC00` | 1 KiB | Embassy Boot state words: 178 × 4 bytes = 712 bytes ≤ 1 KiB. |
| Boot-prefix identity (A) | `0x0801_FC00..0x0802_0000` | 1 KiB | Slot A of the `NIXYBOOT` record; disjoint from State. |

The table leaves 19 KiB after DFU end unassigned (as in the plan); the host tests assert the regions are disjoint and page-aligned.

`memory.x` defines the `FLASH` region as the 16 KiB bootloader partition plus
the linker symbols `__bootloader_{active,dfu,state}_{start,end}` that
`BootLoaderConfig::from_linkerfile_blocking` reads. `src/layout.rs` holds the
same addresses and a host test fails if `memory.x` drifts from them. The
default non-bootloader `stm32-node` build and the LabWired
`cargo xtask firmware-check` scenario stay at `0x0800_0000`; moving the
OTA-enabled app to `0x0800_4000` is part of the hardware card.

## Build and test

From the Nixy Edge root:

```sh
cargo test --locked -p stm32-bootloader
cargo clippy --locked -p stm32-bootloader --features firmware --target thumbv7m-none-eabi --release -- -D warnings
cargo build --locked -p stm32-bootloader --features firmware --target thumbv7m-none-eabi --release
bash bench/check-ota-mcu.sh
```

The ELF lands at `target/thumbv7m-none-eabi/release/stm32-bootloader`. The
`firmware` feature is required for the binary, so a host build only compiles
the layout library.

## Hardware gate

The following are **not** verified in the container and need the owner's
NUCLEO-F103RB (M4-H2/M4-H3, see `docs/m4-signed-ota.md` §6):

1. Measure the bootloader's real flash size on the board (probe-rs) and
   confirm it fits the 16 KiB bootloader partition; adjust the layout in
   `src/layout.rs`, `memory.x`, and the plan if it does not.
2. Link and flash the OTA-enabled `stm32-node` application at Active
   (`0x0800_4000`), verify the `__bootloader_*` symbols and the state words
   on real flash, and confirm the boot-prefix page at `0x0801_FC00` stays
   intact.
3. Prove a valid swap, a forced revert (app fails to call `mark_booted()`),
   and power loss during DFU write, swap, and revert. Record the evidence and
   the exact layout used; do not claim power-loss safety from container
   checks.
