//! A site belongs to `sites.sites.owner_id`. Every route of a site outside `content/`, and every
//! build command, treats another user as if the site did not exist.

mod support;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode};
use ratatoskr_sites::consumer::Durable;
use serde_json::{Value, json};
use support::bus::{TestBus, TestManifest, build_command};
use support::http::{Answer, call, call_from, owner, submit};
use support::{Failure, Fixture, SITE, request};
use uuid::Uuid;

type Outcome = Result<(), Failure>;

/// A site id that never existed, as long as [`SITE`].
const UNKNOWN: &str = "site-x";

/// The source of the router. The walk below reads its paths, so that a new route is in the test
/// without a change of the test.
const ROUTER: &str = include_str!("../src/api.rs");

const METHODS: [Method; 5] = [
    Method::GET,
    Method::PUT,
    Method::POST,
    Method::DELETE,
    Method::PATCH,
];

/// The paths of the router that name a site outside `content/`.
fn site_routes() -> Vec<&'static str> {
    ROUTER
        .split('"')
        .filter(|text| text.starts_with('/') && !text.contains(char::is_whitespace))
        .filter(|path| path.contains("{site}"))
        .filter(|path| !path.contains("/content/"))
        .collect()
}

/// `route` for `site`, with a value for each other parameter.
fn path_of(route: &str, site: &str) -> String {
    let path = route
        .replace("{site}", site)
        .replace("{publication}", "pub-r")
        .replace("{source_ref}", "src_7Hq2kV9xR4mT1wZp")
        .replace("{*slug}", "home")
        .replace("{commit}", "3f6c2a9e8b1d4c7f0a5e2b9d6c3f8a1e4b7d0c2f");
    assert!(!path.contains('{'), "{route}: a parameter has no value");
    path
}

/// A valid manifest of `site`.
fn manifest_of(site: &str) -> Vec<u8> {
    String::from_utf8_lossy(
        &TestManifest::of("s.example.test", &["pub-r"], &["pages.read"]).bytes(),
    )
    .replace(SITE, site)
    .into_bytes()
}

/// The claims of the three session kinds that Edge mints for `user`: a browser, a site owner
/// session, and a deploy device paired for `site`.
fn sessions(
    method: &Method,
    route: &str,
    site: &str,
    user: Uuid,
) -> Result<Vec<Request<Body>>, Failure> {
    let claims: [&[(&'static str, &str)]; 3] = [
        &[("x-ratatoskr-session-kind", "browser")],
        &[("x-ratatoskr-session-kind", "site_owner")],
        &[
            ("x-ratatoskr-session-kind", "device"),
            ("x-ratatoskr-device-kind", "site_deployer"),
            ("x-ratatoskr-site-id", site),
        ],
    ];
    claims
        .into_iter()
        .map(|claims| {
            let mut request = owner(
                method.clone(),
                &path_of(route, site),
                user,
                manifest_of(site),
            )?;
            for (name, value) in claims {
                request
                    .headers_mut()
                    .insert(HeaderName::from_static(name), HeaderValue::from_str(value)?);
            }
            Ok(request)
        })
        .collect()
}

/// The answer to `request`, when there is one to send.
async fn answer_to(
    api: &Router,
    request: Option<Request<Body>>,
) -> Result<Option<Answer>, Failure> {
    match request {
        Some(request) => call(api, request).await.map(Some),
        None => Ok(None),
    }
}

/// What is wrong with the answer `foreign` to a stranger, where `unknown` is the answer for a site
/// that does not exist.
fn difference(foreign: &Answer, unknown: Option<&Answer>) -> Option<String> {
    let refused = foreign.status == StatusCode::NOT_FOUND
        && foreign.code().as_deref() == Some("sites.site_not_found");
    if !refused && foreign.status != StatusCode::METHOD_NOT_ALLOWED {
        return Some(foreign.status.to_string());
    }
    let same = unknown.is_none_or(|unknown| {
        (foreign.status, &foreign.headers, &foreign.body)
            == (unknown.status, &unknown.headers, &unknown.body)
    });
    (!same).then(|| "differs from an unknown site".to_owned())
}

/// Everything that a foreign request could change.
async fn state_of(fixture: &Fixture) -> Result<Value, Failure> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_object( \
         'sites', (select jsonb_agg(s order by site_id) from sites.sites s where site_id = $1), \
         'manifests', (select jsonb_agg(m order by digest) from sites.site_manifests m where site_id = $1), \
         'publications', (select jsonb_agg(p order by publication_id) from sites.publications p where site_id = $1), \
         'builds', (select count(*) from sites.build_requests))",
    )
    .bind(SITE)
    .fetch_one(fixture.database.pool())
    .await?)
}

