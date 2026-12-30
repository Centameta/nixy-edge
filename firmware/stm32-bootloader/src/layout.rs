//! STM32F103RB flash layout for the Embassy Boot bootloader.
//!
//! Candidate partition table from `docs/m4-signed-ota.md` §4.7.2. The
//! constants are plain data so host tests can check the Embassy Boot
//! requirements (page alignment, DFU headroom, state words, disjoint regions)
//! without a board. `memory.x` repeats the same addresses as linker symbols
//! for `BootLoaderConfig::from_linkerfile_blocking`; a host test keeps the two
//! in sync.

/// Base address of the STM32F103RB internal flash.
pub const FLASH_BASE: u32 = 0x0800_0000;
/// One past the last byte of the 128 KiB internal flash.
pub const FLASH_END: u32 = 0x0802_0000;
/// Total internal flash size in bytes (128 KiB).
pub const FLASH_SIZE: u32 = FLASH_END - FLASH_BASE;
/// Erase page size of the STM32F103RB flash (1 KiB).
pub const PAGE_SIZE: u32 = 1024;
/// Minimum program write size of the STM32F103RB flash (16-bit half-word).
pub const WRITE_SIZE: u32 = 2;
/// `NorFlash::WRITE_SIZE` of embassy-stm32 0.6.0's `Flash` driver for the
/// STM32F103RB: each write call programs two 16-bit half-words.
///
/// Embassy Boot sizes its state words by the driver's `WRITE_SIZE`, so the
/// state partition must hold `STATE_WORDS * DRIVER_WRITE_SIZE` bytes. The
/// plan's §4.7.2 table counted 2-byte words; the real driver needs twice the
/// bytes (still well inside the 1 KiB state page).
pub const DRIVER_WRITE_SIZE: u32 = 4;

/// Bootloader partition start: `0x0800_0000`.
pub const BOOTLOADER_START: u32 = 0x0800_0000;
/// Bootloader partition end: `0x0800_4000` (16 KiB).
pub const BOOTLOADER_END: u32 = 0x0800_4000;
/// Active (running application) partition start: `0x0800_4000`.
pub const ACTIVE_START: u32 = 0x0800_4000;
/// Active partition end: `0x0800_F000` (44 KiB).
pub const ACTIVE_END: u32 = 0x0800_F000;
/// DFU (staged update) partition start: `0x0800_F000`.
pub const DFU_START: u32 = 0x0800_F000;
/// DFU partition end: `0x0801_A800` (46 KiB).
pub const DFU_END: u32 = 0x0801_A800;
/// Start of the boot-prefix page with slot B: `0x0801_F400`.
pub const BOOT_PREFIX_B_START: u32 = 0x0801_F400;
/// End of the boot-prefix page with slot B: `0x0801_F800`.
pub const BOOT_PREFIX_B_END: u32 = 0x0801_F800;
/// Embassy Boot state partition start: `0x0801_F800`.
pub const STATE_START: u32 = 0x0801_F800;
/// State partition end: `0x0801_FC00` (1 KiB).
pub const STATE_END: u32 = 0x0801_FC00;
/// Start of the boot-prefix page with slot A: `0x0801_FC00`, the last page.
pub const BOOT_PREFIX_START: u32 = 0x0801_FC00;
/// End of the boot-prefix page with slot A: `0x0802_0000`.
pub const BOOT_PREFIX_END: u32 = 0x0802_0000;

/// Bootloader partition size in bytes (16 KiB).
pub const BOOTLOADER_SIZE: u32 = BOOTLOADER_END - BOOTLOADER_START;
/// Active partition size in bytes (44 KiB).
pub const ACTIVE_SIZE: u32 = ACTIVE_END - ACTIVE_START;
/// DFU partition size in bytes (46 KiB).
pub const DFU_SIZE: u32 = DFU_END - DFU_START;
/// State partition size in bytes (1 KiB).
pub const STATE_SIZE: u32 = STATE_END - STATE_START;
/// Boot-prefix identity page size in bytes (1 KiB).
pub const BOOT_PREFIX_SIZE: u32 = BOOT_PREFIX_END - BOOT_PREFIX_START;

