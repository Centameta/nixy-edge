# `crates/ota` — signed `NIXYOTA1` OTA package

Implements milestone M4-1 (container-verifiable) of the signed OTA plan:
`docs/m4-signed-ota.md` §4.2 (package format, manifest schema 1, trust model,
version rules) and §7.

## What it provides

* **Build** — `build_pi_os_package` (files + `health_check.argv`) and
  `build_stm32_node_package` (raw MCU image) compute hashes/sizes, build the
  schema-1 manifest, validate everything, and sign the container.
* **Parse** — `Package::parse` / `Package::parse_with_limit` split a
  `NIXYOTA1` container into manifest, payload, and signature, enforcing the
  header bounds and exact total length before copying.
* **Verify** — `Package::verify` validates the manifest schema/fields,
  selects the trusted key by the manifest `key_id`, verifies the container
  Ed25519 signature over `b"nixy-edge-ota-package-v1\0" || manifest_bytes`,
  then checks payload size/SHA-256, `pi-os` file sizes/hashes and
  `health_check.argv`, or `stm32-node` `image_sha512`/`image_signature`.
  `Package::verify_for` additionally enforces the device's exact kind and
  target.
* **Version rules** — `decide_version` implements the §4.2.4 ordered decision
  (`AlreadyInstalled`, `FailedUnchanged`, `Downgrade`, `VersionConflict`,
  `Accept`) over active/previous/failed `VersionRecord`s.
* **MCU helpers** — `mcu_image_digest`, `sign_mcu_image`,
  `verify_mcu_image_signature` implement the Embassy Boot 0.7 convention.

## Container format (§4.2.1)

All integers are little-endian:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | Magic ASCII `NIXYOTA1` |
| 8 | 2 | Format version `u16` = 1 |
| 10 | 4 | `manifest_len` `u32` (1..=65,536) |
| 14 | 4 | `payload_len` `u32` (1..=max package bytes) |
| 18 | `manifest_len` | Manifest JSON (UTF-8) |
| 18 + `manifest_len` | `payload_len` | Payload bytes |
| 18 + `manifest_len` + `payload_len` | 64 | Ed25519 signature |

The total file length must equal `18 + manifest_len + payload_len + 64`; any
truncation, trailing bytes, or length mismatch is rejected before allocation
beyond the configured cap. The default package cap is 64 MiB
(`DEFAULT_MAX_PACKAGE_BYTES`); `parse_with_limit` takes a caller-supplied cap.

The container signature is Ed25519 over
`b"nixy-edge-ota-package-v1\0" || manifest_bytes` (`SIGNATURE_DOMAIN`). The
manifest commits to `payload_sha256` and `payload_size`; the verifier checks
the payload hash and size after verifying the signature. The manifest
`key_id` selects the trusted public key.

## Manifest schema 1 (§4.2.2)

Common fields (all required; unknown fields are rejected):

| Field | Type | Rule |
| --- | --- | --- |
| `schema` | integer | Must be `1`; unknown schemas rejected. |
| `kind` | string | `"pi-os"` or `"stm32-node"`. |
| `target` | string | 1..=64 chars `[a-z0-9-]`; `pi-os` uses `"pi-gateway"`, `stm32-node` uses `"stm32f103rb"`. Device compares exact string. |
| `version` | integer | `u32`, `> 0`; monotonic release number. |
| `label` | string | 1..=64 printable ASCII chars (no control characters), e.g. `"0.3.0"`. |
| `key_id` | integer | `u32`, `> 0`; selects the trusted key. |
| `payload_sha256` | string | 64 lowercase hex chars; must equal SHA-256(payload). |
| `payload_size` | integer | `u32`, `> 0`; must equal `payload_len` and actual payload length. |

### `pi-os`

