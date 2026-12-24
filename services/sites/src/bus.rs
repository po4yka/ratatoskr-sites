//! The bus side of the service on `ratatoskr-service-runtime`: the connection of the `SITES`
//! identity, the outbox and the inbox of the schema `sites`, and the settings of the relay.

use std::time::Duration;

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_service_runtime::{
    Backoff, Component, Inbox, NatsPublisher, Outbox, OutboxMessage, Relay, RelayOrder,
    RelaySettings, SchemaName,
};
use ratatoskr_sites_persistence::Database;
use sqlx::PgConnection;

use crate::config::{BusConfig, INBOX_PREFIX};

/// The schema that holds the outbox and the inbox.
const SCHEMA: &str = "sites";

/// How long one connect may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// The wait between two attempts to open the first connection.
const RECONNECT: Backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));

/// The wait before the relay publishes a failed message again. The workspace spec
/// `fleet-bus-topology` allows at most 30 seconds.
const PUBLISH_RETRY: Backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(30));

/// The connection cannot be opened. The message holds no part of the seed.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// The seed file cannot be read.
    #[error("the nkey seed cannot be read")]
    Seed(#[source] std::io::Error),
    /// The server cannot be reached or refuses the identity.
    #[error("the bus cannot be reached: {0}")]
    Server(#[from] async_nats::ConnectError),
}

/// A connection to the server `url` with the identity of `bus`: its nkey seed and the inbox prefix
/// [`INBOX_PREFIX`]. The deployed ACL lets the `SITES` identity subscribe to `_INBOX_sites.>` only,
/// and the answers of `JetStream` arrive there.
///
/// # Errors
///
/// [`ConnectError`] when the seed cannot be read or the server cannot be reached.
pub async fn connect(url: &str, bus: &BusConfig) -> Result<async_nats::Client, ConnectError> {
    let options = match &bus.nkey_seed_path {
        Some(path) => {
            let seed = tokio::fs::read_to_string(path)
                .await
                .map_err(ConnectError::Seed)?;
            async_nats::ConnectOptions::with_nkey(seed.trim().to_owned())
        }
        None => async_nats::ConnectOptions::new(),
    };
    Ok(options
        .custom_inbox_prefix(INBOX_PREFIX)
        .connection_timeout(CONNECT_TIMEOUT)
        .connect(url)
        .await?)
}

/// Try [`connect`] until it succeeds, and report the state to `component`. Each attempt reads the
/// seed again. Later the client connects again by itself, with the seed of this connection.
pub async fn connect_when_up(
    url: &str,
    bus: &BusConfig,
    component: &Component,
) -> async_nats::Client {
    let mut failures = 0_u32;
    loop {
        match connect(url, bus).await {
            Ok(client) => {
                component.ready();
                return client;
            }
            Err(error) => {
                component.down("disconnected");
                failures = failures.saturating_add(1);
                let delay = RECONNECT.delay(failures);
                tracing::warn!(%error, ?delay, "the bus is not connected; it is tried again");
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// The relay of the outbox of `database` over `client`. It publishes in strict order (workspace
/// spec `fleet-bus-topology`): a failed message holds the later ones back.
///
/// # Errors
///
/// `sqlx::Error` when the schema name is refused, which the tests rule out.
pub fn relay(
    database: &Database,
    client: async_nats::Client,
) -> Result<Relay<NatsPublisher>, sqlx::Error> {
    Ok(Relay::new(
        database.pool().clone(),
        Outbox::new(schema()?),
        NatsPublisher::new(client),
        RelaySettings {
            order: RelayOrder::Strict,
            retry: PUBLISH_RETRY,
            ..RelaySettings::default()
        },
    ))
}

/// The inbox of the service.
pub(crate) fn inbox() -> Result<Inbox, sqlx::Error> {
    Ok(Inbox::new(schema()?))
}

/// Queue `envelope` in the transaction of `connection`, on the subject of its event type.
///
/// # Errors
///
/// `sqlx::Error` when the envelope cannot be serialized or the insert fails.
pub async fn enqueue(
    connection: &mut PgConnection,
    envelope: &EventEnvelope,
) -> Result<(), sqlx::Error> {
    let message =
        OutboxMessage::event(envelope).map_err(|error| sqlx::Error::Encode(error.into()))?;
    Outbox::new(schema()?).enqueue(connection, &message).await?;
    Ok(())
}

/// How many messages of the outbox will never be published, because the server cannot take them.
///
/// # Errors
///
/// `sqlx::Error` when the query fails.
pub(crate) async fn undeliverable(database: &Database) -> Result<i64, sqlx::Error> {
    let mut connection = database.pool().acquire().await?;
    let stats = Outbox::new(schema()?).stats(&mut connection).await?;
    Ok(stats.undeliverable)
}

/// The schema of the service, as the crate wants it.
fn schema() -> Result<SchemaName, sqlx::Error> {
    SchemaName::parse(SCHEMA).map_err(|error| sqlx::Error::Configuration(error.into()))
}
