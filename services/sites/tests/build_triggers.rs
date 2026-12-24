//! SITE-025 task 5.22: a build starts only from a command or from a change of a selected file of an
//! automatic publication that already has a release, and changes during a build cause one more
//! build (workspace spec `site-publications`, design D6). Against a real `JetStream`.

mod support;

use std::time::Duration;

use ratatoskr_identifiers::{BlobRef, DigestHex, MediaType, NotesConnectionId, NotesFileId};
use ratatoskr_notes_contracts::{FileChangeKind, FileChanged, VaultPath};
use ratatoskr_sites::consumer::Durable;
use support::bus::{TestBus, build_command, event, requested_build};
use support::{Failure, Fixture, SITE};
use uuid::Uuid;

type Outcome = Result<(), Failure>;

/// How long a test waits for the build worker to finish what the durables delivered.
const PATIENCE: Duration = Duration::from_secs(30);

/// `evt.notes.file.changed.v1` for the file `path` of the fixture connection, as it is now.
fn change(fixture: &Fixture, path: &str, sequence: u64) -> Result<Vec<u8>, Failure> {
    let files = fixture.index.files_now()?;
    let file = files
        .iter()
        .find(|file| file.path == path)
        .ok_or("the fixture holds the file")?;
    let revision: &BlobRef = &file.revision;
    let payload = FileChanged {
        connection_id: NotesConnectionId(fixture.index.connection()),
        file_id: NotesFileId(Uuid::now_v7()),
        connection_sequence: sequence,
        change_kind: FileChangeKind::Updated,
        path: VaultPath::parse(path)?,
        previous_path: None,
        revision: DigestHex::parse(revision.digest.hex.as_str())?,
        media_type: MediaType::parse(revision.media_type.as_str())?,
        blob: Some(revision.clone()),
    };
    event("ratatoskr-notes", fixture.owner, &payload)
}

/// Publish a build command and wait until the worker has no request left.
async fn command(fixture: &Fixture, bus: &TestBus) -> Outcome {
    bus.publish(
        "cmd.sites.release.build_requested.v1",
        build_command(SITE, fixture.owner, Uuid::now_v7())?,
    )
    .await?;
    bus.settled(Durable::ReleaseBuilds).await?;
    idle(fixture).await
}

/// Wait until the build worker has no request row left.
async fn idle(fixture: &Fixture) -> Outcome {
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
    .map_err(|_| "the build worker did not finish its requests")?
}

/// Publish a change of each of `paths` and wait until the durable acknowledged all of them.
async fn changes(fixture: &Fixture, bus: &TestBus, paths: &[&str]) -> Outcome {
    for (sequence, path) in (1..).zip(paths) {
        bus.publish(
            "evt.notes.file.changed.v1",
            change(fixture, path, sequence)?,
        )
        .await?;
    }
    bus.settled(Durable::NoteChanges).await
}

