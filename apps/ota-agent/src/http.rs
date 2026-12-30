//! Loopback-only `GET /api/status` HTTP API (M4-5, §4.3.4).
//!
//! The address is validated to be loopback at startup; every response carries
//! `Cache-Control: no-store`. JSON schema is version 1.

use crate::store::{AgentState, Store};
use axum::{
    Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;

/// JSON schema version of the `/api/status` response.
pub(crate) const SCHEMA: u32 = 1;

/// Value of the `Cache-Control` header on every response.
const CACHE_CONTROL_VALUE: &str = "no-store";

/// `GET /api/status` response body (§4.3.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct StatusResponse {
    pub schema: u32,
    pub device_id: String,
    pub kind: String,
    pub target: String,
    pub state: String,
    pub active_version: Option<u32>,
    pub active_sha256: Option<String>,
    pub previous_version: Option<u32>,
    pub failed_version: Option<u32>,
    pub last_update: Option<LastUpdate>,
    pub releases: Vec<ReleaseStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LastUpdate {
    pub version: Option<u32>,
    pub sha256: Option<String>,
    pub outcome: String,
    pub detail: String,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReleaseStatus {
    pub version: u32,
    pub sha256: String,
    pub state: String,
}

/// Shared state for the HTTP handler: one SQLite connection guarded by a
/// mutex so the handler never blocks async tasks directly.
#[derive(Debug)]
pub(crate) struct StatusState {
    store: Arc<std::sync::Mutex<Store>>,
    target: String,
}

impl StatusState {
    pub(crate) fn new(store: Store, target: impl Into<String>) -> Self {
        Self {
            store: Arc::new(std::sync::Mutex::new(store)),
            target: target.into(),
        }
    }
}

pub(crate) fn router(state: Arc<StatusState>) -> Router {
    Router::new()
        .route("/api/status", get(status_handler))
        .with_state(state)
        .layer(axum::middleware::from_fn(local_web::require_local))
}

async fn status_handler(State(state): State<Arc<StatusState>>) -> Response {
    let store = Arc::clone(&state.store);
    let target = state.target.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .map_err(|_| "status store lock poisoned".to_string())?;
        build_status(&store, &target).map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(Ok(body)) => {
            let mut response = axum::Json(body).into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static(CACHE_CONTROL_VALUE),
            );
            response
        }
        Ok(Err(detail)) => internal_error(&detail),
        Err(_) => internal_error("status handler task failed"),
    }
}

fn internal_error(detail: &str) -> Response {
    let mut response =
        axum::Json(json!({ "schema": SCHEMA, "error": "internal", "detail": detail }))
            .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(CACHE_CONTROL_VALUE),
    );
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