/// One flash partition from the §4.7.2 table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// Partition name as written in the plan.
    pub name: &'static str,
    /// First flash address of the partition.
    pub start: u32,
    /// One past the last flash address of the partition.
    pub end: u32,
}

impl Partition {
    /// Partition size in bytes.
    pub const fn size(&self) -> u32 {
        self.end - self.start
    }
}

/// The six §4.7.2 partitions in address order.
pub const PARTITIONS: [Partition; 6] = [
    Partition {
        name: "bootloader",
        start: BOOTLOADER_START,
        end: BOOTLOADER_END,
    },
    Partition {
        name: "active",
        start: ACTIVE_START,
        end: ACTIVE_END,
    },
    Partition {
        name: "dfu",
        start: DFU_START,
        end: DFU_END,
    },
    Partition {
        name: "boot-prefix-b",
        start: BOOT_PREFIX_B_START,
        end: BOOT_PREFIX_B_END,
    },
    Partition {
        name: "state",
        start: STATE_START,
        end: STATE_END,
    },
    Partition {
        name: "boot-prefix-a",
        start: BOOT_PREFIX_START,
        end: BOOT_PREFIX_END,
    },
];

/// Number of state words Embassy Boot 0.7 needs for an Active partition of
/// `active_size` bytes with `page_size` erase pages.
///
/// Embassy Boot writes one magic word, one progress-validity word, and then
/// two progress words per Active page for swapping plus two for reverting:
/// `2 + 4 * (active_size / page_size)` words. A word is the state partition's
/// `NorFlash::WRITE_SIZE` bytes.
pub const fn state_words(active_size: u32, page_size: u32) -> u32 {
    2 + 4 * (active_size / page_size)
}

/// State words needed for the 44 KiB Active partition: `2 + 4 * 44 = 178`.
pub const STATE_WORDS: u32 = state_words(ACTIVE_SIZE, PAGE_SIZE);
/// State bytes counted with 2-byte half-word words (the plan's §4.7.2 figure):
/// 356 bytes of 1 KiB.
pub const STATE_HALFWORD_BYTES: u32 = STATE_WORDS * WRITE_SIZE;
/// State bytes with embassy-stm32's 4-byte driver write size: 712 bytes of
/// 1 KiB.
pub const STATE_BYTES: u32 = STATE_WORDS * DRIVER_WRITE_SIZE;

#[cfg(test)]
mod tests {
    use super::*;

