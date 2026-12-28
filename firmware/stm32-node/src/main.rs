//! Periodic temperature telemetry and UART field-link configuration for the
//! NUCLEO-F103RB sensor bench.
//!
//! The firmware initialises the BME280 once, reads the two-slot boot-prefix
//! record from the last flash page to pick this boot's record prefix, and
//! persists the next prefix before entering the loop. It then polls USART2
//! for `CONFIG` lines, applies a higher-revision `DesiredConfig` for this
//! node and answers `APPLIED`, and emits a `TELEMETRY` line every reporting
//! interval. In between it sleeps. USART2 carries protocol lines only; sensor or line errors are
//! dropped silently. A failed boot-prefix write or verification halts before
//! any telemetry is emitted.
#![no_std]
#![no_main]

use bme280::{Configuration, Oversampling, i2c::BME280};
use cortex_m::{
    delay::Delay,
    peripheral::{Peripherals, SCB, syst::SystClkSource},
};
use cortex_m_rt::entry;
use embassy_stm32::{i2c, pac, usart};
use embedded_hal::delay::DelayNs;
use panic_halt as _;
use stm32_node::flash;
use stm32_node::identity::{self, BootPlan};
use wire_protocol::{
    MAX_UART_LINE_BYTES, Message, NodeId, Reading, RecordId, decode_uart_line, encode_uart_line,
};

// `NODE` and `DEFAULT_INTERVAL_MS`, generated from the device description.
include!(concat!(env!("OUT_DIR"), "/device.rs"));

/// Sleep slice; RX is polled between slices so a `CONFIG` line applies promptly.
const SLEEP_SLICE_MS: u32 = 10;

/// Core clock after reset, which also drives SysTick.
const CORE_HZ: u32 = 8_000_000;

struct SensorDelay(Delay);

impl DelayNs for SensorDelay {
    fn delay_ns(&mut self, ns: u32) {
        self.0.delay_us(ns.div_ceil(1_000));
    }
}

/// Sleep for [`SLEEP_SLICE_MS`] and hand the delay back.
///
/// SysTick wakes the core while interrupts are masked, so its handler never
/// runs and the pending flag is all there is to clear.
fn sleep_slice(SensorDelay(delay): SensorDelay) -> SensorDelay {
    let mut syst = delay.free();
    cortex_m::interrupt::free(|_| {
        syst.set_clock_source(SystClkSource::Core);
        syst.set_reload(CORE_HZ / 1_000 * SLEEP_SLICE_MS - 1);
        syst.clear_current();
        SCB::clear_pendst();
        syst.enable_interrupt();
        syst.enable_counter();
        while !SCB::is_pendst_pending() {
            cortex_m::asm::wfi();
        }
        syst.disable_counter();
        syst.disable_interrupt();
        SCB::clear_pendst();
    });
    SensorDelay(Delay::new(syst, CORE_HZ))
}

/// Stop without emitting anything on the field link.
fn halt() -> ! {
    loop {
        cortex_m::asm::wfi();
    }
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
fn write_line(uart: &mut usart::Uart<'_, embassy_stm32::mode::Blocking>, message: &Message) {
    let mut buffer = [0; MAX_UART_LINE_BYTES];
    let line = encode_uart_line(message, &mut buffer).expect("bench field-link line fits buffer");
    uart.blocking_write(line).expect("UART write");
    uart.blocking_flush().expect("UART flush");
}

/// Read one byte from USART2 without blocking.
fn read_byte() -> Option<u8> {
    let usart = pac::USART2;
    if usart.sr().read().rxne() {
        Some(usart.dr().read().dr() as u8)
    } else {
        None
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

    /// Consume every byte waiting in the receiver. Complete lines are decoded
    /// and an applicable `DesiredConfig` is answered with `APPLIED`; malformed
    /// and overlong lines are discarded and the assembler resynchronises on the
    /// next newline.
    fn poll(&mut self, uart: &mut usart::Uart<'_, embassy_stm32::mode::Blocking>) {
        while let Some(byte) = read_byte() {
            if byte == b'\n' {
                if !self.discarding && self.len < self.buffer.len() {
                    self.buffer[self.len] = byte;
                    self.len += 1;
                    self.apply_line(uart);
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

    fn apply_line(&mut self, uart: &mut usart::Uart<'_, embassy_stm32::mode::Blocking>) {
        let Ok(Message::DesiredConfig(config)) = decode_uart_line(&self.buffer[..self.len]) else {
            return;
        };
        if config.node != NODE || config.revision.get() <= self.applied_revision {
            return;
        }
        self.applied_revision = config.revision.get();
        self.interval_ms = config.interval_ms.get();
        write_line(uart, &Message::AppliedConfig(config));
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
    let mut uart =
        usart::Uart::new_blocking(board.USART2, board.PA3, board.PA2, usart::Config::default())
            .expect("valid bench UART configuration");
    let bus = i2c::I2c::new_blocking(board.I2C1, board.PB8, board.PB9, Default::default());
    let mut sensor = BME280::new_secondary(bus);
    if sensor
        .init_with_config(
            &mut delay,
            Configuration::default().with_temperature_oversampling(Oversampling::Oversampling1X),
        )
        .is_err()
    {
        // The field link carries protocol lines only, so a failed
        // initialisation halts without emitting anything.
        halt();
    }

    // Record identity must be durable before the first telemetry frame: a
    // failed write or read-back verification halts instead of reusing a
    // prefix that could collide with an earlier boot's records.
    let Some(plan) = boot_plan() else { halt() };
    if flash::persist(&plan.write).is_err() {
        halt();
    }
    let boot_prefix = plan.current;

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
                write_line(&mut uart, &message);
                sequence += 1;
            }
            continue;
        }
        delay = sleep_slice(delay);
        elapsed_ms = elapsed_ms.saturating_add(SLEEP_SLICE_MS);
    }
}
