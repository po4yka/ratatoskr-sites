# Site ownership

Who may read and change a site. The owner and the maintainers of Edge use this file. This service is the only one that decides who owns a site; Edge forwards the user claim and does not repeat the check.

## The owner

- A site belongs to the user in `sites.sites.owner_id`. It is the user claim of the first valid manifest for a site id that nobody has. No route changes it afterwards.
- Two users who submit the same new site id at the same time get one site. The second submission waits for the first and is then refused.

## Routes

- On every route with `{site}` outside `content/`, another user gets the answer of a site that does not exist: 404 `sites.site_not_found`, with the same headers and body. This includes the internal routes, the publications, the drafts and the deploys, and a `site_deployer` device of that user.
- The check runs before the handler and before the body is read. `PUT /v1/sites/{site}/manifest` is the exception, because it can make the site: it reads the body, refuses an invalid manifest with 422 whoever owns the site, and then proves the owner in the transaction that stores the manifest. A refusal changes nothing.
- So a user who submits a valid manifest learns that a site id is taken. Site ids are unique over all users.
- A request without the owner claim gets 401 `sites.request.unauthenticated`, and a peer outside the host gets 403 `sites.request.forbidden` on an internal route. Both come before the owner check.
- For an anonymous reader, Edge reads `GET /internal/sites/{site}/manifest` with the claim of the user who approved the site. That user must be the owner.
- `GET /v1/sites` lists the sites of the caller only, at most 100.
- The routes under `content/` have no user. They follow `sites-delivery.md`.

## Build commands

- A build command whose tenant does not own the site is handled as one for an unknown site. It makes no build and no release, and its operation fails with `sites.site_not_found`.
- The report carries the tenant of the command, because Platform refuses a report with another one.

Tests: `services/sites/tests/site_ownership.rs`. The test of the routes reads the paths from the source of the router, so it covers a new route.
