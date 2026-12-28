//! Local PWA view for `mobile-gateway`.
//!
//! Polls `/api/readings`, `/api/status`, and `/api/config` once a second and
//! renders the upload-queue header, a local temperature plot, and the
//! Requested / Desired / Applied configuration view per node. A form posts
//! new interval requests to `/api/config/request`.
//!
//! Browser-only: the `browser` feature is required to build this binary.

use gloo_net::http::Request;
use gloo_timers::future::TimeoutFuture;
use leptos::{mount::mount_to_body, prelude::*, task::spawn_local};
use serde::{Deserialize, Serialize};
use wire_protocol::Reading;

const POLL_INTERVAL_MS: u32 = 1_000;

const API_READINGS: &str = "/api/readings";
const API_STATUS: &str = "/api/status";
const API_CONFIG: &str = "/api/config";
const API_CONFIG_REQUEST: &str = "/api/config/request";

/// `GET /api/status` response (schema 1).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
struct StatusResponse {
    schema: u32,
    uplink: String,
    pending: usize,
    uploaded: usize,
    history: usize,
    nodes: Vec<String>,
    last_ack_at_ms: Option<i64>,
    last_received_at_ms: Option<i64>,
}

/// `GET /api/config` response (schema 1).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct ConfigResponse {
    schema: u32,
    nodes: Vec<NodeConfig>,
}

/// One node's config view in `GET /api/config`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct NodeConfig {
    node: [u8; 16],
    desired: Option<ConfigSnapshot>,
    applied: Option<ConfigSnapshot>,
    requests: Vec<ConfigRequestView>,
}

/// Desired or applied revision / interval snapshot.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct ConfigSnapshot {
    revision: i64,
    interval_ms: i64,
}

/// One queued config request in `GET /api/config`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct ConfigRequestView {
    revision: i64,
    base_revision: i64,
    interval_ms: i64,
    state: String,
    detail: String,
    created_at_ms: i64,
    updated_at_ms: i64,
}

/// Body of `POST /api/config/request`.
#[derive(Clone, Debug, Serialize)]
struct ConfigRequestBody {
    node: Vec<u8>,
    interval_ms: u32,
}

/// 32-hex display of a 16-byte node id, collapsed in the middle.
fn node_hex(bytes: [u8; 16]) -> String {
    let full: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let (head, tail) = full.split_at(8);
    format!("{head}…{tail}")
}

/// Centi-celsius reading as `24.15 °C`.
fn temperature(centi_c: i16) -> String {
    format!("{:.2} °C", f64::from(centi_c) / 100.0)
}

