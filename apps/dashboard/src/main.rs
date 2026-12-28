//! Browser dashboard for the local fleet bench.

mod simulator;

use gloo_net::http::Request;
use gloo_timers::future::TimeoutFuture;
use leptos::{mount::mount_to_body, prelude::*, task::spawn_local};
use node_faults::{Fault, FaultKind, RecordNumber};
use wire_protocol::Reading;

#[derive(Clone, Copy)]
enum FlowStatus {
    Loading,
    Waiting,
    Live,
    Stale,
    Unavailable,
}

impl FlowStatus {
    fn style(self) -> &'static str {
        match self {
            Self::Loading | Self::Waiting => "",
            Self::Live => "live",
            Self::Stale | Self::Unavailable => "interrupted",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Loading => "Checking telemetry...",
            Self::Waiting => "Waiting for the first reading through the gateway.",
            Self::Live => "Receiving telemetry.",
            Self::Stale => "No recent telemetry. Showing last readings.",
            Self::Unavailable => "Telemetry status unavailable.",
        }
    }
}

#[derive(Clone)]
struct Snapshot {
    flow: FlowStatus,
    readings: Vec<Reading>,
}

async fn load_readings() -> Result<Snapshot, String> {
    let response = Request::get("/readings")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()));
    }
    let flow =
        match response.headers().get("x-telemetry-status").as_deref() {
            Some("waiting") => FlowStatus::Waiting,
            Some("live") => FlowStatus::Live,
            Some("stale") => FlowStatus::Stale,
            _ => return Err(
                "Missing or invalid telemetry status. Check that the fleet server is up to date."
                    .into(),
            ),
        };
    let readings = response.json().await.map_err(|error| error.to_string())?;
    Ok(Snapshot { flow, readings })
}

async fn load_faults() -> Result<Vec<Fault>, String> {
    let response = Request::get("/faults")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()));
    }
    response.json().await.map_err(|error| error.to_string())
}

fn fault_title(kind: FaultKind) -> &'static str {
    match kind {
        FaultKind::Dropped => "Reading missing",
        FaultKind::Delayed => "Reading late",
        FaultKind::OutOfRange => "Value out of range",
        FaultKind::Silent => "Node silent",
    }
}

/// Lists faults with the newest first.
fn faults_view(faults: Vec<Fault>) -> impl IntoView {
    let rows = faults
        .into_iter()
        .rev()
        .map(|fault| {
            let reading = RecordNumber::from(fault.record).sequence;
            let detected = js_sys::Date::new(&(fault.detected_at_ms as f64).into());
            let detected = String::from(detected.to_locale_time_string("en-GB"));
            view! {
                <li>
                    <strong>{fault_title(fault.kind)}</strong>
                    <span>{format!("Reading {reading}: {} · {detected}", fault.detail)}</span>
                    <code>{fault.fault_id}</code>
                </li>
            }
        })
        .collect_view();
    view! { <ul class="faults" id="fault-list">{rows}</ul> }
}

fn temperature(centi_c: i16) -> String {
    format!("{:.2} °C", f64::from(centi_c) / 100.0)
}

