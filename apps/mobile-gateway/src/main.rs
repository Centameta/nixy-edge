//! `mobile-gateway` binary stub (M3-4).
//!
//! M3-4 delivers the durable local store in `src/store.rs`. The CLI flags,
//! Zenoh ingest/uplink, and loopback HTTP API arrive in M3-5 and M3-6; this
//! stub exists so the workspace member ships the `mobile-gateway` binary
//! name now and compiles as part of the workspace.

#[allow(dead_code)] // Wired into the binary in M3-5.
mod store;

fn main() {
    println!("mobile-gateway: local store only (M3-4); see apps/mobile-gateway/src/store.rs");
}
