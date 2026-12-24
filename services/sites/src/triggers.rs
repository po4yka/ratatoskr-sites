//! The handler of the durables: what a build command, a note change, a vault disconnection and
//! an approval change do (workspace specs `site-publications` and `site-manifest`).
//!
//! The service never publishes a command. A build command of Edge and a note change both become a
//! row of `sites.build_requests`, which the build worker takes.

use std::path::PathBuf;
use std::sync::Arc;

use ratatoskr_event_envelope::{CommandEnvelope, EventEnvelope, EventPayload};
use ratatoskr_notes_contracts::{FileChanged, VaultDisconnected, VaultPath};
use ratatoskr_service_runtime::{
    BoxError, Disposition, Handler, Inbox, InboxProcessor, Incoming, Outcome, Processor, Supervisor,
};
use ratatoskr_sites_contracts::{
    ApprovalState, PublicationId, ReleaseBuildRequested, SiteApprovalChanged, SiteId,
};
use ratatoskr_sites_deploys::{SiteProjection, write_projection};
use ratatoskr_sites_persistence::Database;
use ratatoskr_sites_publications::{IndexedFile, Publication, PublicationMode, select};
use sqlx::PgTransaction;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::bus;
use crate::consumer::Durables;
use crate::events;
use crate::notes_index::{IndexError, NotesIndex};
use crate::release_build::{BuildFailure, report};
use crate::scope::{self, ScopeError};
use crate::servable::Servable;
use crate::worker::{BuildQueue, SiteBuilds, build_queue};

/// What the consumers, the build worker and the routes share.
#[derive(Debug, Clone)]
pub struct Shared {
    /// The database.
    pub database: Database,
    /// The servable sites.
    pub servable: Arc<Servable>,
    /// The sites tree where the approval consumer writes the gateway projection of each site
    /// (SITE-026); `None` writes none.
    pub sites_tree: Option<PathBuf>,
}

/// The handlers of the four durables, before the bus is connected.
#[derive(Debug)]
pub struct Triggers<I> {
    shared: Shared,
    index: I,
    queue: BuildQueue,
}

/// Start the build worker in `tasks`, which builds with `builds`, and make the handlers that wake
/// it and read the notes index from `index`.
pub fn start<I: NotesIndex + 'static, B: SiteBuilds>(
    tasks: &mut Supervisor,
    shared: &Shared,
    index: I,
    builds: B,
) -> Triggers<I> {
    let (queue, worker) = build_queue(shared.clone(), builds);
    shared.servable.attach(queue.clone());
    let worker = Arc::new(Mutex::new(worker));
    tasks.spawn("build_worker", move |attempt| {
        let worker = Arc::clone(&worker);
        async move {
            attempt.component.ready();
            worker.lock().await.run(attempt.shutdown).await;
            Ok(())
        }
    });
    Triggers {
        shared: shared.clone(),
        index,
        queue,
    }
}

impl<I: NotesIndex + 'static> Triggers<I> {
    /// Start one consumer in `tasks` for each of `durables`, over `client`.
    ///
    /// # Errors
    ///
    /// `sqlx::Error` when the inbox cannot be named, which the tests rule out.
    pub fn consume(
        self,
        tasks: &mut Supervisor,
        client: &async_nats::Client,
        durables: &Durables,
    ) -> Result<(), sqlx::Error> {
        let inbox = bus::inbox()?;
        let pool = self.shared.database.pool();
        let spec = &durables.release_builds;
        let commands = Commands {
            queue: self.queue.clone(),
        };
        tasks.spawn_consumer(
            client.clone(),
            spec.consumer(),
            InboxProcessor::new(pool.clone(), inbox.clone(), &spec.durable, commands),
        );
        let spec = &durables.vault_disconnections;
        tasks.spawn_consumer(
            client.clone(),
            spec.consumer(),
            InboxProcessor::new(pool.clone(), inbox.clone(), &spec.durable, Disconnections),
        );
        let spec = &durables.approvals;
        tasks.spawn_consumer(
            client.clone(),
            spec.consumer(),
            Approvals {
                stored: InboxProcessor::new(
                    pool.clone(),
                    inbox.clone(),
                    &spec.durable,
                    StoreApproval,
                ),
                shared: self.shared.clone(),
            },
        );
        let spec = &durables.note_changes;
        tasks.spawn_consumer(
            client.clone(),
            spec.consumer(),
            NoteChanges {
                shared: self.shared,
                index: self.index,
                queue: self.queue,
                inbox,
                consumer: spec.durable.clone(),
            },
        );
        Ok(())
    }
}

