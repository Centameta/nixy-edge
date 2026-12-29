# Mobile phone deployment (hardware-gated)

Own the phone-side deployment of `apps/mobile-gateway` and the
`apps/mobile-ui` PWA on a physical Android phone. The container-verifiable M3
slice (M3-1..M3-13) is checked without hardware; the procedures below need an
Android phone, Termux, Chrome, and the Pi gateway and fleet server on the same
LAN.

The exact hardware, procedures, and values to record are in the
[M3 mobile gateway plan](../../docs/m3-mobile-gateway.md#6-physical-phone-validation-hardware-gated):

- [§6.1 Phone install, PWA, LAN sync, background limits, battery (M3-H1)](../../docs/m3-mobile-gateway.md#61-phone-install-pwa-lan-sync-background-limits-battery-m3-h1)
- [§6.2 Real radio, BLE/GPS/battery measurements (M3-H2)](../../docs/m3-mobile-gateway.md#62-real-radio-blegpsbattery-measurements-m3-h2)

## Build for the phone

Every CI run attaches `nixy-phone-arm64-v8a` to its `Workspace` run: the gateway
for 64-bit ARM Android 11 or newer, the web app in `ui/`, `BUILD` (commit and
tool versions), and `SHA256SUMS`. Download it instead of compiling on the
phone. On a computer with the Android NDK, `bash hosts/mobile/build.sh` makes
the same archive in `target/phone/`.

## Check a device

`hosts/mobile/phone-check.py` installs that build in Termux on the Android
device that `adb` reaches, runs the gateway, fleet server, and simulated node on
this computer, and checks:

1. the package arrives intact and starts inside Termux
2. readings reach the phone and are stored once
3. the web app opens in Chrome
4. unsent readings survive a server outage and a killed gateway
5. the phone reconnects by itself after airplane mode
6. an interval request that is out of date is refused, a new one applied
7. what Android does with the gateway in the background; this one is a
   measurement, and only failing to recover afterwards counts as a failure

`agent.sh` runs in Termux and starts the gateway there, so that Android treats
it as an app. A program started by `adb shell` would escape the limits that
matter here. Results, logs, and a screenshot go to `target/phone-runs/`.

CI does this on an Android 12 emulator for every code change (job `android`,
artifact `phone-run`). An emulator has Android's app limits but no real radio or
battery, and not the phone maker's own battery manager.

## Arrival day

The bench phone is a OnePlus Nord N20 5G (GN2200). It shipped with Android 11,
and OnePlus promised one update, to Android 12.

**Safety:** the Zenoh link has no login or encryption yet. Use a private Wi-Fi,
open no router ports, and use a phone without personal accounts on it.

By hand, once:

1. Install all system updates and charge the phone.
2. Join the same private Wi-Fi as the Ubuntu computer. Guest networks often
   keep devices from reaching each other.
3. Install Termux from [F-Droid](https://f-droid.org/packages/com.termux/), not
   from the Play Store, and check that Chrome is there. Open each once and
   finish its welcome screens.
4. Tap the build number seven times to get Developer options, turn on USB
   debugging, connect the phone to the Ubuntu computer by USB, and accept its
   key. Remove the screen lock for the test, or keep the phone unlocked.

On the Ubuntu computer, with `adb` (package `adb`), this repository, and the
`nixy-phone-arm64-v8a` archive from the CI run of the same commit. In a
container, `adb` must reach the phone and TCP port 17447 must be reachable from
the Wi-Fi.

```sh
adb devices                          # one device, "device"
adb shell getprop ro.product.cpu.abi # arm64-v8a
mkdir -p target/phone/arm64-v8a
tar -C target/phone/arm64-v8a -xzf nixy-phone-arm64-v8a.tar.gz
(cd apps/dashboard && trunk build --locked) # the fleet server needs it

# M3-H1a: $LAN is this computer's Wi-Fi address, such as 192.168.1.20
phone_check() {
  python3 hosts/mobile/phone-check.py --package target/phone/arm64-v8a --computer "$LAN" "$@"
}
phone_check                                       # smoke run, a few minutes
phone_check --background-s 900                    # 15 minutes in Doze
phone_check --background-s 900 --wake-lock        # the same with a wake lock

# Then the same with Termux exempt from battery limits
adb shell dumpsys deviceidle whitelist +com.termux
phone_check --background-s 900 --wake-lock

# Battery: turn on Wireless debugging, `adb pair` and `adb connect`, unplug
phone_check --wake-lock --battery-min 30
```

Keep the cable in for every run but the battery one: airplane mode also cuts
`adb` over Wi-Fi, so the battery run skips it.

If Android refuses to start the gateway, build it in Termux instead
([plan §6.1](../../docs/m3-mobile-gateway.md#61-phone-install-pwa-lan-sync-background-limits-battery-m3-h1))
and record that. Copy each `report.md` into the section below. For M3-H1b, start
the gateway on the Raspberry Pi as a router on port 17447 and add
`--pi <its address>`.

## Physical validation (M3-H1)

Not yet recorded — hardware-gated. Append the M3-H1 run here with the date,
commit SHA, phone model/Android version/kernel, Termux and `rustc` versions,
binary SHA-256, PWA install result, LAN sync/dedupe evidence, offline/online
and restart results, config-conflict result, background/Doze and battery
measurements, and log excerpts. Record what failed or was not observed
honestly; do not claim background reliability if Android kills the process.

## Physical measurements (M3-H2)

Not yet recorded — hardware-gated. Append the M3-H2 run here with the date,
commit SHA, device details, radio/link up-down and reconnect timings, BLE
scan availability and required permissions, GPS/battery reading availability,
and the explicit list of behaviours not claimed by M3 (no BLE link, no GPS or
phone-as-source collection, no wire-protocol change).

Physical evidence stays in these sections only and is never mixed into the
container results in the [M3 plan](../../docs/m3-mobile-gateway.md) or the
bench checks. Simulated checks never qualify a phone, its radio, its battery,
or mobile OS background behaviour.
