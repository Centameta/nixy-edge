use gloo_net::http::{Request, Response};
use gloo_timers::future::TimeoutFuture;
use leptos::{prelude::*, task::spawn_local};
use serde::{Deserialize, Serialize};

const COMPONENTS: &str = "/api/components";

#[derive(Clone, Deserialize)]
struct Snapshot {
    device: String,
    state: String,
    pid: Option<u32>,
    exit: Option<String>,
    logs: Vec<String>,
}

#[derive(Serialize)]
struct Power {
    on: bool,
}

async fn check_response(response: Response) -> Result<Response, String> {
    if response.ok() {
        return Ok(response);
    }
    let status = response.status();
    let message = response.text().await.map_err(|error| error.to_string())?;
    Err(format!("HTTP {status}: {message}"))
}

async fn snapshots() -> Result<Vec<Snapshot>, String> {
    let response = Request::get(COMPONENTS)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    check_response(response)
        .await?
        .json()
        .await
        .map_err(|error| error.to_string())
}

async fn set_power(device: &str, on: bool) -> Result<(), String> {
    let response = Request::post(&format!("{COMPONENTS}/{device}/power"))
        .json(&Power { on })
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(|error| error.to_string())?;
    check_response(response).await?;
    Ok(())
}

#[component]
fn DeviceCard(
    device: &'static str,
    name: &'static str,
    states: ReadSignal<Result<Vec<Snapshot>, String>>,
) -> impl IntoView {
    let pending = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let snapshot = move || {
        states.with(|states| {
            states
                .as_ref()
                .ok()?
                .iter()
                .find(|state| state.device == device)
                .cloned()
        })
    };
    let power = move |on| {
        if pending.get_untracked() {
            return;
        }
        pending.set(true);
        error.set(None);
        spawn_local(async move {
            if let Err(message) = set_power(device, on).await {
                error.set(Some(message));
            }
            pending.set(false);
        });
    };

    view! {
        <section class="device-card" aria-label=name>
            <h2>{name}</h2>
            <p class="device-state" role="status">{move || match snapshot() {
                Some(state) => match (state.state.as_str(), state.pid, state.exit) {
                    ("on", Some(pid), _) => format!("ON · PID {pid}"),
                    ("off", _, _) => "OFF".into(),
                    ("exited", _, Some(exit)) => format!("Exited · {exit}"),
                    _ => "Invalid process state".into(),
                },
                None => "Status unavailable".into(),
            }}</p>
            <div class="power-controls">
                <button aria-label=format!("Turn {name} on") on:click=move |_| power(true)
                    disabled=move || pending.get() || snapshot().is_none_or(|s| s.state == "on")>
                    "Turn ON"
                </button>
                <button aria-label=format!("Turn {name} off") on:click=move |_| power(false)
                    disabled=move || pending.get() || snapshot().is_none_or(|s| s.state != "on")>
                    "Turn OFF"
                </button>
            </div>
            {move || error.get().map(|message| view! { <p class="error" role="alert">{message}</p> })}
            <details>
                <summary>"Recent logs"</summary>
                <pre>{move || match snapshot() {
                    Some(state) if !state.logs.is_empty() => state.logs.join("\n"),
                    _ => "No process output yet.".into(),
                }}</pre>
            </details>
        </section>
    }
}

#[component]
pub(super) fn Simulator() -> impl IntoView {
    let (states, set_states) = signal(Ok(Vec::new()));
    spawn_local(async move {
        loop {
            set_states.set(snapshots().await);
            TimeoutFuture::new(700).await;
        }
    });

    view! {
        <main>
            <header>
                <p class="label">"Local bench controls"</p>
                <h1>"Nixy Edge Simulator"</h1>
                <p class="muted">"OFF stops a local process. It does not simulate electrical power loss."</p>
                <p><a href="/dashboard" target="_blank" rel="noopener">"Open managed dashboard"</a></p>
            </header>
            <p aria-label="Bench topology">"STM32 → Pi gateway → Fleet server"</p>
            {move || states.get().err().map(|message| view! {
                <p class="error" role="alert">{format!("Could not load process status: {message}. Retrying.")}</p>
            })}
            <div class="devices">
                <DeviceCard device="node" name="STM32" states=states />
                <DeviceCard device="gateway" name="Pi gateway" states=states />
                <DeviceCard device="server" name="Fleet server" states=states />
            </div>
        </main>
    }
}
