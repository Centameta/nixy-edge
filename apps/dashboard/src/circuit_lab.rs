//! Browser oscilloscope for the shared LabWired RC reference.

use std::{error::Error, path::Path};

use gloo_timers::future::TimeoutFuture;
use labwired_core::{
    Machine,
    bus::SystemBus,
    cosim::CosimSession,
    cpu::CortexM,
    machine::{AdvanceRequest, AdvanceStop},
    system::cortex_m::configure_cortex_m,
};
use leptos::{prelude::*, task::spawn_local};

const SYSTEM: &str =
    include_str!("../../../third_party/labwired/examples/rc-oscilloscope-lab/system.yaml");
const CHIP: &str = include_str!("../../../third_party/labwired/configs/chips/stm32f401.yaml");
const FIRMWARE: &[u8] = include_bytes!(env!(
    "NIXY_RC_FIRMWARE",
    "build with cargo xtask circuit-web"
));
const END_NS: u64 = 40_000_000;
const CHANNEL: &str = "rc.v_out";

type Sample = (u64, f32);

struct Simulation {
    machine: Machine<CortexM>,
    circuit: CosimSession,
    cursor: u64,
}

impl Simulation {
    fn new() -> Result<Self, Box<dyn Error>> {
        let system: labwired_config::SystemManifest = serde_yaml::from_str(SYSTEM)?;
        let chip = serde_yaml::from_str(CHIP)?;
        let mut bus = SystemBus::from_config(&chip, &system)?;
        let (cpu, _) = configure_cortex_m(&mut bus);
        let mut machine = Machine::new(cpu, bus);
        machine.load_firmware(&labwired_loader::load_elf_bytes(FIRMWARE)?)?;
        // The reference uses an inline circuit, with no external model files.
        let circuit = CosimSession::new(&system.cosim_models, Path::new(""), &machine.bus)?
            .ok_or("missing RC co-simulation model")?;
        if let Some(error) = circuit.binding_errors().first() {
            return Err(format!("RC route: {error}").into());
        }
        if circuit.uses_fallback_clock() {
            return Err("RC model has no declared core clock".into());
        }
        machine.attach_analog_trace(circuit.analog_trace_registry());
        Ok(Self {
            machine,
            circuit,
            cursor: 0,
        })
    }

