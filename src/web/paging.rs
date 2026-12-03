//! Shared list-page query parsing: page, page size, search, and window.
//! Keeps those values in the URL so refresh and shared links work.

use serde::Deserialize;

/// Default rows per page on Series / Authors / Upcoming / New / Unmatched.
pub const DEFAULT_PER_PAGE: u32 = 50;

/// Allowed page-size choices (and the default).
pub const PER_PAGE_OPTIONS: &[u32] = &[25, 50, 100];

/// Default Upcoming / New date window in days when `window` is omitted.
pub const DEFAULT_WINDOW_DAYS: i64 = 90;

/// Years before this are treated as unknown in SQL date windows/sorts,
/// matching the dashboard's display floor.
pub const MIN_PLAUSIBLE_RELEASE_YEAR: i32 = 1000;

/// Common `?page=&per_page=&q=` fields shared by every paginated list.
///
/// `page` / `per_page` are strings because `serde_urlencoded` cannot decode
/// integers through `#[serde(flatten)]` (it sees `string "2", expected u32`).
/// `PageRequest::from_query` parses and clamps them.
#[derive(Debug, Clone, Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub per_page: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

/// Upcoming / New date window: default 90 days, or the full list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateWindow {
    Days(i64),
    All,
}

impl DateWindow {
    /// Parses `window=all` or `window=<days>`; anything else (including absent)
    /// becomes the default 90-day window.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            Some("all") => Self::All,
            Some(days) => days
                .parse::<i64>()
                .ok()
                .filter(|d| *d > 0)
                .map(Self::Days)
                .unwrap_or(Self::Days(DEFAULT_WINDOW_DAYS)),
            None => Self::Days(DEFAULT_WINDOW_DAYS),
        }
    }

    pub fn is_all(self) -> bool {
        matches!(self, Self::All)
    }

    pub fn as_query_value(self) -> String {
        match self {
            Self::All => "all".to_string(),
            Self::Days(d) => d.to_string(),
        }
    }
}

/// Normalized page controls ready for SQL LIMIT/OFFSET and the pager UI.
#[derive(Debug, Clone)]
pub struct PageRequest {
    pub page: u32,
    pub per_page: u32,
    pub q: String,
}

impl PageRequest {
    /// Builds a request from query-string fields, clamping page size to the
    /// allowed set and forcing page >= 1.
    pub fn from_query(query: &PageQuery) -> Self {
        let page = query
            .page
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(1)
            .max(1);
        let per_page = match query
            .per_page
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(DEFAULT_PER_PAGE)
        {
            25 => 25,
            100 => 100,
            _ => DEFAULT_PER_PAGE,
        };
        Self {
            page,
            per_page,
            q: query.q.clone().unwrap_or_default(),
        }
    }

    /// 0-based OFFSET for SQL.
    pub fn offset(&self) -> i64 {
        i64::from(self.page.saturating_sub(1)) * i64::from(self.per_page)
    }

    pub fn limit(&self) -> i64 {
        i64::from(self.per_page)
    }

    /// `Some("%needle%")` when search is non-empty, with LIKE metacharacters
    /// escaped so a user typing `%` does not widen the match.
    pub fn like_pattern(&self) -> Option<String> {
        let needle = self.q.trim();
        if needle.is_empty() {
            None
        } else {
            Some(format!("%{}%", escape_like(needle)))
        }
    }
}

/// Escapes `\`, `%`, and `_` for use with `LIKE ... ESCAPE '\'`.
fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Pager state rendered by list templates.
#[derive(Debug, Clone)]
pub struct Pager {
    pub page: u32,
    pub per_page: u32,
    pub total: i64,
    pub total_pages: u32,
    pub from: u64,
    pub to: u64,
    pub q: String,
    pub prev_href: String,
    pub next_href: String,
    pub per_page_25_href: String,
    pub per_page_50_href: String,
    pub per_page_100_href: String,
    pub per_page_25_selected: bool,
    pub per_page_50_selected: bool,
    pub per_page_100_selected: bool,
}

