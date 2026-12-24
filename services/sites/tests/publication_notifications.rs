//! What the owner is told about a site: a release that a build command asked for, and automatic
//! rebuilds that began to fail. Platform tells the owner about a failed build command.

mod support;

use std::time::Duration;

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_sites::release_build::{BuildFailure, BuildJob, BuildOutcome};
use serde_json::{Value, json};
use support::bus::TestBus;
use support::{Failure, Fixture, SITE, request};
use uuid::Uuid;

type Outcome = Result<(), Failure>;

/// How long a test waits for the build worker.
const PATIENCE: Duration = Duration::from_secs(30);

/// The envelopes of the notifications in the outbox, in order.
async fn notifications(fixture: &Fixture) -> Result<Vec<Value>, Failure> {
    Ok(sqlx::query_scalar(
        "select payload from sites.outbox \
         where subject = 'evt.platform.notification.raised.v1' order by position",
    )
    .fetch_all(fixture.database.pool())
    .await?)
}

/// Build the fixture site as after a note change.
async fn rebuild(fixture: &Fixture) -> Result<BuildOutcome, BuildFailure> {
    let job = BuildJob {
        explicit: false,
        ..BuildJob::from(&request(None))
    };
    fixture.builder().build_job(&job).await
}

/// Two notes with one slug, which no build accepts.
fn collide(fixture: &Fixture) -> Outcome {
    fixture.add_note("Notes/A B.md", "One.\n")?;
    fixture.add_note("notes/a-b.md", "Two.\n")
}

/// Remove the second of the two notes.
fn separate(fixture: &Fixture) -> Outcome {
    fixture.remove("notes/a-b.md")
}

/// The member `name` of the payload of `envelope`.
fn member<'a>(envelope: &'a Value, name: &str) -> Option<&'a Value> {
    envelope.get("payload")?.get(name)
}

#[tokio::test]
async fn a_release_of_a_command_is_notified_once() -> Outcome {
    let fixture = Fixture::new().await?;
    let operation = Uuid::now_v7();
    fixture.builder().build(&request(Some(operation))).await?;

    let raised = notifications(&fixture).await?;
    assert_eq!(raised.len(), 1, "one notification: {raised:?}");
    let envelope = raised.first().ok_or("one row")?;
    // The bytes are a valid envelope of the contract.
    EventEnvelope::from_json(&serde_json::to_vec(envelope)?)?;
    let id = member(envelope, "notification_id")
        .and_then(Value::as_str)
        .ok_or("the notification has an id")?;
    assert_eq!(
        envelope.get("aggregate_id"),
        Some(&json!(format!("notification:{id}")))
    );
    assert_eq!(
        envelope.get("correlation_id"),
        Some(&json!(format!("operation:{operation}")))
    );
    assert_eq!(
        envelope.get("payload"),
        Some(&json!({
            "notification_id": id,
            "class_registry_version": 1,
            "class": "site_published",
            "recipient": format!("user:{}", fixture.owner),
            "title": "Site published",
            "message": "A new release of https://r.example.test is live.",
            "operation_ref": format!("operation:{operation}"),
        }))
    );

    // The same content again: the release is current already, and nothing was published.
    fixture
        .builder()
        .build(&request(Some(Uuid::now_v7())))
        .await?;
    assert_eq!(notifications(&fixture).await?.len(), 1);
    fixture.cleanup().await
}

#[tokio::test]
async fn an_automatic_release_is_not_notified() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    fixture.change("other.md", "---\npublish: true\n---\nChanged.\n")?;
    assert!(rebuild(&fixture).await?.new_release);
    assert_eq!(notifications(&fixture).await?, Vec::<Value>::new());
    fixture.cleanup().await
}

#[tokio::test]
async fn a_failed_command_is_left_to_platform() -> Outcome {
    let fixture = Fixture::new().await?;
    collide(&fixture)?;
    let built = fixture
        .builder()
        .build(&request(Some(Uuid::now_v7())))
        .await;
    assert!(built.is_err());
    assert_eq!(notifications(&fixture).await?, Vec::<Value>::new());
    fixture.cleanup().await
}

