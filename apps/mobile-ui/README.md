# mobile-ui

Local PWA view for `mobile-gateway` (nixy-edge M3-8): live temperature plot,
upload queue history, and Requested / Desired / Applied configuration per
node, plus a form that posts new interval requests to `/api/config/request`.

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

## PWA

`trunk build` copies the PWA shell into `dist/` alongside the hashed JS/CSS/WASM
bundles, so the whole directory is deployable as-is.

- `manifest.webmanifest` — standalone app, `start_url "/"`, 192×192 and
  512×512 icons under `icons/`; linked as `/manifest.webmanifest`.
- `sw.js` — precaches the app shell (`/`, `/index.html`, the manifest, and the
  icons), caches same-origin static assets at runtime, and never caches
  `/api/*`. After `navigator.serviceWorker.ready`, `<html data-sw="registered">`.

## Checks

```sh
cargo clippy --locked -p mobile-ui --target wasm32-unknown-unknown --features browser -- -D warnings
(cd apps/mobile-ui && trunk build --locked)
bash bench/check-mobile-ui.sh
cargo test --workspace --locked
cargo fmt --all --check
```

`bench/check-mobile-ui.sh` renders the built `dist/` against the fixture API in
headless Chrome or Chromium; set `CHROME` when no browser is on the `PATH`.
