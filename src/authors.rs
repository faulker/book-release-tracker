//! Conservative author identity for dashboard lists and watches.
//!
//! Audiobookshelf often stores the same person under slightly different
//! strings ("J.K. Rowling", "J. K. Rowling", "JK Rowling"). Watches and the
//! Authors page key off [`normalize_author_key`] so those forms share one
//! row. The rule is intentionally narrow: punctuation and spacing only. It
//! does **not** merge distinct people who merely share a surname or an
//! initial ("John Smith" vs "Jonathan Smith").

use unicode_normalization::UnicodeNormalization;

/// Deterministic author identity key: Unicode NFKC, lowercased, periods and
/// commas removed, other punctuation turned into spaces, whitespace
/// collapsed, then single-letter tokens squeezed together so "J. K." and
/// "J.K." and "JK" match. Equal keys mean "clearly the same spelling
/// variant", not a fuzzy name match.
pub fn normalize_author_key(name: &str) -> String {
    let nfkc: String = name.nfkc().collect();
    let lower = nfkc.to_lowercase();
    let mut cleaned = String::with_capacity(lower.len());
    for ch in lower.chars() {
        match ch {
            '.' | ',' | '\'' | '\u{2019}' => {}
            c if c.is_alphanumeric() || c.is_whitespace() => cleaned.push(c),
            _ => cleaned.push(' '),
        }
    }
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut initials = String::new();
    for word in words {
        if word.chars().count() == 1 {
            initials.push_str(word);
            continue;
        }
        if !initials.is_empty() {
            out.push(std::mem::take(&mut initials));
        }
        out.push(word.to_string());
    }
    if !initials.is_empty() {
        out.push(initials);
    }
    out.join(" ")
}

/// Prefer the longer display form when two variants collide (keeps initials'
/// punctuation when present: "J. K. Rowling" over "JK Rowling").
pub fn prefer_display_name(current: &str, candidate: &str) -> String {
    let current_t = current.trim();
    let candidate_t = candidate.trim();
    if candidate_t.chars().count() > current_t.chars().count() {
        candidate_t.to_string()
    } else {
        current_t.to_string()
    }
}

/// Splits ABS's comma-joined author string into individual names.
pub fn split_author_names(joined: &str) -> Vec<String> {
    joined
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punctuation_and_spacing_variants_share_a_key() {
        let a = normalize_author_key("J.K. Rowling");
        let b = normalize_author_key("J. K. Rowling");
        let c = normalize_author_key("JK Rowling");
        let d = normalize_author_key("  jk   rowling ");
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, d);
        assert_eq!(a, "jk rowling");
    }

    #[test]
    fn does_not_merge_distinct_names() {
        assert_ne!(
            normalize_author_key("John Smith"),
            normalize_author_key("Jonathan Smith")
        );
        assert_ne!(
            normalize_author_key("Pat Rothfuss"),
            normalize_author_key("Patrick Rothfuss")
        );
    }

    #[test]
    fn prefer_display_keeps_longer_form() {
        assert_eq!(
            prefer_display_name("JK Rowling", "J. K. Rowling"),
            "J. K. Rowling"
        );
    }
}
