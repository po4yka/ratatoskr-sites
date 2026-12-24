//! The build of the release of a site (workspace design D4, spec `site-publications`).
//!
//! A build reads the index of each vault connection of the site's publications, reads the bytes of
//! each selected note with a bound, and gives both to the release builder of
//! `ratatoskr-sites-release`, which parses, filters and renders every selected page. The release
//! document is serialised in its RFC 8785 form, and the SHA-256 of those bytes is the release id.
//! A build whose release id is the current one stores nothing and names the current release.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ratatoskr_sites_contracts::{PublicationId, Release, SiteId};
use ratatoskr_sites_persistence::Database;
use ratatoskr_sites_publications::{BuildError, IndexedFile, Publication, PublicationMode};
use ratatoskr_sites_release::{Built, PublicationInput, SiteInput, build_release, selected_notes};
use uuid::Uuid;

use crate::bus;
use crate::effective::effective_set;
use crate::events::{self, BuildReport};
use crate::notes_blobs::{NotesBlobError, NotesBlobReader};
use crate::notes_index::{IndexError, NotesIndex};
use crate::notifications;
use crate::provenance::Provenance;
use crate::sites_blobs::SitesBlobs;

/// The largest note or attachment that a build reads: 64 MiB, the default largest file that
/// `ratatoskr-notes` indexes (`RATATOSKR__FILES__MAX_FILE_BYTES`). A larger reference fails the
/// build with `sites.blob_length` before anything is read.
pub const MAX_NOTE_BYTES: u64 = 64 * 1024 * 1024;

/// The release document in its RFC 8785 form, and the release id: the lower-case hex SHA-256 of
/// those bytes (workspace design D4). The test `release_id_golden` pins both for one document.
///
/// # Errors
///
/// `sites.page_invalid` when the document has no exact RFC 8785 form, for example an integer above
/// 2^53 - 1. The strict serializer refuses such an integer; the default one rounds it.
pub fn canonical_release(release: &Release) -> Result<(Vec<u8>, String), BuildError> {
    let document = serde_jcs::strict::to_vec(release).map_err(|error| BuildError {
        class: ratatoskr_sites_release::PAGE_INVALID,
        detail: error.to_string(),
    })?;
    let release_id = ratatoskr_sites_release::sha256_hex(&document);
    Ok((document, release_id))
}

/// What starts a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRequest {
    /// The site to build.
    pub site_id: String,
    /// The Platform operation that tracks the build, for a build that Edge requested.
    pub operation_id: Option<Uuid>,
}

/// One build of a site, for every request that the build worker took together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildJob {
    /// The site to build.
    pub site_id: String,
    /// The Platform operations of the build commands among the requests; each gets the outcome.
    pub operation_ids: Vec<Uuid>,
    /// `true` when a build command is among the requests, `false` when only file changes are.
    pub explicit: bool,
    /// The operations of `operation_ids` that the worker tries again after a transient failure:
    /// such a failure is not reported to them, and they wait for the next try.
    pub retried: Vec<Uuid>,
    /// `true` when the worker tries the build again after a transient failure, for at least one of
    /// the requests.
    pub tried_again: bool,
    /// `true` when only removal requests are among the requests: the build reads the indexed files
    /// that the current release was built from, never the notes index, so it publishes no note
    /// change that the owner did not release.
    pub from_release: bool,
}

impl From<&BuildRequest> for BuildJob {
    fn from(request: &BuildRequest) -> Self {
        Self {
            site_id: request.site_id.clone(),
            operation_ids: request.operation_id.into_iter().collect(),
            explicit: true,
            retried: Vec::new(),
            tried_again: false,
            from_release: false,
        }
    }
}

/// What a build made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildOutcome {
    /// The release id: the SHA-256 of the RFC 8785 form of the release document.
    pub release_id: String,
    /// `false` when the build made the release that is already current, and false when another
    /// build's release became current first.
    pub new_release: bool,
}

