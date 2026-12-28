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
