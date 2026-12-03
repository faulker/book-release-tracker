//! Collapse Hardcover series books into a primary row plus variants.
//!
//! Applied at sync time (`checker::process_series`) after the language filter
//! so list pages can hide clutter while series detail keeps an expandable
//! group. Rules are intentionally simple and deterministic so they can be
//! tuned later without migration churn.
//!
//! # Collapse rules (inspectable)
//!
//! 1. **Box set / omnibus / multi-book collection** — if [`is_box_set_title`]
//!    says so (substring tokens: "box set", "boxed set", "omnibus", "bundle",
//!    "complete series", "collection", or a trailing `N-M` / `books N-M`
//!    range), the book is a `box_set` variant. It attaches to the nearest
//!    preceding non-box primary by position (else the first non-box book,
//!    else stays a lone primary so an all-omnibus series is not emptied).
//! 2. **Same normalized title** — books whose titles share
//!    [`normalize_collapse_title`] form a group. The primary is the highest
//!    [`primary_score`] (prefer: has ASIN, has a release date, earlier
//!    position, lower Hardcover id). Sibling rows become:
//!    - `translation` when both sides have non-empty language sets that do
//!      not overlap;
//!    - `edition` otherwise (same work, alternate Hardcover book id).
//! 3. Books that match neither rule stay primaries (`primary_of = None`).
//!
//! Language filtering still happens upstream in Hardcover; these rules only
//! collapse what remains after that filter.

use std::collections::HashMap;

use crate::matching::normalize_series_name;
use crate::metadata::RemoteBook;

/// Why a row was collapsed under another Hardcover book in the same series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollapseReason {
    Translation,
    Edition,
    BoxSet,
}

impl CollapseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Translation => "translation",
            Self::Edition => "edition",
            Self::BoxSet => "box_set",
        }
    }

    pub fn parse(raw: Option<&str>) -> Option<Self> {
        match raw? {
            "translation" => Some(Self::Translation),
            "edition" => Some(Self::Edition),
            "box_set" => Some(Self::BoxSet),
            _ => None,
        }
    }
}

/// One remote book after collapse, ready to upsert.
#[derive(Debug, Clone, PartialEq)]
pub struct CollapsedBook {
    pub book: RemoteBook,
    /// When set, this row is a variant of the given Hardcover `source_book_id`.
    pub primary_of: Option<String>,
    pub reason: Option<CollapseReason>,
}

/// Title key used to group alternate editions / leftover translations.
/// Reuses series-name normalization so punctuation and articles do not split
/// groups ("The Guide" vs "Guide").
pub fn normalize_collapse_title(title: &str) -> String {
    normalize_series_name(title)
}

/// True when the title looks like a box set, omnibus, or multi-volume pack.
pub fn is_box_set_title(title: &str) -> bool {
    let nfkc: String = {
        use unicode_normalization::UnicodeNormalization;
        title.nfkc().collect()
    };
    let lower = nfkc.to_lowercase();
    let compact = lower.split_whitespace().collect::<Vec<_>>().join(" ");

    const TOKENS: &[&str] = &[
        "box set",
        "boxset",
        "boxed set",
        "omnibus",
        "bundle",
        "complete series",
    ];
    if TOKENS.iter().any(|t| compact.contains(t)) {
        return true;
    }
    // "collection" alone is common in real titles; require a multi-book hint.
    if compact.contains("collection")
        && (compact.contains("box")
            || compact.contains("omnibus")
            || compact.contains("complete")
            || compact.contains("books"))
    {
        return true;
    }
    looks_like_volume_range(&compact)
}

/// `books 1-3`, `1-3`, `1 – 3` at end of title.
fn looks_like_volume_range(compact: &str) -> bool {
    let bytes = compact.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let after_num = skip_spaces(compact, i);
            let Some(sep_end) = take_dash(compact, after_num) else {
                continue;
            };
            let after_dash = skip_spaces(compact, sep_end);
            let mut j = after_dash;
            if j >= bytes.len() || !bytes[j].is_ascii_digit() {
                continue;
            }
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let rest = compact[j..].trim();
            // Whole-title range, or preceded by "book"/"books".
            let prefix = compact[..start].trim();
            if rest.is_empty()
                && (prefix.is_empty()
                    || prefix.ends_with("book")
                    || prefix.ends_with("books")
                    || prefix.ends_with("vol")
                    || prefix.ends_with("vols")
                    || prefix.ends_with("volume")
                    || prefix.ends_with("volumes"))
            {
                // Avoid treating "2001-2002" years as a volume range: require
                // small-ish numbers typical of series positions.
                let left: u32 = compact[start..i].parse().unwrap_or(999);
                let right_end = compact[after_dash..j].parse().unwrap_or(999);
                if left <= 50 && right_end <= 50 && left < right_end {
                    return true;
                }
            }
            i = start + 1;
        } else {
            i += 1;
        }
    }
    false
}

