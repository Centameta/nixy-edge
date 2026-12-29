//! LabWired machine running the node firmware.

use std::{
    error::Error,
    num::NonZeroU64,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use labwired_config::{ChipDescriptor, SystemManifest};
use labwired_core::{
    Machine,
    bus::{BusTraceEvent, SystemBus},
    cpu::CortexM,
    machine::{AdvanceRequest, AdvanceStop},
    system::{builder::anchor_chip_path, cortex_m::configure_cortex_m},
};

/// Firmware running on a modeled chip, with its field-link UART captured.
pub struct Simulation {
    machine: Machine<CortexM>,
    uart: String,
    transmitted: Arc<Mutex<Vec<u8>>>,
    core_hz: NonZeroU64,
    /// Last bus event taken, by its sequence number.
    bus_seq: u64,
}

impl Simulation {
    /// Load `firmware` into the system described by the manifest at `system`.
    ///
    /// `core_hz` is the clock the firmware runs the core at, which sets how
    /// simulated cycles map to time.
    pub fn new(
        system: &Path,
        firmware: &Path,
        uart: &str,
        core_hz: u32,
    ) -> Result<Self, Box<dyn Error>> {
        let manifest = SystemManifest::from_file(system)?;
        let base = system.parent().unwrap_or(Path::new("."));
        let chip = ChipDescriptor::resolve(&manifest.chip, base)?;
        let mut bus = SystemBus::from_config(&chip, &anchor_chip_path(&manifest, base))?;
        let transmitted = Arc::default();
        if !bus.attach_uart_tx_sink_named(uart, Arc::clone(&transmitted), false) {
            return Err(format!("{} has no UART named {uart:?}", system.display()).into());
        }
        let (cpu, _) = configure_cortex_m(&mut bus);
        let mut machine = Machine::new(cpu, bus);
        machine.load_firmware(&labwired_loader::load_elf(firmware)?)?;
        widen_tick(&mut machine);
        // Skip to the next event while the firmware sleeps, which is most of
        // the time. Simulated time and events are unaffected.
        machine.config.idle_fast_forward_enabled = true;
        Ok(Self {
            machine,
            uart: uart.to_owned(),
            transmitted,
            core_hz: NonZeroU64::new(core_hz.into()).ok_or("the core clock is zero")?,
            bus_seq: 0,
        })
    }

    /// Serve one GDB session on loopback `port`, or on a free one for 0, and
    /// print its address. The firmware waits at reset until GDB continues it.
    pub fn debug(self, port: u16) -> Result<(), Box<dyn Error>> {
        let server = labwired_gdbstub::GdbServer::bind(port)?;
        println!("{}", server.local_addr());
        Ok(server.run(self.machine)?)
    }

    /// Set the temperature that the modeled sensor measures.
    pub fn set_temperature(&mut self, celsius: f64) -> Result<(), Box<dyn Error>> {
        self.machine
            .set_input("temperature", celsius)
            .map_err(|error| format!("cannot set the sensor temperature: {error}").into())
    }

    /// The core clock, in which bus events are timed.
    pub const fn core_hz(&self) -> NonZeroU64 {
        self.core_hz
    }

    /// Append what moved on the sensor bus and UARTs since the last call.
    pub fn take_bus_events(&mut self, events: &mut Vec<BusTraceEvent>) -> Result<(), String> {
        let trace = &self.machine.bus.bus_trace;
        if trace.evicted() > self.bus_seq {
            return Err("bus events were lost; look more often".into());
        }
        let new = trace.snapshot().into_iter();
        events.extend(new.filter(|event| event.seq > self.bus_seq));
        self.bus_seq = trace.latest_seq();
        Ok(())
    }

    /// Simulated time since reset.
    pub fn elapsed(&self) -> Duration {
        Duration::from_micros(self.machine.total_cycles.saturating_mul(1_000_000) / self.core_hz)
    }

    /// Run for about `duration` of simulated time and return the UART output.
    pub fn advance(&mut self, duration: Duration) -> Result<Vec<u8>, Box<dyn Error>> {
        let cycles = u64::try_from(duration.as_micros())? * self.core_hz.get() / 1_000_000;
        let end = self.machine.total_cycles + cycles;
        while self.machine.total_cycles < end {
            let remaining = end - self.machine.total_cycles;
            let report = self
                .machine
                .advance(AdvanceRequest::run(None).with_cycle_limit(remaining))?;
            if report.stop != AdvanceStop::CycleLimit {
                return Err(format!("firmware stopped: {:?}", report.stop).into());
            }
        }
        let mut transmitted = self
            .transmitted
            .lock()
            .map_err(|_| "UART capture buffer is poisoned")?;
        Ok(std::mem::take(&mut *transmitted))
    }

    /// Deliver `bytes` to the firmware's UART receiver.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
        self.machine.bus.deliver_uart_rx_named(&self.uart, bytes)?;
        Ok(())
    }
}

/// Tick peripherals in windows as wide as the model allows, as `labwired test`
/// does. Event timing stays exact; without this the simulation barely keeps up
/// with real time.
fn widen_tick(machine: &mut Machine<CortexM>) {
    let widest = machine.max_safe_tick_interval();
    if widest > 1 && machine.bus.per_cycle_tick_is_trivial() {
        machine.config.peripheral_tick_interval = widest;
        machine.bus.config.peripheral_tick_interval = widest;
        machine.exact_batch_boundaries = true;
    }
}
