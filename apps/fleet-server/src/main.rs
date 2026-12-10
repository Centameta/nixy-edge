//! Receives gateway telemetry and exposes a bounded in-memory history over HTTP.

use axum::{Json, Router, extract::State, http::header::CACHE_CONTROL, routing::get};
use std::{
    collections::VecDeque,
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::Mutex};
use tower_http::services::ServeDir;
use wire_protocol::{Message, Reading, decode};

const HISTORY_LIMIT: usize = 128;
const STALE_AFTER: Duration = Duration::from_secs(5);
type SharedHistory = Arc<Mutex<History>>;

#[derive(Default)]
struct History {
    readings: VecDeque<Reading>,
    last_received: Option<Instant>,
}

impl History {
    fn record(&mut self, reading: Reading, received_at: Instant) {
        if self.readings.len() == HISTORY_LIMIT {
            self.readings.pop_front();
        }
        self.readings.push_back(reading);
        self.last_received = Some(received_at);
    }

    fn telemetry_status(&self, now: Instant) -> &'static str {
        match self.last_received {
            None => "waiting",
            Some(received_at) if now.duration_since(received_at) >= STALE_AFTER => "stale",
            Some(_) => "live",
        }
    }
}

async fn ingest(
    session: &zenoh::Session,
    history: SharedHistory,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let subscriber = session
        .declare_subscriber("bench/gateway/telemetry")
        .await?;

    loop {
        let sample = subscriber.recv_async().await?;
        match decode(&sample.payload().to_bytes()) {
            Ok(Message::Telemetry(reading)) => {
                history.lock().await.record(reading, Instant::now());
            }
            Ok(_) => eprintln!("Ignoring non-telemetry message on {}", sample.key_expr()),
            Err(error) => eprintln!(
                "Ignoring invalid telemetry on {}: {error}",
                sample.key_expr()
            ),
        }
    }
}

async fn readings(State(history): State<SharedHistory>) -> impl axum::response::IntoResponse {
    let history = history.lock().await;
    (
        [
            (CACHE_CONTROL.as_str(), "no-store"),
            (
                "x-telemetry-status",
                history.telemetry_status(Instant::now()),
            ),
        ],
        Json(history.readings.iter().copied().collect::<Vec<_>>()),
    )
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let addr: std::net::SocketAddr = std::env::args()
        .nth(1)
        .as_deref()
        .unwrap_or("127.0.0.1:8080")
        .parse()?;
    if !addr.ip().is_loopback() {
        return Err("the bench HTTP API must bind to a loopback address".into());
    }
    let listener = TcpListener::bind(addr).await?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let history = Arc::new(Mutex::new(History::default()));
    let app = Router::new()
        .route("/readings", get(readings))
        .fallback_service(ServeDir::new("apps/dashboard/dist"))
        .with_state(Arc::clone(&history));
    eprintln!("Fleet HTTP API listening on {}", listener.local_addr()?);

    tokio::select! {
        result = ingest(&session, history) => result,
        result = async { axum::serve(listener, app).await } => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_protocol::{NodeId, RecordId};

    #[test]
    fn telemetry_becomes_stale_without_new_readings_and_recovers_on_receipt() {
        let mut history = History::default();
        let start = Instant::now();
        let reading = Reading {
            node: NodeId([1; 16]),
            record: RecordId([2; 16]),
            temperature_centi_c: 2000,
        };
        assert_eq!(history.telemetry_status(start), "waiting");
        history.record(reading, start);
        assert_eq!(
            history.telemetry_status(start + Duration::from_millis(4_999)),
            "live"
        );
        let stale_at = start + Duration::from_secs(5);
        assert_eq!(history.telemetry_status(stale_at), "stale");
        assert_eq!(history.readings.back(), Some(&reading));
        history.record(reading, stale_at);
        assert_eq!(history.telemetry_status(stale_at), "live");
    }
}
