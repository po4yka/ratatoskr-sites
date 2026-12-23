//! An asset size comes from the notes index as any `u64`, and the release id is computed before the
//! asset bytes are read. A size above 2^53 - 1 has no exact RFC 8785 number, so the build must
//! refuse it: a rounded size would give a release id for a document that nobody asked for.

use ratatoskr_identifiers::{DigestHex, MediaType};
use ratatoskr_sites::release_build::canonical_release;
use ratatoskr_sites_contracts::{MAX_ASSET_SIZE_BYTES, Release, ReleaseAsset, SiteId};

type Outcome = Result<(), Box<dyn std::error::Error>>;

fn release_with_asset_of(size_bytes: u64) -> Result<Release, Box<dyn std::error::Error>> {
    Ok(Release {
        site_id: SiteId::parse("golden-site")?,
        publication_ids: Vec::new(),
        pages: Vec::new(),
        assets: vec![ReleaseAsset {
            sha256: DigestHex::parse(&"0".repeat(64))?,
            media_type: MediaType::parse("image/png")?,
            size_bytes,
        }],
        navigation: Vec::new(),
    })
}

#[test]
fn an_asset_size_that_a_double_cannot_hold_is_refused() -> Outcome {
    for size_bytes in [MAX_ASSET_SIZE_BYTES + 2, u64::MAX] {
        let refused = canonical_release(&release_with_asset_of(size_bytes)?);

        assert_eq!(
            refused.err().map(|error| error.class),
            Some("sites.page_invalid"),
            "size {size_bytes}"
        );
    }
    Ok(())
}

#[test]
fn the_largest_asset_size_is_written_exactly() -> Outcome {
    let (document, _) = canonical_release(&release_with_asset_of(MAX_ASSET_SIZE_BYTES)?)?;

    assert!(String::from_utf8(document)?.contains(r#""size_bytes":9007199254740991}"#));
    Ok(())
}
