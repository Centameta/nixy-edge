# STM32 node

The first sensor node is an STM32 NUCLEO-F103RB with a BME280 breakout on
I2C1. Use Embassy for the sensor loop and reuse `wire-protocol` for telemetry.
Use the [LabWired reference scenario](../../third_party/labwired/examples/nucleo-f103rb-bme280/README.md)
as a starting point for the board and sensor wiring.

## Run the firmware smoke test

From the Nixy Edge root:

```sh
cargo xtask firmware-check
```

This builds the firmware and the in-tree LabWired CLI before running the
scenario. See the [development guide](../../docs/development.md#running-the-headless-circuit-lab-reference)
for artifact paths.

The test sets the modeled BME280 to 31.5 °C before boot and checks the
exact version-one telemetry bytes on USART2, printed as hex for the test
console. This uses the full STM32F103RB model because the narrower chip-ID
fixture lacks the debug control registers Embassy touches on startup.
The firmware uses the Embassy blocking HAL: BME280 is initialised once, then
sampled every configured interval (default 1 s; the test's CONFIG line
requests 10 ms). Each frame is `TELEMETRY <hex>\r\n` with an incrementing
record id, and the boot frame is byte-identical to the golden packet in
`docs/m2-hardware-recovery.md`.
A field-link UART protocol runs on the same USART2: `CONFIG <hex>\r\n`
installs a higher-revision `DesiredConfig` for node `[2; 16]`, which the node
acknowledges with `APPLIED <hex>` and applies (new reporting interval takes
effect immediately). There is no executor dependency and no debug text on
USART2.

Then run the same firmware on the physical board and verify telemetry reaches
the gateway on a Raspberry Pi after adding a field adapter. Signed firmware
updates and rollback are a later milestone.
