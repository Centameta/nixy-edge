//! Links the board memory map into the Cortex-M firmware.

fn main() {
    if std::env::var("TARGET").as_deref() == Ok("thumbv7m-none-eabi") {
        let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo provides manifest path");
        println!("cargo::rerun-if-changed=memory.x");
        println!("cargo::rustc-link-search={manifest}");
        println!("cargo::rustc-link-arg-bin=stm32-node=-Tlink.x");
    }
}
