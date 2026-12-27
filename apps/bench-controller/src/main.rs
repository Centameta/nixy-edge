//! Local browser controls for the fixed fleet bench.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::Redirect,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque, error::Error, ffi::OsString, io, path::PathBuf, process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    net::TcpListener,
    process::{Child, Command},
    sync::Mutex,
};
use tower_http::services::{ServeDir, ServeFile};

const DASHBOARD_ADDR: &str = "127.0.0.1:8082";
const DIST: &str = "apps/dashboard/dist";
const LOG_LIMIT: usize = 24;

const ALLOWED_HOSTS: &[&str] = &["127.0.0.1:8081", "localhost:8081", "[::1]:8081"];
const ALLOWED_ORIGINS: &[&str] = &[
    "http://127.0.0.1:8081",
    "http://localhost:8081",
    "http://[::1]:8081",
];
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
    args: Vec<OsString>,
    child: Option<Child>,
    exit: Option<String>,
    logs: Logs,
}

impl Component {
    fn new(device: Device, bin_dir: &std::path::Path, run_dir: &std::path::Path) -> Self {
        let args = match device {
            Device::Node => Vec::new(),
            Device::Gateway => vec![
                OsString::from("--spool"),
                run_dir.join("gateway-spool.db").into_os_string(),
            ],
            Device::Server => vec![
                OsString::from("--db"),
                run_dir.join("fleet-server.db").into_os_string(),
                OsString::from(DASHBOARD_ADDR),
            ],
        };
        Self {
            device,
            binary: bin_dir.join(format!(
                "{}{}",
                device.binary(),
                std::env::consts::EXE_SUFFIX
            )),
            args,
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
                .args(&self.args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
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
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let host_idx = ALLOWED_HOSTS.iter().position(|&h| h == host);
    if host_idx.is_none() {
        return Err((
            StatusCode::FORBIDDEN,
            "Use the local simulator page.".into(),
        ));
    }

    if mutation {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if origin != ALLOWED_ORIGINS[host_idx.unwrap()] {
            return Err((
                StatusCode::FORBIDDEN,
                "Use the local simulator page.".into(),
            ));
        }
    }

    Ok(())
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
    // Per-run spool and fleet database paths, reused across device restarts.
    let run_dir = tempfile::Builder::new().prefix("nixy-bench-").tempdir()?;
    let components = [Device::Node, Device::Gateway, Device::Server]
        .map(|device| Component::new(device, bin_dir, run_dir.path()));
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
    let listener = TcpListener::bind(ALLOWED_HOSTS[0]).await?;
    // Keep the routing fabric alive if a managed device is switched off.
    let router = zenoh::Config::from_file("bench/managed-router.json5")?;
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
    eprintln!("Simulator: {}/simulator", ALLOWED_ORIGINS[0]);
    eprintln!("Bench data directory: {}", run_dir.path().display());
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                eprintln!("Could not wait for Ctrl+C: {error}");
            }
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde::de::IntoDeserializer;

    fn request_headers(host: Option<&str>, origin: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        }
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        headers
    }

    fn parse_device(raw: &str) -> Result<Device, serde::de::value::Error> {
        Device::deserialize(raw.into_deserializer())
    }

    fn assert_forbidden(result: Result<(), ApiError>) {
        assert_eq!(
            result,
            Err((
                StatusCode::FORBIDDEN,
                "Use the local simulator page.".to_string()
            ))
        );
    }

    #[test]
    fn read_with_local_host_and_no_origin_is_allowed() {
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), None);
        assert_eq!(local_request(&headers, false), Ok(()));
    }

    #[test]
    fn read_with_localhost_host_and_no_origin_is_allowed() {
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), None);
        assert_eq!(local_request(&headers, false), Ok(()));
    }

    #[test]
    fn read_with_ipv6_loopback_host_and_no_origin_is_allowed() {
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), None);
        assert_eq!(local_request(&headers, false), Ok(()));
    }

    #[test]
    fn read_without_host_is_forbidden() {
        let headers = request_headers(None, None);
        assert_forbidden(local_request(&headers, false));
    }

    #[test]
    fn read_with_wrong_host_is_forbidden() {
        let headers = request_headers(Some("127.0.0.1:8082"), None);
        assert_forbidden(local_request(&headers, false));
        let headers = request_headers(Some("example.test"), None);
        assert_forbidden(local_request(&headers, false));
        let headers = request_headers(Some("localhost:8082"), None);
        assert_forbidden(local_request(&headers, false));
        let headers = request_headers(Some("[::1]:8082"), None);
        assert_forbidden(local_request(&headers, false));
    }

    #[test]
    fn mutation_with_matching_host_and_origin_is_allowed() {
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), Some(ALLOWED_ORIGINS[0]));
        assert_eq!(local_request(&headers, true), Ok(()));
    }

    #[test]
    fn mutation_with_localhost_host_and_origin_is_allowed() {
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), Some(ALLOWED_ORIGINS[1]));
        assert_eq!(local_request(&headers, true), Ok(()));
    }

    #[test]
    fn mutation_with_ipv6_loopback_host_and_origin_is_allowed() {
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), Some(ALLOWED_ORIGINS[2]));
        assert_eq!(local_request(&headers, true), Ok(()));
    }

    #[test]
    fn mutation_without_origin_is_forbidden() {
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), None);
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), None);
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), None);
        assert_forbidden(local_request(&headers, true));
    }

    #[test]
    fn mutation_with_foreign_origin_is_forbidden() {
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), Some("http://example.test"));
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), Some("http://example.test"));
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), Some("http://example.test"));
        assert_forbidden(local_request(&headers, true));
    }

    #[test]
    fn mutation_with_null_origin_is_forbidden() {
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), Some("null"));
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), Some("null"));
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), Some("null"));
        assert_forbidden(local_request(&headers, true));
    }

    #[test]
    fn mutation_with_cross_pair_host_origin_is_forbidden() {
        // Host: 127.0.0.1:8081, Origin: http://localhost:8081
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), Some(ALLOWED_ORIGINS[1]));
        assert_forbidden(local_request(&headers, true));
        // Host: 127.0.0.1:8081, Origin: http://[::1]:8081
        let headers = request_headers(Some(ALLOWED_HOSTS[0]), Some(ALLOWED_ORIGINS[2]));
        assert_forbidden(local_request(&headers, true));
        // Host: localhost:8081, Origin: http://127.0.0.1:8081
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), Some(ALLOWED_ORIGINS[0]));
        assert_forbidden(local_request(&headers, true));
        // Host: localhost:8081, Origin: http://[::1]:8081
        let headers = request_headers(Some(ALLOWED_HOSTS[1]), Some(ALLOWED_ORIGINS[2]));
        assert_forbidden(local_request(&headers, true));
        // Host: [::1]:8081, Origin: http://127.0.0.1:8081
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), Some(ALLOWED_ORIGINS[0]));
        assert_forbidden(local_request(&headers, true));
        // Host: [::1]:8081, Origin: http://localhost:8081
        let headers = request_headers(Some(ALLOWED_HOSTS[2]), Some(ALLOWED_ORIGINS[1]));
        assert_forbidden(local_request(&headers, true));
    }

    #[test]
    fn mutation_with_matching_origin_but_wrong_host_is_forbidden() {
        let headers = request_headers(Some("127.0.0.1:8082"), Some(ALLOWED_ORIGINS[0]));
        assert_forbidden(local_request(&headers, true));
        let headers = request_headers(None, Some(ALLOWED_ORIGINS[0]));
        assert_forbidden(local_request(&headers, true));
    }

    #[test]
    fn device_binary_names_match_the_bench_binaries() {
        assert_eq!(Device::Node.binary(), "node-sim");
        assert_eq!(Device::Gateway.binary(), "edge-gateway");
        assert_eq!(Device::Server.binary(), "fleet-server");
    }

    #[test]
    fn device_indices_match_component_order() {
        assert_eq!(Device::Node.index(), 0);
        assert_eq!(Device::Gateway.index(), 1);
        assert_eq!(Device::Server.index(), 2);
    }

    #[test]
    fn managed_gateway_and_server_receive_per_run_spool_and_db_paths() {
        let run_dir = std::path::Path::new("/tmp/nixy-bench-run");
        let bin_dir = std::path::Path::new("/tmp/bin");

        let node = Component::new(Device::Node, bin_dir, run_dir);
        assert!(node.args.is_empty());

        let gateway = Component::new(Device::Gateway, bin_dir, run_dir);
        assert_eq!(
            gateway.args,
            vec![
                OsString::from("--spool"),
                run_dir.join("gateway-spool.db").into_os_string(),
            ]
        );

        let server = Component::new(Device::Server, bin_dir, run_dir);
        assert_eq!(
            server.args,
            vec![
                OsString::from("--db"),
                run_dir.join("fleet-server.db").into_os_string(),
                OsString::from(DASHBOARD_ADDR),
            ]
        );

        // Restarting a managed device reuses the same paths within a run.
        let restarted = Component::new(Device::Gateway, bin_dir, run_dir);
        assert_eq!(restarted.args, gateway.args);
    }

    #[test]
    fn device_deserializes_from_lowercase_names() {
        assert!(matches!(parse_device("node"), Ok(Device::Node)));
        assert!(matches!(parse_device("gateway"), Ok(Device::Gateway)));
        assert!(matches!(parse_device("server"), Ok(Device::Server)));
    }

    #[test]
    fn device_rejects_non_lowercase_names() {
        for raw in [
            "Node", "NODE", "Gateway", "GATEWAY", "Server", "SERVER", "node-sim", "",
        ] {
            assert!(
                parse_device(raw).is_err(),
                "expected {raw:?} to be rejected"
            );
        }
    }
}