#[tokio::test]
async fn every_site_route_answers_a_foreign_owner_as_for_an_unknown_site() -> Outcome {
    let fixture = Fixture::new().await?;
    fixture.builder().build(&request(None)).await?;
    let api = fixture.api().await?;
    let before = state_of(&fixture).await?;
    let stranger = Uuid::now_v7();

    let routes = site_routes();
    assert!(routes.len() >= 10, "the walk found the routes: {routes:?}");
    let mut wrong = Vec::new();
    for route in routes {
        let mut answered = 0;
        for method in METHODS {
            let foreign = sessions(&method, route, SITE, stranger)?;
            let unknown = sessions(&method, route, UNKNOWN, stranger)?;
            // A submission for an unknown site makes that site, so its answer is no reference.
            let creates = method == Method::PUT && route == "/v1/sites/{site}/manifest";
            for (foreign, unknown) in foreign.into_iter().zip(unknown) {
                let foreign = call(&api, foreign).await?;
                answered += usize::from(foreign.status != StatusCode::METHOD_NOT_ALLOWED);
                let unknown = answer_to(&api, (!creates).then_some(unknown)).await?;
                wrong.extend(
                    difference(&foreign, unknown.as_ref())
                        .map(|problem| format!("{method} {route}: {problem}")),
                );
            }
        }
        assert!(answered > 0, "{route}: no method was tried");
    }
    assert_eq!(wrong, Vec::<String>::new());
    assert_eq!(state_of(&fixture).await?, before, "nothing changed");
    fixture.cleanup().await
}

/// The owner reaches the handler of every route that refuses a stranger.
#[tokio::test]
async fn every_site_route_knows_the_owner() -> Outcome {
    let fixture = Fixture::new().await?;
    let api = fixture.api().await?;
    for route in site_routes() {
        for request in sessions(&Method::GET, route, SITE, fixture.owner)? {
            let answer = call(&api, request).await?;
            assert_ne!(
                answer.code().as_deref(),
                Some("sites.site_not_found"),
                "{route}"
            );
        }
    }
    fixture.cleanup().await
}

/// The host rule comes first: another peer cannot use the internal routes to learn who owns a site.
#[tokio::test]
async fn a_remote_peer_learns_nothing_from_an_internal_route() -> Outcome {
    let fixture = Fixture::new().await?;
    let api = fixture.api().await?;
    let peer = std::net::SocketAddr::from(([192, 0, 2, 7], 40_000));
    for route in site_routes() {
        if !route.starts_with("/internal/") {
            continue;
        }
        for user in [fixture.owner, Uuid::now_v7()] {
            let asked = owner(Method::GET, &path_of(route, SITE), user, Vec::new())?;
            let answer = call_from(&api, asked, peer).await?;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{route}");
        }
    }
    fixture.cleanup().await
}

#[tokio::test]
async fn a_submission_for_a_foreign_site_changes_nothing() -> Outcome {
    let fixture = Fixture::new().await?;
    let api = fixture.api().await?;
    let before = state_of(&fixture).await?;
    let wider = TestManifest::of("evil.example.test", &["pub-r"], &["pages.read"]);

    let refused = submit(&api, Uuid::now_v7(), &wider).await?;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.code().as_deref(), Some("sites.site_not_found"));
    assert_eq!(state_of(&fixture).await?, before);

    assert_eq!(
        submit(&api, fixture.owner, &wider).await?.status,
        StatusCode::OK
    );
    fixture.cleanup().await
}

