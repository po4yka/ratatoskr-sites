//! The operator plane is ready only while the bus tasks work: the connection, the relay, the build
//! worker and the consumer of each durable. Against a real `JetStream`.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ratatoskr_service_runtime::{ComponentState, Readiness, connect_when_up};
use ratatoskr_sites::admin::{RuntimeState, admin_router};
use ratatoskr_sites::bus;
use ratatoskr_sites::config::BusConfig;
use ratatoskr_sites::consumer::Durable;
use support::bus::{TestBus, nats_url};
use support::{Failure, Fixture};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

type Outcome = Result<(), Failure>;

/// How long a test waits for a state.
const PATIENCE: Duration = Duration::from_secs(30);

/// The operator plane of a started service with a verifier, over `readiness`.
fn operator_plane(fixture: &Fixture, readiness: Option<&Readiness>) -> Router {
    let mut runtime = RuntimeState::new(fixture.database.database.clone());
    if let Some(readiness) = readiness {
        runtime = runtime.with_bus(readiness.clone());
    }
    runtime.mark_verifier_ready();
    runtime.mark_started();
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    admin_router(Arc::new(runtime), recorder.handle())
}

/// The status and the body of `/health/ready`.
async fn ready(router: &Router) -> Result<(StatusCode, String), Failure> {
    let request = Request::builder()
        .uri("/health/ready")
        .body(Body::empty())?;
    let answer = router.clone().oneshot(request).await?;
    let status = answer.status();
    let body = axum::body::to_bytes(answer.into_body(), 64 * 1024).await?;
    Ok((status, String::from_utf8(body.to_vec())?))
}

#[tokio::test]
async fn a_service_without_a_bus_is_ready() -> Outcome {
    let fixture = Fixture::new().await?;
    let router = operator_plane(&fixture, None);
    assert_eq!(ready(&router).await?, (StatusCode::OK, String::new()));
    fixture.cleanup().await
}

#[tokio::test]
async fn a_lost_durable_withdraws_readiness_until_it_returns() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, 0).await?;
    let router = operator_plane(&fixture, Some(&running.readiness));
    running.becomes(true).await?;
    assert_eq!(ready(&router).await?, (StatusCode::OK, String::new()));

    bus.withdraw(Durable::Approvals).await?;
    running.becomes(false).await?;
    assert_eq!(
        ready(&router).await?,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "ratatoskr_sites_approvals: restarting\n".to_owned()
        )
    );

    bus.provision(Durable::Approvals).await?;
    running.becomes(true).await?;
    assert_eq!(ready(&router).await?.0, StatusCode::OK);

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn the_connection_waits_for_a_late_server() -> Outcome {
    // A free port with no server on it yet.
    let address = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?;
    let readiness = Readiness::new();
    let component = readiness.component("bus");
    let connecting = tokio::spawn(async move {
        let url = format!("nats://{address}");
        let identity = BusConfig::default();
        connect_when_up(&component, &CancellationToken::new(), || {
            bus::connect(&url, &identity)
        })
        .await
    });
    let refused = [("bus".to_owned(), ComponentState::Down("disconnected"))];
    tokio::time::timeout(PATIENCE, async {
        while readiness.components() != refused {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "the refused connection is not reported")?;

    // The server comes up: a listener on that port that forwards to the real one.
    let listener = tokio::net::TcpListener::bind(address).await?;
    let server = nats_url().replace("nats://", "");
    let forward = tokio::spawn(async move {
        let (mut inbound, _) = listener.accept().await?;
        let mut outbound = tokio::net::TcpStream::connect(server).await?;
        tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await
    });
    let client = tokio::time::timeout(PATIENCE, connecting)
        .await??
        .ok_or("the wait was not stopped")?;
    assert!(readiness.is_ready(), "the connection is reported");
    drop(client);
    forward.abort();
    Ok(())
}
