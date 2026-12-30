//! Periodic temperature telemetry and UART field-link configuration for the
//! NUCLEO-F103RB sensor bench.
//!
//! The firmware initialises the BME280, trying again until it answers, reads
//! the two boot-prefix slots from flash to pick this boot's record prefix, and
//! persists the next prefix before entering the loop. It then reads USART2 for
//! `CONFIG` lines, applies a higher-revision `DesiredConfig` for this node and
//! answers `APPLIED`, and emits a `TELEMETRY` line every reporting interval. In
//! between it sleeps. USART2 carries protocol lines only; sensor or line errors
//! are dropped silently.
//!
//! The receiver runs from its interrupt: the F103 USART holds a single byte,
//! which the next one overwrites after 87 us at 115200 baud.
//!
//! A failed boot-prefix write or verification resets the node before any
//! telemetry is emitted. The user LED is on until the node reports.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};

use bme280::{Configuration, Oversampling, i2c::BME280};
use cortex_m::{
    delay::Delay,
    peripheral::{Peripherals, SCB, syst::SystClkSource},
};
use cortex_m_rt::{entry, exception};
use embassy_stm32::{
    bind_interrupts,
    gpio::{Level, Output, Speed},
    i2c, pac, peripherals, usart,
};
use embedded_hal::delay::DelayNs;
use embedded_io::{Read, ReadReady};
use panic_halt as _;
use stm32_node::flash;
use stm32_node::identity::{self, BootPlan};
use wire_protocol::{
    MAX_UART_LINE_BYTES, Message, NodeId, Reading, RecordId, decode_uart_line, encode_uart_line,
};

// `NODE` and `DEFAULT_INTERVAL_MS`, generated from the device description.
include!(concat!(env!("OUT_DIR"), "/device.rs"));

bind_interrupts!(struct Irqs {
    USART2 => usart::BufferedInterruptHandler<peripherals::USART2>;
});

/// Sleep slice; received bytes are read between slices so a `CONFIG` line
/// applies promptly.
const SLEEP_SLICE_MS: u32 = 10;

/// Core clock after reset, which also drives SysTick.
const CORE_HZ: u32 = 8_000_000;

/// Received bytes held between two reads. A slice, a measurement, and a
/// `TELEMETRY` line take about 40 ms together, which is 460 bytes.
const RX_BUFFER_BYTES: usize = 512;

/// Pause between two attempts to initialise the sensor, and before the reset
/// after a failed flash write. The latter bounds the wear of a failing page.
const RETRY_MS: u32 = 1_000;
const FLASH_RETRY_MS: u32 = 60_000;

/// Set by SysTick at the end of a sleep slice.
static SLICE_ENDED: AtomicBool = AtomicBool::new(false);

#[exception]
fn SysTick() {
    SLICE_ENDED.store(true, Ordering::Relaxed);
}

struct SensorDelay(Delay);

impl DelayNs for SensorDelay {
    fn delay_ns(&mut self, ns: u32) {
        self.0.delay_us(ns.div_ceil(1_000));
    }
}

/// Sleep for [`SLEEP_SLICE_MS`] and hand the delay back.
///
/// Interrupts stay enabled, so the receiver keeps its bytes. They are masked
/// only between the check and the `wfi`, which a pending one still ends.
fn sleep_slice(SensorDelay(delay): SensorDelay) -> SensorDelay {
    let mut syst = delay.free();
    SLICE_ENDED.store(false, Ordering::Relaxed);
    syst.set_clock_source(SystClkSource::Core);
    syst.set_reload(CORE_HZ / 1_000 * SLEEP_SLICE_MS - 1);
    syst.clear_current();
    syst.enable_interrupt();
    syst.enable_counter();
    while !SLICE_ENDED.load(Ordering::Relaxed) {
        cortex_m::interrupt::free(|_| {
            if !SLICE_ENDED.load(Ordering::Relaxed) {
                cortex_m::asm::wfi();
            }
        });
    }
    syst.disable_counter();
    syst.disable_interrupt();
    SensorDelay(Delay::new(syst, CORE_HZ))
}

/// Sleep for `ms`, in slices.
fn sleep(mut delay: SensorDelay, ms: u32) -> SensorDelay {
    for _ in 0..ms / SLEEP_SLICE_MS {
        delay = sleep_slice(delay);
    }
    delay
}

/// Start over without having emitted anything on the field link.
fn reset_later(delay: SensorDelay) -> ! {
    sleep(delay, FLASH_RETRY_MS);
    SCB::sys_reset();
}

/// Read both boot-prefix slots and plan this boot's record prefix.
fn boot_plan() -> Option<BootPlan> {
    let slot_a = flash::read_slot(identity::Slot::A);
    let slot_b = flash::read_slot(identity::Slot::B);
    identity::plan_boot(&slot_a, &slot_b).ok()
}

/// Record identity: the 8-byte boot prefix followed by the 8-byte sequence.
fn record_id(prefix: u64, sequence: u64) -> RecordId {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&prefix.to_be_bytes());
    bytes[8..].copy_from_slice(&sequence.to_be_bytes());
    RecordId(bytes)
}

