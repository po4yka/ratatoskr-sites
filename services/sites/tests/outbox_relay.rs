//! SITE-025 task 5.21, review L1 (workspace 5.21e): the outbox relay publishes each row once, on its
//! subject, with the event id as `Nats-Msg-Id`, and marks it published after the `PubAck`. It runs
//! against a real `JetStream` server: `SITES_TEST_NATS_URL`, default `nats://127.0.0.1:4222`.

mod support;

use ratatoskr_sites::bus;
use ratatoskr_sites::config::BusConfig;
use support::bus::nats_url;
use support::{Failure, Fixture, request};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type Outcome = Result<(), Failure>;

#[tokio::test]
async fn relay_publishes_each_row_once() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture
        .builder()
        .build(&request(Some(Uuid::now_v7())))
        .await?;

    let client = async_nats::connect(nats_url()).await?;
    let jetstream = async_nats::jetstream::new(client);
    let name = format!("sites_relay_test_{}", Uuid::now_v7().simple());
    let mut stream = jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: name.clone(),
            subjects: vec![
                "evt.sites.release.published.v1".to_owned(),
                "evt.platform.operation.reported.v1".to_owned(),
                "evt.platform.notification.raised.v1".to_owned(),
            ],
            ..Default::default()
        })
        .await?;
    let client = bus::connect(&nats_url(), &BusConfig::default()).await?;
    let relay = bus::relay(&fixture.database.database, client)?;
    let running = CancellationToken::new();

    let first = relay.pass(&running).await;
    let second = relay.pass(&running).await;
    // A stop between the PubAck and the mark publishes a row again; JetStream drops the copy.
    sqlx::query("update sites.outbox set published_at = null")
        .execute(fixture.database.pool())
        .await?;
    let again = relay.pass(&running).await;
    let messages = stream.info().await?.state.messages;
    let unpublished: i64 =
        sqlx::query_scalar("select count(*) from sites.outbox where published_at is null")
            .fetch_one(fixture.database.pool())
            .await?;
    jetstream.delete_stream(&name).await?;

    assert_eq!(
        first?.published, 3,
        "the release event, the notification and the report are published"
    );
    assert_eq!(
        second?.published, 0,
        "a published row is not published again"
    );
    assert_eq!(
        again?.published, 3,
        "rows that lost their mark are sent again"
    );
    assert_eq!(messages, 3, "JetStream keeps one copy of each event");
    assert_eq!(unpublished, 0, "every row is marked published");
    fixture.cleanup().await
}

/// SITE-027 task 9.5: under only the vendored `SITES` stanza, the relay publishes the draft change
/// event, the release event and the notification, and marks them published.
#[tokio::test]
async fn outbox_relay_publishes_draft_changed() -> Outcome {
    let fixture = Fixture::new().await?;
    let broker = support::identity_broker::IdentityBroker::start().await?;
    let jetstream = async_nats::jetstream::new(broker.admin().await?);
    jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: "ratatoskr_events".to_owned(),
            subjects: vec![
                "evt.sites.release.published.v1".to_owned(),
                "evt.sites.draft.changed.v1".to_owned(),
                "evt.platform.operation.reported.v1".to_owned(),
                "evt.platform.notification.raised.v1".to_owned(),
            ],
            ..Default::default()
        })
        .await?;

    // The control first: the release event, which the stanza has always allowed.
    fixture
        .builder()
        .build(&request(Some(Uuid::now_v7())))
        .await?;
    let draft = ratatoskr_sites::events::draft_changed(
        Uuid::now_v7(),
        fixture.owner,
        support::SITE,
        "src_7Hq2kV9xR4mT1wZp",
        &"a".repeat(64),
        None,
    )?;
    bus::enqueue(&mut *fixture.database.pool().acquire().await?, &draft).await?;

    let identity = BusConfig {
        url: Some(broker.url.clone()),
        nkey_seed_path: Some(broker.sites_seed()),
    };
    let client = bus::connect(&broker.url, &identity).await?;
    let relay = bus::relay(&fixture.database.database, client)?;
    relay.pass(&CancellationToken::new()).await?;
    let published: Vec<(String, bool)> = sqlx::query_as(
        "select subject, published_at is not null from sites.outbox order by position",
    )
    .fetch_all(fixture.database.pool())
    .await?;
    assert!(
        published.contains(&("evt.sites.release.published.v1".to_owned(), true)),
        "the control: the release event is acknowledged: {published:?}"
    );
    assert!(
        published.contains(&("evt.sites.draft.changed.v1".to_owned(), true)),
        "the draft change event is acknowledged and marked published: {published:?}"
    );
    assert!(
        published.contains(&("evt.platform.notification.raised.v1".to_owned(), true)),
        "the notification is acknowledged and marked published: {published:?}"
    );
    drop(broker);
    fixture.cleanup().await
}

/// The workspace spec `fleet-bus-topology` wants the outbox of this service in strict order: a
/// message that fails holds the later ones back, and they follow it in their order.
#[tokio::test]
async fn a_failed_message_holds_back_the_later_ones() -> Outcome {
    let fixture = Fixture::new().await?;
    let broker = support::identity_broker::IdentityBroker::start().await?;
    let jetstream = async_nats::jetstream::new(broker.admin().await?);
    // No stream takes the release event yet, which the build queues before its report.
    let mut config = async_nats::jetstream::stream::Config {
        name: "ratatoskr_events".to_owned(),
        subjects: vec![
            "evt.platform.operation.reported.v1".to_owned(),
            "evt.platform.notification.raised.v1".to_owned(),
        ],
        ..Default::default()
    };
    jetstream.create_stream(config.clone()).await?;
    fixture
        .builder()
        .build(&request(Some(Uuid::now_v7())))
        .await?;
    let client = bus::connect(
        &broker.url,
        &BusConfig {
            url: None,
            nkey_seed_path: Some(broker.sites_seed()),
        },
    )
    .await?;
    let relay = bus::relay(&fixture.database.database, client)?;

    let blocked = relay.pass(&CancellationToken::new()).await?;
    assert_eq!(
        (blocked.published, blocked.failed),
        (0, 1),
        "the notification and the report wait behind the release event"
    );

    config
        .subjects
        .push("evt.sites.release.published.v1".to_owned());
    jetstream.update_stream(config).await?;
    sqlx::query("update sites.outbox set next_attempt_at = enqueued_at")
        .execute(fixture.database.pool())
        .await?;
    let released = relay.pass(&CancellationToken::new()).await?;
    assert_eq!((released.published, released.failed), (3, 0));
    let order: Vec<String> =
        sqlx::query_scalar("select subject from sites.outbox order by stream_sequence")
            .fetch_all(fixture.database.pool())
            .await?;
    assert_eq!(
        order,
        [
            "evt.sites.release.published.v1",
            "evt.platform.notification.raised.v1",
            "evt.platform.operation.reported.v1"
        ]
    );
    drop(broker);
    fixture.cleanup().await
}
