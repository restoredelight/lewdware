//! Slugs: the identity strings pack names and mode ids share. See `design/identity.md`.
//!
//! A slug is dot-separated segments, each `[a-z0-9]+(-[a-z0-9]+)*`, at most [`MAX_LEN`]
//! characters in all. Lowercase only, so there is no case folding to get wrong, and always safe in
//! a filename.
//!
//! The writers (the pack editor, `lw`, the converter) validate what they store. Readers (the
//! engine, config) go through [`Slug`]'s `Deserialize` or [`Slug::parse`] and treat a failure as a
//! damaged pack or mode.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

pub const MAX_LEN: usize = 64;

/// The first segment kept for the built-in modes (`lewdware.sandbox`, `lewdware.timeline`).
pub const RESERVED_SEGMENT: &str = "lewdware";

/// The longest the author segment of a derived slug gets, so a long author name still leaves
/// room for the title.
const MAX_AUTHOR_LEN: usize = 31;

const SUFFIX_LEN: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Slug(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlugError {
    Empty,
    TooLong,
    /// A segment is empty: a leading, trailing or doubled `.`.
    EmptySegment,
    /// A character other than `a-z`, `0-9`, `-` and `.`.
    InvalidCharacter(char),
    /// A segment starts or ends with `-`, or has two in a row.
    MisplacedHyphen,
}

impl fmt::Display for SlugError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlugError::Empty => write!(f, "can't be empty"),
            SlugError::TooLong => write!(f, "can be at most {MAX_LEN} characters"),
            SlugError::EmptySegment => {
                write!(f, "can't start or end with a dot, or have two in a row")
            }
            SlugError::InvalidCharacter(c) if c.is_ascii_uppercase() => {
                write!(f, "must be lowercase")
            }
            SlugError::InvalidCharacter(c) => {
                write!(f, "can only use a-z, 0-9, hyphens and dots, not {c:?}")
            }
            SlugError::MisplacedHyphen => write!(
                f,
                "can't have a hyphen next to a dot, at either end, or two in a row"
            ),
        }
    }
}

impl std::error::Error for SlugError {}

impl Slug {
    pub fn parse(s: &str) -> Result<Self, SlugError> {
        validate(s)?;
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether it starts with the segment kept for the built-in modes. Writers refuse these
    /// anywhere else; readers accept them, since the built-ins have to be read too.
    pub fn is_reserved(&self) -> bool {
        self.0.split('.').next() == Some(RESERVED_SEGMENT)
    }

    /// The default slug for something with this title and author: `author.title`, or
    /// `title-xxxx` with four random characters when there's no author.
    ///
    /// Called once, when the thing is first saved, and stored: it never follows later edits to the
    /// title or author.
    pub fn derive(author: Option<&str>, title: &str) -> Self {
        derive(author, title, || {
            let bytes = *uuid::Uuid::new_v4().as_bytes();
            base36_suffix(&bytes)
        })
    }

    /// [`Slug::derive`], but the no-author suffix is a hash of `seed` rather than random, so the
    /// same input always gives the same slug. For the converter, which re-converts the same
    /// Edgeware pack into the same name.
    pub fn derive_seeded(author: Option<&str>, title: &str, seed: &[u8]) -> Self {
        derive(author, title, || {
            base36_suffix(blake3::hash(seed).as_bytes())
        })
    }

    /// Whether this is what [`Slug::derive`] gives for `author` and `title`, whatever its
    /// no-author suffix. False once the title or author has changed since it was derived (or it
    /// was set by hand), which is when the editor offers to update it.
    pub fn is_derived_from(&self, author: Option<&str>, title: &str) -> bool {
        let a = derive(author, title, || "0000".to_owned());
        let b = derive(author, title, || "zzzz".to_owned());
        if a == b {
            return *self == a;
        }
        let stem = &a.0[..a.0.len() - SUFFIX_LEN];
        self.0.len() == a.0.len()
            && self.0.starts_with(stem)
            && self.0[stem.len()..]
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    }

    /// The built-in Sandbox mode.
    pub fn sandbox() -> Self {
        Self("lewdware.sandbox".to_owned())
    }

    /// The built-in Timeline mode.
    pub fn timeline() -> Self {
        Self("lewdware.timeline".to_owned())
    }
}

impl fmt::Display for Slug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Slug {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for Slug {
    type Err = SlugError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Slug {
    type Error = SlugError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate(&value)?;
        Ok(Self(value))
    }
}

impl From<Slug> for String {
    fn from(value: Slug) -> Self {
        value.0
    }
}

pub fn validate(s: &str) -> Result<(), SlugError> {
    if s.is_empty() {
        return Err(SlugError::Empty);
    }
    if let Some(c) = s
        .chars()
        .find(|c| !matches!(c, 'a'..='z' | '0'..='9' | '-' | '.'))
    {
        return Err(SlugError::InvalidCharacter(c));
    }
    if s.len() > MAX_LEN {
        return Err(SlugError::TooLong);
    }
    for segment in s.split('.') {
        if segment.is_empty() {
            return Err(SlugError::EmptySegment);
        }
        if segment.starts_with('-') || segment.ends_with('-') || segment.contains("--") {
            return Err(SlugError::MisplacedHyphen);
        }
    }
    Ok(())
}

/// One segment's worth of `s`: ASCII-folded, lowercased, each run of anything else collapsed
/// into `-`, and trimmed. Empty when `s` has no letters or digits at all.
pub fn slugify(s: &str) -> String {
    let folded = deunicode::deunicode(s).to_ascii_lowercase();
    let mut out = String::with_capacity(folded.len());
    let mut pending_hyphen = false;
    for c in folded.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_hyphen && !out.is_empty() {
                out.push('-');
            }
            pending_hyphen = false;
            out.push(c);
        } else {
            pending_hyphen = true;
        }
    }
    out
}