fn chart_points(readings: &[Reading], low: i16, high: i16) -> String {
    let width = readings.len().saturating_sub(1).max(1) as f64;
    let span = (f64::from(high) - f64::from(low)).max(1.0);
    readings
        .iter()
        .enumerate()
        .map(|(index, reading)| {
            let x = 8.0 + 624.0 * index as f64 / width;
            let y = if low == high {
                100.0
            } else {
                192.0 - 184.0 * (f64::from(reading.temperature_centi_c) - f64::from(low)) / span
            };
            format!("{x:.2},{y:.2}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn telemetry_view(readings: Vec<Reading>) -> impl IntoView {
    let latest = readings.last().map(|reading| reading.temperature_centi_c);
    let low = readings
        .iter()
        .map(|reading| reading.temperature_centi_c)
        .min();
    let high = readings
        .iter()
        .map(|reading| reading.temperature_centi_c)
        .max();
    let chart = low
        .zip(high)
        .map(|(low, high)| (chart_points(&readings, low, high), low, high));
    view! {
        <p class="label">"Latest temperature"</p>
        <p class="temperature" id="latest-temperature">
            {latest.map(temperature).unwrap_or_else(|| "--".into())}
        </p>
        <p class="muted">{format!("{} readings in recent history", readings.len())}</p>
        {chart.map(|(points, low, high)| view! {
            <svg viewBox="0 0 640 200" role="img" aria-label="Recent temperatures, oldest to newest">
                <polyline points=points fill="none" stroke="currentColor"
                    stroke-width="2" vector-effect="non-scaling-stroke" />
            </svg>
            <p class="muted range">
                {format!("Low: {} · High: {}", temperature(low), temperature(high))}
            </p>
        })}
    }
}

#[component]
fn Dashboard() -> impl IntoView {
    let readings = RwSignal::new(None);
    let faults = RwSignal::new(None);
    spawn_local(async move {
        loop {
            readings.set(Some(load_readings().await));
            faults.set(Some(load_faults().await));
            TimeoutFuture::new(1_000).await;
        }
    });
    let flow = move || {
        readings.with(|result| match result {
            None => FlowStatus::Loading,
            Some(Ok(snapshot)) => snapshot.flow,
            Some(Err(_)) => FlowStatus::Unavailable,
        })
    };

    view! {
        <main>
            <header>
                <p class="label">"Local bench"</p>
                <h1>"Nixy Edge Dashboard"</h1>
                <p class="muted">"Live telemetry from a simulated STM32."</p>
            </header>
            <section aria-labelledby="topology">
                <h2 id="topology">"Data flow"</h2>
                <ol class=move || format!("flow {}", flow().style())>
                    <li><strong>"STM32"</strong><span>"Telemetry source"</span></li>
                    <li><strong>"Gateway"</strong><span>"Forwards telemetry"</span></li>
                    <li><strong>"Fleet server"</strong><span>{move || match flow() {
                        FlowStatus::Loading => "Checking API...",
                        FlowStatus::Unavailable => "API unavailable",
                        _ => "API reachable",
                    }}</span></li>
                </ol>
                <p role="status" class=move || format!("flow-status {}", flow().style())>
                    {move || flow().message()}
                </p>
            </section>
            <section aria-labelledby="telemetry">
                <h2 id="telemetry">"Telemetry"</h2>
                {move || match readings.get() {
                    None => view! { <p role="status">"Loading readings..."</p> }.into_any(),
                    Some(Err(error)) => view! {
                        <p role="status" class="error">{format!("Could not load readings: {error}. Retrying.")}</p>
                    }.into_any(),
                    Some(Ok(snapshot)) if snapshot.readings.is_empty() => view! {
                        <p class="muted">"No temperature readings yet."</p>
                    }.into_any(),
                    Some(Ok(snapshot)) => telemetry_view(snapshot.readings).into_any(),
                }}
            </section>
            <section aria-labelledby="faults">
                <h2 id="faults">"Detected faults"</h2>
                {move || match faults.get() {
                    None => view! { <p role="status">"Loading faults..."</p> }.into_any(),
                    Some(Err(error)) => view! {
                        <p role="status" class="error">{format!("Could not load faults: {error}. Retrying.")}</p>
                    }.into_any(),
                    Some(Ok(faults)) if faults.is_empty() => view! {
                        <p class="muted" id="no-faults">"No faults detected."</p>
                    }.into_any(),
                    Some(Ok(faults)) => faults_view(faults).into_any(),
                }}
            </section>
        </main>
    }
}

fn main() {
    let path = web_sys::window()
        .expect("dashboard runs in a browser")
        .location()
        .pathname()
        .expect("browser location is available");
    if path == "/simulator" {
        mount_to_body(simulator::Simulator);
    } else {
        mount_to_body(Dashboard);
    }
}
