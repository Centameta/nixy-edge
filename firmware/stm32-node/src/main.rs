//! One-shot temperature telemetry for the NUCLEO-F103RB sensor bench.
#![no_std]
#![no_main]

use bme280::{Configuration, Oversampling, i2c::BME280};
use cortex_m::{delay::Delay, peripheral::Peripherals};
use cortex_m_rt::entry;
use embassy_stm32::{i2c, usart};
use embedded_hal::delay::DelayNs;
use panic_halt as _;
use wire_protocol::{Message, NodeId, Reading, RecordId, encode};

struct SensorDelay(Delay);

impl DelayNs for SensorDelay {
    fn delay_ns(&mut self, ns: u32) {
        self.0.delay_us(ns.div_ceil(1_000));
    }
}

fn sample(
    bus: i2c::I2c<'_, embassy_stm32::mode::Blocking, i2c::Master>,
    delay: &mut SensorDelay,
) -> Result<i16, &'static [u8]> {
    let mut sensor = BME280::new_secondary(bus);
    sensor
        .init_with_config(
            delay,
            Configuration::default().with_temperature_oversampling(Oversampling::Oversampling1X),
        )
        .map_err(|_| &b"ERROR: BME280 initialization failed\r\n"[..])?;
    let reading = sensor
        .measure(delay)
        .map_err(|_| &b"ERROR: BME280 acquisition failed\r\n"[..])?;
    if !(-40.0..=85.0).contains(&reading.temperature) {
        return Err(b"ERROR: BME280 temperature out of range\r\n");
    }
    let scaled = reading.temperature * 100.0;
    Ok((scaled + 0.5_f32.copysign(scaled)) as i16)
}

#[entry]
fn main() -> ! {
    let board = embassy_stm32::init(Default::default());
    let core = Peripherals::take().expect("core peripherals available");
    let mut delay = SensorDelay(Delay::new(core.SYST, 8_000_000));
    let mut uart = usart::UartTx::new_blocking(board.USART2, board.PA2, Default::default())
        .expect("valid bench UART configuration");
    let bus = i2c::I2c::new_blocking(board.I2C1, board.PB8, board.PB9, Default::default());

    match sample(bus, &mut delay) {
        Ok(temperature_centi_c) => {
            let message = Message::Telemetry(Reading {
                node: NodeId([2; 16]),
                record: RecordId(1_u128.to_be_bytes()),
                temperature_centi_c,
            });
            let mut buffer = [0; 64];
            let packet = encode(&message, &mut buffer).expect("bench packet fits buffer");
            let mut hex = [0; 128];
            let digits = b"0123456789abcdef";
            for (byte, encoded) in packet.iter().zip(hex.as_chunks_mut::<2>().0) {
                encoded[0] = digits[usize::from(byte >> 4)];
                encoded[1] = digits[usize::from(byte & 0x0f)];
            }
            uart.blocking_write(b"TELEMETRY ").expect("UART write");
            uart.blocking_write(&hex[..packet.len() * 2])
                .expect("UART packet write");
            uart.blocking_write(b"\r\n").expect("UART newline write");
        }
        Err(error) => uart.blocking_write(error).expect("UART error write"),
    }
    uart.blocking_flush().expect("UART flush");
    loop {
        cortex_m::asm::wfi();
    }
}