/// Build the status snapshot from the current store state (§4.3.4).
pub(crate) fn build_status(
    store: &Store,
    target: &str,
) -> Result<StatusResponse, crate::store::StoreError> {
    let state = store.state()?;
    let releases = store.releases()?;
    let last_update = match state.state {
        AgentState::Idle => None,
        AgentState::Active => Some(LastUpdate {
            version: state.active.as_ref().map(|release| release.version),
            sha256: state.active.as_ref().map(|release| release.sha256.clone()),
            outcome: if state.detail == "already_installed" {
                "already_installed".to_string()
            } else {
                "active".to_string()
            },
            detail: state.detail.clone(),
            updated_at_ms: state.updated_at_ms,
        }),
        AgentState::RolledBack | AgentState::Failed => Some(LastUpdate {
            // Version 0 stands for a package whose manifest could not be read.
            version: state
                .attempt
                .as_ref()
                .map(|release| release.version)
                .filter(|version| *version != 0),
            sha256: state.attempt.as_ref().map(|release| release.sha256.clone()),
            outcome: match state.state {
                AgentState::RolledBack => "rolled_back".to_string(),
                AgentState::Failed => "failed".to_string(),
                _ => "unknown".to_string(),
            },
            detail: state.detail.clone(),
            updated_at_ms: state.updated_at_ms,
        }),
        AgentState::Activating => {
            let staged = store.staged_release()?;
            Some(LastUpdate {
                version: staged.as_ref().map(|release| release.version),
                sha256: staged.as_ref().map(|release| release.sha256.clone()),
                outcome: "activating".to_string(),
                detail: state.detail.clone(),
                updated_at_ms: state.updated_at_ms,
            })
        }
    };
    Ok(StatusResponse {
        schema: SCHEMA,
        device_id: state.device_id,
        kind: "pi-os".to_string(),
        target: target.to_string(),
        state: state.state.as_str().to_string(),
        active_version: state.active.as_ref().map(|release| release.version),
        active_sha256: state.active.as_ref().map(|release| release.sha256.clone()),
        previous_version: state.previous.as_ref().map(|release| release.version),
        failed_version: state.failed.as_ref().map(|release| release.version),
        last_update,
        releases: releases
            .into_iter()
            .map(|release| ReleaseStatus {
                version: release.version,
                sha256: release.sha256,
                state: release.state,
            })
            .collect(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::store::ReleaseVersion;
    use axum::body::Body;
    use axum::http::Request;
    use tower::util::ServiceExt;

    fn open_store(dir: &tempfile::TempDir) -> Store {
        Store::open(dir.path().join("ota.db"), "pi-gateway-01", 1000).unwrap()
    }

    #[tokio::test]
    async fn idle_status_shape() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir);
        let response = router(Arc::new(StatusState::new(store, "pi-gateway-01")))
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::HOST, "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "schema": 1,
                "device_id": "pi-gateway-01",
                "kind": "pi-os",
                "target": "pi-gateway-01",
                "state": "idle",
                "active_version": null,
                "active_sha256": null,
                "previous_version": null,
                "failed_version": null,
                "last_update": null,
                "releases": []
            })
        );
    }

    #[tokio::test]
    async fn active_status_shape() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir);
        store
            .begin_activating(
                &crate::store::ReleaseCandidate {
                    version: 1,
                    sha256: "11".repeat(32),
                    label: "1.0.0".into(),
                    dir: "releases/1".into(),
                },
                1000,
            )
            .unwrap();
        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: "11".repeat(32),
                },
                "activated",
                1000,
            )
            .unwrap();
        let response = router(Arc::new(StatusState::new(store, "pi-gateway-01")))
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::HOST, "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "schema": 1,
                "device_id": "pi-gateway-01",
                "kind": "pi-os",
                "target": "pi-gateway-01",
                "state": "active",
                "active_version": 1,
                "active_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                "previous_version": null,
                "failed_version": null,
                "last_update": {
                    "version": 1,
                    "sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                    "outcome": "active",
                    "detail": "activated",
                    "updated_at_ms": 1000,
                },
                "releases": [
                    {
                        "version": 1,
                        "sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                        "state": "active"
                    }
                ]
            })
        );
    }

    #[tokio::test]
    async fn rolled_back_status_shape() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir);
        store
            .begin_activating(
                &crate::store::ReleaseCandidate {
                    version: 1,
                    sha256: "11".repeat(32),
                    label: "1.0.0".into(),
                    dir: "releases/1".into(),
                },
                1000,
            )
            .unwrap();
        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: "11".repeat(32),
                },
                "activated",
                1000,
            )
            .unwrap();
        store
            .begin_activating(
                &crate::store::ReleaseCandidate {
                    version: 4,
                    sha256: "44".repeat(32),
                    label: "4.0.0".into(),
                    dir: "releases/4".into(),
                },
                1500,
            )
            .unwrap();
        store
            .rollback_failed(
                &ReleaseVersion {
                    version: 4,
                    sha256: "44".repeat(32),
                },
                "health_check_failed",
                2000,
            )
            .unwrap();
        let response = router(Arc::new(StatusState::new(store, "pi-gateway-01")))
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::HOST, "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "schema": 1,
                "device_id": "pi-gateway-01",
                "kind": "pi-os",
                "target": "pi-gateway-01",
                "state": "rolled_back",
                "active_version": 1,
                "active_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                "previous_version": null,
                "failed_version": 4,
                "last_update": {
                    "version": 4,
                    "sha256": "4444444444444444444444444444444444444444444444444444444444444444",
                    "outcome": "rolled_back",
                    "detail": "health_check_failed",
                    "updated_at_ms": 2000,
                },
                "releases": [
                    {
                        "version": 4,
                        "sha256": "4444444444444444444444444444444444444444444444444444444444444444",
                        "state": "rolled_back"
                    },
                    {
                        "version": 1,
                        "sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                        "state": "active"
                    }
                ]
            })
        );
    }

    #[tokio::test]
    async fn activating_status_shows_staged_release() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir);
        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: "11".repeat(32),
                },
                "activated",
                1000,
            )
            .unwrap();
        store
            .begin_activating(
                &crate::store::ReleaseCandidate {
                    version: 5,
                    sha256: "55".repeat(32),
                    label: "5.0.0".into(),
                    dir: "releases/5".into(),
                },
                2000,
            )
            .unwrap();
        let response = router(Arc::new(StatusState::new(store, "pi-gateway-01")))
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::HOST, "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["state"], "activating");
        assert_eq!(value["last_update"]["outcome"], "activating");
        assert_eq!(value["last_update"]["version"], 5);
        assert_eq!(value["last_update"]["sha256"], "55".repeat(32));
        // While activating no release is confirmed active: previous holds the
        // last confirmed release and failed is cleared.
        assert_eq!(value["active_version"], serde_json::Value::Null);
        assert_eq!(value["active_sha256"], serde_json::Value::Null);
        assert_eq!(value["previous_version"], 1);
        assert_eq!(value["failed_version"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn already_installed_detail() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir);
        store.mark_already_installed(1000).unwrap();
        let response = router(Arc::new(StatusState::new(store, "pi-gateway-01")))
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header(header::HOST, "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["state"], "active");
        assert_eq!(value["last_update"]["outcome"], "already_installed");
    }
}