/// SVG polyline points spreading `readings` across a 640x200 view box.
fn chart_points(readings: &[Reading], low: i16, high: i16) -> String {
    let span = (f64::from(high) - f64::from(low)).max(1.0);
    let width = readings.len().saturating_sub(1).max(1) as f64;
    readings
        .iter()
        .enumerate()
        .map(|(index, reading)| {
            let x = 8.0 + 624.0 * index as f64 / width;
            let y =
                192.0 - 184.0 * (f64::from(reading.temperature_centi_c) - f64::from(low)) / span;
            format!("{x:.2},{y:.2}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

async fn load_json<T>(url: &str, signal: RwSignal<Option<T>>)
where
    T: serde::de::DeserializeOwned + Clone + Send + Sync + 'static,
{
    let response = match Request::get(url).send().await {
        Ok(response) => response,
        Err(error) => {
            leptos::logging::warn!("{url}: {error}");
            return;
        }
    };
    if !response.ok() {
        leptos::logging::warn!("{url}: HTTP {}", response.status());
        return;
    }
    match response.json::<T>().await {
        Ok(value) => signal.set(Some(value)),
        Err(error) => leptos::logging::warn!("{url} json: {error}"),
    }
}

#[component]
fn App() -> impl IntoView {
    let status = RwSignal::new(None::<StatusResponse>);
    let readings = RwSignal::new(None::<Vec<Reading>>);
    let config = RwSignal::new(None::<ConfigResponse>);

    let form_node = RwSignal::new(String::new());
    let form_interval = RwSignal::new(String::new());
    let form_message = RwSignal::new(String::new());

    spawn_local(async move {
        loop {
            load_json(API_STATUS, status).await;
            load_json(API_READINGS, readings).await;
            load_json(API_CONFIG, config).await;
            TimeoutFuture::new(POLL_INTERVAL_MS).await;
        }
    });

    let submit_request = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();

        let node_hex = form_node.get().trim().to_string();
        let interval_text = form_interval.get().trim().to_string();

        let Ok(bytes) = hex::decode(&node_hex) else {
            form_message.set("node must be 32 hex characters".into());
            return;
        };
        if bytes.len() != 16 {
            form_message.set("node must be 16 bytes (32 hex characters)".into());
            return;
        }
        let Ok(interval_ms) = interval_text.parse::<u32>() else {
            form_message.set("interval_ms must be a positive integer".into());
            return;
        };
        if interval_ms == 0 {
            form_message.set("interval_ms must be greater than 0".into());
            return;
        }

        let body = ConfigRequestBody {
            node: bytes,
            interval_ms,
        };

        spawn_local(async move {
            let request = match Request::post(API_CONFIG_REQUEST).json(&body) {
                Ok(request) => request,
                Err(error) => {
                    form_message.set(format!("request failed: {error}"));
                    return;
                }
            };
            match request.send().await {
                Ok(response) if response.ok() => {
                    form_node.set(String::new());
                    form_interval.set(String::new());
                    form_message.set("config request queued".into());
                }
                Ok(response) => {
                    form_message.set(format!("request rejected: HTTP {}", response.status()));
                }
                Err(error) => {
                    form_message.set(format!("request failed: {error}"));
                }
            }
        });
    };

    view! {
        <main>
            <header>
                <h1>"Nixy Mobile Gateway"</h1>
                <div class="uplink">
                    <span class="badge">
                        {move || status.get().map(|s| s.uplink.clone()).unwrap_or_default()}
                    </span>
                    <span class="counts">
                        {move || {
                            let s = status.get().unwrap_or_default();
                            format!(
                                "Pending: {}  Uploaded: {}  History: {}",
                                s.pending, s.uploaded, s.history
                            )
                        }}
                    </span>
                </div>
            </header>

            <section class="plot">
                <h2>"Local plot"</h2>
                <p id="latest-temperature">
                    {move || {
                        readings
                            .get()
                            .and_then(|r| r.last().cloned())
                            .map(|r| temperature(r.temperature_centi_c))
                            .unwrap_or_else(|| "--".into())
                    }}
                </p>
                <div id="local-chart">
                    <svg attr:viewBox="0 0 640 200" attr:preserveAspectRatio="none">
                        <polyline
                            points=move || {
                                let r = readings.get().unwrap_or_default();
                                if r.is_empty() {
                                    String::new()
                                } else {
                                    let low = r.iter().map(|r| r.temperature_centi_c).min().unwrap_or(0);
                                    let high = r.iter().map(|r| r.temperature_centi_c).max().unwrap_or(0);
                                    chart_points(&r, low, high)
                                }
                            }
                            fill="none"
                            attr:strokeWidth="2"
                            stroke="#77decf"
                        />
                    </svg>
                </div>
                <p class="range">
                    {move || {
                        let r = readings.get().unwrap_or_default();
                        if r.is_empty() {
                            "no readings yet".into()
                        } else {
                            let low = r.iter().map(|r| r.temperature_centi_c).min().unwrap_or(0);
                            let high = r.iter().map(|r| r.temperature_centi_c).max().unwrap_or(0);
                            format!(
                                "{} readings in recent history · low {:.2} °C · high {:.2} °C",
                                r.len(),
                                f64::from(low) / 100.0,
                                f64::from(high) / 100.0
                            )
                        }
                    }}
                </p>
            </section>

            <section class="config">
                <h2>"Configuration"</h2>
                {move || {
                    let nodes = config
                        .get()
                        .map(|c| {
                            c.nodes
                                .into_iter()
                                .enumerate()
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    nodes
                        .into_iter()
                        .map(|(index, node)| view! { <ConfigCard index node /> })
                        .collect::<Vec<_>>()
                }}
            </section>

            <section class="form">
                <h2>"Request configuration"</h2>
                <form on:submit=submit_request>
                    <label>
                        "Node (32 hex)"
                        <input type="text" maxlength="32" value=move || form_node.get()
                            on:input=move |ev| form_node.set(event_target_value(&ev)) />
                    </label>
                    <label>
                        "Interval (ms)"
                        <input type="number" min="1" value=move || form_interval.get()
                            on:input=move |ev| form_interval.set(event_target_value(&ev)) />
                    </label>
                    <button type="submit">"Request"</button>
                </form>
                {move || {
                    let message = form_message.get();
                    if message.is_empty() {
                        None
                    } else {
                        Some(view! { <p class="message">{message}</p> })
                    }
                }}
            </section>
        </main>
    }
}

#[component]
fn ConfigCard(index: usize, node: NodeConfig) -> impl IntoView {
    let latest = node
        .requests
        .iter()
        .max_by_key(|request| request.updated_at_ms)
        .cloned();

    let requested_text = match &latest {
        Some(request) => format!(
            "revision {} · {} ms · {} · {}",
            request.revision, request.interval_ms, request.state, request.detail
        ),
        None => "no requests".into(),
    };
    let desired_text = match &node.desired {
        Some(snapshot) => format!(
            "revision {} · {} ms",
            snapshot.revision, snapshot.interval_ms
        ),
        None => "none desired".into(),
    };
    let applied_text = match &node.applied {
        Some(snapshot) => format!(
            "revision {} · {} ms",
            snapshot.revision, snapshot.interval_ms
        ),
        None => "not confirmed".into(),
    };

    let state_id = |prefix: &str| -> String {
        if index == 0 {
            prefix.to_string()
        } else {
            format!("{prefix}-{index}")
        }
    };

    view! {
        <article class="config-card">
            <h3>{node_hex(node.node)}</h3>
            <div id=state_id("config-requested") class="config-state">
                <span class="label">"Requested"</span>
                <p>{requested_text}</p>
            </div>
            <div id=state_id("config-desired") class="config-state">
                <span class="label">"Desired"</span>
                <p>{desired_text}</p>
            </div>
            <div id=state_id("config-applied") class="config-state">
                <span class="label">"Applied"</span>
                <p>{applied_text}</p>
            </div>
        </article>
    }
}

fn main() {
    mount_to_body(App);
}
