# Dashboard

The Leptos/WASM dashboard displays the bench topology, latest temperature, and
a chart of recent readings from the fleet server API. It polls once a second
and marks the path stale if the server has not received a reading for five
seconds. It keeps the last readings visible without guessing which component
stopped. Below the chart it lists the faults the fleet server detected, newest
first, with their fault IDs. The Simulator shows local process states separately.
Multiple nodes, replay status, and device configuration are planned.

## OTA updates

Below the faults, a read-only `id="ota-status"` section polls `GET /ota/status`
once a second:

- Packages show the `sha256` prefix, kind, target, version, label, and size.
- Devices show `device_id`, kind, target, installed `version <n>`, device
  state, `online` / `stale` heartbeat, and detail.
- Rollouts show the rollout id, kind, target, version, state (`in_progress` /
  `paused` / `completed`), canary device, and each device's state and detail.
- When the fleet server reports `enabled: false` or the request fails, the
  section shows `OTA updates unavailable`.

There are no rollout controls: command authorization is still open.

## Advisory alerts

Below the fault list, a read-only `id="advisory-alerts"` section polls
`GET /advisories` once a second:

- When the fleet server reports `enabled: false` or the request fails, the
  section shows `Advisory analytics unavailable`.
- When enabled, it shows the model id, `version <n>`, and the scope (`all
  nodes` or `canary <node prefix>`).
- Each advisory shows its confidence band (`high` / `medium` / `low`), routing
  (`Advisory` or `Needs Human Inspection`), node and record, score in
  milli-sigma, detail, and advisory ID.
- Low-confidence and novel advisories render the literal text `Needs Human
  Inspection`.

Advisories are decision support only: there are no advisory action buttons or
device commands.

See the [local bench guide](../../docs/development.md#running-the-local-bench)
for build and run commands.

`bash bench/check-dashboard.sh` renders the built dashboard in headless Chrome
or Chromium from the fixtures in `bench/fixtures/dashboard` (including
`ota.json` for the OTA panel and `advisories.json` for the advisory alerts
panel) and checks the latest temperature, every fault ID, the OTA status
panel, and the advisory alerts panel. Build the dashboard with
`(cd apps/dashboard && trunk build --locked)`; set `CHROME` when no browser is
on the `PATH`.
