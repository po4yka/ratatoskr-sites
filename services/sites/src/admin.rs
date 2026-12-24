//! The operator plane: liveness, readiness, metrics and version, on the operator listener only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use metrics_exporter_prometheus::PrometheusHandle;
use ratatoskr_service_runtime::{ComponentState, Readiness};
use ratatoskr_sites_persistence::Database;

use crate::bus;

/// The facts that readiness is computed from.
#[derive(Debug)]
pub struct RuntimeState {
    database: Database,
    started: AtomicBool,
    verifier_ready: AtomicBool,
    stopping: AtomicBool,
    deploys: Option<ratatoskr_sites_deploys::DeployStore>,
    bus: Option<Readiness>,
}

impl RuntimeState {
    /// A state that is not ready until [`RuntimeState::mark_started`].
    #[must_use]
    pub const fn new(database: Database) -> Self {
        Self {
            database,
            started: AtomicBool::new(false),
            verifier_ready: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            deploys: None,
            bus: None,
        }
    }

    /// Share the deploy operation counters with the operator listener.
    #[must_use]
    pub fn with_deploy_metrics(mut self, deploys: ratatoskr_sites_deploys::DeployStore) -> Self {
        self.deploys = Some(deploys);
        self
    }

    /// Require every component of `bus`: the connection, the relay, the consumers and the build
    /// worker. A service without a bus has none.
    #[must_use]
    pub fn with_bus(mut self, bus: Readiness) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Both listeners are bound; readiness may answer 200.
    pub fn mark_started(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    /// The root-owned verifier passed startup checks.
    pub fn mark_verifier_ready(&self) {
        self.verifier_ready.store(true, Ordering::SeqCst);
    }

    /// A stop signal arrived; readiness answers 503 from now on.
    pub fn mark_stopping(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct AdminState {
    runtime: Arc<RuntimeState>,
    metrics: PrometheusHandle,
}

/// The admin router. It is served only on the operator listener, never on the domain listener.
pub fn admin_router(runtime: Arc<RuntimeState>, metrics: PrometheusHandle) -> Router {
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/metrics", get(render_metrics))
        .route("/version", get(version))
        .with_state(AdminState { runtime, metrics })
}

async fn live() -> StatusCode {
    StatusCode::OK
}

/// 200 only after startup completed, before the stop signal, while every bus component is ready and
/// while the database answers. The body of a 503 names each bus component that is down, with its
/// fixed reason, one on each line.
async fn ready(State(state): State<AdminState>) -> (StatusCode, String) {
    let runtime = &state.runtime;
    let bus_ready = runtime.bus.as_ref().is_none_or(Readiness::is_ready);
    if runtime.started.load(Ordering::SeqCst)
        && runtime.verifier_ready.load(Ordering::SeqCst)
        && !runtime.stopping.load(Ordering::SeqCst)
        && bus_ready
        && runtime.database.ping().await.is_ok()
    {
        return (StatusCode::OK, String::new());
    }
    let components = runtime.bus.as_ref().map(Readiness::components);
    let mut down = String::new();
    for (name, state) in components.unwrap_or_default() {
        if let ComponentState::Down(reason) = state {
            down.push_str(&name);
            down.push_str(": ");
            down.push_str(reason);
            down.push('\n');
        }
    }
    (StatusCode::SERVICE_UNAVAILABLE, down)
}

/// The recorded metrics, the outcomes of the deploys, and the outbox messages that will never be
/// published.
async fn render_metrics(State(state): State<AdminState>) -> impl IntoResponse {
    let mut output = state.metrics.render();
    if let Some(deploys) = &state.runtime.deploys {
        output.push_str(&deploys.operation_metrics());
    }
    match bus::undeliverable(&state.runtime.database).await {
        Ok(count) => {
            output.push_str("# TYPE ratatoskr_sites_outbox_undeliverable gauge\n");
            output.push_str("ratatoskr_sites_outbox_undeliverable ");
            output.push_str(&count.to_string());
            output.push('\n');
        }
        // No line is better than a wrong number.
        Err(error) => tracing::warn!(%error, "the outbox could not be counted"),
    }
    output
}

async fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
