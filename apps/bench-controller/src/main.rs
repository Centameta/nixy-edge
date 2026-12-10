//! Local browser controls for the fixed fleet bench.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::Redirect,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, error::Error, io, path::PathBuf, process::Stdio, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    net::TcpListener,
    process::{Child, Command},
    sync::Mutex,
};
use tower_http::services::{ServeDir, ServeFile};

const HOST: &str = "127.0.0.1:8081";
const ORIGIN: &str = "http://127.0.0.1:8081";
const DASHBOARD_ADDR: &str = "127.0.0.1:8082";
const DIST: &str = "apps/dashboard/dist";
const LOG_LIMIT: usize = 24;
type Logs = Arc<Mutex<VecDeque<String>>>;
type Bench = Arc<Mutex<[Component; 3]>>;
type ApiError = (StatusCode, String);

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Device {
    Node,
    Gateway,
    Server,
}

impl Device {
    fn binary(self) -> &'static str {
        match self {
            Self::Node => "node-sim",
            Self::Gateway => "edge-gateway",
            Self::Server => "fleet-server",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Node => 0,
            Self::Gateway => 1,
            Self::Server => 2,
        }
    }
}

#[derive(Deserialize)]
struct Power {
    on: bool,
}

#[derive(Serialize)]
struct Snapshot {
    device: Device,
    state: &'static str,
    pid: Option<u32>,
    exit: Option<String>,
    logs: Vec<String>,
}

struct Component {
    device: Device,
    binary: PathBuf,
    child: Option<Child>,
    exit: Option<String>,
    logs: Logs,
}

impl Component {
    fn new(device: Device, bin_dir: &std::path::Path) -> Self {
        Self {
            device,
            binary: bin_dir.join(format!(
                "{}{}",
                device.binary(),
                std::env::consts::EXE_SUFFIX
            )),
            child: None,
            exit: None,
            logs: Logs::default(),
        }
    }

    fn reap(&mut self) -> io::Result<()> {
        if let Some(child) = &mut self.child
            && let Some(status) = child.try_wait()?
        {
            self.exit = Some(status.to_string());
            self.child = None;
        }
        Ok(())
    }

    async fn set_power(&mut self, on: bool) -> io::Result<()> {
        self.reap()?;
        if on && self.child.is_none() {
            let mut command = Command::new(&self.binary);
            command
                .env("ZENOH_CONFIG", "bench/managed-client.json5")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if matches!(self.device, Device::Server) {
                command.arg(DASHBOARD_ADDR);
            }
            let mut child = command.spawn()?;
            self.logs = Logs::default();
            if let Some(stdout) = child.stdout.take() {
                tokio::spawn(capture(stdout, Arc::clone(&self.logs)));
            }
            if let Some(stderr) = child.stderr.take() {
                tokio::spawn(capture(stderr, Arc::clone(&self.logs)));
            }
            self.child = Some(child);
            self.exit = None;
        } else if !on {
            if let Some(child) = &mut self.child {
                child.kill().await?;
                self.child = None;
            }
            self.exit = None;
        }
        Ok(())
    }

    async fn snapshot(&mut self) -> io::Result<Snapshot> {
        self.reap()?;
        let pid = self.child.as_ref().and_then(Child::id);
        Ok(Snapshot {
            device: self.device,
            state: if pid.is_some() {
                "on"
            } else if self.exit.is_some() {
                "exited"
            } else {
                "off"
            },
            pid,
            exit: self.exit.clone(),
            logs: self.logs.lock().await.iter().cloned().collect(),
        })
    }
}

async fn capture(pipe: impl AsyncRead + Unpin, logs: Logs) {
    let mut lines = BufReader::new(pipe).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                eprintln!("Could not read child output: {error}");
                break;
            }
        };
        let mut logs = logs.lock().await;
        if logs.len() == LOG_LIMIT {
            logs.pop_front();
        }
        logs.push_back(line);
    }
}

fn local_request(headers: &HeaderMap, mutation: bool) -> Result<(), ApiError> {
    if headers.get(header::HOST).and_then(|v| v.to_str().ok()) == Some(HOST)
        && (!mutation || headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some(ORIGIN))
    {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "Use the local simulator page.".into(),
        ))
    }
}

fn process_error(error: io::Error) -> ApiError {
    eprintln!("Bench process error: {error}");
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

async fn list_components(
    State(bench): State<Bench>,
    headers: HeaderMap,
) -> Result<Json<Vec<Snapshot>>, ApiError> {
    local_request(&headers, false)?;
    let mut components = bench.lock().await;
    let mut snapshots = Vec::with_capacity(components.len());
    for component in components.iter_mut() {
        snapshots.push(component.snapshot().await.map_err(process_error)?);
    }
    Ok(Json(snapshots))
}

async fn power(
    State(bench): State<Bench>,
    Path(device): Path<Device>,
    headers: HeaderMap,
    Json(power): Json<Power>,
) -> Result<Json<Snapshot>, ApiError> {
    local_request(&headers, true)?;
    let mut components = bench.lock().await;
    let component = &mut components[device.index()];
    component.set_power(power.on).await.map_err(process_error)?;
    Ok(Json(component.snapshot().await.map_err(process_error)?))
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let executable = std::env::current_exe()?;
    let bin_dir = executable
        .parent()
        .ok_or_else(|| io::Error::other("missing binary directory"))?;
    let components = [Device::Node, Device::Gateway, Device::Server]
        .map(|device| Component::new(device, bin_dir));
    for component in &components {
        if !component.binary.is_file() {
            return Err(format!(
                "Missing {}; run cargo build --locked --bins",
                component.binary.display()
            )
            .into());
        }
    }
    let index = format!("{DIST}/index.html");
    if !std::path::Path::new(&index).is_file() {
        return Err("Missing dashboard assets; run (cd apps/dashboard && trunk build --locked) from the repo root".into());
    }
    let listener = TcpListener::bind(HOST).await?;
    // Keep the routing fabric alive if a managed device is switched off.
    let router = zenoh::Config::from_json5(
        r#"{ mode: "router", listen: { endpoints: ["tcp/127.0.0.1:17448"], exit_on_failure: true },
             scouting: { multicast: { enabled: false } } }"#,
    )?;
    let _router = zenoh::open(router).await?;
    let app = Router::new()
        .route_service("/simulator", ServeFile::new(index))
        .route(
            "/dashboard",
            get(|| async { Redirect::temporary(&format!("http://{DASHBOARD_ADDR}/")) }),
        )
        .route("/api/components", get(list_components))
        .route("/api/components/{device}/power", post(power))
        .fallback_service(ServeDir::new(DIST))
        .with_state(Arc::new(Mutex::new(components)));
    eprintln!("Simulator: {ORIGIN}/simulator");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                eprintln!("Could not wait for Ctrl+C: {error}");
            }
        })
        .await?;
    Ok(())
}