#[tokio::test]
async fn failing_rebuilds_are_notified_once_until_one_succeeds() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    collide(&fixture)?;

    assert!(rebuild(&fixture).await.is_err());
    let raised = notifications(&fixture).await?;
    assert_eq!(raised.len(), 1, "the first failure is notified");
    let first = raised.first().ok_or("one row")?;
    assert_eq!(member(first, "class"), Some(&json!("operation_failed")));
    assert_eq!(member(first, "operation_ref"), None);
    assert_eq!(
        member(first, "message"),
        Some(&json!(
            "An automatic build of https://r.example.test failed (sites.slug_collision). \
             The current release stays online. Request a build to see the details."
        )),
        "the text names no file of the vault"
    );

    // Each build uses a new builder, as after a restart: the state is in the database.
    assert!(rebuild(&fixture).await.is_err());
    assert_eq!(notifications(&fixture).await?.len(), 1, "not again");

    separate(&fixture)?;
    rebuild(&fixture).await?;
    fixture.add_note("notes/a-b.md", "Two.\n")?;
    assert!(rebuild(&fixture).await.is_err());
    let raised = notifications(&fixture).await?;
    assert_eq!(raised.len(), 2, "a failure after a success is a new fact");
    assert_ne!(
        raised
            .first()
            .and_then(|row| member(row, "notification_id")),
        raised.last().and_then(|row| member(row, "notification_id"))
    );
    fixture.cleanup().await
}

/// A build that makes the current release again is a success too.
#[tokio::test]
async fn a_rebuild_of_the_current_release_ends_the_failures() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    for expected in [1, 2] {
        fixture.add_note("Notes/A B.md", "One.\n")?;
        fixture.add_note("notes/a-b.md", "Two.\n")?;
        assert!(rebuild(&fixture).await.is_err());
        assert_eq!(notifications(&fixture).await?.len(), expected);
        fixture.remove("Notes/A B.md")?;
        fixture.remove("notes/a-b.md")?;
        assert!(!rebuild(&fixture).await?.new_release);
    }
    fixture.cleanup().await
}

/// A withdrawn site has nothing to build. The owner withdrew it, so that is no failure.
#[tokio::test]
async fn a_withdrawn_site_is_not_a_failure() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    sqlx::query("update sites.approval_projection set state = 'withdrawn'")
        .execute(fixture.database.pool())
        .await?;
    assert!(rebuild(&fixture).await.is_err());
    assert_eq!(notifications(&fixture).await?, Vec::<Value>::new());
    fixture.cleanup().await
}

/// Let the worker take one file change that failed `attempts` times, while the notes index fails
/// `failures` times, and give back the notifications after it.
async fn after_file_change(attempts: i32, failures: usize) -> Result<Vec<Value>, Failure> {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    sqlx::query(
        "insert into sites.build_requests (request_id, site_id, origin, requested_at, attempts) \
         values ($1, $2, 'file_change', now(), $3)",
    )
    .bind(Uuid::now_v7())
    .bind(SITE)
    .bind(attempts)
    .execute(fixture.database.pool())
    .await?;
    fixture.index.fail_next(failures);
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    tokio::time::timeout(PATIENCE, async {
        loop {
            let left: i64 = sqlx::query_scalar("select count(*) from sites.build_requests")
                .fetch_one(fixture.database.pool())
                .await?;
            if left == 0 {
                return Ok::<(), Failure>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "the build worker did not finish its requests")??;
    let raised = notifications(&fixture).await?;
    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await?;
    Ok(raised)
}

#[tokio::test]
async fn a_failure_that_is_tried_again_is_not_notified() -> Outcome {
    assert_eq!(after_file_change(0, 1).await?, Vec::<Value>::new());
    Ok(())
}

#[tokio::test]
async fn the_last_try_of_a_file_change_is_notified() -> Outcome {
    let raised = after_file_change(2, 1).await?;
    assert_eq!(raised.len(), 1, "{raised:?}");
    Ok(())
}
