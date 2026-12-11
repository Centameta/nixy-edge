# STM32 node

The first sensor node is an STM32 NUCLEO-F103RB with a BME280 breakout on
I2C1. Use Embassy for the sensor loop and reuse `wire-protocol` for telemetry.
Use the [LabWired reference scenario](https://github.com/Centameta/labwired/tree/4b5288d0466054f46aeeaee12242a4014f073edb/examples/nucleo-f103rb-bme280)
as a starting point for the board and sensor wiring.

## Run the firmware smoke test

Build the LabWired CLI from the pinned Centameta revision in a separate
checkout:

```sh
git clone https://github.com/Centameta/labwired.git
git -C labwired switch --detach 4b5288d0466054f46aeeaee12242a4014f073edb
(cd labwired && cargo build --locked -p labwired-cli)
```

From the Nixy Edge root, with that `labwired` binary on `PATH`:

```sh
cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release
labwired test --script bench/stm32-node.test.yaml --output-dir target/labwired/stm32-node
```

The test sets the modeled BME280 to 31.5 °C before boot and checks the
exact version-one telemetry bytes on USART2, printed as hex for the test
console. This uses the full STM32F103RB model because the narrower chip-ID
fixture lacks the debug control registers Embassy touches on startup.
The firmware uses the Embassy blocking HAL and reads once per boot. The
test does not establish periodic reporting, physical sensor accuracy,
stable record identity across restarts, or a gateway UART protocol.

Then run the same firmware on the physical board and verify telemetry reaches
the gateway on a Raspberry Pi after adding a field adapter. Signed firmware
updates and rollback are a later milestone.
