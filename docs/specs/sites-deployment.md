# Deployment files

What the shipped files under `deploy/` set for the service on the host, and how the service checks the note bytes that it reads there. The operator uses these files.

## Configuration example

`deploy/systemd/sites.conf.example` loads through the service's own configuration loader and sets:

| Key | Value |
|---|---|
| `RATATOSKR__API__LISTEN_ADDRESS` | `127.0.0.1:8100` |
| `RATATOSKR__ADMIN__BIND` | `127.0.0.1:9472` |
| `RATATOSKR__BUS__NKEY_SEED_PATH` | `/etc/ratatoskr/sites.nkey` |
| `RATATOSKR__DATABASE__URL` | `postgres://ratatoskr_sites:CHANGE-ME@127.0.0.1:5432/ratatoskr` |

The inbox prefix of the bus identity is `_INBOX_sites`. `fleet-bus-topology.md` and `postgres-provisioning.md` under `docs/specs/` of `ratatoskr-workspace` hold the shared rules.

Tests: `services/sites/tests/deployment_profile.rs`.

## Database role

- `deploy/postgres/role.sql` creates the role `ratatoskr_sites` without a password and with `nosuperuser nocreatedb nocreaterole noreplication nobypassrls`.
- It grants `connect` and `create` on the database `ratatoskr`, and revokes everything on the schema `public`.

Tests: `services/sites/tests/deploy_files.rs`.

## Read access to note bytes

- `deploy/sysusers.d/ratatoskr-sites.conf` joins the user to the group with the line `m ratatoskr-sites ratatoskr-notes-blobs`. It must not create a user or a group of that name, because `ratatoskr-notes` owns it.
- `SupplementaryGroups=` of `deploy/systemd/ratatoskr-sites.service` names `ratatoskr-notes-blobs` and `ratatoskr`.

Tests: `services/sites/tests/deploy_files.rs`.

## Verification of a note blob

The reader checks the owner, the digest algorithm, the length and a fresh hash of the bytes before it returns them. `docs/specs/blob-references.md` of `ratatoskr-workspace` requires this.

| Problem | Class |
|---|---|
| the owner is not `ratatoskr-notes`; nothing is read | `blob_owner` |
| a digest algorithm other than SHA-256; nothing is read | `blob_algorithm` |
| no file at the path of the digest | `blob_missing` |
| the file is longer or shorter than `length_bytes`, or the reference is above the read limit | `blob_length` |
| the bytes do not hash to the digest | `blob_digest` |
| not a regular file, or not readable | `blob_unreadable` |

- No bytes are returned after a failed check. A build reads at most 64 MiB for one note or attachment.
- In an operation report the class has the prefix `sites.`.

Tests: `services/sites/tests/notes_blob_read.rs`.
