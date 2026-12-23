# Bundle receipt

What remains in the sites tree, which the gateway reads, when a deploy is refused. The rules of the archive itself are in `docs/specs/site-bundles.md` of `ratatoskr-workspace`.

- An archive may hold its entries in any order. The receipt writes them into a private staging directory, and only a bundle that passed every check becomes visible under the directory of the site.
- When the receipt refuses a bundle, no file of it remains under the directory of the site, whatever came first in the archive.
- An unsafe entry, such as `../../etc/passwd` or a symbolic link, is refused with `sites.bundle.unsafe_path`, also after safe entries were already written.
- Staging that an interrupted process left behind is removed at the next start.

Tests: `crates/deploys/tests/receipt.rs`.
