{
  description = "nixy-edge workspace for offline telemetry and device management";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, rust-overlay, ... }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
    in {
      devShells = nixpkgs.lib.genAttrs systems (system:
        let
          pkgs = import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; };
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          default = pkgs.mkShell { packages = [ rust pkgs.trunk ]
            # GDB for `cargo xtask debug`; Nix has none for Apple processors.
            ++ pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.gdb ]; };
        in {
          inherit default;
          # The Dockerfile's shell: everything `scripts/try.sh` and the slice
          # need on a bare machine. Chromium renders the dashboard for the checks.
          try = pkgs.mkShell {
            inputsFrom = [ default ];
            packages = [ pkgs.python3 pkgs.git pkgs.curl ]
              ++ pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.chromium ];
          };
        });
    };
}