/// A build command of Edge: one request row, keyed by the command id. A command for a site
/// that its tenant does not own fails its operation at once, in the same transaction, as one for a
/// site that does not exist.
#[derive(Debug)]
struct Commands {
    queue: BuildQueue,
}

impl Handler for Commands {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Some((command_id, owner, request)) = parse_command(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        let site_id = request.site_id.as_str();
        let operation_id = request.operation_id.0;
        // A site of another owner is an unknown one. The report names the tenant of the command,
        // because Platform takes no other report for its operation.
        let known: bool = sqlx::query_scalar(
            "select exists (select 1 from sites.sites where site_id = $1 and owner_id = $2)",
        )
        .bind(site_id)
        .bind(owner)
        .fetch_one(&mut **transaction)
        .await?;
        if known {
            sqlx::query(
                "insert into sites.build_requests (request_id, site_id, origin, operation_id, \
                 requested_at) values ($1, $2, 'command', $3, now()) \
                 on conflict (request_id) do nothing",
            )
            .bind(command_id)
            .bind(site_id)
            .bind(operation_id)
            .execute(&mut **transaction)
            .await?;
        } else {
            let outcome = Err(BuildFailure::SiteNotFound);
            report(transaction, owner, operation_id, &outcome).await?;
        }
        Ok(Outcome::Applied)
    }

    /// Wake the worker. For a refused command it finds no request.
    fn settled(&self, message: &Incoming, committed: bool) {
        if committed && let Some((_, _, request)) = parse_command(&message.payload) {
            self.queue.wake(request.site_id.as_str());
        }
    }
}

/// A note change: a request row for each site whose build it requests
/// ([`NoteChanges::sites_to_build`]), and the draft change events ([`NoteChanges::drafts_of`]).
///
/// It is a [`Processor`] and not a [`Handler`], because it reads the notes index over HTTP for up to
/// 30 seconds. No transaction is open during that read.
#[derive(Debug)]
struct NoteChanges<I> {
    shared: Shared,
    index: I,
    queue: BuildQueue,
    inbox: Inbox,
    consumer: String,
}

impl<I: NotesIndex + 'static> Processor for NoteChanges<I> {
    async fn process(&self, message: &Incoming) -> Disposition {
        let Some((event_id, change)) = parse_event::<FileChanged>(&message.payload) else {
            return Disposition::Reject("invalid_envelope");
        };
        match self.apply(event_id, &change, &message.subject).await {
            Ok(true) => {
                self.inbox.clean_up(self.shared.database.pool()).await;
                Disposition::Done
            }
            Ok(false) => Disposition::Retry,
            Err(error) => {
                tracing::warn!(%error, %event_id, "a note change could not be applied; it comes again");
                Disposition::Retry
            }
        }
    }
}

