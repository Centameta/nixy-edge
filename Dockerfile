# Try nixy-edge with nothing installed but Docker:
#
#   docker build -t nixy-edge-try .
#   docker run --rm nixy-edge-try
#
# The image holds the repository's pinned Nix environment (the flake's `try`
# shell: the Rust toolchain, Trunk, Chromium, Python) and a warm build of the
# chain, so `docker run` only runs scripts/try.sh: a sensor swap, a circuit
# part swap and the S1 slice with its eight checks. Everything is simulation;
# see docs/sim-slice.md.
FROM nixos/nix:2.36.1

RUN echo 'experimental-features = nix-command flakes' >> /etc/nix/nix.conf

WORKDIR /nixy-edge

# Fetch the environment first, so code changes do not repeat this layer. The
# saved profile keeps it without the flake, so the rest of the store can go.
COPY flake.nix flake.lock rust-toolchain.toml ./
RUN nix develop --no-update-lock-file --profile /nix/var/nix/profiles/try path:.#try --command true \
    && nix-collect-garbage

COPY . .

# Warm every build that the try script needs, so a run starts at once. Host
# builds keep no debug info, which keeps the image a fraction of its size;
# `cargo xtask debug` uses its own firmware profile and is not affected. The
# results of this warm-up run are discarded.
ENV NIXY_AGENT=try-container NIXY_TASK=quickstart \
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
RUN nix develop /nix/var/nix/profiles/try --command bash -euo pipefail -c '\
        cargo build --locked --bins; \
        cargo xtask swap-sensor --sensor bmp280; \
        cargo xtask swap-part --part R1 --value 10.5k; \
        cargo xtask slice; \
        rm -rf target/slice-runs target/swap-runs'

ENTRYPOINT ["nix", "develop", "/nix/var/nix/profiles/try", "--command"]
CMD ["bash", "scripts/try.sh"]