/// Write one field-link line on USART2 and wait for it to leave the shifter.
///
/// This feeds the transmitter itself. Embassy's buffered one clears TC by
/// writing the status register, and LabWired's F103 model sends a byte for that.
fn write_line(message: &Message) {
    let usart = pac::USART2;
    let mut buffer = [0; MAX_UART_LINE_BYTES];
    let line = encode_uart_line(message, &mut buffer).expect("bench field-link line fits buffer");
    for &byte in line {
        while !usart.sr().read().txe() {}
        usart.dr().write(|w| w.set_dr(u16::from(byte)));
    }
    while !usart.sr().read().tc() {}
}

/// Take one received byte without blocking.
fn read_byte(uart: &mut usart::BufferedUart<'_>) -> Option<u8> {
    let mut byte = [0];
    match uart.read_ready() {
        Ok(true) if uart.read(&mut byte).is_ok() => Some(byte[0]),
        _ => None,
    }
}

/// Non-blocking RX line assembler and configuration state for the field link.
struct FieldLink {
    buffer: [u8; MAX_UART_LINE_BYTES],
    len: usize,
    discarding: bool,
    applied_revision: u32,
    interval_ms: u32,
}

impl FieldLink {
    fn new() -> Self {
        Self {
            buffer: [0; MAX_UART_LINE_BYTES],
            len: 0,
            discarding: false,
            applied_revision: 0,
            interval_ms: DEFAULT_INTERVAL_MS,
        }
    }

    /// Consume every byte received so far. Complete lines are decoded
    /// and an applicable `DesiredConfig` is answered with `APPLIED`; malformed
    /// and overlong lines are discarded and the assembler resynchronises on the
    /// next newline.
    fn poll(&mut self, uart: &mut usart::BufferedUart<'_>) {
        while let Some(byte) = read_byte(uart) {
            if byte == b'\n' {
                if !self.discarding && self.len < self.buffer.len() {
                    self.buffer[self.len] = byte;
                    self.len += 1;
                    self.apply_line();
                }
                self.len = 0;
                self.discarding = false;
            } else if self.discarding {
                continue;
            } else if self.len < self.buffer.len() {
                self.buffer[self.len] = byte;
                self.len += 1;
            } else {
                self.discarding = true;
                self.len = 0;
            }
        }
    }

    fn apply_line(&mut self) {
        let Ok(Message::DesiredConfig(config)) = decode_uart_line(&self.buffer[..self.len]) else {
            return;
        };
        if config.node != NODE || config.revision.get() <= self.applied_revision {
            return;
        }
        self.applied_revision = config.revision.get();
        self.interval_ms = config.interval_ms.get();
        write_line(&Message::AppliedConfig(config));
    }
}

impl Default for FieldLink {
    fn default() -> Self {
        Self::new()
    }
}

#[entry]
fn main() -> ! {
    let board = embassy_stm32::init(Default::default());
    let core = Peripherals::take().expect("core peripherals available");
    let mut delay = SensorDelay(Delay::new(core.SYST, CORE_HZ));
    let mut not_reporting = Output::new(board.PA5, Level::High, Speed::Low);
    // Unused: `write_line` feeds the transmitter.
    let mut tx_buffer = [0; 1];
    let mut rx_buffer = [0; RX_BUFFER_BYTES];
    let mut uart = usart::BufferedUart::new(
        board.USART2,
        board.PA3,
        board.PA2,
        &mut tx_buffer,
        &mut rx_buffer,
        Irqs,
        usart::Config::default(),
    )
    .expect("valid bench UART configuration");
    let bus = i2c::I2c::new_blocking(board.I2C1, board.PB8, board.PB9, Default::default());
    let mut sensor = BME280::new_secondary(bus);
    // The field link carries protocol lines only, so the LED is the one sign of
    // a sensor that does not answer.
    while sensor
        .init_with_config(
            &mut delay,
            Configuration::default().with_temperature_oversampling(Oversampling::Oversampling1X),
        )
        .is_err()
    {
        delay = sleep(delay, RETRY_MS);
    }

    // Record identity must be durable before the first telemetry frame: a
    // failed write or read-back verification starts over instead of reusing a
    // prefix that could collide with an earlier boot's records.
    let Some(plan) = boot_plan() else {
        reset_later(delay)
    };
    if flash::persist(&plan.write).is_err() {
        reset_later(delay);
    }
    let boot_prefix = plan.current;
    not_reporting.set_low();

    let mut link = FieldLink::new();
    let mut sequence = 1_u64;
    let mut elapsed_ms = 0_u32;

    loop {
        link.poll(&mut uart);
        if elapsed_ms >= link.interval_ms {
            elapsed_ms = 0;
            if let Ok(reading) = sensor.measure(&mut delay)
                && (-40.0..=85.0).contains(&reading.temperature)
            {
                let scaled = reading.temperature * 100.0;
                let temperature_centi_c = (scaled + 0.5_f32.copysign(scaled)) as i16;
                let message = Message::Telemetry(Reading {
                    node: NODE,
                    record: record_id(boot_prefix, sequence),
                    temperature_centi_c,
                });
                write_line(&message);
                sequence += 1;
            }
            continue;
        }
        delay = sleep_slice(delay);
        elapsed_ms = elapsed_ms.saturating_add(SLEEP_SLICE_MS);
    }
}
