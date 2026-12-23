# Builds and delivery

Which publications and which bytes a build reads, and how the service answers when there is nothing to show. The shared rules are in `site-publications.md`, `site-manifest.md` and `site-content-delivery.md` under `docs/specs/` of `ratatoskr-workspace`.

The effective set of a site is what both the approved manifest and the active manifest name. A publication is in it only while it exists.

## What a build reads

| Requested by | Publications | Files |
|---|---|---|
| a build command | the whole effective set | the notes index |
| a file change | those of the effective set that the current release contains | the notes index for an automatic publication, the current release for a manual one |
| removals only | those of the effective set that the current release contains | the current release, never the notes index |

- So the first release of a publication always comes from a command. A note change of a publication that was never released starts no build.
- A file change requests a build only for an active publication with the release mode `automatic` that the current release contains, and only when the publication selects the file now, or its current release used the file or the previous path of a renamed file.
- Requests that wait together make one build. A command among them makes it a command build.
- A build fails with `sites.publication_suspended` when a publication that it reads is suspended, as after a vault disconnection. The current release does not change.

Tests: `services/sites/tests/build_triggers.rs`, `services/sites/tests/disconnect.rs`.

## Removal

- For a site with a current release, a build request of the origin `removal` is written, in each release mode, when a publication leaves the effective set and when a publication is deleted or changed. It is not written while another removal request waits that no build has taken.
- A removed publication leaves the delivery at once. The build then takes its slugs and titles out of the pages that stay.
- A removal build reads the indexed files that the current release was built from. A note that changed after the release keeps its released text, so the build publishes nothing that the owner did not release.

Tests: `services/sites/tests/removal_build.rs`.

## Sources of a release

- `sites.release_sources` has one row for each note and attachment that the release publishes. A row holds only the part of the indexed file that rendering reads, the publications that published it, and whether the note's `publish` value names the site, with the tags that matched an included tag.
- An attachment is there only by a path that a published note links to or embeds. A copy with the same bytes at another path is not recorded.
- No column holds data of an unselected file, a private path or a field outside this list.

Tests: `services/sites/tests/release_sources.rs`.

## A build from the release only shrinks

- A publication gets only the rows that name it, and its current configuration selects among them. A new excluded folder or a removed included tag drops the notes that it no longer selects.
- A flagged publication keeps its notes: a note stays published when its `publish` value named the site or when it had an included tag.

Tests: `services/sites/tests/removal_build.rs`, `services/sites/tests/release_narrowing.rs`.

## Absence

- A missing site, an unapproved site, a withdrawn site and a capability outside the effective set, for example a search without `search.publication`, give one answer on the delivery routes: 404 `sites.site_not_found` with `Cache-Control: no-store` and the same body. A shared cache must not keep it after the site becomes servable.

Tests: `services/sites/tests/delivery.rs`.

## Internal manifest route

- `GET /internal/sites/{site}/manifest` answers only a peer on a loopback address. Any other peer gets 403 `sites.request.forbidden` and no manifest data.

Tests: `services/sites/tests/manifest_projection.rs`.