/// Why a build made no release.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildFailure {
    /// The site does not exist.
    #[error("the site does not exist")]
    SiteNotFound,
    /// A publication that the build reads is suspended: its vault connection was removed.
    #[error("a publication of the site is suspended")]
    PublicationSuspended,
    /// The build reads no publication: the effective set of the site names none that exists.
    #[error("the build reads no publication of the site")]
    PublicationNotFound,
    /// A stored publication does not satisfy the contract.
    #[error("a publication of the site is not valid")]
    PublicationInvalid,
    /// The notes service does not know a vault connection of a publication for the owner of the
    /// site: it failed, was removed, or belongs to another user.
    #[error("a vault connection of the site does not exist")]
    ConnectionNotFound,
    /// The notes index of a connection could not be read.
    #[error("the notes index is unavailable")]
    IndexUnavailable,
    /// The bytes of a note could not be read or verified.
    #[error("a note could not be read")]
    Note(#[source] NotesBlobError),
    /// The release builder made no release.
    #[error("the release builder made no release")]
    Build(#[source] BuildError),
    /// A page or an asset could not be stored.
    #[error("the release could not be stored")]
    Store(#[source] std::io::Error),
    /// A query failed.
    #[error("a database query of the build failed")]
    Database(#[source] sqlx::Error),
}

impl BuildFailure {
    /// The stable class of the failure, for the operation report.
    #[must_use]
    pub fn class(&self) -> String {
        match self {
            Self::SiteNotFound => "sites.site_not_found".to_owned(),
            Self::PublicationNotFound => "sites.publication_not_found".to_owned(),
            Self::PublicationSuspended => "sites.publication_suspended".to_owned(),
            Self::PublicationInvalid => "sites.publication_invalid".to_owned(),
            Self::IndexUnavailable => "sites.notes_index_unavailable".to_owned(),
            Self::ConnectionNotFound => "sites.connection_not_found".to_owned(),
            Self::Note(error) => format!("sites.{}", error.class()),
            Self::Build(error) => error.class.to_owned(),
            Self::Store(_) | Self::Database(_) => "sites.service_unavailable".to_owned(),
        }
    }

    /// What the owner reads in the operation. The detail of a build failure names only files that
    /// the publication selects.
    fn message(&self) -> String {
        match self {
            Self::Build(error) => error.detail.clone(),
            other => other.to_string(),
        }
    }

    /// Whether a new request for the same content can succeed.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::IndexUnavailable | Self::Store(_) | Self::Database(_) | Self::Note(_)
        )
    }
}

/// The builder of the releases of the sites.
#[derive(Debug)]
pub struct ReleaseBuilder<I> {
    database: Database,
    index: I,
    notes: NotesBlobReader,
    blobs: SitesBlobs,
    #[cfg(feature = "test-support")]
    pause: std::sync::Arc<std::sync::Mutex<Option<crate::servable::RefreshPause>>>,
}

/// A publication row of the site.
#[derive(Debug)]
struct PublicationRow {
    publication_id: String,
    connection_id: Uuid,
    mode: String,
    included_folders: Vec<String>,
    excluded_folders: Vec<String>,
    included_tags: Vec<String>,
    frontmatter_allow: Vec<String>,
    /// `true` when the build reads the files of the publication from the current release, not
    /// from the notes index: in a build from the release, and for a manual publication in a build
    /// that no command requested.
    released: bool,
}

/// The files of one vault connection from the notes index (`None`), or the files of the current
/// release that one publication selected (`Some(publication id)`).
type FilesKey = (Uuid, Option<String>);

/// One file of the current release: its vault connection, the projection of its indexed file, and
/// the publications that selected it.
type ReleasedFile = (Uuid, IndexedFile, Vec<String>);

impl<I: NotesIndex> ReleaseBuilder<I> {
    /// A builder that reads the index from `index`, note bytes with `notes` within
    /// [`MAX_NOTE_BYTES`], and writes pages and assets under `blob_root`. The bound of `notes`, if
    /// any, is replaced by [`MAX_NOTE_BYTES`].
    #[must_use]
    pub fn new(database: Database, index: I, notes: NotesBlobReader, blob_root: PathBuf) -> Self {
        Self {
            database,
            index,
            notes: notes.with_max_bytes(MAX_NOTE_BYTES),
            blobs: SitesBlobs::new(blob_root),
            #[cfg(feature = "test-support")]
            pause: std::sync::Arc::default(),
        }
    }

    /// Stop the next build that finds its release current between that read and the lock of the
    /// current-release row. Built only with the feature `test-support`.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn pause_before_lock(&self) -> crate::servable::RefreshPause {
        let pause = crate::servable::RefreshPause::default();
        if let Ok(mut held) = self.pause.lock() {
            *held = Some(pause.clone());
        }
        pause
    }

    /// Build the release of `request.site_id`, and report the operation of the request.
    ///
    /// # Errors
    ///
    /// [`BuildFailure`] when the build makes no release.
    pub async fn build(&self, request: &BuildRequest) -> Result<BuildOutcome, BuildFailure> {
        self.build_job(&BuildJob::from(request)).await
    }

    /// Build the release of `job.site_id`, and report the outcome to each operation of the job.
    ///
    /// # Errors
    ///
    /// [`BuildFailure`] when the build makes no release.
    pub async fn build_job(&self, job: &BuildJob) -> Result<BuildOutcome, BuildFailure> {
        let owner: Option<Uuid> =
            sqlx::query_scalar("select owner_id from sites.sites where site_id = $1")
                .bind(&job.site_id)
                .fetch_optional(self.database.pool())
                .await
                .map_err(BuildFailure::Database)?;
        let owner = owner.ok_or(BuildFailure::SiteNotFound)?;
        let outcome = self.build_site(job, owner).await;
        let transient = outcome.as_ref().is_err_and(BuildFailure::retryable);
        if let Err(failure) = &outcome
            && job.operation_ids.is_empty()
            && !(transient && job.tried_again)
            && let Err(error) =
                notifications::rebuild_failed(&self.database, owner, &job.site_id, failure).await
        {
            // The state is not stored either, so the next failure is notified.
            tracing::warn!(%error, site_id = %job.site_id, "a failed rebuild could not be notified");
        }
        for &operation_id in &job.operation_ids {
            if transient && job.retried.contains(&operation_id) {
                continue;
            }
            let reported = async {
                let mut connection = self.database.pool().acquire().await?;
                report(&mut connection, owner, operation_id, &outcome).await
            };
            if let Err(error) = reported.await {
                // The outcome of the build stays the answer; Platform's stale-operation reaper
                // ends an operation whose report is lost.
                tracing::error!(%error, %operation_id, "the report of a build could not be written");
            }
            if let Err(failure) = &outcome
                && let Err(error) = sqlx::query(
                    "insert into sites.failed_builds (operation_id, site_id, failed_at, code, \
                     message) values ($1, $2, now(), $3, $4) on conflict do nothing",
                )
                .bind(operation_id)
                .bind(&job.site_id)
                .bind(failure.class())
                .bind(safe_message(&failure.message()))
                .execute(self.database.pool())
                .await
            {
                tracing::warn!(%error, %operation_id, "a failed build could not be recorded");
            }
        }
        outcome
    }

    /// Build `site_id`. A build that is not `explicit` reads only the publications that the current
    /// release contains, so the first release of a publication always comes from a command
    /// (workspace design D6).
    async fn build_site(&self, job: &BuildJob, owner: Uuid) -> Result<BuildOutcome, BuildFailure> {
        type Row = (
            String,
            Uuid,
            String,
            Vec<String>,
            Vec<String>,
            Vec<String>,
            Vec<String>,
            String,
        );
        let site_id = job.site_id.as_str();
        let explicit = job.explicit;
        let rows: Vec<Row> = sqlx::query_as(
            "select publication_id, connection_id, mode, included_folders, excluded_folders, \
             included_tags, frontmatter_allow, release_mode from sites.publications \
             where site_id = $1 \
             and ($2 or publication_id in (select jsonb_array_elements_text(convert_from( \
             r.document, 'UTF8')::jsonb -> 'publication_ids') from sites.current_releases c \
             join sites.releases r on r.release_id = c.release_id where c.site_id = $1)) \
             order by publication_id",
        )
        .bind(site_id)
        .bind(explicit)
        .fetch_all(self.database.pool())
        .await
        .map_err(BuildFailure::Database)?;
        let rows: Vec<PublicationRow> = rows
            .into_iter()
            .map(
                |(
                    publication_id,
                    connection_id,
                    mode,
                    included,
                    excluded,
                    tags,
                    allow,
                    release,
                )| {
                    PublicationRow {
                        publication_id,
                        connection_id,
                        mode,
                        included_folders: included,
                        excluded_folders: excluded,
                        included_tags: tags,
                        frontmatter_allow: allow,
                        // A manual publication releases only what a command asks for.
                        released: job.from_release || (!explicit && release == "manual"),
                    }
                },
            )
            .collect();
        // Only the publications of the effective set enter a release (workspace spec
        // `site-manifest`): an added publication waits for an approval.
        let effective = effective_set(&self.database, site_id)
            .await
            .map_err(BuildFailure::Database)?;
        let rows: Vec<PublicationRow> = rows
            .into_iter()
            .filter(|row| effective.publications.contains(&row.publication_id))
            .collect();
        if rows.is_empty() {
            return Err(BuildFailure::PublicationNotFound);
        }
        let read: Vec<&str> = rows.iter().map(|row| row.publication_id.as_str()).collect();
        let suspended: bool = sqlx::query_scalar(
            "select exists (select 1 from sites.publications where site_id = $1 \
             and publication_id = any($2) and state = 'suspended')",
        )
        .bind(site_id)
        .bind(&read)
        .fetch_one(self.database.pool())
        .await
        .map_err(BuildFailure::Database)?;
        if suspended {
            // The current release keeps the pages of the suspended publication.
            return Err(BuildFailure::PublicationSuspended);
        }
        let indexes = self.indexes(job, owner, &rows).await?;
        let site = site_input(site_id, &rows, &indexes)?;
        let publications: Vec<(Uuid, String)> = rows
            .iter()
            .map(|row| (row.connection_id, row.publication_id.clone()))
            .collect();
        let mut provenance = Provenance::of(&publications, &site).map_err(BuildFailure::Build)?;
        let built = self.render(&site).await?;
        provenance.add_rendered(&publications, &site, &built);
        self.store(job, owner, &built, &provenance).await
    }

    /// The files of each vault connection of `rows`: from the notes index, or, for a row that
    /// reads the release, the files that the current release was built from.
    async fn indexes(
        &self,
        job: &BuildJob,
        owner: Uuid,
        rows: &[PublicationRow],
    ) -> Result<BTreeMap<FilesKey, Vec<IndexedFile>>, BuildFailure> {
        let mut indexes: BTreeMap<FilesKey, Vec<IndexedFile>> = BTreeMap::new();
        let released = if rows.iter().any(|row| row.released) {
            self.released_files(&job.site_id).await?
        } else {
            Vec::new()
        };
        for row in rows {
            if row.released {
                // Only the notes and the attachments that the publication published in the current
                // release; its current configuration selects among them.
                let files = released
                    .iter()
                    .filter(|(connection_id, _, publications)| {
                        *connection_id == row.connection_id
                            && publications.contains(&row.publication_id)
                    })
                    .map(|(_, file, _)| file.clone())
                    .collect();
                indexes.insert((row.connection_id, Some(row.publication_id.clone())), files);
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(vacant) =
                indexes.entry((row.connection_id, None))
            {
                let files =
                    self.index.files(row.connection_id, owner).await.map_err(
                        |error| match error {
                            IndexError::Unavailable => BuildFailure::IndexUnavailable,
                            IndexError::ConnectionNotFound => BuildFailure::ConnectionNotFound,
                        },
                    )?;
                vacant.insert(files);
            }
        }
        Ok(indexes)
    }

    /// The files that the current release of `site_id` was built from: for each published note
    /// and attachment, its vault connection, the projection of its indexed file with the stored
    /// selection inputs (`publish: true` when its value named the site, and the tags that matched
    /// an included tag), and the publications that selected it (none for an attachment).
    async fn released_files(&self, site_id: &str) -> Result<Vec<ReleasedFile>, BuildFailure> {
        type Row = (Uuid, serde_json::Value, Vec<String>, bool, Vec<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "select s.connection_id, s.file, s.publication_ids, s.names_site, s.selection_tags \
             from sites.release_sources s \
             join sites.current_releases c on c.release_id = s.release_id \
             where c.site_id = $1 order by s.connection_id, s.path",
        )
        .bind(site_id)
        .fetch_all(self.database.pool())
        .await
        .map_err(BuildFailure::Database)?;
        rows.into_iter()
            .map(|(connection_id, file, publications, names_site, tags)| {
                let mut file: IndexedFile =
                    serde_json::from_value(file).map_err(|_| BuildFailure::PublicationInvalid)?;
                // The selection inputs that the release stored, as the selection reads them.
                if let Some(frontmatter) = file.frontmatter.as_mut() {
                    frontmatter.remove("publish");
                }
                if names_site {
                    file.frontmatter
                        .get_or_insert_with(serde_json::Map::new)
                        .insert("publish".to_owned(), serde_json::Value::Bool(true));
                }
                file.tags = tags.iter().map(|tag| format!("#{tag}")).collect();
                Ok((connection_id, file, publications))
            })
            .collect()
    }

    /// Read every selected note with the bound of the reader, and build the release.
    async fn render(&self, site: &SiteInput<'_>) -> Result<Built, BuildFailure> {
        let mut texts = BTreeMap::new();
        for file in selected_notes(site) {
            let bytes = self
                .notes
                .read(&file.revision)
                .await
                .map_err(BuildFailure::Note)?;
            texts.insert(
                file.revision.digest.hex.as_str().to_owned(),
                String::from_utf8_lossy(&bytes).into_owned(),
            );
        }
        build_release(site, &texts).map_err(BuildFailure::Build)
    }

    /// Store the release unless it is the current one, and make it current.
    async fn store(
        &self,
        job: &BuildJob,
        owner: Uuid,
        built: &Built,
        provenance: &Provenance,
    ) -> Result<BuildOutcome, BuildFailure> {
        let site_id = job.site_id.as_str();
        let (document, release_id) =
            canonical_release(&built.release).map_err(BuildFailure::Build)?;
        let current: Option<String> =
            sqlx::query_scalar("select release_id from sites.current_releases where site_id = $1")
                .bind(site_id)
                .fetch_optional(self.database.pool())
                .await
                .map_err(BuildFailure::Database)?;
        if current.as_deref() == Some(release_id.as_str()) {
            // The same document can come from other publications: the provenance of its sources,
            // pages, assets and search rows is written again, so a removed publication leaves it.
            #[cfg(feature = "test-support")]
            {
                let pause = self.pause.lock().ok().and_then(|mut held| held.take());
                if let Some(pause) = pause {
                    pause.reached.notify_one();
                    pause.release.notified().await;
                }
            }
            let mut transaction = self
                .database
                .pool()
                .begin()
                .await
                .map_err(BuildFailure::Database)?;
            // Read again under the lock: another build may have switched the site meanwhile. Then
            // that build's release stays current: this one writes, switches and announces nothing.
            let locked = lock_current(&mut transaction, site_id).await?;
            if locked.as_deref() == Some(release_id.as_str()) {
                provenance
                    .rewrite(&mut transaction, &release_id, built)
                    .await
                    .map_err(BuildFailure::Database)?;
                notifications::rebuild_succeeded(&mut transaction, site_id)
                    .await
                    .map_err(BuildFailure::Database)?;
                transaction.commit().await.map_err(BuildFailure::Database)?;
            }
            return Ok(BuildOutcome {
                release_id,
                new_release: false,
            });
        }
        for page in &built.pages {
            let hex = ratatoskr_sites_release::sha256_hex(&page.bytes);
            self.blobs
                .store(&hex, &page.bytes)
                .await
                .map_err(BuildFailure::Store)?;
        }
        for asset in &built.assets {
            let bytes = self.notes.read(asset).await.map_err(BuildFailure::Note)?;
            self.blobs
                .store(asset.digest.hex.as_str(), &bytes)
                .await
                .map_err(BuildFailure::Store)?;
        }
        self.record(job, owner, &release_id, &document, built, provenance)
            .await?;
        Ok(BuildOutcome {
            release_id,
            new_release: true,
        })
    }

    /// The rows of the release, the current-release pointer and the outbox row of
    /// `sites.release.published.v1`, in one transaction: a reader sees the previous release or this
    /// one, and the event exists exactly when the switch does. The notification of the owner, for a
    /// release that a command asked for, is part of it.
    async fn record(
        &self,
        job: &BuildJob,
        owner: Uuid,
        release_id: &str,
        document: &[u8],
        built: &Built,
        provenance: &Provenance,
    ) -> Result<(), BuildFailure> {
        let site_id = job.site_id.as_str();
        let event_id = Uuid::now_v7();
        let envelope = events::release_published(event_id, owner, release_id, &built.release)
            .map_err(|error| {
                BuildFailure::Build(BuildError {
                    class: ratatoskr_sites_release::PAGE_INVALID,
                    detail: error.to_string(),
                })
            })?;
        let mut transaction = self
            .database
            .pool()
            .begin()
            .await
            .map_err(BuildFailure::Database)?;
        lock_current(&mut transaction, site_id).await?;
        sqlx::query(
            "insert into sites.releases (release_id, site_id, document, page_count, built_at) \
             values ($1, $2, $3, $4, now()) on conflict (release_id) do nothing",
        )
        .bind(release_id)
        .bind(site_id)
        .bind(document)
        .bind(i32::try_from(built.pages.len()).unwrap_or(i32::MAX))
        .execute(&mut *transaction)
        .await
        .map_err(BuildFailure::Database)?;
        for page in &built.release.pages {
            sqlx::query(
                "insert into sites.release_pages (release_id, slug, title, page_digest, \
                 publication_ids) values ($1, $2, $3, $4, $5) on conflict do nothing",
            )
            .bind(release_id)
            .bind(page.slug.as_str())
            .bind(page.title.as_str())
            .bind(page.page_sha256.as_str())
            .bind(provenance.page(page.slug.as_str()))
            .execute(&mut *transaction)
            .await
            .map_err(BuildFailure::Database)?;
        }
        crate::search::index(&mut transaction, release_id, &built.pages, provenance)
            .await
            .map_err(BuildFailure::Database)?;
        let asset_publications = provenance.assets(built);
        for asset in &built.release.assets {
            sqlx::query(
                "insert into sites.release_assets (release_id, digest, media_type, length_bytes, \
                 publication_ids) values ($1, $2, $3, $4, $5) on conflict do nothing",
            )
            .bind(release_id)
            .bind(asset.sha256.as_str())
            .bind(asset.media_type.as_str())
            .bind(i64::try_from(asset.size_bytes).unwrap_or(i64::MAX))
            .bind(
                asset_publications
                    .get(asset.sha256.as_str())
                    .cloned()
                    .unwrap_or_default(),
            )
            .execute(&mut *transaction)
            .await
            .map_err(BuildFailure::Database)?;
        }
        provenance
            .rewrite(&mut transaction, release_id, built)
            .await
            .map_err(BuildFailure::Database)?;
        sqlx::query(
            "insert into sites.current_releases (site_id, release_id, made_current_at) \
             values ($1, $2, now()) on conflict (site_id) do update \
             set release_id = excluded.release_id, made_current_at = excluded.made_current_at",
        )
        .bind(site_id)
        .bind(release_id)
        .execute(&mut *transaction)
        .await
        .map_err(BuildFailure::Database)?;
        bus::enqueue(&mut transaction, &envelope)
            .await
            .map_err(BuildFailure::Database)?;
        notifications::rebuild_succeeded(&mut transaction, site_id)
            .await
            .map_err(BuildFailure::Database)?;
        if let Some(&operation_id) = job.operation_ids.first() {
            notifications::site_published(&mut transaction, owner, site_id, operation_id)
                .await
                .map_err(BuildFailure::Database)?;
        }
        transaction.commit().await.map_err(BuildFailure::Database)
    }
}

/// Queue the report of the operation in the transaction of `connection`. A report that cannot be built is logged:
/// Platform's stale-operation reaper ends an operation whose report is lost.
pub(crate) async fn report(
    connection: &mut sqlx::PgConnection,
    owner: Uuid,
    operation_id: Uuid,
    outcome: &Result<BuildOutcome, BuildFailure>,
) -> Result<(), sqlx::Error> {
    let event_id = Uuid::now_v7();
    let (class, message) = match outcome {
        Ok(_) => (String::new(), String::new()),
        Err(failure) => (failure.class(), safe_message(&failure.message())),
    };
    let report = match outcome {
        Ok(outcome) => BuildReport::Succeeded {
            release_id: &outcome.release_id,
        },
        Err(failure) => BuildReport::Failed {
            class: &class,
            message: &message,
            retryable: failure.retryable(),
        },
    };
    match events::build_reported(event_id, owner, operation_id, report) {
        Ok(envelope) => bus::enqueue(connection, &envelope).await,
        Err(error) => {
            tracing::error!(%error, %operation_id, "a build report could not be built");
            Ok(())
        }
    }
}

/// Lock the current-release row of `site_id` until the transaction ends, so the provenance of a
/// release and the switch to it are written by one build at a time, and answer the current release
/// as the lock sees it. A site without a release has no row; the one build worker is then the only
/// writer.
async fn lock_current(
    transaction: &mut sqlx::PgConnection,
    site_id: &str,
) -> Result<Option<String>, BuildFailure> {
    sqlx::query_scalar(
        "select release_id from sites.current_releases where site_id = $1 for update",
    )
    .bind(site_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(BuildFailure::Database)
}

/// The longest message of an operation report, in UTF-8 bytes (`SafeMessage`).
const MAX_MESSAGE_BYTES: usize = 1024;

/// `text` as a message that `SafeMessage` accepts: control characters become spaces, and a text
/// over [`MAX_MESSAGE_BYTES`] is cut at a character boundary and ends with `...`. An empty text
/// becomes a fixed message.
fn safe_message(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return "The build made no release.".to_owned();
    }
    if cleaned.len() <= MAX_MESSAGE_BYTES {
        return cleaned.to_owned();
    }
    let mut cut = String::with_capacity(MAX_MESSAGE_BYTES);
    for character in cleaned.chars() {
        if cut.len() + character.len_utf8() > MAX_MESSAGE_BYTES - 3 {
            break;
        }
        cut.push(character);
    }
    cut.push_str("...");
    cut
}

/// The input of the release builder from the publication rows and the indexes.
fn site_input<'a>(
    site_id: &str,
    rows: &[PublicationRow],
    indexes: &'a BTreeMap<FilesKey, Vec<IndexedFile>>,
) -> Result<SiteInput<'a>, BuildFailure> {
    let site = SiteId::parse(site_id).map_err(|_| BuildFailure::SiteNotFound)?;
    let mut publications = Vec::with_capacity(rows.len());
    for row in rows {
        let key = (
            row.connection_id,
            row.released.then(|| row.publication_id.clone()),
        );
        let files = indexes.get(&key).ok_or(BuildFailure::IndexUnavailable)?;
        let publication_id = PublicationId::parse(&row.publication_id)
            .map_err(|_| BuildFailure::PublicationInvalid)?;
        // A publication read from the release has only the files that it selected then; its
        // current configuration selects among them, so it can only shrink.
        let publication = Publication {
            site_id: site.clone(),
            publication_id,
            mode: match row.mode.as_str() {
                "all" => PublicationMode::All,
                _ => PublicationMode::Flagged,
            },
            included_folders: row.included_folders.clone(),
            excluded_folders: row.excluded_folders.clone(),
            included_tags: row.included_tags.clone(),
        };
        publications.push(PublicationInput {
            publication,
            connection_id: row.connection_id.to_string(),
            frontmatter_allow: row.frontmatter_allow.clone(),
            files,
        });
    }
    Ok(SiteInput {
        site_id: site,
        publications,
    })
}
