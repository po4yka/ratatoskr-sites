# Owner editing

What the service tells Edge and a site owner session about the source notes of a site. The shared rules are in `docs/specs/site-owner-editing.md` of `ratatoskr-workspace`.

## Scope

- A note is in the scope of a site while an active publication of its effective set selects the note in the notes index now. The scope is decided again at each request.
- `GET /internal/sites/{site}/scope?connection_id=&path=` gives the `source_ref` of a note in scope. `GET /internal/sites/{site}/sources/{source_ref}` gives the connection and the path.
- Both answer only a loopback peer; any other gets 403 `sites.request.forbidden`. A note out of scope and an unknown `source_ref` are 404 `sites.page_not_found`. A user who does not own the site gets 404 `sites.site_not_found`.
- A `source_ref` is random and stable for one note of one site. It holds no path.

Tests: `services/sites/tests/scope.rs`.

## Drafts

- `GET /v1/sites/{site}/drafts/sources/{source_ref}` and `GET /v1/sites/{site}/drafts/pages/{slug}` give the current source of a note in scope, with `Cache-Control: no-store`.
- Only a `site_owner` session is served. The anonymous claim and every other session kind get 401 `sites.request.unauthenticated` and no source.

Tests: `services/sites/tests/drafts.rs`, `services/sites/tests/route_classes.rs`.

## Draft change events

- When `evt.notes.file.changed.v1` arrives for a note in the scope of a site, one `evt.sites.draft.changed.v1` for that site is written to the outbox, with the `source_ref` and the revision. This holds in both release modes.
- A change of a note that no publication selects, a deleted note included, writes no event.

Tests: `services/sites/tests/draft_events.rs`.
