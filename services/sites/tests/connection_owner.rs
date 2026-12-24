//! A site reads only the vault connections of its owner. Against a stub HTTP server that answers
//! the internal index route as `ratatoskr-notes` does: with `owner`, a connection of another user
//! is a missing one, and without it nobody checks the owner.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use ratatoskr_identifiers::{BlobRef, DigestHex, MediaType, NotesConnectionId, NotesFileId};
use ratatoskr_notes_contracts::{FileChangeKind, FileChanged, VaultPath};
use ratatoskr_sites::consumer::Durable;
use ratatoskr_sites::notes_index::HttpNotesIndex;
use ratatoskr_sites::release_build::{BuildJob, BuildRequest};
use ratatoskr_sites::servable::Servable;
use ratatoskr_sites::triggers::Shared;
use serde_json::{Value, json};
use support::bus::{TestBus, TestManifest, event};
use support::http::{Answer, call, owner, site_owner};
use support::{Failure, Fixture, SITE, StubIndex, request};
use uuid::Uuid;

type Outcome = Result<(), Failure>;

/// A second site over the connection of the fixture, after [`SITE`] in the order of the ids.
const OTHER_SITE: &str = "site-s";

const PATIENCE: Duration = Duration::from_secs(30);

/// The notes domain listener: the vault of the fixture, the user who owns its connection, and the
/// query of each request.
#[derive(Clone)]
struct Notes {
    index: StubIndex,
    owner: Uuid,
    asked: Arc<Mutex<Vec<Option<String>>>>,
}

async fn files(
    State(notes): State<Notes>,
    Path(connection): Path<Uuid>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let named = query.get("owner").cloned();
    if let Ok(mut asked) = notes.asked.lock() {
        asked.push(named.clone());
    }
    let foreign = named.is_some_and(|named| named != notes.owner.to_string());
    if connection != notes.index.connection() || foreign {
        let missing = json!({
            "code": "notes.connection.not_found",
            "message": "The connection does not exist.",
            "retryable": false,
        });
        return (StatusCode::NOT_FOUND, Json(missing)).into_response();
    }
    notes.index.files_now().map_or_else(
        |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |files| Json(json!({ "files": files })).into_response(),
    )
}

