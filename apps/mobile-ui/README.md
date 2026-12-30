# mobile-ui

Local PWA view for `mobile-gateway` (nixy-edge M3-8, M4-10): live temperature
plot, upload queue history, Requested / Desired / Applied configuration per
node, and the OTA Updates section. Forms post new interval requests to
`/api/config/request`, raw package bytes to `/api/ota/packages`, and
`device_id` + `sha256` delivery requests to `/api/ota/deliver`.

A Leptos CSR app, browser-only (`[[bin]] required-features = ["browser"]`),
served by `mobile-gateway` at `GET /`.

## Build

```sh
cargo build --locked -p mobile-ui --target wasm32-unknown-unknown --features browser
(cd apps/mobile-ui && trunk build --locked)
```

`dist/` is the deployable app shell; serve it on the same origin as
`mobile-gateway` and open it in a browser. Physical phone install and
validation are hardware-gated; see
[hosts/mobile/README.md](../../hosts/mobile/README.md).

## Updates

The Updates section polls `GET /api/ota` once a second alongside the M3
endpoints:

- `id="ota-packages"` lists cached packages (`sha256` prefix, kind, target,
  version, label, size) and a file input that POSTs the selected package's raw
  bytes to `POST /api/ota/packages`.
- `id="ota-deliveries"` lists each delivery (`device_id`, `version <n>`,
  `pending` / `installed` / `rolled_back` / `failed`, and `reported` /
  `unreported`) and has a form that posts `device_id` + `sha256` to
  `POST /api/ota/deliver`.
- When the gateway reports `enabled: false`, the section shows `OTA disabled`
  and hides the forms.

`bench/check-mobile-ui.sh` serves `bench/fixtures/mobile/ota.json` at
`/api/ota` through `bench/serve-mobile-fixture.py` and asserts the fixture
packages and deliveries. `bench/check-mobile-ota.sh` uses the built `dist/`
and exercises mobile-assisted delivery end to end through `mobile-gateway`.

## PWA

`trunk build` copies the PWA shell into `dist/` alongside the hashed JS/CSS/WASM
bundles, so the whole directory is deployable as-is.

- `manifest.webmanifest` — standalone app, `start_url "/"`, 192×192 and
  512×512 icons under `icons/`; linked as `/manifest.webmanifest`.
- `sw.js` — precaches the app shell (`/`, `/index.html`, the manifest, and the
  icons), caches same-origin static assets at runtime, and never caches
  `/api/*`. The page is loaded from the gateway whenever it answers, so an
  updated gateway shows its new page at once; the saved copy is for offline use. After `navigator.serviceWorker.ready`, `<html data-sw="registered">`.

## Checks

```sh
cargo clippy --locked -p mobile-ui --target wasm32-unknown-unknown --features browser -- -D warnings
(cd apps/mobile-ui && trunk build --locked)
bash bench/check-mobile-ui.sh
bash bench/check-mobile-ota.sh
cargo test --workspace --locked
cargo fmt --all --check
```

`bench/check-mobile-ui.sh` renders the built `dist/` against the fixture API in
headless Chrome or Chromium; set `CHROME` when no browser is on the `PATH`.
`bench/check-mobile-ota.sh` also needs the built `dist/`.