impl<I: NotesIndex + 'static> NoteChanges<I> {
    /// Apply `change` once. Returns `false` when the notes index is unavailable.
    async fn apply(
        &self,
        event_id: Uuid,
        change: &FileChanged,
        subject: &str,
    ) -> Result<bool, sqlx::Error> {
        let Some(sites) = self.sites_to_build(change).await? else {
            return Ok(false);
        };
        let Some(drafts) = self.drafts_of(change).await? else {
            return Ok(false);
        };
        let mut transaction = self.shared.database.pool().begin().await?;
        let fresh = self
            .inbox
            .record(&mut transaction, &self.consumer, event_id, subject)
            .await?;
        if !fresh {
            return Ok(true);
        }
        for site_id in &sites {
            sqlx::query(
                "insert into sites.build_requests (request_id, site_id, origin, operation_id, \
                 requested_at) values ($1, $2, 'file_change', null, now())",
            )
            .bind(Uuid::now_v7())
            .bind(site_id)
            .execute(&mut *transaction)
            .await?;
        }
        for draft in &drafts {
            bus::enqueue(&mut transaction, draft).await?;
        }
        transaction.commit().await?;
        for site_id in &sites {
            self.queue.wake(site_id);
        }
        Ok(true)
    }

    /// The sites whose build `change` requests, or `None` when the notes index is unavailable.
    ///
    /// A publication takes part when it is automatic and active, and the current release of its
    /// site contains it: the first release of a publication always comes from a command. The
    /// change requests a build when the publication selects the file now, or selected it (or its
    /// path before a rename) in the current release.
    async fn sites_to_build(
        &self,
        change: &FileChanged,
    ) -> Result<Option<Vec<String>>, sqlx::Error> {
        type Row = (
            String,
            Uuid,
            String,
            String,
            Vec<String>,
            Vec<String>,
            Vec<String>,
            bool,
        );
        let paths: Vec<&str> = std::iter::once(change.path.as_str())
            .chain(change.previous_path.as_ref().map(VaultPath::as_str))
            .collect();
        let rows: Vec<Row> = sqlx::query_as(
            "select p.site_id, o.owner_id, p.publication_id, p.mode, p.included_folders, \
             p.excluded_folders, p.included_tags, exists (select 1 from sites.release_sources s \
             where s.release_id = c.release_id and s.connection_id = p.connection_id \
             and s.path = any($2)) from sites.publications p \
             join sites.sites o on o.site_id = p.site_id \
             join sites.current_releases c on c.site_id = p.site_id \
             join sites.releases r on r.release_id = c.release_id \
             where p.connection_id = $1 and p.release_mode = 'automatic' and p.state = 'active' \
             and (convert_from(r.document, 'UTF8')::jsonb -> 'publication_ids') ? p.publication_id \
             order by o.owner_id, p.site_id, p.publication_id",
        )
        .bind(change.connection_id.0)
        .bind(&paths)
        .fetch_all(self.shared.database.pool())
        .await?;
        // The files that one owner may read. The rows come in the order of the owners, so one index
        // is held at a time, and it never decides for the site of another user.
        let mut files: Option<(Uuid, Vec<IndexedFile>)> = None;
        let mut sites: Vec<String> = Vec::new();
        for (site_id, owner, publication_id, mode, included, excluded, tags, selected_before) in
            rows
        {
            if sites.contains(&site_id) {
                continue;
            }
            let selected_now = if selected_before {
                false
            } else {
                if files.as_ref().is_none_or(|(reader, _)| *reader != owner) {
                    match self.index.files(change.connection_id.0, owner).await {
                        Ok(read) => files = Some((owner, read)),
                        // A connection that is removed or not of this owner has no file that a
                        // publication selects now.
                        Err(IndexError::ConnectionNotFound) => files = Some((owner, Vec::new())),
                        Err(IndexError::Unavailable) => return Ok(None),
                    }
                }
                let (Ok(site), Ok(publication_id)) = (
                    SiteId::parse(&site_id),
                    PublicationId::parse(&publication_id),
                ) else {
                    continue;
                };
                let publication = Publication {
                    site_id: site,
                    publication_id,
                    mode: if mode == "all" {
                        PublicationMode::All
                    } else {
                        PublicationMode::Flagged
                    },
                    included_folders: included,
                    excluded_folders: excluded,
                    included_tags: tags,
                };
                select(
                    &publication,
                    files.as_ref().map_or(&[][..], |(_, read)| read),
                )
                .contains(change.path.as_str())
            };
            if selected_before || selected_now {
                sites.push(site_id);
            }
        }
        Ok(Some(sites))
    }
    /// The draft change events of `change`: one for each site whose effective publications select
    /// the note now, in either release mode (SITE-027, workspace design D5). `None` when the notes
    /// index is unavailable. A deleted note is selected by no publication, so it makes none.
    async fn drafts_of(
        &self,
        change: &FileChanged,
    ) -> Result<Option<Vec<EventEnvelope>>, sqlx::Error> {
        let sites: Vec<(String, Uuid)> = sqlx::query_as(
            "select distinct p.site_id, s.owner_id from sites.publications p \
             join sites.sites s on s.site_id = p.site_id \
             where p.connection_id = $1 and p.state = 'active' order by p.site_id",
        )
        .bind(change.connection_id.0)
        .fetch_all(self.shared.database.pool())
        .await?;
        let connection_id = change.connection_id.0;
        let path = change.path.as_str();
        let mut drafts = Vec::new();
        for (site_id, owner_id) in sites {
            match scope::in_scope(
                &self.shared.database,
                &self.index,
                &site_id,
                connection_id,
                path,
            )
            .await
            {
                Ok(Some(_)) => {}
                Ok(None) => continue,
                Err(ScopeError::Unavailable) => return Ok(None),
                Err(ScopeError::Database(error)) => return Err(error),
            }
            let publications =
                scope::effective_publications(&self.shared.database, &site_id).await?;
            let slug = scope::released_slug(
                &self.shared.database,
                &site_id,
                &publications,
                connection_id,
                path,
            )
            .await?;
            let source_ref =
                scope::source_ref(&self.shared.database, &site_id, connection_id, path).await?;
            let built = events::draft_changed(
                Uuid::now_v7(),
                owner_id,
                &site_id,
                &source_ref,
                change.revision.as_str(),
                slug.as_deref(),
            );
            match built {
                Ok(envelope) => drafts.push(envelope),
                Err(error) => tracing::warn!(%error, "a draft change event could not be built"),
            }
        }
        Ok(Some(drafts))
    }
}

