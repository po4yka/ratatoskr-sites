//! The notifications that this service raises for the owner of a site (contract
//! `platform.notification.raised.v1`): a release that a build command asked for, and automatic
//! builds that began to fail.
//!
//! Platform raises the notification of a failed build command, because it owns the operation. Each
//! notification here is queued in the transaction that stores its fact, so a fact has one
//! notification id, however often the bus delivers it.

use ratatoskr_event_envelope::EventPayload as _;
use ratatoskr_identifiers::{
    EntityRef, Extensions, NotificationId, SafeMessage, TenantRef, UserId,
};
use ratatoskr_notification_contracts::{
    NOTIFICATION_CLASS_REGISTRY_VERSION, NotificationClass, NotificationRaised,
};
use ratatoskr_sites_persistence::Database;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::bus;
use crate::events;
use crate::release_build::BuildFailure;

/// Queue the notification that the release of `site_id`, which the command of `operation_id` asked
/// for, became current.
pub(crate) async fn site_published(
    connection: &mut PgConnection,
    owner: Uuid,
    site_id: &str,
    operation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let address = address(connection, site_id).await?;
    raise(
        connection,
        owner,
        NotificationClass::SitePublished,
        Some(operation_id),
        "Site published",
        &format!("A new release of {address} is live."),
    )
    .await
}

/// A build of `site_id` succeeded: the next failure of an automatic build is a new fact.
pub(crate) async fn rebuild_succeeded(
    connection: &mut PgConnection,
    site_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("delete from sites.failing_rebuilds where site_id = $1")
        .bind(site_id)
        .execute(connection)
        .await?;
    Ok(())
}

/// An automatic build of `site_id` failed for good. The first failure since the last successful
/// build is stored and notified; a later one changes nothing.
///
/// The text names the class of the failure and no detail, because a detail can name a file of the
/// vault. A site without a publication to build, for example a withdrawn one, is no failure.
pub(crate) async fn rebuild_failed(
    database: &Database,
    owner: Uuid,
    site_id: &str,
    failure: &BuildFailure,
) -> Result<(), sqlx::Error> {
    if matches!(failure, BuildFailure::PublicationNotFound) {
        return Ok(());
    }
    let mut transaction = database.pool().begin().await?;
    let first = sqlx::query(
        "insert into sites.failing_rebuilds (site_id) values ($1) on conflict do nothing",
    )
    .bind(site_id)
    .execute(&mut *transaction)
    .await?;
    if first.rows_affected() == 0 {
        return Ok(());
    }
    let address = address(&mut transaction, site_id).await?;
    raise(
        &mut transaction,
        owner,
        NotificationClass::OperationFailed,
        None,
        "Site build failed",
        &format!(
            "An automatic build of {address} failed ({}). The current release stays online. \
             Request a build to see the details.",
            failure.class()
        ),
    )
    .await?;
    transaction.commit().await
}

/// The address of `site_id`: its approved hostname, or the site id while it has none.
async fn address(connection: &mut PgConnection, site_id: &str) -> Result<String, sqlx::Error> {
    let hostname: Option<String> = sqlx::query_scalar(
        "select hostname from sites.approval_projection where site_id = $1 and state = 'approved'",
    )
    .bind(site_id)
    .fetch_optional(connection)
    .await?;
    Ok(hostname.map_or_else(
        || site_id.to_owned(),
        |hostname| format!("https://{hostname}"),
    ))
}

/// Queue one notification for `owner`. One that cannot be built is logged, so that it never stops
/// a release.
async fn raise(
    connection: &mut PgConnection,
    owner: Uuid,
    class: NotificationClass,
    operation_id: Option<Uuid>,
    title: &str,
    message: &str,
) -> Result<(), sqlx::Error> {
    let id = Uuid::now_v7();
    let event_id = Uuid::now_v7();
    let operation = operation_id.map(|id| format!("operation:{id}"));
    let (Ok(title), Ok(message), Ok(operation_ref)) = (
        SafeMessage::parse(title),
        SafeMessage::parse(message),
        operation.as_deref().map(EntityRef::parse).transpose(),
    ) else {
        tracing::error!(%class, "a notification could not be built");
        return Ok(());
    };
    let payload = NotificationRaised {
        notification_id: NotificationId(id),
        class_registry_version: NOTIFICATION_CLASS_REGISTRY_VERSION,
        class,
        recipient: TenantRef::of_user(UserId(owner)),
        title,
        message: Some(message),
        operation_ref,
        analysis_ref: None,
        priority_hint: None,
        quiet_hours: None,
        extensions: Extensions::new(),
    };
    let envelope = events::envelope(
        event_id,
        NotificationRaised::event_type(),
        &format!("notification:{id}"),
        &operation.unwrap_or_else(|| format!("event:{event_id}")),
        owner,
        &payload,
    );
    match envelope {
        Ok(envelope) => bus::enqueue(connection, &envelope).await,
        Err(error) => {
            tracing::error!(%error, "a notification could not be built");
            Ok(())
        }
    }
}
