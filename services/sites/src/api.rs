//! The domain API on the loopback listener that Edge forwards `/v1/sites` to (ADR-0017 of
//! `ratatoskr-platform`).
//!
//! Every route reads the claims that Edge mints. Edge removes every reserved header that a client
//! sends, and this listener is reachable only on loopback.

mod delivery;
mod deploys;
mod drafts;
mod fault;
mod manage;
mod publications;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, RawPathParams, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post, put};
use ratatoskr_sites_deploys::DeployStore;
use ratatoskr_sites_persistence::Database;

use crate::scope::NotesAccess;
use crate::servable::Servable;
use crate::sites_blobs::SitesBlobs;
use crate::triggers::Shared;
use fault::Fault;

/// The largest manifest that a submission may carry.
const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// What the domain handlers share.
#[derive(Debug)]
pub struct ApiState {
    database: Database,
    blobs: SitesBlobs,
    servable: Arc<Servable>,
    notes: NotesAccess,
    deploys: DeployStore,
}

impl ApiState {
    /// The state of the routes over `shared`, the sites blob root `blobs`, the notes that the
    /// routes of the site owner session read, `notes`, and the deploy store `deploys`, whose
    /// largest bundle is `max_bundle_bytes`.
    ///
    /// # Errors
    ///
    /// A query error when the state cannot be read.
    pub fn load(
        shared: &Shared,
        blobs: SitesBlobs,
        notes: NotesAccess,
        deploys: (DeployStore, u64),
    ) -> Result<Arc<Self>, sqlx::Error> {
        let (deploys, _max_bundle_bytes) = deploys;
        Ok(Arc::new(Self {
            database: shared.database.clone(),
            blobs,
            servable: Arc::clone(&shared.servable),
            notes,
            deploys,
        }))
    }

    /// The servable sites.
    #[must_use]
    pub fn servable(&self) -> &Servable {
        &self.servable
    }
}

/// The domain router. A path that no route holds is 404 `sites.route_not_found`. Every route
/// outside `content/` needs the owner claim ([`require_owner`]), and every one of a site belongs to
/// [`site_routes`]; every route under `content/` answers `GET` and `HEAD` with the anonymous claim.
pub fn router(state: Arc<ApiState>) -> Router {
    site_routes(&state)
        // These two check the owner in their own query: the list has no `{site}`, and a submission
        // can make the site.
        .route("/v1/sites", get(manage::list_sites))
        .route("/v1/sites/{site}/manifest", put(manage::put_manifest))
        .route_layer(middleware::from_fn(require_owner))
        // The Content Delivery API: Edge's anonymous claim, no owner claim.
        .route("/v1/sites/{site}/content/release", get(delivery::release))
        .route(
            "/v1/sites/{site}/content/pages/{*slug}",
            get(delivery::page),
        )
        .route(
            "/v1/sites/{site}/content/assets/{sha256}",
            get(delivery::asset),
        )
        .route("/v1/sites/{site}/content/search", get(delivery::search))
        .fallback(route_not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(MAX_MANIFEST_BYTES))
        .with_state(state)
}

/// The routes of one site outside `content/`, for its owner only. A route that is added here cannot
/// forget the check ([`require_site_owner`]), and one without a `{site}` answers nobody.
fn site_routes(state: &Arc<ApiState>) -> Router<Arc<ApiState>> {
    Router::new()
        .route("/v1/sites/{site}/manifest", get(manage::get_manifest))
        .route("/v1/sites/{site}/releases", get(manage::list_releases))
        .route("/v1/sites/{site}/publications", get(publications::list))
        .route(
            "/v1/sites/{site}/publications/{publication}",
            get(publications::read)
                .put(publications::write)
                .delete(publications::remove),
        )
        .route("/internal/sites/{site}/manifest", get(manage::get_manifest))
        // The routes of the site owner session (SITE-027): the loopback scope query and the
        // drafts.
        .route(
            "/internal/sites/{site}/sources/{source_ref}",
            get(drafts::internal_source),
        )
        .route("/internal/sites/{site}/scope", get(drafts::internal_scope))
        .route(
            "/v1/sites/{site}/drafts/sources/{source_ref}",
            get(drafts::source),
        )
        .route("/v1/sites/{site}/drafts/pages/{*slug}", get(drafts::page))
        // The deploy routes (SITE-026): the archive streams under a limit of its own.
        .route(
            "/v1/sites/{site}/deploys",
            post(deploys::upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/v1/sites/{site}/deploys/{commit}/activate",
            post(deploys::activate),
        )
        // The layer that is added last runs first.
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(state),
            require_site_owner,
        ))
        .route_layer(middleware::from_fn(require_loopback))
}

/// The second line of ADR-0017: a request with Edge's anonymous claim, or without the owner claim,
/// is 401 `sites.request.unauthenticated` and reaches no handler.
async fn require_owner(request: Request, next: Next) -> Response {
    if manage::owner_of(request.headers()).is_none() {
        return Fault::Unauthenticated.into_response();
    }
    next.run(request).await
}

/// Refuse a peer that is not on a loopback address on every route under `/internal/`, before
/// anything about the site is read.
async fn require_loopback(request: Request, next: Next) -> Response {
    let local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback());
    if request.uri().path().starts_with("/internal/") && !local {
        return Fault::Forbidden.into_response();
    }
    next.run(request).await
}

/// Refuse a user who does not own the site of the route exactly as for a site that does not exist:
/// 404 `sites.site_not_found`, before the handler and the body. This service is the only one that
/// decides this; Edge only forwards the claim.
async fn require_site_owner(
    State(state): State<Arc<ApiState>>,
    parameters: RawPathParams,
    request: Request,
    next: Next,
) -> Response {
    let Some(user) = manage::owner_of(request.headers()) else {
        return Fault::Unauthenticated.into_response();
    };
    let site = parameters
        .iter()
        .find_map(|(name, value)| (name == "site").then_some(value));
    match manage::owns(&state, user, site.unwrap_or_default()).await {
        Ok(true) => next.run(request).await,
        Ok(false) => Fault::SiteNotFound.into_response(),
        Err(fault) => fault.into_response(),
    }
}

async fn route_not_found() -> Fault {
    Fault::RouteNotFound
}

async fn method_not_allowed() -> Fault {
    Fault::MethodNotAllowed
}
