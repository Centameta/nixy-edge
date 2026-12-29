//! Links the STM32F103RB memory map and Embassy Boot partition symbols into
//! the bootloader firmware.
//!
//! The same linker script as `firmware/stm32-node`: `memory.x` is found on the
//! manifest search path and `link.x` from `cortex-m-rt` includes it.

use std::env;
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let target = env::var("TARGET")?;
    if target != "thumbv7m-none-eabi" {
        return Ok(());
    }
    let manifest = env::var("CARGO_MANIFEST_DIR")?;
    println!("cargo::rerun-if-changed=memory.x");
    println!("cargo::rustc-link-search={manifest}");
    println!("cargo::rustc-link-arg-bin=stm32-bootloader=-Tlink.x");
    Ok(())
}
