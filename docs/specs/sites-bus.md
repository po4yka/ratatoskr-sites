# Bus tasks

How the service moves messages between its database and NATS, when it is ready, and how it stops. The operator and the maintainers use this file. The outbox, the relay, the inbox and the consumers are the crate `ratatoskr-service-runtime`; `docs/specs/service-runtime.md` of `ratatoskr-contracts` describes them. The streams, the subjects and the durables are in `docs/specs/fleet-bus-topology.md` of `ratatoskr-workspace`.

## Start

- Without `RATATOSKR__BUS__URL`, no build worker, relay or consumer runs, and events stay in the outbox.
- With it, the build worker starts at once. The service then tries to connect, after 1 second and up to 30 seconds between two attempts, and each attempt reads the nkey seed again. The routes are served during that time.
- The relay and the four consumers start after the first connection. They share it. Later the client connects again by itself with the seed of the first connection, so a new seed needs a restart of the service.
- A database whose `sites` schema is older than these tables does not get them. DEVELOPMENT.md (Schema) says how to make the schema again.

## Outbox

- The outbox takes only the subjects `evt.sites.release.published.v1`, `evt.sites.draft.changed.v1`, `evt.platform.operation.reported.v1` and `evt.platform.notification.raised.v1`.
- NATS must allow the `SITES` identity to publish each of them. A denied message is one that fails, so it holds back everything after it.
- The relay publishes in strict order: a message that fails holds back the later ones. It is tried again after 2 seconds, then after twice as long each time, up to 30 seconds, and never given up. A message above the size limit of the server is `undeliverable_at` at once and holds nothing back.
- `/metrics` gives the number of these messages as the gauge `ratatoskr_sites_outbox_undeliverable`. It is counted in the database at each request, so a restart does not reset it. When the database does not answer, the line is absent.
- The relay deletes a message 7 days after it was published. Waiting and undeliverable messages stay. No table refers to a row of the outbox or the inbox.
- Each message has a random id, so the deletion of its row cannot cause a second message. A later release with the content of an earlier one is a new fact, with or without the earlier row.

Tests: `services/sites/tests/outbox_metrics.rs`, `services/sites/tests/outbox_relay.rs`, `services/sites/tests/messaging_tables.rs`.

## Messages

- The effect of a message and its inbox row commit together. The failed report of a build command for a site that is unknown or belongs to another user is part of that effect.
- A message that fails is delivered again after 5 seconds, without a limit. A message that is no valid envelope of its subject is ended at its first delivery.
- A note change reads the notes index before its transaction. While the index is unavailable, the message is delivered again.
- After an approval change is stored, the service reads the servable site again and writes `site.json`. When that fails, the message is delivered again, and the redelivery repeats only this part.
- An inbox row is deleted 8 days after its message was consumed, one day more than the streams keep a message. Each of the four consumers starts this after a message, at most once an hour while no old row is left.

Tests: `services/sites/tests/build_triggers.rs`, `services/sites/tests/gateway_projection.rs`.

## Readiness

- `GET /health/ready` is 200 only after the start, before the stop signal, with the site verifier, while the database answers and, with a bus, while every bus component is ready.
- The bus components are `bus` (the first connection), `build_worker`, `outbox`, and one for each durable, with its name. The last five exist after the first connection.
- The body of a 503 has one line `<component>: <reason>` for each bus component that is down. Reasons are fixed words, such as `starting`, `disconnected`, `restarting`, `publish_failed` and `message_overdue`. Other causes of a 503 are not named.
- A task that fails or panics starts again after 1 second, then after twice as long each time, up to 30 seconds.

Tests: `services/sites/tests/bus_readiness.rs`, `services/sites/tests/verifier_readiness.rs`.

## Stop

- After SIGTERM or SIGINT the listeners finish their requests within `RATATOSKR__SHUTDOWN__GRACE_SECONDS`. Then each bus task finishes the build or the message that is in process, within the same time again.
- A task that does not finish is aborted, and the process exits with code 1. The work runs again after the next start.
