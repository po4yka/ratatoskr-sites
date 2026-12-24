//! The fixture of the release build tests: a disposable database with one site and one
//! publication, a notes blob root with the bytes of `fixtures/privacy-vault/`, a stub of the notes
//! internal index route, and an empty sites blob root.

#![allow(dead_code, reason = "each test file uses a part of the fixture")]

pub(crate) mod bus;
pub(crate) mod http;
pub(crate) mod identity_broker;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ratatoskr_sites::notes_blobs::NotesBlobReader;
use ratatoskr_sites::notes_index::{IndexError, NotesIndex};
use ratatoskr_sites::release_build::{BuildRequest, ReleaseBuilder};
use ratatoskr_sites_persistence::test_support::TestDatabase;
use ratatoskr_sites_publications::IndexedFile;
use ratatoskr_sites_publications::test_support::{load_index, revision_of};
use uuid::Uuid;

pub(crate) type Failure = Box<dyn std::error::Error>;

pub(crate) const SITE: &str = "site-r";

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/privacy-vault");

/// The bound of a note read in a build: the default largest file of `ratatoskr-notes`, written
/// here apart from the service.
pub(crate) const MAX_NOTE_BYTES: u64 = 64 * 1024 * 1024;

/// A stub of the notes internal index route: one connection and its files.
#[derive(Debug, Clone)]
pub(crate) struct StubIndex {
    connection: Uuid,
    owner: Uuid,
    files: Arc<Mutex<Vec<IndexedFile>>>,
    failures: Arc<std::sync::atomic::AtomicUsize>,
}

impl StubIndex {
    /// The next `count` reads answer that the index is unavailable.
    pub(crate) fn fail_next(&self, count: usize) {
        self.failures
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    /// The connection of the stub.
    pub(crate) const fn connection(&self) -> Uuid {
        self.connection
    }

    /// What one read of the index answers.
    fn answer(&self, connection_id: Uuid, owner_id: Uuid) -> Result<Vec<IndexedFile>, IndexError> {
        if connection_id != self.connection || owner_id != self.owner {
            return Err(IndexError::ConnectionNotFound);
        }
        let failing = self.failures.try_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |left| left.checked_sub(1),
        );
        if failing.is_ok() {
            return Err(IndexError::Unavailable);
        }
        Ok(self
            .files
            .lock()
            .map_err(|_| IndexError::Unavailable)?
            .clone())
    }

    /// The files of the stub as they are now.
    pub(crate) fn files_now(&self) -> Result<Vec<IndexedFile>, Failure> {
        Ok(self
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?
            .clone())
    }
}

impl NotesIndex for StubIndex {
    fn files(
        &self,
        connection_id: Uuid,
        owner_id: Uuid,
    ) -> impl Future<Output = Result<Vec<IndexedFile>, IndexError>> {
        std::future::ready(self.answer(connection_id, owner_id))
    }
}

pub(crate) struct Fixture {
    pub(crate) database: TestDatabase,
    pub(crate) notes_root: tempfile::TempDir,
    pub(crate) sites_root: tempfile::TempDir,
    pub(crate) deploys_root: tempfile::TempDir,
    pub(crate) index: StubIndex,
    pub(crate) owner: Uuid,
}

/// The path of the blob `hex` under `root`.
pub(crate) fn blob_path(root: &Path, hex: &str) -> Result<PathBuf, Failure> {
    let (prefix, rest) = hex
        .split_at_checked(2)
        .ok_or("a digest has 64 hex digits")?;
    Ok(root.join("sha256").join(prefix).join(rest))
}