/// A vault disconnection: every publication over the connection becomes `suspended`. The current
/// release of each site stays current (workspace spec `site-publications`).
#[derive(Debug)]
struct Disconnections;

impl Handler for Disconnections {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Some((_, disconnected)) = parse_event::<VaultDisconnected>(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        let suspended = sqlx::query(
            "update sites.publications set state = 'suspended' where connection_id = $1",
        )
        .bind(disconnected.connection_id.0)
        .execute(&mut **transaction)
        .await?;
        Ok(if suspended.rows_affected() > 0 {
            Outcome::Applied
        } else {
            Outcome::Skipped
        })
    }
}

/// An approval change of Platform: the read projection keeps the last approved digest, its
/// capabilities, its hostname and the state of each site (workspace spec `site-manifest`). An
/// older change than the stored one changes nothing, so a redelivery out of order is safe.
#[derive(Debug)]
struct StoreApproval;

impl Handler for StoreApproval {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Ok(envelope) = EventEnvelope::from_json(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        let Ok(change) = envelope.payload_as::<SiteApprovalChanged>() else {
            return Ok(Outcome::Rejected);
        };
        let state = match change.state {
            ApprovalState::Approved => "approved",
            _ => "withdrawn",
        };
        let capabilities: Vec<&str> = change
            .capabilities
            .iter()
            .map(|capability| capability.as_str())
            .collect();
        let stored = sqlx::query(
            "insert into sites.approval_projection (site_id, approved_digest, state, \
             capabilities, hostname, changed_at, github_repository) \
             values ($1, $2, $3, $4, $5, $6::timestamptz, $7) \
             on conflict (site_id) do update set approved_digest = excluded.approved_digest, \
             state = excluded.state, capabilities = excluded.capabilities, \
             hostname = excluded.hostname, changed_at = excluded.changed_at, \
             github_repository = excluded.github_repository \
             where sites.approval_projection.changed_at <= excluded.changed_at",
        )
        .bind(change.site_id.as_str())
        .bind(change.manifest_sha256.as_str())
        .bind(state)
        .bind(&capabilities)
        .bind(change.hostname.as_str())
        .bind(envelope.occurred_at.to_string())
        .bind(change.github_repository.as_ref().map(sqlx::types::Json))
        .execute(&mut **transaction)
        .await?;
        Ok(if stored.rows_affected() > 0 {
            Outcome::Applied
        } else {
            Outcome::Skipped
        })
    }
}

