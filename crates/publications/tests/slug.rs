//! SITE-025 task 5.12: every page has one stable slug (workspace spec `site-publications`,
//! requirement "Every page has one stable slug"), and the proposed class `sites.slug_invalid`.

use ratatoskr_sites_publications::test_support::revision_of;
use ratatoskr_sites_publications::{IndexedFile, assign_slugs};
use serde_json::{Map, Value, json};

type Outcome = Result<(), Box<dyn std::error::Error>>;

fn note(path: &str, frontmatter: Value) -> Result<IndexedFile, Box<dyn std::error::Error>> {
    let frontmatter: Option<Map<String, Value>> = match frontmatter {
        Value::Object(map) => Some(map),
        _ => None,
    };
    Ok(IndexedFile {
        path: path.to_owned(),
        revision: revision_of(path.as_bytes(), "text/markdown")?,
        frontmatter,
        tags: Vec::new(),
        headings: Vec::new(),
        blocks: Vec::new(),
        links: Vec::new(),
        embeds: Vec::new(),
    })
}

fn slugs_of(files: &[IndexedFile]) -> Result<Vec<(String, String)>, String> {
    let selected: Vec<&IndexedFile> = files.iter().collect();
    assign_slugs(&selected)
        .map(|slugs| {
            slugs
                .into_iter()
                .map(|(slug, path)| (path, slug.as_str().to_owned()))
                .collect()
        })
        .map_err(|error| format!("{}: {}", error.class, error.detail))
}

#[test]
fn slug_from_path_is_lower_case_and_dashed() -> Outcome {
    let files = [
        note("Notes/A B.md", Value::Null)?,
        note("Blog/Café au lait!.md", Value::Null)?,
        note("Daily/2024-01-01.md", Value::Null)?,
    ];
    let mut slugs = slugs_of(&files)?;
    slugs.sort();
    assert_eq!(
        slugs,
        [
            (
                "Blog/Café au lait!.md".to_owned(),
                "blog/caf-au-lait-".to_owned()
            ),
            (
                "Daily/2024-01-01.md".to_owned(),
                "daily/2024-01-01".to_owned()
            ),
            ("Notes/A B.md".to_owned(), "notes/a-b".to_owned()),
        ]
    );
    Ok(())
}

#[test]
fn frontmatter_slug_wins() -> Outcome {
    let files = [note(
        "Notes/Long Title.md",
        json!({ "slug": "handbook/start" }),
    )?];
    assert_eq!(
        slugs_of(&files)?,
        [(
            "Notes/Long Title.md".to_owned(),
            "handbook/start".to_owned()
        )]
    );
    Ok(())
}

#[test]
fn colliding_paths_fail_the_build() -> Outcome {
    let files = [
        note("Notes/A B.md", Value::Null)?,
        note("notes/a-b.md", Value::Null)?,
    ];
    let selected: Vec<&IndexedFile> = files.iter().collect();
    let built = assign_slugs(&selected);
    let error = built.as_ref().err();
    assert_eq!(
        error.map(|error| error.class),
        Some("sites.slug_collision"),
        "two selected files with one slug make no release: {built:?}"
    );
    let detail = error.map_or("", |error| error.detail.as_str());
    assert!(
        detail.contains("Notes/A B.md") && detail.contains("notes/a-b.md"),
        "the operation detail names both files: {detail}"
    );
    Ok(())
}

#[test]
fn frontmatter_slug_outside_the_grammar_fails() -> Outcome {
    let files = [note("Notes/Bad.md", json!({ "slug": "Not A Slug" }))?];
    let selected: Vec<&IndexedFile> = files.iter().collect();
    let built = assign_slugs(&selected);
    let error = built.as_ref().err();
    assert_eq!(
        error.map(|error| error.class),
        Some("sites.slug_invalid"),
        "a frontmatter slug outside the grammar makes no release: {built:?}"
    );
    assert!(
        error.is_some_and(|error| error.detail.contains("Notes/Bad.md")),
        "the detail names the file: {built:?}"
    );
    Ok(())
}