impl Notes {
    /// Notes in which `owner` owns the connection of `fixture`, and the index that reads it.
    async fn start(fixture: &Fixture, owner: Uuid) -> Result<(Self, HttpNotesIndex), Failure> {
        let notes = Self {
            index: fixture.index.clone(),
            owner,
            asked: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let router = Router::new()
            .route("/internal/connections/{connection}/files", get(files))
            .with_state(notes.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let index = HttpNotesIndex::new(&base, Duration::from_secs(10), 8 * 1024 * 1024);
        Ok((notes, index))
    }

    /// The `owner` of each request since the last call.
    fn asked(&self) -> Result<Vec<Option<String>>, Failure> {
        let mut asked = self.asked.lock().map_err(|_| "the stub is poisoned")?;
        Ok(std::mem::take(&mut *asked))
    }
}

async fn api(fixture: &Fixture, index: HttpNotesIndex) -> Result<Router, Failure> {
    let shared = Shared {
        database: fixture.database.database.clone(),
        servable: Servable::load(&fixture.database.database).await?,
        sites_tree: Some(fixture.deploys_root.path().to_path_buf()),
    };
    fixture.api_over(&shared, index)
}

/// Save the publication `publication` of the site over `connection`.
async fn save(
    api: &Router,
    fixture: &Fixture,
    publication: &str,
    connection: Uuid,
) -> Result<Answer, Failure> {
    let body = json!({
        "connection_id": connection, "mode": "flagged", "release_mode": "manual",
        "included_folders": [], "excluded_folders": ["private"], "included_tags": [],
        "frontmatter_allow": [],
    });
    let path = format!("/v1/sites/{SITE}/publications/{publication}");
    call(
        api,
        owner(
            Method::PUT,
            &path,
            fixture.owner,
            serde_json::to_vec(&body)?,
        )?,
    )
    .await
}

#[tokio::test]
async fn a_build_names_the_owner_of_the_site() -> Outcome {
    let fixture = Fixture::new().await?;
    let (notes, index) = Notes::start(&fixture, fixture.owner).await?;
    let built = fixture.builder_over(index).build(&request(None)).await?;
    assert!(built.new_release, "the owner publishes their own vault");
    assert_eq!(notes.asked()?, [Some(fixture.owner.to_string())]);
    fixture.cleanup().await
}

#[tokio::test]
async fn a_connection_of_another_user_makes_no_release() -> Outcome {
    let fixture = Fixture::new().await?;
    let (_notes, index) = Notes::start(&fixture, Uuid::now_v7()).await?;
    let builder = fixture.builder_over(index);
    let foreign = builder.build(&request(Some(Uuid::now_v7()))).await;
    assert!(foreign.is_err(), "the vault of another user is published");

    sqlx::query("update sites.publications set connection_id = $1")
        .bind(Uuid::now_v7())
        .execute(fixture.database.pool())
        .await?;
    let missing = builder.build(&request(Some(Uuid::now_v7()))).await;
    assert!(missing.is_err());

    assert_eq!(fixture.release_count().await?, 0);
    let mut reports = fixture.reports().await?;
    for report in &mut reports {
        assert!(report.to_string().contains("sites.connection_not_found"));
        for own in ["operation_id", "occurred_at", "reported_at"] {
            if let Some(fields) = report.as_object_mut() {
                fields.remove(own);
            }
        }
    }
    assert_eq!(reports.len(), 2);
    assert_eq!(
        reports.first(),
        reports.last(),
        "a foreign and a missing connection look the same"
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn a_note_of_another_user_is_not_in_the_scope() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    let (_, own) = Notes::start(&fixture, fixture.owner).await?;
    let (_, foreign) = Notes::start(&fixture, Uuid::now_v7()).await?;
    let own = api(&fixture, own).await?;
    let foreign = api(&fixture, foreign).await?;

    let connection = fixture.index.connection();
    let scope = format!("/internal/sites/{SITE}/scope?connection_id={connection}&path=home.md");
    let draft = format!("/v1/sites/{SITE}/drafts/pages/home");
    for path in [scope, draft] {
        let read = || site_owner(Method::GET, &path, fixture.owner);
        assert_eq!(call(&own, read()?).await?.status, StatusCode::OK, "{path}");
        let refused = call(&foreign, read()?).await?;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(refused.code().as_deref(), Some("sites.page_not_found"));
    }
    fixture.cleanup().await
}

#[tokio::test]
async fn a_publication_over_a_foreign_connection_is_refused_when_it_is_saved() -> Outcome {
    let fixture = Fixture::new().await?;
    let connection = fixture.index.connection();
    let (_, own) = Notes::start(&fixture, fixture.owner).await?;
    let (notes, foreign) = Notes::start(&fixture, Uuid::now_v7()).await?;
    let own = api(&fixture, own).await?;
    let foreign = api(&fixture, foreign).await?;

    let refused = save(&foreign, &fixture, "handbook", connection).await?;
    let missing = save(&foreign, &fixture, "handbook", Uuid::now_v7()).await?;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(
        refused.code().as_deref(),
        Some("sites.connection_not_found")
    );
    assert_eq!(refused.status, missing.status);
    assert_eq!(refused.body, missing.body, "both look the same");
    let moved = save(&own, &fixture, "pub-r", Uuid::now_v7()).await?;
    assert_eq!(moved.status, StatusCode::NOT_FOUND, "a changed connection");
    let stored: Vec<(String, Uuid)> =
        sqlx::query_as("select publication_id, connection_id from sites.publications")
            .fetch_all(fixture.database.pool())
            .await?;
    assert_eq!(
        stored,
        [("pub-r".to_owned(), connection)],
        "nothing changed"
    );

    // The filter of a publication can always become narrower, also when its connection is gone.
    notes.asked()?;
    let narrowed = save(&foreign, &fixture, "pub-r", connection).await?;
    assert_eq!(narrowed.status, StatusCode::OK);
    assert_eq!(notes.asked()?, [], "the same connection is not read again");
    let saved = save(&own, &fixture, "handbook", connection).await?;
    assert_eq!(
        saved.status,
        StatusCode::OK,
        "the owner uses their own vault"
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn a_new_connection_is_not_saved_while_notes_does_not_answer() -> Outcome {
    let fixture = Fixture::new().await?;
    let gone = HttpNotesIndex::new("http://127.0.0.1:1", Duration::from_secs(1), 1024);
    let api = api(&fixture, gone).await?;
    let connection = fixture.index.connection();
    let answer = save(&api, &fixture, "handbook", connection).await?;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    let count: i64 = sqlx::query_scalar("select count(*) from sites.publications")
        .fetch_one(fixture.database.pool())
        .await?;
    assert_eq!(count, 1, "nothing is stored without the check");
    fixture.cleanup().await
}

/// Publish the connection of the fixture on [`OTHER_SITE`], and then give that site to a new user.
async fn foreign_site(fixture: &Fixture) -> Result<Uuid, Failure> {
    let pool = fixture.database.pool();
    let manifest = TestManifest::of("s.example.test", &["pub-s"], &["pages.read"]);
    let bytes = String::from_utf8(manifest.bytes())?.replace(SITE, OTHER_SITE);
    let digest = ratatoskr_sites_manifest::digest(bytes.as_bytes());
    sqlx::query("insert into sites.sites (site_id, owner_id, created_at) values ($1, $2, now())")
        .bind(OTHER_SITE)
        .bind(fixture.owner)
        .execute(pool)
        .await?;
    sqlx::query(
        "insert into sites.publications (site_id, publication_id, connection_id, mode, \
         excluded_folders, created_at) values ($1, 'pub-s', $2, 'all', '{private}', now())",
    )
    .bind(OTHER_SITE)
    .bind(fixture.index.connection())
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into sites.site_manifests (site_id, digest, manifest, submitted_at, is_active) \
         values ($1, $2, $3, now(), true)",
    )
    .bind(OTHER_SITE)
    .bind(&digest)
    .bind(bytes.as_bytes())
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into sites.approval_projection (site_id, approved_digest, state, capabilities, \
         hostname, changed_at) values ($1, $2, 'approved', '{pages.read}', 's.example.test', \
         '-infinity')",
    )
    .bind(OTHER_SITE)
    .bind(&digest)
    .execute(pool)
    .await?;
    let first = BuildRequest {
        site_id: OTHER_SITE.to_owned(),
        operation_id: None,
    };
    fixture.builder().build_job(&BuildJob::from(&first)).await?;
    let user = Uuid::now_v7();
    sqlx::query("update sites.sites set owner_id = $2 where site_id = $1")
        .bind(OTHER_SITE)
        .bind(user)
        .execute(pool)
        .await?;
    Ok(user)
}

/// `evt.notes.file.changed.v1` of the owner of the connection for the note `path`, as it is now.
fn change(fixture: &Fixture, path: &str) -> Result<Vec<u8>, Failure> {
    let files = fixture.index.files_now()?;
    let file = files
        .iter()
        .find(|file| file.path == path)
        .ok_or("the fixture holds the file")?;
    let revision: &BlobRef = &file.revision;
    let payload = FileChanged {
        connection_id: NotesConnectionId(fixture.index.connection()),
        file_id: NotesFileId(Uuid::now_v7()),
        connection_sequence: 1,
        change_kind: FileChangeKind::Created,
        path: VaultPath::parse(path)?,
        previous_path: None,
        revision: DigestHex::parse(revision.digest.hex.as_str())?,
        media_type: MediaType::parse(revision.media_type.as_str())?,
        blob: Some(revision.clone()),
    };
    event("ratatoskr-notes", fixture.owner, &payload)
}

/// Two sites of two users name one connection. A new note reaches only the site of its owner.
#[tokio::test]
async fn a_note_change_builds_only_the_site_of_the_owner() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    let user = foreign_site(&fixture).await?;
    sqlx::query("delete from sites.outbox")
        .execute(fixture.database.pool())
        .await?;
    let (_notes, index) = Notes::start(&fixture, fixture.owner).await?;
    let bus = TestBus::new().await?;
    let running = fixture.start_over(&bus, usize::MAX >> 4, index).await?;

    fixture.add_note("new.md", "A new note of the owner.\n")?;
    bus.publish("evt.notes.file.changed.v1", change(&fixture, "new.md")?)
        .await?;
    bus.settled(Durable::NoteChanges).await?;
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
    .await??;

    assert_eq!(fixture.release_count().await?, 2, "the owner gets the note");
    let releases: i64 =
        sqlx::query_scalar("select count(*) from sites.releases where site_id = $1")
            .bind(OTHER_SITE)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(releases, 1, "the other user does not");
    let told: Vec<Value> = sqlx::query_scalar(
        "select payload from sites.outbox where payload::text like '%' || $1 || '%'",
    )
    .bind(user.to_string())
    .fetch_all(fixture.database.pool())
    .await?;
    assert_eq!(told, Vec::<Value>::new(), "no event tells them of the note");
    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}
