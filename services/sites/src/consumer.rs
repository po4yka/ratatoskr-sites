//! The four durables that Edge provisions for the sites service (workspace spec
//! `fleet-bus-topology`).
//!
//! Edge creates the streams and the durables; this service never creates either. The consumer of
//! `ratatoskr-service-runtime` looks each durable up by name and compares it with [`DurableSpec`].
//! The workspace check `bus_durables.rs` reads the ack waits from [`Durables::production`].

use std::time::Duration;

use ratatoskr_service_runtime::{Backoff, ConsumerSpec};

/// The command stream that Edge owns.
pub const COMMAND_STREAM: &str = "ratatoskr_commands";

/// The event stream that Edge owns.
pub const EVENT_STREAM: &str = "ratatoskr_events";

/// How long the server waits before it delivers again a message whose effect failed.
const REDELIVERY_DELAY: Duration = Duration::from_secs(5);

/// One of the four durables of the sites service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durable {
    /// `ratatoskr_sites_release_builds`: `cmd.sites.release.build_requested.v1`.
    ReleaseBuilds,
    /// `ratatoskr_sites_note_changes`: `evt.notes.file.changed.v1`.
    NoteChanges,
    /// `ratatoskr_sites_vault_disconnections`: `evt.notes.vault.disconnected.v1`.
    VaultDisconnections,
    /// `ratatoskr_sites_approvals`: `evt.platform.site_approval.changed.v1`.
    Approvals,
}

/// The stream, the name, the filter and the ack wait of one durable, as Edge provisions it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableSpec {
    /// The stream that holds the durable.
    pub stream: String,
    /// The durable name.
    pub durable: String,
    /// The one subject that the durable delivers.
    pub filter: String,
    /// How long the server waits for an acknowledgement.
    pub ack_wait: Duration,
}

impl DurableSpec {
    fn of(stream: &str, durable: &str, filter: &str, ack_wait_seconds: u64) -> Self {
        Self {
            stream: stream.to_owned(),
            durable: durable.to_owned(),
            filter: filter.to_owned(),
            ack_wait: Duration::from_secs(ack_wait_seconds),
        }
    }

    /// The specification that the consumer compares the durable with. Edge sets no delivery limit.
    #[must_use]
    pub fn consumer(&self) -> ConsumerSpec {
        ConsumerSpec::new(&self.stream, &self.durable, [&self.filter], self.ack_wait)
            .redelivery(Backoff::fixed(REDELIVERY_DELAY))
    }
}

/// The four durables of the sites service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Durables {
    /// The build commands that Edge publishes.
    pub release_builds: DurableSpec,
    /// The file changes of notes.
    pub note_changes: DurableSpec,
    /// The vault disconnections of notes.
    pub vault_disconnections: DurableSpec,
    /// The site approvals of Platform.
    pub approvals: DurableSpec,
}

impl Durables {
    /// The durables as Edge provisions them (`ratatoskr-platform`, `crates/eventing/src/stream.rs`):
    /// a build waits 300 s for its acknowledgement, a note change 120 s, the others 30 s.
    #[must_use]
    pub fn production() -> Self {
        Self {
            release_builds: DurableSpec::of(
                COMMAND_STREAM,
                "ratatoskr_sites_release_builds",
                "cmd.sites.release.build_requested.v1",
                300,
            ),
            note_changes: DurableSpec::of(
                EVENT_STREAM,
                "ratatoskr_sites_note_changes",
                "evt.notes.file.changed.v1",
                120,
            ),
            vault_disconnections: DurableSpec::of(
                EVENT_STREAM,
                "ratatoskr_sites_vault_disconnections",
                "evt.notes.vault.disconnected.v1",
                30,
            ),
            approvals: DurableSpec::of(
                EVENT_STREAM,
                "ratatoskr_sites_approvals",
                "evt.platform.site_approval.changed.v1",
                30,
            ),
        }
    }

    /// The spec of `durable`.
    #[must_use]
    pub const fn spec(&self, durable: Durable) -> &DurableSpec {
        match durable {
            Durable::ReleaseBuilds => &self.release_builds,
            Durable::NoteChanges => &self.note_changes,
            Durable::VaultDisconnections => &self.vault_disconnections,
            Durable::Approvals => &self.approvals,
        }
    }
}