| Field | Rule |
| --- | --- |
| `files` | 1..=256 entries in payload order: `{"path": "...", "size": n, "sha256": "<64 hex>", "mode": 420 \| 493}`. Paths are relative, non-empty, no leading `/`, no `.` or `..` component, no `\` or NUL. `mode` is `0644` (`420`) or `0755` (`493`). Concatenated file sizes equal `payload_size`; each file's bytes match its hash. |
| `health_check` | `{"argv": ["bin/health-check", ...]}`: 1..=16 argv strings, each a relative path or argument with no `..` component and no leading `/`; `argv[0]` must name a file present in `files`. Executed directly (no shell) with `cwd = releases/<version>`. Timeout is the agent's `--health-timeout-ms` (default 5000 ms). |

Example:

```json
{
  "schema": 1,
  "kind": "pi-os",
  "target": "pi-gateway",
  "version": 1,
  "label": "0.3.0",
  "key_id": 1,
  "payload_sha256": "2c9846325a96aec121f4afb82f209f379def5c790d659c46af4a307ef7255edc",
  "payload_size": 36,
  "files": [
    { "path": "bin/health-check", "size": 17, "sha256": "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb", "mode": 493 },
    { "path": "etc/nixy.conf", "size": 19, "sha256": "ececb56fc8a3e3d3698acf4254886891cc291d563a74a49b9066f5f9de01977a", "mode": 420 }
  ],
  "health_check": { "argv": ["bin/health-check"] }
}
```

### `stm32-node`

| Field | Rule |
| --- | --- |
| `image_sha512` | 128 lowercase hex chars; must equal SHA-512(payload). |
| `image_signature` | 128 lowercase hex chars; Ed25519 signature over the 64-byte `SHA-512(payload)` digest, matching Embassy Boot 0.7's `ed25519-dalek` `verify_and_mark_updated` convention. Verified with the `key_id` key. |

Example:

```json
{
  "schema": 1,
  "kind": "stm32-node",
  "target": "stm32f103rb",
  "version": 1,
  "label": "0.3.0",
  "key_id": 2,
  "payload_sha256": "3a78f5c69b0c07242073caab3df0b236550eddece0d1e6ea736dc4acf894532e",
  "payload_size": 29,
  "image_sha512": "aa5009a46091e5091d5fbdcc78980c70aa961baba84ba6ec07a8929c19f5ae3068f64af8f15d0fc7e48538772a01f12d28536bc7f0a6eafc79f351679c4d7000",
  "image_signature": "dc632b2f3543e0d58b18c2045762476b8d19f497613c757a575a43cfd1ae4661f7b7b4659e8a1a66db1815f70317d17f715817d552c6091c53e2ba392ab84300"
}
```

## Trust store (§4.2.3)

`TrustStore::from_json_bytes` parses the `--trusted-keys` JSON array of
1..=4 entries:

```json
[
  { "key_id": 1, "public_key": "<64 hex>" },
  { "key_id": 2, "public_key": "<64 hex>" },
  { "key_id": 3, "public_key": "<64 hex>" }
]
```

`key_id`s are restricted to `1..=4`, must be unique, and each `public_key` is
a 32-byte Ed25519 verifying key. An unknown manifest `key_id` is rejected with
`OtaError::UnknownKeyId`.

## Verification order

1. Manifest schema/common/kind-specific field validation (`schema`, `kind`,
   `target`, `version`, `label`, `key_id`, hex fields, paths, modes, argv,
   file sizes).
2. Trusted-key lookup by the manifest `key_id` (unknown → rejected).
3. Container Ed25519 signature over `SIGNATURE_DOMAIN || manifest_bytes`.
4. Payload size and SHA-256, then kind-specific checks: `pi-os` per-file
   slices in payload order (size + SHA-256) and `health_check.argv[0]`
   presence; `stm32-node` `image_sha512` and `image_signature` over the
   SHA-512 digest.
5. `verify_for` compares the manifest `kind` and `target` to the device's
   expected values (`WrongKind` / `WrongTarget`).

## Version rules (§4.2.4)

`decide_version(&VersionState, VersionRecord)` applies, in order:

1. `version == active.version` and same hash → `AlreadyInstalled`.
2. `version == failed.version` and same hash → `FailedUnchanged`.
3. `version < max(active, previous, failed)` → `Downgrade`.
4. `version == max(active, previous, failed)` with a different hash →
   `VersionConflict`.
5. Otherwise `Accept`.

`Manifest::version_record()` / `Package::version_record()` decode the manifest
`version` and `payload_sha256` into a `VersionRecord`.

## MCU image signature

`stm32-node` image signatures are Ed25519 over the raw 64-byte SHA-512 digest
of the MCU image bytes, matching Embassy Boot 0.7's `ed25519-dalek`
`verify_and_mark_updated` convention (`hash::<Sha512>(update_len, ...)` then
`public_key.verify(&message, &signature)`).

## Signing CLI (`cargo xtask ota-package` / `ota-image`)

M4-2 adds two `xtask` subcommands that wrap the builders above:

```sh
# pi-os package from a payload directory
cargo xtask ota-package --kind pi-os --target pi-gateway --version <n> \
  --label <label> --key-file <32-byte seed> --key-id <k> \
  --payload-dir <dir> --health-check <relative argv0> \
  [--health-arg <arg> ...] --out <file>

# stm32-node package from a raw MCU image
cargo xtask ota-image --image <bin> --version <n> --label <label> \
  --target stm32f103rb --key-file <seed> --key-id <k> --out <file>
