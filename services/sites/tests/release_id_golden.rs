//! The release id is the SHA-256 of the RFC 8785 form of the release document (workspace design
//! D4), so a change of the canonical bytes changes the id of every release. This test pins the
//! bytes and the id of one release document that carries every member type of `sites/release.v1`.
//!
//! The expected bytes and id came from `serde_jcs` 0.2.0, the version before the dependency
//! refresh DEP-032, which serialised the same document in a separate crate. If this test fails
//! after a dependency update, the update changed the release ids: do not edit the expected values
//! to make it pass.

use ratatoskr_identifiers::{DigestHex, MediaType};
use ratatoskr_sites::release_build::canonical_release;
use ratatoskr_sites_contracts::{
    MAX_ASSET_SIZE_BYTES, NavigationEntry, PageTitle, PublicationId, Release, ReleaseAsset,
    ReleasePage, SiteId, Slug,
};

type Outcome = Result<(), Box<dyn std::error::Error>>;

/// The JSON form of the long title: RFC 8785 escapes `"` and `\` and writes every other character
/// of a title as UTF-8, including U+2028 and U+0085.
macro_rules! title_json {
    () => {
        concat!(
            r#"Start \"here\" \\ Q&A <1> na"#,
            "\u{ef}ve \u{2603} \u{1d11e} \u{2028}\u{85}"
        )
    };
}

/// The RFC 8785 form of [`golden_release`], as `serde_jcs` 0.2.0 wrote it.
const EXPECTED_DOCUMENT: &str = concat!(
    r#"{"assets":["#,
    r#"{"media_type":"image/svg+xml","sha256":"0000000000000000000000000000000000000000000000000000000000000000","size_bytes":0},"#,
    r#"{"media_type":"application/pdf","sha256":"1111111111111111111111111111111111111111111111111111111111111111","size_bytes":67108864},"#,
    r#"{"media_type":"image/png","sha256":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff","size_bytes":9007199254740991}],"#,
    r#""navigation":["#,
    r#"{"children":[{"children":[{"children":[],"slug":"notes/a-b","title":"Notes"}],"slug":"handbook/start","title":""#,
    title_json!(),
    r#""}],"title":"Handbook"},"#,
    r#"{"children":[],"slug":"notes/a-b","title":"Notes"}],"#,
    r#""pages":["#,
    r#"{"page_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","slug":"handbook/start","title":""#,
    title_json!(),
    r#""},"#,
    r#"{"page_sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","slug":"notes/a-b","title":"Notes"}],"#,
    r#""publication_ids":["pub-a","pub-b"],"site_id":"golden-site"}"#,
);

/// The SHA-256 of [`EXPECTED_DOCUMENT`], as `shasum -a 256` gave it for the `serde_jcs` 0.2.0
/// output.
const EXPECTED_RELEASE_ID: &str =
    "8b92d355fc4d90070466e880aea4857804ebc4258d4e111a44813e3078bd0ddb";

/// A release that carries every member type of `sites/release.v1`: strings with characters that
/// RFC 8785 escapes and characters that it writes as they are, the integers 0, 64 MiB and 2^53 - 1,
/// a navigation entry with and without a slug, and nested and empty `children`.
fn golden_release() -> Result<Release, Box<dyn std::error::Error>> {
    let digest = |nibble: char| DigestHex::parse(&nibble.to_string().repeat(64));
    let title =
        PageTitle::parse("Start \"here\" \\ Q&A <1> na\u{ef}ve \u{2603} \u{1d11e} \u{2028}\u{85}")?;
    Ok(Release {
        site_id: SiteId::parse("golden-site")?,
        publication_ids: vec![
            PublicationId::parse("pub-a")?,
            PublicationId::parse("pub-b")?,
        ],
        pages: vec![
            ReleasePage {
                slug: Slug::parse("handbook/start")?,
                title: title.clone(),
                page_sha256: digest('a')?,
            },
            ReleasePage {
                slug: Slug::parse("notes/a-b")?,
                title: PageTitle::parse("Notes")?,
                page_sha256: digest('b')?,
            },
        ],
        assets: vec![
            ReleaseAsset {
                sha256: digest('0')?,
                media_type: MediaType::parse("image/svg+xml")?,
                size_bytes: 0,
            },
            ReleaseAsset {
                sha256: digest('1')?,
                media_type: MediaType::parse("application/pdf")?,
                size_bytes: 64 * 1024 * 1024,
            },
            ReleaseAsset {
                sha256: digest('f')?,
                media_type: MediaType::parse("image/png")?,
                size_bytes: MAX_ASSET_SIZE_BYTES,
            },
        ],
        navigation: vec![
            NavigationEntry {
                title: PageTitle::parse("Handbook")?,
                slug: None,
                children: vec![NavigationEntry {
                    title,
                    slug: Some(Slug::parse("handbook/start")?),
                    children: vec![NavigationEntry {
                        title: PageTitle::parse("Notes")?,
                        slug: Some(Slug::parse("notes/a-b")?),
                        children: Vec::new(),
                    }],
                }],
            },
            NavigationEntry {
                title: PageTitle::parse("Notes")?,
                slug: Some(Slug::parse("notes/a-b")?),
                children: Vec::new(),
            },
        ],
    })
}

#[test]
fn the_release_id_of_a_known_document_does_not_change() -> Outcome {
    let release = golden_release()?;
    release.validate()?;

    let (document, release_id) = canonical_release(&release)?;

    assert_eq!(String::from_utf8(document)?, EXPECTED_DOCUMENT);
    assert_eq!(release_id, EXPECTED_RELEASE_ID);
    Ok(())
}

#[test]
fn the_golden_document_is_a_valid_release() -> Outcome {
    let parsed: Release = serde_json::from_str(EXPECTED_DOCUMENT)?;

    assert_eq!(parsed, golden_release()?);
    Ok(())
}