fn store(root: &Path, bytes: &[u8], hex: &str) -> Result<(), Failure> {
    let path = blob_path(root, hex)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

impl Fixture {
    /// A site `site-r` with one publication of the fixture vault in the mode `all`, which excludes
    /// `private/`, and an approved manifest that names it ([`Fixture::approved_manifest`]). The
    /// approval is older than any test event, so an approval event of a test replaces it.
    pub(crate) async fn new() -> Result<Self, Failure> {
        let fixture = Self::unapproved().await?;
        let manifest = Self::approved_manifest();
        sqlx::query(
            "insert into sites.site_manifests (site_id, digest, manifest, submitted_at, \
             is_active) values ($1, $2, $3, now(), true)",
        )
        .bind(SITE)
        .bind(manifest.digest())
        .bind(manifest.bytes())
        .execute(fixture.database.pool())
        .await?;
        sqlx::query(
            "insert into sites.approval_projection (site_id, approved_digest, state, \
             capabilities, hostname, changed_at) values ($1, $2, 'approved', $3, $4, \
             '-infinity')",
        )
        .bind(SITE)
        .bind(manifest.digest())
        .bind(&manifest.capabilities)
        .bind(&manifest.hostname)
        .execute(fixture.database.pool())
        .await?;
        Ok(fixture)
    }

    /// Make `manifest` the active and the approved manifest of the site, without events.
    pub(crate) async fn approve_directly(
        &self,
        manifest: &bus::TestManifest,
    ) -> Result<(), Failure> {
        sqlx::query("update sites.site_manifests set is_active = false where site_id = $1")
            .bind(SITE)
            .execute(self.database.pool())
            .await?;
        sqlx::query(
            "insert into sites.site_manifests (site_id, digest, manifest, submitted_at, \
             is_active) values ($1, $2, $3, now(), true)",
        )
        .bind(SITE)
        .bind(manifest.digest())
        .bind(manifest.bytes())
        .execute(self.database.pool())
        .await?;
        sqlx::query(
            "update sites.approval_projection set approved_digest = $2, capabilities = $3, \
             hostname = $4 where site_id = $1",
        )
        .bind(SITE)
        .bind(manifest.digest())
        .bind(&manifest.capabilities)
        .bind(&manifest.hostname)
        .execute(self.database.pool())
        .await?;
        Ok(())
    }

    /// The manifest that [`Fixture::new`] submits and approves.
    pub(crate) fn approved_manifest() -> bus::TestManifest {
        bus::TestManifest::of(
            "r.example.test",
            &["pub-r"],
            &["pages.read", "assets.read", "search.publication"],
        )
    }

    /// As [`Fixture::new`], with no manifest and no approval.
    pub(crate) async fn unapproved() -> Result<Self, Failure> {
        let database = TestDatabase::create().await?;
        let notes_root = tempfile::tempdir()?;
        let sites_root = tempfile::tempdir()?;
        let deploys_root = tempfile::tempdir()?;
        let files = load_index(Path::new(FIXTURE))?;
        for file in &files {
            let bytes = std::fs::read(Path::new(FIXTURE).join("vault").join(&file.path))?;
            store(notes_root.path(), &bytes, file.revision.digest.hex.as_str())?;
        }
        let owner = Uuid::now_v7();
        let connection = Uuid::now_v7();
        sqlx::query(
            "insert into sites.sites (site_id, owner_id, created_at) values ($1, $2, now())",
        )
        .bind(SITE)
        .bind(owner)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "insert into sites.publications (site_id, publication_id, connection_id, mode, \
             excluded_folders, created_at) values ($1, 'pub-r', $2, 'all', '{private}', now())",
        )
        .bind(SITE)
        .bind(connection)
        .execute(database.pool())
        .await?;
        Ok(Self {
            database,
            notes_root,
            sites_root,
            deploys_root,
            index: StubIndex {
                connection,
                owner,
                files: Arc::new(Mutex::new(files)),
                failures: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            owner,
        })
    }

    pub(crate) fn builder(&self) -> ReleaseBuilder<StubIndex> {
        self.builder_over(self.index.clone())
    }

    /// As [`Fixture::builder`], with another index than the stub.
    pub(crate) fn builder_over<I: NotesIndex>(&self, index: I) -> ReleaseBuilder<I> {
        ReleaseBuilder::new(
            self.database.database.clone(),
            index,
            NotesBlobReader::new(self.notes_root.path()),
            self.sites_root.path().to_path_buf(),
        )
    }

    /// Give the note `path` the text `text`, as a new revision in notes.
    pub(crate) fn change(&self, path: &str, text: &str) -> Result<(), Failure> {
        let mut files = self
            .index
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?;
        let file = files
            .iter_mut()
            .find(|file| file.path == path)
            .ok_or("the fixture holds the file")?;
        file.revision = revision_of(text.as_bytes(), "text/markdown")?;
        // The notes index reads the frontmatter of the new revision; the stub reads `publish`.
        if let Some(publish) = publish_of(text) {
            file.frontmatter
                .get_or_insert_with(serde_json::Map::new)
                .insert("publish".to_owned(), serde_json::Value::Bool(publish));
        }
        store(
            self.notes_root.path(),
            text.as_bytes(),
            file.revision.digest.hex.as_str(),
        )
    }

    /// Give the file `path` the bytes `bytes` with the media type `media_type`, as a new revision
    /// in notes.
    pub(crate) fn replace(
        &self,
        path: &str,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<(), Failure> {
        let mut files = self
            .index
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?;
        let file = files
            .iter_mut()
            .find(|file| file.path == path)
            .ok_or("the fixture holds the file")?;
        file.revision = revision_of(bytes, media_type)?;
        store(
            self.notes_root.path(),
            bytes,
            file.revision.digest.hex.as_str(),
        )
    }

    /// Remove the file `path` from the connection, as a deletion in the vault.
    pub(crate) fn remove(&self, path: &str) -> Result<(), Failure> {
        self.index
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?
            .retain(|file| file.path != path);
        Ok(())
    }

    /// Add the note `path` with the text `text` to the connection.
    pub(crate) fn add_note(&self, path: &str, text: &str) -> Result<(), Failure> {
        let revision = revision_of(text.as_bytes(), "text/markdown")?;
        store(
            self.notes_root.path(),
            text.as_bytes(),
            revision.digest.hex.as_str(),
        )?;
        self.index
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?
            .push(IndexedFile {
                path: path.to_owned(),
                revision,
                frontmatter: None,
                tags: Vec::new(),
                headings: Vec::new(),
                blocks: Vec::new(),
                links: Vec::new(),
                embeds: Vec::new(),
            });
        Ok(())
    }

    /// Add the note with the text `text` and the index entry `entry` (the members of
    /// `IndexedFile` without `revision`) to the connection.
    pub(crate) fn add_indexed(&self, entry: serde_json::Value, text: &str) -> Result<(), Failure> {
        let revision = revision_of(text.as_bytes(), "text/markdown")?;
        store(
            self.notes_root.path(),
            text.as_bytes(),
            revision.digest.hex.as_str(),
        )?;
        let mut entry = entry;
        entry
            .as_object_mut()
            .ok_or("an index entry is an object")?
            .insert("revision".to_owned(), serde_json::to_value(&revision)?);
        let file: IndexedFile = serde_json::from_value(entry)?;
        self.index
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?
            .push(file);
        Ok(())
    }

    /// Add the file `path` with the bytes `bytes` and the media type `media_type`, which no note
    /// links to, to the connection.
    pub(crate) fn add_file(
        &self,
        path: &str,
        bytes: &[u8],
        media_type: &str,
    ) -> Result<(), Failure> {
        let revision = revision_of(bytes, media_type)?;
        store(self.notes_root.path(), bytes, revision.digest.hex.as_str())?;
        self.index
            .files
            .lock()
            .map_err(|_| "the stub index is poisoned")?
            .push(IndexedFile {
                path: path.to_owned(),
                revision,
                frontmatter: None,
                tags: Vec::new(),
                headings: Vec::new(),
                blocks: Vec::new(),
                links: Vec::new(),
                embeds: Vec::new(),
            });
        Ok(())
    }

    /// The payloads of the operation reports in the outbox.
    pub(crate) async fn reports(&self) -> Result<Vec<serde_json::Value>, Failure> {
        Ok(sqlx::query_scalar(
            "select payload -> 'payload' from sites.outbox \
             where subject = 'evt.platform.operation.reported.v1' order by position",
        )
        .fetch_all(self.database.pool())
        .await?)
    }

    pub(crate) async fn release_count(&self) -> Result<i64, Failure> {
        Ok(
            sqlx::query_scalar("select count(*) from sites.releases where site_id = $1")
                .bind(SITE)
                .fetch_one(self.database.pool())
                .await?,
        )
    }

    pub(crate) async fn document(&self, release_id: &str) -> Result<Vec<u8>, Failure> {
        Ok(
            sqlx::query_scalar("select document from sites.releases where release_id = $1")
                .bind(release_id)
                .fetch_one(self.database.pool())
                .await?,
        )
    }

    pub(crate) async fn cleanup(self) -> Result<(), Failure> {
        Ok(self.database.cleanup().await?)
    }
}

/// The value of `publish: true` or `publish: false` in the frontmatter of `text`.
fn publish_of(text: &str) -> Option<bool> {
    let frontmatter = text.strip_prefix("---\n")?.split("\n---").next()?;
    frontmatter.lines().find_map(|line| match line.trim() {
        "publish: true" => Some(true),
        "publish: false" => Some(false),
        _ => None,
    })
}

pub(crate) fn request(operation_id: Option<Uuid>) -> BuildRequest {
    BuildRequest {
        site_id: SITE.to_owned(),
        operation_id,
    }
}