    /// Return the `name = value;` linker symbol from `memory.x`.
    fn memory_x_symbol(name: &str) -> u32 {
        let memory_x = include_str!("../memory.x");
        for line in memory_x.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix(name) else {
                continue;
            };
            let Some(value) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            let value = value.trim().trim_end_matches(';').trim();
            let hex = value.strip_prefix("0x").unwrap_or(value);
            return u32::from_str_radix(hex, 16).unwrap_or_else(|_| panic!("bad value for {name}"));
        }
        panic!("memory.x does not define {name}");
    }

    /// Return the `FLASH` region's origin and length from `memory.x`.
    fn memory_x_flash() -> (u32, u32) {
        let memory_x = include_str!("../memory.x");
        for line in memory_x.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("FLASH") else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix(':') else {
                continue;
            };
            let mut origin = None;
            let mut length = None;
            for field in rest.split(',') {
                let Some((key, value)) = field.split_once('=') else {
                    continue;
                };
                let value = value.trim();
                match key.trim() {
                    "ORIGIN" => origin = Some(parse_number(value)),
                    "LENGTH" => length = Some(parse_number(value)),
                    _ => {}
                }
            }
            if let (Some(origin), Some(length)) = (origin, length) {
                return (origin, length);
            }
        }
        panic!("memory.x has no FLASH region");
    }

    /// Parse `0x08000000` or `16K` from the linker script.
    fn parse_number(value: &str) -> u32 {
        if let Some(hex) = value.strip_prefix("0x") {
            return u32::from_str_radix(hex, 16).expect("hex value");
        }
        if let Some(kib) = value.strip_suffix('K') {
            return kib.parse::<u32>().expect("K value") * 1024;
        }
        value.parse::<u32>().expect("decimal value")
    }

    #[test]
    fn partitions_are_page_aligned() {
        for partition in PARTITIONS {
            assert_eq!(
                partition.start % PAGE_SIZE,
                0,
                "{} start is not page aligned",
                partition.name
            );
            assert_eq!(
                partition.end % PAGE_SIZE,
                0,
                "{} end is not page aligned",
                partition.name
            );
            assert!(
                partition.end > partition.start,
                "{} is empty",
                partition.name
            );
        }
    }

    #[test]
    fn partition_sizes_match_the_plan_table() {
        assert_eq!(BOOTLOADER_SIZE, 16 * 1024);
        assert_eq!(ACTIVE_SIZE, 44 * 1024);
        assert_eq!(DFU_SIZE, 46 * 1024);
        assert_eq!(STATE_SIZE, 1024);
        assert_eq!(BOOT_PREFIX_SIZE, 1024);
        assert_eq!(FLASH_SIZE, 128 * 1024);
    }

    #[test]
    fn dfu_is_at_least_one_page_bigger_than_active() {
        const { assert!(DFU_SIZE >= ACTIVE_SIZE + PAGE_SIZE) };
        assert_eq!(DFU_SIZE - ACTIVE_SIZE, 2 * PAGE_SIZE);
    }

    #[test]
    fn state_words_fit_in_one_page() {
        assert_eq!(state_words(ACTIVE_SIZE, PAGE_SIZE), 178);
        assert_eq!(STATE_WORDS, 178);
        assert_eq!(STATE_HALFWORD_BYTES, 356);
        assert_eq!(DRIVER_WRITE_SIZE, 4);
        assert_eq!(STATE_BYTES, 712);
        const { assert!(STATE_HALFWORD_BYTES <= STATE_SIZE) };
        const { assert!(STATE_BYTES <= STATE_SIZE) };
        // The condition Embassy Boot's assert_partitions checks with the
        // driver's write size: 2 + 4 * (active / page_size) <= state capacity
        // / WRITE_SIZE, where WRITE_SIZE is 4 for embassy-stm32's Flash.
        const { assert!(STATE_WORDS <= STATE_SIZE / DRIVER_WRITE_SIZE) };
    }

    #[test]
    fn partitions_are_disjoint_and_inside_flash() {
        let mut previous_end = FLASH_BASE;
        for partition in PARTITIONS {
            assert!(
                partition.start >= previous_end,
                "{} overlaps the previous partition",
                partition.name
            );
            assert!(
                partition.end <= FLASH_END,
                "{} is outside flash",
                partition.name
            );
            previous_end = partition.end;
        }
        // The plan table leaves 19 KiB after DFU unassigned.
        assert_eq!(BOOT_PREFIX_B_START - DFU_END, 0x4C00);
    }

    #[test]
    fn state_and_boot_prefix_pages_are_disjoint() {
        const { assert!(STATE_END <= BOOT_PREFIX_START) };
        assert_eq!(BOOT_PREFIX_START, FLASH_END - PAGE_SIZE);
        assert_eq!(BOOT_PREFIX_SIZE, PAGE_SIZE);
        assert_eq!(STATE_SIZE, PAGE_SIZE);
    }

    #[test]
    fn memory_x_matches_the_layout() {
        let (origin, length) = memory_x_flash();
        assert_eq!(origin, BOOTLOADER_START);
        assert_eq!(length, BOOTLOADER_SIZE);

        assert_eq!(memory_x_symbol("__bootloader_active_start"), ACTIVE_START);
        assert_eq!(memory_x_symbol("__bootloader_active_end"), ACTIVE_END);
        assert_eq!(memory_x_symbol("__bootloader_dfu_start"), DFU_START);
        assert_eq!(memory_x_symbol("__bootloader_dfu_end"), DFU_END);
        assert_eq!(memory_x_symbol("__bootloader_state_start"), STATE_START);
        assert_eq!(memory_x_symbol("__bootloader_state_end"), STATE_END);
    }
}
