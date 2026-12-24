# Releases

How a build names its pages and its release, and what a reader of a release can rely on. The rules shared with other repositories are in `docs/specs/site-publications.md` of `ratatoskr-workspace`.

## Slugs

- A page takes the frontmatter `slug` of its note. Without one, the slug comes from the vault path without `.md`: in Unicode NFC, lower-cased, with each Cyrillic letter of the table below transliterated, and then with each run of characters other than ASCII letters, digits and `/` replaced by one `-`. `Заметка о сети.md` gives `zametka-o-seti`.
- One table serves every language: а a, б b, в v, г g, д d, е e, ё yo, ж zh, з z, и i, й y, к k, л l, м m, н n, о o, п p, р r, с s, т t, у u, ф f, х kh, ц ts, ч ch, ш sh, щ shch, ы y, э e, ю yu, я ya; ґ g, є ye, і i, ї yi, ў u. The signs ъ and ь give nothing.
- A composed and a decomposed form of one path give one slug.
- A character that is not in the table, for example `é` or `日`, is part of a run and becomes `-`.
- A folder or file name that has a non-ASCII character and gives no ASCII letter or digit fails the build with `sites.slug_invalid`, and the detail names the file. A name of ASCII characters only, such as `!!!`, still gives `-`.
- A frontmatter `slug` is never transliterated, and with one the path is not read.
- A slug outside the grammar of `Slug`, or a frontmatter `slug` that is not a string, fails the build with `sites.slug_invalid`. The operation detail names the file.
- Two selected files with one slug fail the build with `sites.slug_collision`, and the detail names both.
- A failed build makes no release.

Tests: `crates/publications/tests/slug.rs`, `crates/release/tests/contract_markup.rs`.

## Release id

- The release id is the lower-case hex SHA-256 of the RFC 8785 form of the `sites/release.v1` document. The stored document is exactly those bytes, and the build reports this id.
- A document without an RFC 8785 form fails the build with `sites.page_invalid`.
- A build whose id is already the current one makes no new release. It only writes again which publications the sources, pages, assets and search rows belong to.

Tests: `services/sites/tests/release_build.rs`, `services/sites/tests/release_id_golden.rs`.

## Notifications of the owner

The service raises `platform.notification.raised.v1` for the owner of the site. `docs/specs/telegram-notification-integration.md` of `ratatoskr-workspace` describes the delivery.

- `site_published`: a build command made a new release. The text holds the address of the site, and `operation_ref` names the operation of the command, the first one when several commands share the build. It commits in the transaction of the release.
- A release that no command asked for raises nothing. A command that makes the current release again raises nothing.
- `operation_failed`, without `operation_ref`: the first build failure since the last successful build in which no command took part. The text holds the address and the class of the failure, and no detail, because a detail can name a file of the vault.
- A transient failure counts only when no request of the build is tried again. A build without a publication in force, for example of a withdrawn site, does not count.
- `sites.failing_rebuilds` holds the sites whose failure was raised, so a restart does not raise it again. Each successful build of the site, also one of a command, deletes the row.
- A failed build command raises nothing here. Its operation report reaches Platform.
- A fact and its notification commit together, with one `notification_id`. While the site has no approved hostname, the text holds the site id.

Tests: `services/sites/tests/publication_notifications.rs`.

## Reading one release

- The rows of a release, the pointer to the current release and the outbox row of `evt.sites.release.published.v1` commit in one transaction. A reader sees the previous release or the new one, never a mixture.
- The page route of the Content Delivery API takes no release id. It serves the page of the release that the in-memory set of servable sites names, and the `ETag` of the answer starts with that release id. A page answer never mixes two releases, but after a switch a reader of the previous release document gets the page of the new one.
- `release_read::page` binds a read to a release: it takes the id of the fetched release document and gives the page only while that release is current. After a switch the answer is not found. No route calls it yet.

Tests: `services/sites/tests/release_switch.rs`, `services/sites/tests/delivery.rs`.
