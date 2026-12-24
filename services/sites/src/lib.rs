//! The `ratatoskr-sites` service library: the process lifecycle and the routes.
//!
//! The binary's `main` calls [`run`] or [`check_config`] and nothing else. The library is separate
//! from the binary so that integration tests drive the real routes.
//!
//! # Exit codes
//!
//! | Code | Meaning |
//! |---|---|
//! | `0` | Clean start and clean shutdown |
//! | `1` | Runtime startup failure: telemetry, the database, the schema, or a listener. Also a bus task that did not end within the grace window of the stop |
//! | `78` | `EX_CONFIG`: the configuration is unreadable or invalid; nothing was bound |

pub mod admin;
pub mod api;
pub mod bus;
pub mod config;
pub mod consumer;
pub mod effective;
pub mod events;
pub mod notes_blobs;
pub mod notes_index;
mod notifications;
mod provenance;
pub mod release_build;
pub mod release_read;
pub mod scope;
pub mod search;
pub mod servable;
pub mod sites_blobs;
pub mod triggers;
pub mod worker;

use std::process::ExitCode;
use std::sync::Arc;

use axum::Router;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use ratatoskr_service_runtime::{Readiness, Supervisor, connect_when_up};
use ratatoskr_sites_deploys::{DeployStore, Limits};
use ratatoskr_sites_persistence::Database;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::admin::{RuntimeState, admin_router};
use crate::api::ApiState;
use crate::config::{LogFormat, SitesConfig, TelemetryConfig};
use crate::consumer::Durables;
use crate::notes_blobs::NotesBlobReader;
use crate::notes_index::HttpNotesIndex;

/// How long one read of the notes index of a connection may take.
const NOTES_INDEX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The largest answer of the notes index of a connection: 32 MiB, the index of a vault of tens of
/// thousands of notes.
const NOTES_INDEX_MAX_BYTES: usize = 32 * 1024 * 1024;
use crate::release_build::ReleaseBuilder;
use crate::scope::NotesAccess;
use crate::servable::Servable;
use crate::sites_blobs::SitesBlobs;
use crate::triggers::Shared;

/// The whole process lifecycle.
///
/// 1. Load the configuration; on failure write the report to stderr and exit 78.
/// 2. Initialise logging and the metrics recorder; on failure exit 1.
/// 3. Connect the database and apply the schema; on failure exit 1.
/// 4. Bind the operator and the domain listeners; on failure exit 1.
/// 5. When `RATATOSKR__BUS__URL` is set, start the build worker, connect the bus, and then start the
///    outbox relay and the consumers of the durables. The service serves while the bus is down.
/// 6. Serve until SIGTERM or SIGINT, then let in-flight requests finish within the grace window,
///    and after them let each bus task finish its unit of work within one more grace window.
pub async fn run() -> ExitCode {
    let config = match config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{}", error.report());
            return ExitCode::from(error.exit_code());
        }
    };
    let metrics = match init_telemetry(&config.telemetry) {
        Ok(metrics) => metrics,
        Err(reason) => {
            eprintln!("ratatoskr-sites: refusing to start; {reason}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(config = ?config, version = env!("CARGO_PKG_VERSION"), "effective configuration");

    match serve(&config, metrics).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            tracing::error!(%reason, "the process stopped with a failure");
            ExitCode::FAILURE
        }
    }
}

/// `ratatoskr-sites check-config`: load and validate without binding anything, and exit 0 or 78.
///
/// Both outputs go to stderr: the workspace forbids writing to stdout.
pub fn check_config() -> ExitCode {
    match config::load() {
        Ok(config) => {
            // Safe by type: the database URL renders as `[REDACTED]`.
            eprintln!("ratatoskr-sites: configuration is valid.\n{config:#?}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}", error.report());
            ExitCode::from(error.exit_code())
        }
    }
}

fn init_telemetry(telemetry: &TelemetryConfig) -> Result<PrometheusHandle, String> {
    let filter = EnvFilter::try_new(&telemetry.log_filter)
        .map_err(|_| "the log filter could not be parsed".to_owned())?;
    let registry = tracing_subscriber::registry().with(filter);
    let installed = match telemetry.log_format {
        LogFormat::Text => registry
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .try_init(),
        LogFormat::Json => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_writer(std::io::stderr),
            )
            .try_init(),
    };
    installed.map_err(|_| "the log subscriber could not be installed".to_owned())?;
    PrometheusBuilder::new()
        .install_recorder()
        .map_err(|_| "the metrics recorder could not be installed".to_owned())
}