#[tokio::test]
async fn unrelated_change_starts_no_build() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    command(&fixture, &bus).await?;
    assert_eq!(running.builds(), 1, "the command builds the first release");

    // `private/` is excluded, so the publication neither selects the note now nor selected it in
    // the current release.
    changes(&fixture, &bus, &["private/zq7plannote.md"]).await?;
    idle(&fixture).await?;
    assert_eq!(
        running.builds(),
        1,
        "a change of an unselected file starts no build"
    );

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn changes_during_a_build_coalesce_into_one() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, 1).await?;
    command(&fixture, &bus).await?;
    assert_eq!(running.builds(), 1, "the command builds the first release");

    // A change starts a build, which waits at the gate while five more changes arrive.
    changes(&fixture, &bus, &["a.md"]).await?;
    running.started(2).await?;
    changes(&fixture, &bus, &["a.md", "b.md", "c.md", "d.md", "home.md"]).await?;
    running.open(64);
    idle(&fixture).await?;
    assert_eq!(
        running.builds(),
        3,
        "the five changes during the second build make exactly one more build"
    );

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn manual_publication_ignores_file_changes() -> Outcome {
    let fixture = Fixture::new().await?;
    sqlx::query("update sites.publications set release_mode = 'manual'")
        .execute(fixture.database.pool())
        .await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    command(&fixture, &bus).await?;
    assert_eq!(running.builds(), 1, "the command builds the first release");

    changes(&fixture, &bus, &["a.md"]).await?;
    idle(&fixture).await?;
    assert_eq!(
        running.builds(),
        1,
        "a change of a selected file of a manual publication starts no build"
    );

    command(&fixture, &bus).await?;
    assert_eq!(running.builds(), 2, "the next command builds");

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn first_release_needs_an_explicit_request() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;

    // The automatic publication has no release, and `a.md` carries `publish: true`.
    changes(&fixture, &bus, &["a.md"]).await?;
    idle(&fixture).await?;
    assert_eq!(
        running.builds(),
        0,
        "a file change does not build a publication that has no release"
    );
    assert_eq!(fixture.release_count().await?, 0, "no release exists");

    command(&fixture, &bus).await?;
    assert_eq!(running.builds(), 1, "the command builds the first release");
    assert_eq!(
        fixture.release_count().await?,
        1,
        "the first release exists"
    );

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn transient_failure_is_retried() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;

    // The notes index is unavailable once; the build is tried again without a new command.
    fixture.index.fail_next(1);
    let report = requested_build(&fixture, &bus, Uuid::now_v7()).await?;
    assert_eq!(
        report.get("status"),
        Some(&serde_json::json!("succeeded")),
        "a transient failure is retried: {report}"
    );
    assert_eq!(fixture.release_count().await?, 1, "the release exists");

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn redelivered_command_builds_once() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    let command = build_command(SITE, fixture.owner, Uuid::now_v7())?;

    bus.publish("cmd.sites.release.build_requested.v1", command.clone())
        .await?;
    bus.settled(Durable::ReleaseBuilds).await?;
    running.started(1).await?;
    idle(&fixture).await?;
    // The same command again, as a redelivery after a lost acknowledgement.
    bus.publish("cmd.sites.release.build_requested.v1", command)
        .await?;
    bus.settled(Durable::ReleaseBuilds).await?;
    idle(&fixture).await?;
    assert_eq!(running.builds(), 1, "a command is applied once");

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

/// The report of a command that names no site commits together with the inbox row of the command.
/// A failure of the report therefore leaves the command for its redelivery, which writes it.
#[tokio::test]
async fn a_command_for_an_unknown_site_is_reported_after_a_failure() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let operation = Uuid::now_v7();
    // The outbox cannot take the report.
    sqlx::query("alter table sites.outbox rename to outbox_gone")
        .execute(fixture.database.pool())
        .await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    bus.publish(
        "cmd.sites.release.build_requested.v1",
        build_command("site-unknown", fixture.owner, operation)?,
    )
    .await?;
    bus.delivered(Durable::ReleaseBuilds, 2).await?;
    sqlx::query("alter table sites.outbox_gone rename to outbox")
        .execute(fixture.database.pool())
        .await?;
    bus.settled(Durable::ReleaseBuilds).await?;

    let report = support::bus::report_of(&fixture, operation)
        .await?
        .ok_or("the redelivered command wrote no report")?;
    assert_eq!(report.get("status"), Some(&serde_json::json!("failed")));

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn each_request_counts_its_own_attempts() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    // A file change that failed twice, and a new command that joins it.
    let operation = Uuid::now_v7();
    sqlx::query(
        "insert into sites.build_requests (request_id, site_id, origin, operation_id, \
         requested_at, attempts) values ($1, $2, 'file_change', null, now(), 2), \
         ($3, $2, 'command', $4, now(), 0)",
    )
    .bind(Uuid::now_v7())
    .bind(SITE)
    .bind(Uuid::now_v7())
    .bind(operation)
    .execute(fixture.database.pool())
    .await?;
    fixture.index.fail_next(1);
    let running = fixture.start(&bus, usize::MAX >> 4).await?;

    let report = tokio::time::timeout(PATIENCE, async {
        loop {
            let left: i64 = sqlx::query_scalar("select count(*) from sites.build_requests")
                .fetch_one(fixture.database.pool())
                .await?;
            if let Some(report) = support::bus::report_of(&fixture, operation).await?
                && left == 0
            {
                return Ok::<_, Failure>(report);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "the command was never reported")??;
    assert_eq!(
        report.get("status"),
        Some(&serde_json::json!("succeeded")),
        "the new command is tried again, not failed with the attempts of another request: {report}"
    );

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

#[tokio::test]
async fn automatic_change_keeps_manual_text() -> Outcome {
    use axum::http::{Method, StatusCode};
    use support::http::{anonymous, call};

    let fixture = Fixture::new().await?;
    // pub-r is automatic; pub-s, manual, publishes the folder private/.
    sqlx::query(
        "insert into sites.publications (site_id, publication_id, connection_id, mode, \
         release_mode, included_folders, created_at) \
         values ($1, 'pub-s', $2, 'all', 'manual', '{private}', now())",
    )
    .bind(SITE)
    .bind(fixture.index.connection())
    .execute(fixture.database.pool())
    .await?;
    let both = support::bus::TestManifest::of(
        "r.example.test",
        &["pub-r", "pub-s"],
        &["pages.read", "assets.read", "search.publication"],
    );
    fixture.approve_directly(&both).await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    let api = fixture.api_of(&running.shared)?;
    command(&fixture, &bus).await?;
    let first = fixture.release_count().await?;

    // The owner edits the manual note and does not release it; then a note of pub-r changes.
    fixture.change(
        "private/zq7plannote.md",
        "---\ntitle: zq7plantitle\n---\n# zq7planheading\n\nEdited after the release.\n",
    )?;
    fixture.change("a.md", "---\npublish: true\n---\nThe note a, changed.\n")?;
    changes(&fixture, &bus, &["private/zq7plannote.md", "a.md"]).await?;
    idle(&fixture).await?;
    assert!(
        fixture.release_count().await? > first,
        "the change of pub-r makes a release"
    );

    let page = call(
        &api,
        anonymous(
            Method::GET,
            &format!("/v1/sites/{SITE}/content/pages/private/zq7plannote"),
        )?,
    )
    .await?;
    assert_eq!(page.status, StatusCode::OK);
    let text = String::from_utf8_lossy(&page.body);
    assert!(
        text.contains("zq7planbody") && !text.contains("Edited after the release"),
        "the release holds the released text of the manual note: {text}"
    );

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

/// A message that no redelivery can help ends at its first delivery, on every durable: without an
/// identity, with an identity and no envelope, and with the envelope of another subject.
#[tokio::test]
async fn an_invalid_message_is_not_delivered_again() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    let foreign = build_command(SITE, fixture.owner, Uuid::now_v7())?;
    let identity = |name: &str| format!("{{\"{name}\":\"{}\"}}", Uuid::now_v7()).into_bytes();
    for (durable, subject) in [
        (
            Durable::ReleaseBuilds,
            "cmd.sites.release.build_requested.v1",
        ),
        (Durable::NoteChanges, "evt.notes.file.changed.v1"),
        (
            Durable::VaultDisconnections,
            "evt.notes.vault.disconnected.v1",
        ),
        (Durable::Approvals, "evt.platform.site_approval.changed.v1"),
    ] {
        let other = if durable == Durable::ReleaseBuilds {
            support::bus::disconnection(fixture.index.connection(), fixture.owner)?
        } else {
            foreign.clone()
        };
        let messages = [b"not json".to_vec(), identity("event_id"), other];
        for message in messages {
            bus.publish(subject, message).await?;
        }
        bus.delivered(durable, 3).await?;
        bus.settled(durable).await?;
        assert_eq!(
            bus.deliveries(durable).await?,
            3,
            "{subject}: each message is delivered once"
        );
    }
    let requests: i64 = sqlx::query_scalar("select count(*) from sites.build_requests")
        .fetch_one(fixture.database.pool())
        .await?;
    assert_eq!(requests, 0, "no invalid message has an effect");

    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}

/// Note changes are the most frequent messages, and their durable has a processor of its own. It
/// starts the cleanup of the inbox without a message of another durable.
#[tokio::test]
async fn a_note_change_deletes_the_old_inbox_rows() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    sqlx::query(
        "insert into sites.inbox (consumer, message_id, subject, outcome, consumed_at) \
         select 'c-' || days, gen_random_uuid(), 'evt.notes.file.changed.v1', 'applied', \
         now() - days * interval '1 day' from unnest(array[7, 9]) days",
    )
    .execute(fixture.database.pool())
    .await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    changes(&fixture, &bus, &["other.md"]).await?;

    let left: Vec<String> =
        sqlx::query_scalar("select consumer from sites.inbox where consumer like 'c-%'")
            .fetch_all(fixture.database.pool())
            .await?;
    assert_eq!(left, ["c-7"], "a row older than 8 days is deleted");
    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}
