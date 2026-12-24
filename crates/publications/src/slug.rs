//! The slug of each selected page (workspace spec `site-publications`, requirement "Every page has
//! one stable slug").

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use ratatoskr_sites_contracts::Slug;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization as _;

use crate::error::BuildError;
use crate::index::IndexedFile;

/// The class of two selected files with one slug.
pub const SLUG_COLLISION: &str = "sites.slug_collision";

/// The class of a slug outside the grammar of [`Slug`]. The workspace spec names no class for it;
/// this one is proposed by this repository.
pub const SLUG_INVALID: &str = "sites.slug_invalid";

/// The slug of each file of `selected`, by slug, with the vault path of its file.
///
/// # Errors
///
/// [`BuildError`] with [`SLUG_INVALID`] when a frontmatter `slug` or a derived slug is outside the
/// grammar, and with [`SLUG_COLLISION`] when two files get one slug. The detail names the files.
pub fn assign_slugs(selected: &[&IndexedFile]) -> Result<BTreeMap<Slug, String>, BuildError> {
    let mut slugs: BTreeMap<Slug, String> = BTreeMap::new();
    for file in selected {
        let slug = slug_of(file)?;
        match slugs.entry(slug) {
            Entry::Vacant(vacant) => {
                vacant.insert(file.path.clone());
            }
            Entry::Occupied(occupied) => {
                return Err(BuildError {
                    class: SLUG_COLLISION,
                    detail: format!(
                        "{} and {} have the slug {}",
                        occupied.get(),
                        file.path,
                        occupied.key().as_str()
                    ),
                });
            }
        }
    }
    Ok(slugs)
}

/// The frontmatter `slug` of `file`, or else the slug of its vault path.
fn slug_of(file: &IndexedFile) -> Result<Slug, BuildError> {
    let invalid = || BuildError {
        class: SLUG_INVALID,
        detail: format!("{} has no valid slug", file.path),
    };
    let text = match file.frontmatter_value("slug") {
        Some(Value::String(slug)) => slug.clone(),
        Some(_) => return Err(invalid()),
        None => derived(&file.path).ok_or_else(|| BuildError {
            class: SLUG_INVALID,
            detail: format!(
                "{} has a folder or file name that gives no letter or digit for the slug; \
                 set the frontmatter key slug",
                file.path
            ),
        })?,
    };
    Slug::parse(&text).map_err(|_| invalid())
}

/// `path` without `.md`, in NFC and lower case, with each Cyrillic letter of [`latin`]
/// transliterated and each run of other characters than ASCII letters, digits and `/` replaced by
/// one `-`. `None` when a segment with a non-ASCII character gives no letter or digit; an ASCII
/// segment such as `!!!` stays `-`.
fn derived(path: &str) -> Option<String> {
    let stem = path
        .strip_suffix(".md")
        .or_else(|| path.strip_suffix(".MD"))
        .unwrap_or(path);
    let segments: Option<Vec<String>> = stem.split('/').map(segment_slug).collect();
    Some(segments?.join("/"))
}

fn segment_slug(segment: &str) -> Option<String> {
    // NFC first: `и` with a combining breve is the letter `й`.
    let composed: String = segment.nfc().collect();
    let mut slug = String::with_capacity(segment.len());
    let mut in_run = false;
    for character in composed.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
            in_run = false;
        } else if let Some(letters) = latin(character) {
            slug.push_str(letters);
            // A sign gives nothing, so it does not end a run.
            in_run = in_run && letters.is_empty();
        } else if !in_run {
            slug.push('-');
            in_run = true;
        }
    }
    let readable = segment.is_ascii() || slug.contains(|c: char| c.is_ascii_alphanumeric());
    readable.then_some(slug)
}

/// The Latin letters of a lower-case Cyrillic letter: the Russian alphabet, then the letters that
/// Ukrainian and Belarusian add. One table for every language, so a letter that two languages read
/// differently has its Russian form. A changed entry moves the address of published pages.
fn latin(character: char) -> Option<&'static str> {
    Some(match character {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' | 'ґ' => "g",
        'д' => "d",
        'е' | 'э' => "e",
        'ё' => "yo",
        'ж' => "zh",
        'з' => "z",
        'и' | 'і' => "i",
        'й' | 'ы' => "y",
        'к' => "k",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' | 'ў' => "u",
        'ф' => "f",
        'х' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' => "sh",
        'щ' => "shch",
        'ъ' | 'ь' => "",
        'ю' => "yu",
        'я' => "ya",
        'є' => "ye",
        'ї' => "yi",
        _ => return None,
    })
}
