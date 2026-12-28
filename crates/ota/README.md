# `crates/ota` — signed `NIXYOTA1` OTA package

Implements milestone M4-1 (container-verifiable) of the signed OTA plan:
`docs/m4-signed-ota.md` §4.2 (package format, manifest schema 1, trust model,
version rules) and §7.

## What it provides

* **Build** — assemble a `NIXYOTA1` container: `MAGIC || manifest_bytes ||
  payload || signature`. The signature (Ed25519) covers
  `b"nixy-edge-ota-package-v1\0" || manifest_bytes`.
* **Parse** — split a raw byte buffer back into manifest, payload, and
  signature (structure only; integrity is checked by `verify`).
* **Verify** — validate manifest schema/target/version rules, file hashes and
  modes (`pi-os`), MCU image SHA-512 hash + Ed25519 image signature
  (`stm32-node`), health-check `argv` (`pi-os`), and the container signature
  against a `TrustStore`. Returns the trusted `key_id` that validated.

## Format

```
offset 0  : magic "nixy-edge-ota-package-v1\0"   (21 bytes)
offset 21 : manifest JSON (schema 1)             (variable)
...       : payload bytes                         (variable)
...       : Ed25519 signature                     (64 bytes)
```

The package signature covers `magic || manifest_bytes`.

## Manifest schema 1

Two target variants:

### `pi-os`

```json
{
  "schema": 1,
  "target": "pi-os",
  "version": "1.2.3",
  "files": [
    { "path": "opt/nixy/app.bin", "mode": 0o755, "sha256": "..." }
  ],
  "health_check": {
    "command": "/usr/bin/nixy-health",
    "argv": ["/usr/bin/nixy-health", "--check"],
    "interval_sec": 30,
    "timeout_sec": 5,
    "retries": 3
  }
}
```

### `stm32-node`

```json
{
  "schema": 1,
  "target": "stm32-node",
  "version": "2.0.0",
  "image_sha512": "<128 hex chars>",
  "image_signature": "<64-byte Ed25519 signature over SHA-512(image)>"
}
```

## Trust model

Trusted signing keys are keyed by `key_id` in `1..=4`. A container verifies
only if its signature validates under one of the trusted keys; unknown
`key_id`s are rejected. Verification tries every trusted key so no key is
leaked through error differences.

## MCU image signature

`stm32-node` image signatures are Ed25519 over the raw 64-byte SHA-512 digest
of the MCU image bytes, matching Embassy Boot 0.7's
`ed25519-dalek` `verify_and_mark_updated` convention.

## Rules enforced

* Schema must be `1`; target must be `pi-os` or `stm32-node`.
* Version must parse as `major.minor.patch`.
* `pi-os` file paths: no absolute paths, no `..` components, no empty parts.
* `pi-os` file modes: regular-file bits only, owner-readable, no setuid/
  setgid/sticky.
* `pi-os` `health_check.argv` must be non-empty with non-empty entries; interval,
  timeout, and retries must be non-zero.
* `stm32-node` `image_sha512` must be 128 hex chars matching SHA-512(payload).
* `stm32-node` `image_signature` must be exactly 64 bytes and verify over the
  SHA-512 digest; a one-byte payload tamper is rejected.
* Manifest and payload are size-capped (64 KiB / 64 MiB).

## Dependencies

* `ed25519-dalek 2.2.0` (`default-features = false`, features `["digest"]`)
* `sha2 0.10`, `serde 1`, `serde_json 1`, `hex 0.4`, `thiserror 1`

All licenses (BSD-3-Clause / Apache-2.0 / MIT) are allowed by `deny.toml`.

## Running

```sh
cargo test --locked -p ota
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```

No `unwrap`/`expect`/`panic` is used in non-test code.