/// `segment` cut to at most `max` characters, without leaving a trailing hyphen.
fn truncate(segment: &str, max: usize) -> &str {
    // ASCII only, so any byte index is a char boundary.
    let cut = &segment[..segment.len().min(max)];
    cut.trim_end_matches('-')
}

fn derive(author: Option<&str>, title: &str, suffix: impl FnOnce() -> String) -> Slug {
    let title = match slugify(title) {
        t if t.is_empty() => "untitled".to_owned(),
        t => t,
    };
    // An author that slugifies to nothing is no author. Nor is one that would claim the
    // reserved segment.
    let author = author
        .map(slugify)
        .filter(|a| !a.is_empty() && a != RESERVED_SEGMENT);

    let slug = match author {
        Some(author) => {
            let author = truncate(&author, MAX_AUTHOR_LEN);
            let title = truncate(&title, MAX_LEN - author.len() - 1);
            format!("{author}.{title}")
        }
        None => {
            let title = truncate(&title, MAX_LEN - SUFFIX_LEN - 1);
            format!("{title}-{}", suffix())
        }
    };
    debug_assert_eq!(validate(&slug), Ok(()), "derived slug {slug:?}");
    Slug(slug)
}

fn base36_suffix(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    (0..SUFFIX_LEN)
        .map(|_| {
            let digit = DIGITS[(n % 36) as usize] as char;
            n /= 36;
            digit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_folds_lowercases_and_collapses() {
        assert_eq!(slugify("Feet Paradise"), "feet-paradise");
        assert_eq!(slugify("  Café — Crème!! "), "cafe-creme");
        assert_eq!(slugify("a.b_c"), "a-b-c");
        assert_eq!(slugify("!!!"), "");
        assert_eq!(slugify("restoredelight"), "restoredelight");
    }

    #[test]
    fn derive_with_an_author_is_author_dot_title() {
        let slug = Slug::derive(Some("RestoreDelight"), "Feet Paradise");
        assert_eq!(slug.as_str(), "restoredelight.feet-paradise");
    }

    #[test]
    fn derive_without_an_author_adds_a_suffix() {
        let slug = Slug::derive(None, "Feet Paradise");
        let (title, suffix) = slug.as_str().rsplit_once('-').unwrap();
        assert_eq!(title, "feet-paradise");
        assert_eq!(suffix.len(), 4);
        assert!(validate(slug.as_str()).is_ok());
    }

    #[test]
    fn a_blank_author_is_no_author() {
        let slug = Slug::derive(Some("  ?? "), "x");
        assert!(slug.as_str().starts_with("x-"));
    }

    #[test]
    fn an_author_called_lewdware_does_not_claim_the_reserved_segment() {
        let slug = Slug::derive(Some("Lewdware"), "Pack");
        assert!(!slug.is_reserved());
    }

    #[test]
    fn a_title_with_nothing_to_slugify_is_untitled() {
        assert_eq!(Slug::derive(Some("a"), "!!!").as_str(), "a.untitled");
    }

    #[test]
    fn seeded_derive_is_deterministic() {
        let a = Slug::derive_seeded(None, "Pack", b"pack.zip");
        let b = Slug::derive_seeded(None, "Pack", b"pack.zip");
        let c = Slug::derive_seeded(None, "Pack", b"other.zip");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn is_derived_from_ignores_only_the_suffix() {
        let with_author = Slug::derive(Some("Me"), "Pack");
        assert!(with_author.is_derived_from(Some("Me"), "Pack"));
        assert!(!with_author.is_derived_from(Some("Me"), "Other pack"));
        assert!(!with_author.is_derived_from(None, "Pack"));

        let without = Slug::derive(None, "Pack");
        assert!(without.is_derived_from(None, "Pack"));
        assert!(Slug::derive(None, "Pack").is_derived_from(None, "Pack"));
        assert!(!without.is_derived_from(Some("Me"), "Pack"));
        assert!(!Slug::parse("pack").unwrap().is_derived_from(None, "Pack"));
    }

    #[test]
    fn long_inputs_are_cut_to_fit() {
        let long = "word ".repeat(40);
        for slug in [Slug::derive(Some(&long), &long), Slug::derive(None, &long)] {
            assert!(slug.as_str().len() <= MAX_LEN, "{slug}");
            assert!(validate(slug.as_str()).is_ok(), "{slug}");
        }
    }

    #[test]
    fn validate_accepts_dotted_hyphenated_slugs() {
        for ok in [
            "a",
            "restoredelight.feet-paradise",
            "a1.b-2.c",
            "lewdware.sandbox",
        ] {
            assert_eq!(validate(ok), Ok(()), "{ok}");
        }
    }

    #[test]
    fn validate_rejects_malformed_slugs() {
        assert_eq!(validate(""), Err(SlugError::Empty));
        assert_eq!(validate("A"), Err(SlugError::InvalidCharacter('A')));
        assert_eq!(validate("a b"), Err(SlugError::InvalidCharacter(' ')));
        assert_eq!(validate(".a"), Err(SlugError::EmptySegment));
        assert_eq!(validate("a..b"), Err(SlugError::EmptySegment));
        assert_eq!(validate("a."), Err(SlugError::EmptySegment));
        assert_eq!(validate("-a"), Err(SlugError::MisplacedHyphen));
        assert_eq!(validate("a-.b"), Err(SlugError::MisplacedHyphen));
        assert_eq!(validate("a--b"), Err(SlugError::MisplacedHyphen));
        assert_eq!(validate(&"a".repeat(65)), Err(SlugError::TooLong));
    }

    #[test]
    fn reserved_is_the_first_segment_only() {
        assert!(Slug::sandbox().is_reserved());
        assert!(Slug::parse("lewdware").unwrap().is_reserved());
        assert!(!Slug::parse("lewdware-fan.pack").unwrap().is_reserved());
        assert!(!Slug::parse("me.lewdware").unwrap().is_reserved());
    }

    #[test]
    fn deserializing_validates() {
        assert!(serde_json::from_str::<Slug>("\"ok.slug\"").is_ok());
        assert!(serde_json::from_str::<Slug>("\"Not OK\"").is_err());
    }
}