async fn serve(config: &SitesConfig, metrics: PrometheusHandle) -> Result<(), String> {
    let database = Database::connect(
        &config.database.url,
        config.database.max_connections,
        config.database.acquire_timeout(),
    )
    .await
    .map_err(|error| {
        format!("the database could not be reached: {error}; check RATATOSKR__DATABASE__URL")
    })?;
    database
        .apply_schema()
        .await
        .map_err(|error| format!("the sites schema could not be applied: {error}"))?;

    let shared = Shared {
        database: database.clone(),
        servable: Servable::load(&database)
            .await
            .map_err(|error| format!("the servable sites could not be read: {error}"))?,
        sites_tree: Some(config.deploys.root.clone()),
    };
    let notes = NotesAccess::new(
        notes_index(config),
        NotesBlobReader::new(&config.blobs.notes_root)
            .with_max_bytes(release_build::MAX_NOTE_BYTES),
    );
    let (deploys, verifier_ready) = deploy_store(config, database.clone()).await;
    let deploy_jobs = deploys.clone();
    let api_state = ApiState::load(
        &shared,
        SitesBlobs::new(&config.blobs.root),
        notes,
        (deploys, config.deploys.max_bundle_bytes),
    )
    .map_err(|error| format!("the domain state could not be read: {error}"))?;
    let readiness = Readiness::new();
    let mut tasks = Supervisor::new(readiness.clone(), CancellationToken::new());
    let mut runtime = RuntimeState::new(database.clone()).with_deploy_metrics(deploy_jobs.clone());
    if config.bus.url.is_some() {
        runtime = runtime.with_bus(readiness.clone());
    }
    let runtime = Arc::new(runtime);
    if verifier_ready {
        runtime.mark_verifier_ready();
    }
    let admin = bind(config.admin.bind, "operator").await?;
    let api = bind(config.api.listen_address, "domain").await?;

    let (stop_sender, stop_receiver) = tokio::sync::watch::channel(false);
    let admin_task = spawn_server(
        admin,
        admin_router(Arc::clone(&runtime), metrics),
        stop_receiver.clone(),
    );
    let api_task = spawn_server(api, api::router(api_state), stop_receiver);

    runtime.mark_started();
    tracing::info!(
        admin = %config.admin.bind,
        api = %config.api.listen_address,
        "startup complete"
    );

    let served = work_until_stopped(config, &shared, &mut tasks, &readiness).await;
    runtime.mark_stopping();
    deploy_jobs.shutdown().await;
    tracing::info!("stop signal received; draining");
    let _ = stop_sender.send(true);

    let grace = std::time::Duration::from_secs(config.shutdown.grace_seconds);
    let drained = tokio::time::timeout(grace, async {
        let _ = admin_task.await;
        let _ = api_task.await;
    })
    .await
    .is_ok();
    // A build or a message that is in process at the stop ends first; the grace window bounds the
    // wait. What is aborted then runs again after the next start.
    let finished = tasks.drain(grace).await;
    tracing::info!(graceful = drained, "the process stopped");
    database.close().await;
    served?;
    finished.map_err(|error| error.to_string())
}

/// Missing verification policy keeps serving independent of deployment readiness.
async fn deploy_store(config: &SitesConfig, database: Database) -> (DeployStore, bool) {
    let store = DeployStore::new(
        database,
        config.deploys.root.clone(),
        Limits {
            max_bundle_bytes: config.deploys.max_bundle_bytes,
            retention: config.deploys.retention,
        },
    );
    match store.remove_stale_staging().await {
        Ok(0) => {}
        Ok(removed) => tracing::info!(removed, "stale site receipts are removed"),
        Err(error) => {
            tracing::warn!(%error, "stale site receipts cannot be removed");
            return (store, false);
        }
    }
    let Some(policy) = &config.deploys.verifier else {
        return (store, false);
    };
    match store.load_verifier(policy.clone()).await {
        Ok(verified) => (verified, true),
        Err(error) => {
            tracing::warn!(%error, "site verification startup refused");
            (store, false)
        }
    }
}

/// Run the bus tasks in `tasks` until the stop signal. The build worker starts at once. The outbox
/// relay, which also publishes the events of an earlier process, and the consumers of the four
/// durables start when the bus is connected for the first time.
async fn work_until_stopped(
    config: &SitesConfig,
    shared: &Shared,
    tasks: &mut Supervisor,
    readiness: &Readiness,
) -> Result<(), String> {
    let stop = CancellationToken::new();
    let signalled = stop.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        signalled.cancel();
    });
    let Some(url) = &config.bus.url else {
        tracing::info!(
            "RATATOSKR__BUS__URL is not set; the outbox is not relayed and no durable is read"
        );
        stop.cancelled().await;
        return Ok(());
    };
    let index = notes_index(config);
    let builder = ReleaseBuilder::new(
        shared.database.clone(),
        index.clone(),
        NotesBlobReader::new(&config.blobs.notes_root),
        config.blobs.root.clone(),
    );
    let connection = readiness.component("bus");
    let triggers = triggers::start(tasks, shared, index, builder);
    let connected = connect_when_up(&connection, &stop, || {
        Box::pin(bus::connect(url, &config.bus))
    })
    .await;
    let Some(client) = connected else {
        return Ok(());
    };
    let started = bus::relay(&shared.database, client.clone()).and_then(|relay| {
        tasks.spawn_relay(relay);
        triggers.consume(tasks, &client, &Durables::production())
    });
    started.map_err(|error| format!("the bus tasks could not start: {error}"))?;
    stop.cancelled().await;
    Ok(())
}

/// The client of the notes internal index route at `RATATOSKR__NOTES__BASE_URL`.
fn notes_index(config: &SitesConfig) -> HttpNotesIndex {
    HttpNotesIndex::new(
        &config.notes.base_url,
        NOTES_INDEX_TIMEOUT,
        NOTES_INDEX_MAX_BYTES,
    )
}

async fn bind(address: std::net::SocketAddr, name: &str) -> Result<TcpListener, String> {
    TcpListener::bind(address)
        .await
        .map_err(|error| format!("the {name} listener could not bind {address}: {error}"))
}

fn spawn_server(
    listener: TcpListener,
    router: Router,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let served = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop.wait_for(|stopping| *stopping).await;
        })
        .await;
        if let Err(error) = served {
            tracing::error!(%error, "a listener stopped with an error");
        }
    })
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate = match tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::terminate(),
        ) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::error!(%error, "SIGTERM cannot be observed; only SIGINT stops the process");
                let _ = interrupt.await;
                return;
            }
        };
        tokio::select! {
            _ = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = interrupt.await;
    }
}