/// The slug of the one selected note `path`, which has no frontmatter.
fn slug_from(path: &str) -> Result<String, Box<dyn std::error::Error>> {
    let slugs = slugs_of(&[note(path, Value::Null)?])?;
    let (_, slug) = slugs.into_iter().next().ok_or("one slug")?;
    Ok(slug)
}

#[test]
fn cyrillic_path_is_transliterated() -> Outcome {
    for (path, slug) in [
        ("Заметка о сети.md", "zametka-o-seti"),
        (
            "Блог/Объём и щётка (2024).md",
            "blog/obyom-i-shchyotka-2024-",
        ),
        // The whole Russian alphabet, in both cases.
        (
            "абвгдеёжзийклмнопрстуфхцчшщъыьэюя.md",
            "abvgdeyozhziyklmnoprstufkhtschshshchyeyuya",
        ),
        (
            "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ.md",
            "abvgdeyozhziyklmnoprstufkhtschshshchyeyuya",
        ),
        // The letters that Ukrainian and Belarusian add.
        ("ґєіїў ҐЄІЇЎ.md", "gyeiyiu-gyeiyiu"),
        // A sign has no Latin letter, and it does not split a run of other characters.
        ("a ь b.md", "a-b"),
    ] {
        assert_eq!(slug_from(path)?, slug, "{path}");
    }
    Ok(())
}

#[test]
fn composed_and_decomposed_paths_have_one_slug() -> Outcome {
    for (composed, decomposed, slug) in [
        ("Мо\u{439}.md", "Мо\u{438}\u{306}.md", "moy"),
        ("\u{401}ж.md", "\u{415}\u{308}ж.md", "yozh"),
        (
            "\u{457}\u{45e}.md",
            "\u{456}\u{308}\u{443}\u{306}.md",
            "yiu",
        ),
        // A letter without a mapping, too.
        ("caf\u{e9}.md", "cafe\u{301}.md", "caf-"),
    ] {
        assert_eq!(slug_from(composed)?, slug, "{composed}");
        assert_eq!(slug_from(decomposed)?, slug, "{decomposed}");
    }
    Ok(())
}

#[test]
fn ascii_path_keeps_its_slug() -> Outcome {
    for (path, slug) in [
        ("Notes/A  B_c.MD", "notes/a-b-c"),
        ("-x-/y.z.md", "-x-/y-z"),
        ("Daily/!!!.md", "daily/-"),
        ("---.md", "-"),
    ] {
        assert_eq!(slug_from(path)?, slug, "{path}");
    }
    Ok(())
}

#[test]
fn segment_without_a_letter_or_digit_fails() -> Outcome {
    for path in ["日本語.md", "Notes/日本語.md", "日本語/note.md", "Ь.md"] {
        let error = slugs_of(&[note(path, Value::Null)?])
            .err()
            .ok_or_else(|| format!("{path} makes no release"))?;
        assert!(
            error.starts_with("sites.slug_invalid: ")
                && error.contains(path)
                && error.contains("no letter or digit"),
            "the error names the file and the reason: {error}"
        );
    }
    let files = [note("日本語.md", json!({ "slug": "japanese" }))?];
    assert_eq!(
        slugs_of(&files)?,
        [("日本語.md".to_owned(), "japanese".to_owned())],
        "a frontmatter slug needs nothing from the path"
    );
    Ok(())
}

#[test]
fn colliding_transliterations_fail_the_build() -> Outcome {
    let files = [note("Сеть.md", Value::Null)?, note("Set.md", Value::Null)?];
    let error = slugs_of(&files).err().ok_or("two files with one slug")?;
    assert!(
        error.starts_with("sites.slug_collision: ")
            && error.contains("Сеть.md")
            && error.contains("Set.md"),
        "the collision names both files: {error}"
    );
    Ok(())
}
