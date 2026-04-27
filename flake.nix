{
  description = "nixy-edge – Automotive fleet management daemon for NixOS-based edge devices";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-24.11";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane = {
      url = "github:ipetkov/crane";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay, crane }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "clippy" "rustfmt" ];
        };

        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        # Common build arguments
        commonArgs = {
          src = craneLib.cleanCargoSource ./.;
          buildInputs = with pkgs; [
            openssl
            pkg-config
          ] ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
            pkgs.libiconv
            pkgs.darwin.apple_sdk.frameworks.Security
            pkgs.darwin.apple_sdk.frameworks.SystemConfiguration
          ];
          nativeBuildInputs = with pkgs; [
            pkg-config
          ];
        };

        # Build the workspace
        nixy-edge = craneLib.buildPackage (commonArgs // {
          pname = "nixy-edge";
          cargoExtraArgs = "--bin nixy-edge";
        });

      in
      {
        # ── Packages ──────────────────────────────────────────────────────────
        packages = {
          inherit nixy-edge;
          default = nixy-edge;
        };

        # ── Checks (run with `nix flake check`) ───────────────────────────────
        checks = {
          # Build
          inherit nixy-edge;

          # Run the full Cargo test suite
          nixy-edge-tests = craneLib.cargoTest (commonArgs // {
            cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          });

          # Clippy lints (MISRA-inspired strict mode)
          nixy-edge-clippy = craneLib.cargoClippy (commonArgs // {
            cargoArtifacts = craneLib.buildDepsOnly commonArgs;
            cargoClippyExtraArgs = "--all-targets -- -D warnings";
          });

          # Rustfmt check
          nixy-edge-fmt = craneLib.cargoFmt commonArgs;
        };

        # ── Development shell ─────────────────────────────────────────────────
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            rustToolchain
            pkg-config
            openssl
            # CAN bus tools
            can-utils
            # MQTT testing
            mosquitto
          ];

          shellHook = ''
            echo "nixy-edge development shell"
            echo "Rust $(rustc --version)"
            echo ""
            echo "Useful commands:"
            echo "  cargo build          – build all crates"
            echo "  cargo test           – run all tests"
            echo "  cargo clippy         – run lints"
            echo "  cargo doc --open     – open API docs"
            echo "  mosquitto            – start local MQTT broker"
            echo "  cansend can0 ...     – send test CAN frame"
          '';
        };
      }
    ) //
    {
      # ── NixOS module ─────────────────────────────────────────────────────────
      nixosModules.default = { config, lib, pkgs, ... }:
        let
          cfg = config.services.nixy-edge;
        in
        {
          options.services.nixy-edge = {
            enable = lib.mkEnableOption "nixy-edge automotive fleet management daemon";

            package = lib.mkPackageOption self.packages.${pkgs.system} "nixy-edge" { };

            configFile = lib.mkOption {
              type = lib.types.path;
              description = "Path to the nixy-edge TOML configuration file.";
              example = "/etc/nixy-edge/config.toml";
            };

            user = lib.mkOption {
              type = lib.types.str;
              default = "nixy-edge";
              description = "User account under which nixy-edge runs.";
            };

            group = lib.mkOption {
              type = lib.types.str;
              default = "nixy-edge";
              description = "Group under which nixy-edge runs.";
            };
          };

          config = lib.mkIf cfg.enable {
            users.users.${cfg.user} = {
              isSystemUser = true;
              group = cfg.group;
              description = "nixy-edge service user";
              extraGroups = [ "dialout" ]; # CAN bus access
            };

            users.groups.${cfg.group} = { };

            systemd.services.nixy-edge = {
              description = "nixy-edge Automotive Fleet Management Daemon";
              wantedBy = [ "multi-user.target" ];
              after = [ "network.target" "can.service" ];

              serviceConfig = {
                Type = "simple";
                User = cfg.user;
                Group = cfg.group;
                ExecStart = "${cfg.package}/bin/nixy-edge --config ${cfg.configFile}";
                Restart = "on-failure";
                RestartSec = "5s";

                # Hardening (ISO 26262 §8.4 – software isolation)
                NoNewPrivileges = true;
                PrivateTmp = true;
                ProtectSystem = "strict";
                ProtectHome = true;
                ReadWritePaths = [ "/var/lib/nixy-edge" ];

                # Logging
                StandardOutput = "journal";
                StandardError = "journal";
                SyslogIdentifier = "nixy-edge";
              };

              environment = {
                RUST_LOG = "info";
              };
            };

            # Ensure the state directory exists
            systemd.tmpfiles.rules = [
              "d /var/lib/nixy-edge 0750 ${cfg.user} ${cfg.group} -"
            ];
          };
        };
    };
}