```

* `--key-file` is read as **raw bytes** and must be exactly 32 bytes (an
  Ed25519 seed); other sizes and missing files are rejected.
* `--payload-dir` walks every regular file recursively in sorted relative-path
  order (`bin/health-check` < `etc/nixy.conf`, ...). Files must be mode
  `0644` or `0755`; symlinks, other modes, and empty directories are rejected.
  The manifest `files` entries use those paths and modes.
* `--health-check` is the relative `argv[0]` and must name a payload file;
  each `--health-arg` is appended to `health_check.argv`.
* `--version` and `--key-id` must be `> 0`; `--target` and `--label` follow the
  schema-1 rules in §4.2.2. `ota-package` accepts only `--kind pi-os`.
* Output is deterministic: identical inputs produce identical package bytes
  and signature, so re-running the CLI regenerates committed fixtures exactly.

## Fixtures (`bench/fixtures/ota/`)

Committed deterministic fixtures from plan §5.1 (tiny test scripts/config, no
secrets). The seed is explicitly **test-only and non-secret** — never valid
for a field deployment:

* `test-seed.txt` — exactly 32 ASCII bytes
  `nixy-edge-test-only-seed-0000001` (key id `1`, the pi-os test key).
* `test-trusted-keys.json` — trust store for key ids `1` (pi-os), `2`
  (stm32-node; 32 bytes of `0x22`, matching the crate golden test), and `3`
  (rotation test key; 32 bytes of `0x33`; no fixture is signed with it).
* `payload-v1/` … `payload-v7/` and `payload-v5-other/` — tiny pi-os bundles
  with `bin/health-check` (exit 0), `bin/health-check-fail` (exit 1),
  `bin/health-check-slow` (`sleep 30`), and `etc/nixy.conf`; the manifest's
  `health_check.argv` selects the behavior per fixture.
* `mcu-image-v1.bin` — deterministic 29-byte raw MCU test image.

| Fixture | Kind | Target | Version | Label | Key | Health argv | Purpose |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `pi-os-v1.nixyota` | `pi-os` | `pi-gateway` | 1 | `0.1.0` | 1 | `bin/health-check ok` | first install |
| `pi-os-v2.nixyota` | `pi-os` | `pi-gateway` | 2 | `0.2.0` | 1 | `bin/health-check` | upgrade |
| `pi-os-v2-tampered.nixyota` | `pi-os` | `pi-gateway` | 2 | `0.2.0` | 1 | `bin/health-check` | last payload byte flipped, signature unchanged → verify fails |
| `pi-os-v3-wrong-target.nixyota` | `pi-os` | `pi-gateway-02` | 3 | `0.3.0` | 1 | `bin/health-check` | `wrong_target` gate |
| `pi-os-v4-bad-health.nixyota` | `pi-os` | `pi-gateway` | 4 | `0.4.0` | 1 | `bin/health-check-fail` | health check exits 1 → rollback |
| `pi-os-v5.nixyota` | `pi-os` | `pi-gateway` | 5 | `0.5.0` | 1 | `bin/health-check` | upgrade |
| `pi-os-v5-other.nixyota` | `pi-os` | `pi-gateway` | 5 | `0.5.0-other` | 1 | `bin/health-check` | same version, different payload → `version_conflict` |
| `pi-os-v6-slow-health.nixyota` | `pi-os` | `pi-gateway` | 6 | `0.6.0` | 1 | `bin/health-check-slow` | sleeps 30 s → kill during `activating` |
| `pi-os-v7.nixyota` | `pi-os` | `pi-gateway` | 7 | `0.7.0` | 1 | `bin/health-check` | post-recovery update |
| `mcu-v1.nixyota` | `stm32-node` | `stm32f103rb` | 1 | `0.3.0` | 2 | — | valid MCU package |
| `mcu-v1-tampered.nixyota` | `stm32-node` | `stm32f103rb` | 1 | `0.3.0` | 2 | — | last image byte flipped, signature unchanged → verify fails |

Tampered fixtures are the valid fixture with the **last payload byte XOR
`0x01`** and the trailing 64-byte signature unchanged.

Regeneration (from the repository root; `mcu-seed.bin` is the 32-byte `0x22`
key id 2 seed, kept out of the repository because only the explicit ASCII
test-only seed is committed):

```sh
F=bench/fixtures/ota
cargo xtask ota-package --kind pi-os --target pi-gateway --version 1 --label 0.1.0 \
  --key-file $F/test-seed.txt --key-id 1 --payload-dir $F/payload-v1 \
  --health-check bin/health-check --health-arg ok --out $F/pi-os-v1.nixyota
# ...same pattern for v2..v7, v5-other, and the v3/v4/v6 variants...
cargo xtask ota-image --image $F/mcu-image-v1.bin --version 1 --label 0.3.0 \
  --target stm32f103rb --key-file mcu-seed.bin --key-id 2 --out $F/mcu-v1.nixyota
```

`crates/ota/tests/fixtures.rs` verifies every valid fixture with
`test-trusted-keys.json`, asserts the tampered fixtures fail with
`PayloadHashMismatch` and an unchanged signature, checks the payload
directories/health scripts, and pins each fixture's golden SHA-256.
`xtask/tests/ota_cli.rs` regenerates every committed fixture byte for byte
through the CLI, rejects non-32-byte seeds, and rejects invalid CLI inputs.

## Determinism

Manifest JSON is serialized in the fixed schema-1 field order, Ed25519 signing
is deterministic, and `golden_package_bytes` asserts exact byte vectors for a
fixed `pi-os` package and a fixed `stm32-node` package (test-only seed
`nixy-edge-test-only-seed-0000001`, never valid for a field deployment).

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