fn skip_spaces(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn take_dash(s: &str, i: usize) -> Option<usize> {
    let rest = s.get(i..)?;
    if rest.starts_with('-') || rest.starts_with('\u{2013}') || rest.starts_with('\u{2014}') {
        Some(i + rest.chars().next()?.len_utf8())
    } else {
        None
    }
}

/// Collapse a series' remote books into primaries + variants.
pub fn collapse_remote_books(books: &[RemoteBook]) -> Vec<CollapsedBook> {
    if books.is_empty() {
        return Vec::new();
    }

    let mut indexed: Vec<(usize, &RemoteBook)> = books.iter().enumerate().collect();
    indexed.sort_by(|a, b| {
        position_key(a.1.position)
            .partial_cmp(&position_key(b.1.position))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.source_book_id.cmp(&b.1.source_book_id))
    });

    // First pass: title groups among non-box-set books.
    let mut title_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, book) in &indexed {
        if is_box_set_title(&book.title) {
            continue;
        }
        let key = normalize_collapse_title(&book.title);
        if key.is_empty() {
            continue;
        }
        title_groups.entry(key).or_default().push(*idx);
    }

    let mut primary_of: HashMap<usize, (String, CollapseReason)> = HashMap::new();
    let mut primary_idxs: Vec<usize> = Vec::new();

    for idxs in title_groups.values() {
        if idxs.len() == 1 {
            primary_idxs.push(idxs[0]);
            continue;
        }
        let primary_idx = idxs
            .iter()
            .copied()
            .max_by_key(|i| primary_score(&books[*i]))
            .expect("group non-empty");
        primary_idxs.push(primary_idx);
        let primary_id = books[primary_idx].source_book_id.clone();
        for idx in idxs {
            if *idx == primary_idx {
                continue;
            }
            let reason = if languages_are_translations(&books[primary_idx], &books[*idx]) {
                CollapseReason::Translation
            } else {
                CollapseReason::Edition
            };
            primary_of.insert(*idx, (primary_id.clone(), reason));
        }
    }

    // Lone books that never entered a title group (empty normalized title).
    for (idx, book) in books.iter().enumerate() {
        if is_box_set_title(&book.title) {
            continue;
        }
        if primary_of.contains_key(&idx) || primary_idxs.contains(&idx) {
            continue;
        }
        primary_idxs.push(idx);
    }

    primary_idxs.sort_by(|a, b| {
        position_key(books[*a].position)
            .partial_cmp(&position_key(books[*b].position))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| books[*a].source_book_id.cmp(&books[*b].source_book_id))
    });

    // Attach box sets to the nearest preceding primary by position.
    for (idx, book) in books.iter().enumerate() {
        if !is_box_set_title(&book.title) {
            continue;
        }
        if let Some(host) = nearest_primary(book, &primary_idxs, books) {
            primary_of.insert(
                idx,
                (books[host].source_book_id.clone(), CollapseReason::BoxSet),
            );
        } else {
            // Series is only omnibus entries: keep as a listable primary.
            primary_idxs.push(idx);
        }
    }

    books
        .iter()
        .enumerate()
        .map(|(idx, book)| {
            let (primary_of, reason) = match primary_of.get(&idx) {
                Some((id, reason)) => (Some(id.clone()), Some(*reason)),
                None => (None, None),
            };
            CollapsedBook {
                book: book.clone(),
                primary_of,
                reason,
            }
        })
        .collect()
}

fn nearest_primary(book: &RemoteBook, primaries: &[usize], books: &[RemoteBook]) -> Option<usize> {
    let pos = position_key(book.position);
    let mut best: Option<(f64, usize)> = None;
    for &idx in primaries {
        let p = position_key(books[idx].position);
        if p <= pos {
            let distance = pos - p;
            if best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, idx));
            }
        }
    }
    best.map(|(_, idx)| idx)
        .or_else(|| primaries.first().copied())
}

