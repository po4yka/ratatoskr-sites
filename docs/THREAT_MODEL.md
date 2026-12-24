# Sites threat model

## Assets

- The content of every connected vault that the service can read: the note bytes in the notes blob
  root and the index that `ratatoskr-notes` serves.
- The notes that a publication does not select. They must never reach a release.
- The releases, their pages, assets and search index in the sites blob root and the `sites` schema.
- The site bundles and the gateway projection in the sites tree.
- The nkey seed `/etc/ratatoskr/sites.nkey`.

## Trust boundaries

| Boundary | Rule |
|---|---|
| Visitor to Edge to Sites | Edge mints an anonymous claim for the `public` route class. Sites serves only the current release of an approved site, and refuses an anonymous claim outside `content/`. |
| Edge to Sites | Sites listens on loopback only and trusts only the claims that Edge mints. |
| Sites to Notes | Sites reads note bytes read-only through the read group `ratatoskr-notes-blobs`, and verifies each `BlobRef` before it uses the bytes. Only Notes writes. Each read of the index of a connection names the owner of the site, and Notes answers for a connection of another user as for a missing one. |
| Platform to Sites | Platform holds the only approval. Sites keeps a projection of the approval event and changes it from no other input. |
| Deployer to Sites | The proof in a deploy request is untrusted. Sites verifies it, derives the artifact reference from the approved repository, and fetches the artifact itself. |
| Visitor to gateway | The gateway serves only a site whose projection is approved and names the host. It removes inbound `x-ratatoskr-*` headers before it forwards to Edge. |

## Threats and controls

| Threat | Control |
|---|---|
| An unselected note leaks into a release | One privacy filter on the parsed tree before every renderer; a canary test over every byte of the release. |
| A link reveals the title or path of an unselected note | A link to an unselected note renders exactly like a link to a missing note. |
| A note carries a script | The HTML body passes a closed element and attribute allowlist. |
| Changed or foreign bytes are read as a note | The owner, the algorithm, the digest, the length and a fresh hash of the bytes are verified before use. |
| A response shows whether a site exists | An unknown, unapproved or withdrawn site takes one code path and gives one answer. |
| A foreign or changed bundle is served | The signature, the repository identity, the fixed workflow revision, the archive manifest and every file pass before the bundle is stored; a different artifact for a stored commit is a conflict. |
| A user reads or changes the site of another user | Every site route outside `content/` checks the user claim against `sites.sites.owner_id` in one layer, a manifest submission in its transaction, and a build command its tenant. A refusal is the answer of an unknown site. |
| A user publishes the vault of another user by its connection id | Every index read takes the owner from `sites.sites.owner_id`, never from a request or an event. A foreign connection gives no release, no note in the scope of a site and no draft event, and a publication cannot be saved with it. |
| A widened manifest takes effect without the owner | The effective set is the approved manifest intersected with the active one. |

## Residual risk

A shared cache can keep withdrawn content for its cache lifetime: 60 seconds for pages and 3600
seconds for assets (workspace spec `site-content-delivery`).