impl Pager {
    /// Builds pager links for `path` using `params` as the stable query
    /// string (without `page` / `per_page`, which this fills in).
    pub fn build(path: &str, req: &PageRequest, total: i64, extra: &[(&str, &str)]) -> Self {
        let total_pages = if total <= 0 {
            1
        } else {
            let pages = (total as u64).div_ceil(u64::from(req.per_page));
            u32::try_from(pages).unwrap_or(u32::MAX).max(1)
        };
        let page = req.page.min(total_pages).max(1);
        let from = if total == 0 {
            0
        } else {
            u64::from(page.saturating_sub(1)) * u64::from(req.per_page) + 1
        };
        let to = if total == 0 {
            0
        } else {
            (from + u64::from(req.per_page) - 1).min(total as u64)
        };

        let href = |page: u32, per_page: u32| -> String {
            let mut pairs: Vec<(&str, String)> = Vec::new();
            pairs.push(("page", page.to_string()));
            pairs.push(("per_page", per_page.to_string()));
            if !req.q.trim().is_empty() {
                pairs.push(("q", req.q.trim().to_string()));
            }
            for (k, v) in extra {
                if !v.is_empty() {
                    pairs.push((k, (*v).to_string()));
                }
            }
            let qs = pairs
                .iter()
                .map(|(k, v)| format!("{k}={}", encode_query_component(v)))
                .collect::<Vec<_>>()
                .join("&");
            format!("{path}?{qs}")
        };

        Self {
            page,
            per_page: req.per_page,
            total,
            total_pages,
            from,
            to,
            q: req.q.trim().to_string(),
            prev_href: if page > 1 {
                href(page - 1, req.per_page)
            } else {
                String::new()
            },
            next_href: if page < total_pages {
                href(page + 1, req.per_page)
            } else {
                String::new()
            },
            per_page_25_href: href(1, 25),
            per_page_50_href: href(1, 50),
            per_page_100_href: href(1, 100),
            per_page_25_selected: req.per_page == 25,
            per_page_50_selected: req.per_page == 50,
            per_page_100_selected: req.per_page == 100,
        }
    }
}

/// Percent-encodes a query component (spaces as `%20`).
fn encode_query_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_request_clamps_per_page_and_page() {
        let req = PageRequest::from_query(&PageQuery {
            page: Some("0".into()),
            per_page: Some("99".into()),
            q: Some("  dune  ".into()),
        });
        assert_eq!(req.page, 1);
        assert_eq!(req.per_page, 50);
        assert_eq!(req.q, "  dune  ");
        assert_eq!(req.like_pattern().as_deref(), Some("%dune%"));
        assert_eq!(req.offset(), 0);
    }

    #[test]
    fn like_pattern_escapes_metacharacters() {
        let req = PageRequest::from_query(&PageQuery {
            page: None,
            per_page: Some("25".into()),
            q: Some(r"100%_off\".into()),
        });
        assert_eq!(req.per_page, 25);
        assert_eq!(req.like_pattern().as_deref(), Some(r"%100\%\_off\\%"));
    }

    #[test]
    fn date_window_defaults_to_ninety_days() {
        assert_eq!(DateWindow::parse(None), DateWindow::Days(90));
        assert_eq!(DateWindow::parse(Some("")), DateWindow::Days(90));
        assert_eq!(DateWindow::parse(Some("all")), DateWindow::All);
        assert_eq!(DateWindow::parse(Some("30")), DateWindow::Days(30));
        assert_eq!(DateWindow::parse(Some("nope")), DateWindow::Days(90));
    }

    #[test]
    fn pager_builds_prev_next_and_clamps_page() {
        let req = PageRequest {
            page: 99,
            per_page: 50,
            q: "inn".into(),
        };
        let pager = Pager::build("/upcoming", &req, 120, &[("window", "all")]);
        assert_eq!(pager.page, 3);
        assert_eq!(pager.total_pages, 3);
        assert_eq!(pager.from, 101);
        assert_eq!(pager.to, 120);
        assert!(pager.prev_href.contains("page=2"));
        assert!(pager.prev_href.contains("window=all"));
        assert!(pager.next_href.is_empty());
        assert!(pager.per_page_25_href.contains("per_page=25"));
        assert!(pager.per_page_25_href.contains("page=1"));
    }
}
