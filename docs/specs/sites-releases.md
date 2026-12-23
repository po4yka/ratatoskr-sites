# Releases

How a build names its pages and its release, and what a reader of a release can rely on. The rules shared with other repositories are in `docs/specs/site-publications.md` of `ratatoskr-workspace`.

## Slugs

- A page takes the frontmatter `slug` of its note. Without one, the slug is the vault path without `.md`, lower-cased, with each run of characters other than ASCII letters, digits and `/` replaced by one `-`.
- A slug outside the grammar of `Slug`, or a frontmatter `slug` that is not a string, fails the build with `sites.slug_invalid`. The operation detail names the file.
- Two selected files with one slug fail the build with `sites.slug_collision`, and the detail names both.
- A failed build makes no release.

Tests: `crates/publications/tests/slug.rs`.

## Release id

- The release id is the lower-case hex SHA-256 of the RFC 8785 form of the `sites/release.v1` document. The stored document is exactly those bytes, and the build reports this id.
- A document without an RFC 8785 form fails the build with `sites.page_invalid`.
- A build whose id is already the current one makes no new release. It only writes again which publications the sources, pages, assets and search rows belong to.

Tests: `services/sites/tests/release_build.rs`, `services/sites/tests/release_id_golden.rs`.

## Reading one release

- The rows of a release, the pointer to the current release and the outbox row of `evt.sites.release.published.v1` commit in one transaction. A reader sees the previous release or the new one, never a mixture.
- The page route of the Content Delivery API takes no release id. It serves the page of the release that the in-memory set of servable sites names, and the `ETag` of the answer starts with that release id. A page answer never mixes two releases, but after a switch a reader of the previous release document gets the page of the new one.
- `release_read::page` binds a read to a release: it takes the id of the fetched release document and gives the page only while that release is current. After a switch the answer is not found. No route calls it yet.

Tests: `services/sites/tests/release_switch.rs`, `services/sites/tests/delivery.rs`.
