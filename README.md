# nixy-edge

A Rust-first platform for collecting and managing data at sites that cannot
depend on internet access. This clean-slate workspace replaces the unused
automotive prototype. The [Centameta blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html)
informs the roadmap.

**Current status: foundation.** The workspace provides the versioned demo wire
contract and build checks. The Zenoh gateway, simulators, cloud receiver, and
dashboard are not implemented yet.

## Development

Enter the pinned environment with `nix develop`, or use Rustup with the
repository's toolchain file. Run the same checks as CI:

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo check --locked -p wire-protocol --target thumbv7em-none-eabihf
cargo check --locked -p wire-protocol --target wasm32-unknown-unknown
```

See the [architecture and milestone roadmap](docs/architecture.md).