/// Another user creates the site while a submission runs: the submission waits for that
/// transaction and is then refused.
#[tokio::test]
async fn a_submission_that_loses_the_creation_is_refused() -> Outcome {
    let fixture = Fixture::new().await?;
    let api = fixture.api().await?;
    let winner = Uuid::now_v7();
    let mut creation = fixture.database.pool().begin().await?;
    sqlx::query("insert into sites.sites (site_id, owner_id, created_at) values ($1, $2, now())")
        .bind("site-new")
        .bind(winner)
        .execute(&mut *creation)
        .await?;

    let asked = owner(
        Method::PUT,
        "/v1/sites/site-new/manifest",
        Uuid::now_v7(),
        manifest_of("site-new"),
    )?;
    let late: tokio::task::JoinHandle<Result<Answer, String>> = {
        let api: Router = api.clone();
        tokio::spawn(async move { call(&api, asked).await.map_err(|error| error.to_string()) })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            // Asked on the connection of the creation: the pool of a test has no third one.
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_locks where locktype = 'transactionid' \
                 and not granted and transactionid = pg_current_xact_id()::xid)",
            )
            .fetch_one(&mut *creation)
            .await?;
            if waiting {
                return Ok::<(), Failure>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "the submission did not wait for the other creation")??;
    creation.commit().await?;

    let late = late.await??;
    assert_eq!(late.code().as_deref(), Some("sites.site_not_found"));
    let (site_owner, manifests): (Uuid, i64) = sqlx::query_as(
        "select owner_id, (select count(*) from sites.site_manifests m \
         where m.site_id = s.site_id) from sites.sites s where site_id = 'site-new'",
    )
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!((site_owner, manifests), (winner, 0));
    fixture.cleanup().await
}

#[tokio::test]
async fn the_list_holds_only_the_sites_of_the_caller() -> Outcome {
    let fixture = Fixture::new().await?;
    let api = fixture.api().await?;
    let stranger = Uuid::now_v7();
    // More foreign sites than the list may hold, all before the site of the owner.
    sqlx::query(
        "insert into sites.sites (site_id, owner_id, created_at) \
         select 'a-' || lpad(n::text, 4, '0'), $1, now() from generate_series(1, 101) n",
    )
    .bind(stranger)
    .execute(fixture.database.pool())
    .await?;

    let listed = call(
        &api,
        owner(Method::GET, "/v1/sites", fixture.owner, Vec::new())?,
    )
    .await?;
    let ids: Vec<Value> = listed
        .json()?
        .get("sites")
        .and_then(Value::as_array)
        .ok_or("a list")?
        .iter()
        .filter_map(|site| site.get("site_id").cloned())
        .collect();
    assert_eq!(ids, [json!(SITE)]);

    let nobody = call(
        &api,
        owner(Method::GET, "/v1/sites", Uuid::now_v7(), Vec::new())?,
    )
    .await?;
    assert_eq!(nobody.json()?, json!({ "sites": [] }));
    fixture.cleanup().await
}

#[tokio::test]
async fn a_command_of_a_foreign_tenant_builds_nothing() -> Outcome {
    let fixture = Fixture::new().await?;
    let bus = TestBus::new().await?;
    let running = fixture.start(&bus, usize::MAX >> 4).await?;
    let (stranger, operation) = (Uuid::now_v7(), Uuid::now_v7());
    bus.publish(
        "cmd.sites.release.build_requested.v1",
        build_command(SITE, stranger, operation)?,
    )
    .await?;
    bus.settled(Durable::ReleaseBuilds).await?;
    // A build of the owner after it: when that one is reported, the worker has taken every request.
    let own = support::bus::requested_build(&fixture, &bus, Uuid::now_v7()).await?;
    assert_eq!(own.get("status"), Some(&json!("succeeded")), "{own}");

    let reports: Vec<Value> = sqlx::query_scalar(
        "select payload from sites.outbox where payload #>> '{payload,operation_id}' = $1",
    )
    .bind(operation.to_string())
    .fetch_all(fixture.database.pool())
    .await?;
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = reports.first().ok_or("one report")?;
    assert_eq!(report.pointer("/payload/status"), Some(&json!("failed")));
    assert_eq!(
        report.pointer("/payload/error/code"),
        Some(&json!("sites.site_not_found"))
    );
    assert_eq!(
        report.get("tenant_id"),
        Some(&json!(format!("user:{stranger}"))),
        "Platform takes a report only from the tenant of the command"
    );
    assert_eq!(running.builds(), 1, "only the command of the owner built");
    running.stop().await?;
    bus.cleanup().await?;
    fixture.cleanup().await
}
