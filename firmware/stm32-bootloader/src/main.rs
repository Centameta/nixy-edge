//! Embassy Boot bootloader for the NUCLEO-F103RB (STM32F103RB).
//!
//! On reset the bootloader reads the Embassy Boot state partition, completes
//! a pending swap or revert of the Active/DFU partitions, and jumps into the
//! application at [`layout::ACTIVE_START`]. The partition table and the
//! `__bootloader_*` linker symbols come from `docs/m4-signed-ota.md` §4.7.2
//! (`memory.x`). A preparation error halts instead of jumping.
#![no_std]
#![no_main]

use core::cell::RefCell;

use cortex_m_rt::entry;
use embassy_boot::BootError;
use embassy_boot_stm32::{BootLoader, BootLoaderConfig};
use embassy_stm32::flash::Flash;
use embassy_stm32::mode::Blocking;
use embassy_sync::blocking_mutex::Mutex;
use embedded_storage::nor_flash::NorFlash;
use panic_halt as _;
use stm32_bootloader::layout;

/// Swap buffer size: one 1 KiB flash page, a multiple of `PAGE_SIZE` and of
/// the flash write size as Embassy Boot requires.
const BUFFER_SIZE: usize = layout::PAGE_SIZE as usize;

/// The STM32F103RB flash driver must use the erase page and write sizes the
/// layout and the state-word calculation assume.
const _: () =
    assert!(<Flash<'static, Blocking> as NorFlash>::ERASE_SIZE as u32 == layout::PAGE_SIZE);
const _: () =
    assert!(<Flash<'static, Blocking> as NorFlash>::WRITE_SIZE as u32 == layout::DRIVER_WRITE_SIZE);

/// Stop without jumping into an unprepared active partition.
fn halt() -> ! {
    loop {
        cortex_m::asm::wfi();
    }
}

/// Jump into the application at the start of the Active partition.
///
/// Embassy Boot needs this one unsafe call to load the application's vector
/// table; it never returns.
#[allow(unsafe_code)]
fn jump_to_active(loader: BootLoader) -> ! {
    // SAFETY: `layout::ACTIVE_START` is the active partition start defined by
    // memory.x and checked by the host layout tests; `try_prepare` prepared the
    // partitions for this boot, and jumping is the last action before the app.
    unsafe { loader.load(layout::ACTIVE_START) }
}

#[entry]
fn main() -> ! {
    let board = embassy_stm32::init(Default::default());
    let flash = Flash::new_blocking(board.FLASH);
    let flash = Mutex::new(RefCell::new(flash));

    let config = BootLoaderConfig::from_linkerfile_blocking(&flash, &flash, &flash);
    let prepared: Result<BootLoader, BootError> =
        BootLoader::try_prepare::<_, _, _, BUFFER_SIZE>(config);
    match prepared {
        Ok(loader) => jump_to_active(loader),
        Err(_) => halt(),
    }
}
