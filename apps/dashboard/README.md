# Dashboard

The Leptos/WASM dashboard displays the bench topology, latest temperature, and
a chart of recent readings from the fleet server API. It polls once a second
and marks the path stale if the server has not received a reading for five
seconds. It keeps the last readings visible without guessing which component
stopped. Below the chart it lists the faults the fleet server detected, newest
first, with their fault IDs. The Simulator shows local process states separately.
Multiple nodes, replay status, and device configuration are planned.

See the [local bench guide](../../docs/development.md#running-the-local-bench)
for build and run commands.

`bash bench/check-dashboard.sh` renders the built dashboard in headless Chrome
or Chromium from a fixture and checks the temperature and every fault ID.
