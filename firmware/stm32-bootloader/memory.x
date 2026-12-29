/* STM32F103RB (128 KiB flash, 1 KiB pages) Embassy Boot partition table
 * from docs/m4-signed-ota.md §4.7.2. The bootloader links into the first
 * 16 KiB; the __bootloader_* symbols are read by
 * BootLoaderConfig::from_linkerfile_blocking in src/main.rs.
 * Keep in sync with src/layout.rs (checked by host tests). */
MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 16K
  RAM : ORIGIN = 0x20000000, LENGTH = 20K
}

__bootloader_active_start = 0x08004000;
__bootloader_active_end = 0x0800F000;
__bootloader_dfu_start = 0x0800F000;
__bootloader_dfu_end = 0x0801A800;
__bootloader_state_start = 0x0801F800;
__bootloader_state_end = 0x0801FC00;
