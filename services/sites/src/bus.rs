//! The bus side of the service on `ratatoskr-service-runtime`: the connection of the `SITES`
//! identity, the outbox and the inbox of the schema `sites`, and the settings of the relay.

use std::time::Duration;

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_service_runtime::{
    Inbox, NatsPublisher, Outbox, OutboxMessage, Relay, RelaySettings, SchemaName,
};
use ratatoskr_sites_persistence::Database;
use sqlx::PgConnection;

use crate::config::{BusConfig, INBOX_PREFIX};

/// The schema that holds the outbox and the inbox.
const SCHEMA: &str = "sites";

/// How long one connect may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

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
        RelaySettings::strict(),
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