/// Stores an approval change, then refreshes the servable sites and the gateway projection from the
/// stored state.
///
/// The second part can fail after the commit, and the message is then a duplicate when it comes
/// again. So the second part also runs for a duplicate, which `Handler::settled` does not allow.
#[derive(Debug)]
struct Approvals {
    stored: InboxProcessor<StoreApproval>,
    shared: Shared,
}

/// Why the state after an approval change could not be refreshed. The message is delivered again.
#[derive(Debug, thiserror::Error)]
enum ProjectError {
    /// A query failed.
    #[error("a query failed: {0}")]
    Database(#[from] sqlx::Error),
    /// The gateway projection could not be written.
    #[error("the gateway projection could not be written: {0}")]
    Write(#[source] std::io::Error),
}

impl Processor for Approvals {
    async fn process(&self, message: &Incoming) -> Disposition {
        let stored = self.stored.process(message).await;
        if stored != Disposition::Done {
            return stored;
        }
        let Some((_, change)) = parse_event::<SiteApprovalChanged>(&message.payload) else {
            // A duplicate of a message that was rejected before.
            return stored;
        };
        match self.refresh(change.site_id.as_str()).await {
            Ok(()) => stored,
            Err(error) => {
                tracing::warn!(%error, "an approval change could not be projected; it comes again");
                Disposition::Retry
            }
        }
    }
}

impl Approvals {
    /// Read `site_id` again into the servable sites, and rewrite its gateway projection.
    async fn refresh(&self, site_id: &str) -> Result<(), ProjectError> {
        self.shared
            .servable
            .refresh(&self.shared.database, site_id)
            .await?;
        self.project(site_id).await
    }

    /// Rewrite the gateway projection `site.json` of `site_id` from the approval projection, which
    /// an older event does not change (SITE-026, workspace design D2).
    async fn project(&self, site_id: &str) -> Result<(), ProjectError> {
        let Some(root) = self.shared.sites_tree.clone() else {
            return Ok(());
        };
        let row: Option<(String, String)> = sqlx::query_as(
            "select state, hostname from sites.approval_projection where site_id = $1",
        )
        .bind(site_id)
        .fetch_optional(self.shared.database.pool())
        .await?;
        let Some((state, hostname)) = row else {
            return Ok(());
        };
        let projection = SiteProjection::of(site_id, state == "approved", &hostname);
        tokio::task::spawn_blocking(move || write_projection(&root, &projection))
            .await
            .map_err(|_| ProjectError::Write(std::io::Error::other("the write stopped")))?
            .map_err(ProjectError::Write)
    }
}

/// The event id and the payload of an event, or `None` when the message is not one.
fn parse_event<P: EventPayload + serde::de::DeserializeOwned>(payload: &[u8]) -> Option<(Uuid, P)> {
    let envelope = EventEnvelope::from_json(payload).ok()?;
    let event = envelope.payload_as::<P>().ok()?;
    Some((envelope.event_id.0, event))
}

/// The command id, the owner and the payload of a build command.
fn parse_command(payload: &[u8]) -> Option<(Uuid, Uuid, ReleaseBuildRequested)> {
    let command = CommandEnvelope::from_json(payload).ok()?;
    let request = command.payload_as::<ReleaseBuildRequested>().ok()?;
    let owner = command.tenant_id?.user_id().0;
    Some((command.command_id.0, owner, request))
}
