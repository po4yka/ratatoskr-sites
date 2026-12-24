//! The operator sees how many outbox messages will never be published.

mod support;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use ratatoskr_sites::admin::{RuntimeState, admin_router};
use support::{Failure, Fixture, request};
use tower::ServiceExt as _;

type Outcome = Result<(), Failure>;

/// The status and the text of `GET /metrics`.
async fn metrics(plane: &Router) -> Result<(StatusCode, String), Failure> {
    let request = Request::builder().uri("/metrics").body(Body::empty())?;
    let response = plane.clone().oneshot(request).await?;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes().to_vec();
    Ok((status, String::from_utf8(body)?))
}

#[tokio::test]
async fn undeliverable_messages_are_counted() -> Outcome {
    let fixture = Fixture::new().await?;
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let runtime = Arc::new(RuntimeState::new(fixture.database.database.clone()));
    let plane = admin_router(runtime, recorder.handle());

    // One message that still waits.
    fixture.builder().build(&request(None)).await?;
    let (_, text) = metrics(&plane).await?;
    assert!(
        text.contains("# TYPE ratatoskr_sites_outbox_undeliverable gauge\nratatoskr_sites_outbox_undeliverable 0\n"),
        "{text}"
    );

    sqlx::query("update sites.outbox set undeliverable_at = now()")
        .execute(fixture.database.pool())
        .await?;
    let (_, text) = metrics(&plane).await?;
    assert!(
        text.contains("\nratatoskr_sites_outbox_undeliverable 1\n"),
        "{text}"
    );

    // Without an answer of the database the other metrics stay, and no wrong number is given.
    sqlx::query("alter table sites.outbox rename to outbox_gone")
        .execute(fixture.database.pool())
        .await?;
    let (status, text) = metrics(&plane).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!text.contains("outbox_undeliverable"), "{text}");
    fixture.cleanup().await
}