fn languages_are_translations(a: &RemoteBook, b: &RemoteBook) -> bool {
    !a.languages.is_empty()
        && !b.languages.is_empty()
        && a.languages
            .iter()
            .all(|la| b.languages.iter().all(|lb| !la.eq_ignore_ascii_case(lb)))
}

fn primary_score(book: &RemoteBook) -> (u8, u8, i64, i64) {
    let asin = u8::from(book.asin.as_ref().is_some_and(|a| !a.trim().is_empty()));
    let dated = u8::from(book.release_date.is_some());
    let position = book
        .position
        .map(|p| -((p * 1000.0) as i64))
        .unwrap_or(i64::MIN / 4);
    let id = -(book.source_book_id.parse::<i64>().unwrap_or(0));
    (asin, dated, position, id)
}

fn position_key(position: Option<f64>) -> f64 {
    position.unwrap_or(f64::MAX / 4.0)
}

/// Helper for tests: build a remote book with optional languages.
#[cfg(test)]
pub fn remote_book(
    id: &str,
    title: &str,
    position: Option<f64>,
    release_date: Option<chrono::NaiveDate>,
    languages: &[&str],
) -> RemoteBook {
    RemoteBook {
        source_book_id: id.into(),
        title: title.into(),
        position,
        release_date,
        asin: None,
        languages: languages.iter().map(|s| (*s).to_string()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_set_titles_are_detected() {
        assert!(is_box_set_title("The Expanse Box Set"));
        assert!(is_box_set_title("Mistborn Omnibus"));
        assert!(is_box_set_title("Books 1-3"));
        assert!(is_box_set_title("Complete Series Collection"));
        assert!(!is_box_set_title("Leviathan Wakes"));
        assert!(!is_box_set_title("The Collection of Secrets"));
    }

    #[test]
    fn collapses_same_title_editions() {
        let books = vec![
            remote_book("1", "Leviathan Wakes", Some(1.0), None, &["en"]),
            remote_book("2", "Leviathan Wakes", Some(1.0), None, &["en"]),
        ];
        let collapsed = collapse_remote_books(&books);
        let primaries: Vec<_> = collapsed
            .iter()
            .filter(|c| c.primary_of.is_none())
            .collect();
        let variants: Vec<_> = collapsed
            .iter()
            .filter(|c| c.primary_of.is_some())
            .collect();
        assert_eq!(primaries.len(), 1);
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].reason, Some(CollapseReason::Edition));
        assert_eq!(
            variants[0].primary_of.as_deref(),
            Some(primaries[0].book.source_book_id.as_str())
        );
    }

    #[test]
    fn collapses_translations_when_languages_differ() {
        let books = vec![
            remote_book("1", "Dune", Some(1.0), None, &["en"]),
            remote_book("2", "Dune", Some(1.0), None, &["de"]),
        ];
        let collapsed = collapse_remote_books(&books);
        let variant = collapsed
            .iter()
            .find(|c| c.primary_of.is_some())
            .expect("variant");
        assert_eq!(variant.reason, Some(CollapseReason::Translation));
    }

    #[test]
    fn box_set_attaches_to_prior_primary() {
        let books = vec![
            remote_book("1", "Book One", Some(1.0), None, &["en"]),
            remote_book("2", "Book Two", Some(2.0), None, &["en"]),
            remote_book("9", "Books 1-2 Box Set", Some(2.5), None, &["en"]),
        ];
        let collapsed = collapse_remote_books(&books);
        let box_set = collapsed
            .iter()
            .find(|c| c.book.source_book_id == "9")
            .expect("box set");
        assert_eq!(box_set.reason, Some(CollapseReason::BoxSet));
        assert_eq!(box_set.primary_of.as_deref(), Some("2"));
    }

    #[test]
    fn prefers_asin_and_date_when_picking_primary() {
        let mut a = remote_book("10", "Title", Some(1.0), None, &["en"]);
        let mut b = remote_book(
            "11",
            "Title",
            Some(1.0),
            Some(chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap()),
            &["en"],
        );
        b.asin = Some("B00TEST".into());
        a.asin = None;
        let collapsed = collapse_remote_books(&[a, b]);
        let primary = collapsed
            .iter()
            .find(|c| c.primary_of.is_none())
            .expect("primary");
        assert_eq!(primary.book.source_book_id, "11");
    }
}