    fn advance(&mut self, samples: &mut Vec<Sample>) -> Result<bool, Box<dyn Error>> {
        let result = self.circuit.advance_budget(
            &mut self.machine,
            AdvanceRequest::run(Some(16_000)).with_cycle_limit(32_000),
        )?;
        if let Some(error) = result.new_routing_errors.first() {
            return Err(format!("RC route: {error}").into());
        }
        if !matches!(
            result.report.stop,
            AdvanceStop::FuelLimit | AdvanceStop::CycleLimit
        ) || result.report.elapsed_cycles == 0
        {
            return Err(format!("RC simulation stopped: {:?}", result.report.stop).into());
        }
        let trace = self.machine.analog_trace_snapshot(self.cursor);
        if trace.dropped != 0 {
            return Err("RC trace lost samples".into());
        }
        let channel = trace
            .channels
            .iter()
            .position(|channel| channel.name == CHANNEL && channel.unit == "V")
            .ok_or("missing RC output voltage channel")?;
        for sample in trace.samples {
            let volts = *sample
                .values
                .get(channel)
                .ok_or("RC trace sample is missing its voltage")?;
            if !volts.is_finite() {
                return Err("RC trace contains a non-finite voltage".into());
            }
            if sample.time_ns <= END_NS {
                samples.push((sample.time_ns, volts));
            }
            if sample.time_ns >= END_NS {
                return Ok(true);
            }
        }
        self.cursor = trace.next_cursor;
        Ok(false)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Ready,
    Running,
    Paused,
    Complete,
    Failed,
}

fn circuit_lab() -> impl IntoView {
    let simulation = StoredValue::new_local(None::<Simulation>);
    let state = RwSignal::new(State::Ready);
    let error = RwSignal::new(None::<String>);
    let samples = RwSignal::new(Vec::<Sample>::new());
    let reset = move || {
        samples.set(Vec::new());
        match Simulation::new() {
            Ok(model) => {
                simulation.set_value(Some(model));
                error.set(None);
                state.set(State::Ready);
            }
            Err(reason) => {
                simulation.set_value(None);
                error.set(Some(format!("Could not start Circuit Lab: {reason}")));
                state.set(State::Failed);
            }
        }
    };
    reset();
    spawn_local(async move {
        loop {
            TimeoutFuture::new(16).await;
            match state.try_get_untracked() {
                Some(State::Running) => {}
                Some(_) => continue,
                None => break,
            }
            let mut result = Err("simulation was not initialized".into());
            simulation.update_value(|model| {
                if let Some(model) = model {
                    samples.update(|samples| result = model.advance(samples));
                }
            });
            match result {
                Ok(true) => state.set(State::Complete),
                Ok(false) => {}
                Err(reason) => {
                    error.set(Some(format!("Could not advance Circuit Lab: {reason}")));
                    state.set(State::Failed);
                }
            }
        }
    });

    let points = move || {
        samples.with(|samples| {
            samples
                .iter()
                .map(|&(ns, volts)| {
                    let x = 56.0 + 500.0 * ns as f64 / END_NS as f64;
                    let y = 172.0 - 144.0 * f64::from(volts) / 3.3;
                    format!("{x:.2},{y:.2}")
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
    };
    view! {
        <main>
            <p class="label">"Nixy Edge"</p>
            <h1>"Circuit Lab"</h1>
            <p class="muted">
                "STM32F401 firmware drives a 10 kΩ / 100 nF circuit. LabWired runs locally in this browser."
            </p>
            <section aria-label="RC oscilloscope">
                <h2>"RC output voltage"</h2>
                <div class="power-controls">
                    <button disabled=move || !matches!(state.get(), State::Ready | State::Paused)
                        on:click=move |_| state.set(State::Running)>"Run"</button>
                    <button disabled=move || state.get() != State::Running
                        on:click=move |_| state.set(State::Paused)>"Pause"</button>
                    <button on:click=move |_| reset()>"Reset"</button>
                </div>
                <p id="run-state" role="status">{move || match state.get() {
                    State::Ready => "Ready",
                    State::Running => "Running",
                    State::Paused => "Paused",
                    State::Complete => "Complete",
                    State::Failed => "Failed",
                }}</p>
                {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
                <svg viewBox="0 0 580 222" role="img" aria-label="RC output voltage against simulation time">
                    <path d="M56 28 V172 H556 M56 28 H556" fill="none" stroke="#64788b"/>
                    <g fill="#b7c8da" font-size="13">
                        <text x="12" y="33">"3.3 V"</text>
                        <text x="24" y="177">"0 V"</text>
                        <text x="56" y="192">"0"</text>
                        <text x="556" y="192" text-anchor="end">"40 ms"</text>
                        <text x="306" y="213" text-anchor="middle">"Simulation time"</text>
                    </g>
                    <polyline points=points fill="none" stroke="currentColor" stroke-width="2"/>
                </svg>
                <p class="range" id="sample-time">{move || samples.with(|samples| {
                    samples.last().map_or_else(
                        || "No samples yet".to_string(),
                        |&(ns, volts)| format!("{:.1} ms · {volts:.3} V · {} samples", ns as f64 / 1e6, samples.len()),
                    )
                })}</p>
                {move || matches!(state.get(), State::Paused | State::Complete)
                    .then(|| samples.with(|samples| {
                        let mut csv = String::from("data:text/csv,time_ns,rc.v_out%0A");
                        for (ns, volts) in samples {
                            csv.push_str(&format!("{ns},{volts}%0A"));
                        }
                        view! { <p><a download="waveform.csv" href=csv>"Download waveform CSV"</a></p> }
                    }))}
            </section>
        </main>
    }
}

fn main() {
    mount_to_body(circuit_lab);
}
