//! One handler per dashboard page, plus the override and run-now form posts.
//! Handlers pre-format everything into plain-string view rows so the askama
//! templates stay logic-free.

use std::collections::{HashMap, HashSet};

use askama::Template;
use askama_web::WebTemplate;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Datelike, Local, NaiveDate, Utc};
use serde::Deserialize;

use crate::checker::{self, ScanMode};
use crate::config;
use crate::db::models::{CheckRunStatus, KnownRelease, MatchStatus, ReleaseStatus};
use crate::db::queries::{self, QueryError};
use crate::matching::normalize_series_name;

use super::AppState;
use super::paging::{DateWindow, PageQuery, PageRequest, Pager};

/// How many check runs the status page shows.
const RUN_HISTORY_LIMIT: i64 = 20;

/// Flash token appended to `/` when a run-now press finds a check already
/// running or queued.
const FLASH_ALREADY_RUNNING: &str = "check-already-running";

/// Handler-side failure. Everything the dashboard can't render becomes a
/// plain 500 with the cause in the body; there is no partial page state
/// worth preserving.
#[derive(Debug, thiserror::Error)]
pub enum WebError {
    #[error("database error: {0}")]
    Db(#[from] QueryError),
    #[error("config error: {0}")]
    Config(#[from] crate::config::ConfigError),
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        tracing::error!(error = %self, "dashboard request failed");
        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string()).into_response()
    }
}

/// Status page: recent check runs, headline counts, and configured interval.
#[derive(Template, WebTemplate)]
#[template(path = "index.html")]
pub struct IndexTemplate {
    flash: String,
    /// Human-friendly interval phrase, e.g. "every week".
    interval_label: String,
    /// Next scheduled check, or "in progress" / "pending first check".
    next_check_label: String,
    series_count: usize,
    upcoming_count: usize,
    new_count: usize,
    watched_count: usize,
    unmatched_count: usize,
    overridden_count: usize,
    runs: Vec<RunRow>,
}

/// One `check_runs` row, pre-formatted for the status table.
struct RunRow {
    status: &'static str,
    started_at: String,
    finished_at: String,
    series_checked: i64,
    events_found: i64,
    errors: String,
}

/// Optional `?flash=` token on the status page (set by `POST /check`).
#[derive(Debug, Deserialize)]
pub struct IndexQuery {
    flash: Option<String>,
}

/// `GET /status`: check-run history plus upcoming/new/unmatched counts.
pub async fn index(
    State(state): State<AppState>,
    Query(query): Query<IndexQuery>,
) -> Result<IndexTemplate, WebError> {
    let runs = queries::recent_check_runs(&state.pool, RUN_HISTORY_LIMIT).await?;
    let series_count = queries::list_series(&state.pool)
        .await?
        .iter()
        .filter(|series| series.archived_at.is_none())
        .count();
    let upcoming_count = queries::list_upcoming_releases(&state.pool).await?.len();
    let new_count = queries::list_new_releases(&state.pool).await?.len();
    let watched_count = queries::watched_release_ids(&state.pool).await?.len();
    // Match the Unmatched page: it lists both unmatched and hand-overridden.
    let unmatched_count = queries::get_series_by_match_status(&state.pool, MatchStatus::Unmatched)
        .await?
        .len();
    let overridden_count =
        queries::get_series_by_match_status(&state.pool, MatchStatus::Overridden)
            .await?
            .len();

    let flash = match query.flash.as_deref() {
        Some(FLASH_ALREADY_RUNNING) => "A check is already running or queued.".to_string(),
        _ => String::new(),
    };

    let (interval, timezone) = {
        let live = state.live.read().await;
        (live.interval, live.timezone.clone())
    };
    let next_check_label = next_check_label(&runs, interval, &timezone);

    Ok(IndexTemplate {
        flash,
        interval_label: fmt_interval_days(interval.as_secs() / 86_400),
        next_check_label,
        series_count,
        upcoming_count,
        new_count,
        watched_count,
        unmatched_count,
        overridden_count,
        runs: runs
            .iter()
            .map(|run| RunRow {
                status: run_status_label(run.status),
                started_at: fmt_time(&run.started_at, &timezone),
                finished_at: run
                    .finished_at
                    .as_ref()
                    .map(|time| fmt_time(time, &timezone))
                    .unwrap_or_default(),
                series_checked: run.series_checked,
                events_found: run.events_found,
                errors: fmt_errors(run.errors.as_deref()),
            })
            .collect(),
    })
}

/// Upcoming or new releases, pre-formatted for the shared table layout.
/// `id`/`watched` feed the upcoming page's watch buttons. The `*_url` fields
/// are empty strings when no link target is known; templates fall back to
/// plain text.
struct ReleaseRow {
    id: i64,
    watched: bool,
    series: String,
    /// In-app series detail page (`/series/{id}`).
    series_url: String,
    /// Hardcover series page; empty when the series has no stored slug.
    hardcover_url: String,
    /// Comma-joined author names, feeding the client-side text filter.
    author: String,
    /// One display link per author. `url` is the in-app author page.
    /// Watched authors carry `watched` so the template can star that name.
    authors: Vec<AuthorLink>,
    title: String,
    /// Audible product page for the release; empty when no ASIN is known.
    book_url: String,
    position: String,
    release_date: String,
    when: String,
}

/// One linked author name. `url` is this app's author page. `watched` is
/// true when that name is on the author watch list.
struct AuthorLink {
    name: String,
    url: String,
    watched: bool,
}

/// Upcoming-releases page.
#[derive(Template, WebTemplate)]
#[template(path = "upcoming.html")]
pub struct UpcomingTemplate {
    rows: Vec<ReleaseRow>,
    pager: Pager,
    window_all: bool,
    window_default_href: String,
    window_all_href: String,
    watched_filter: String,
    show_undated: bool,
}

/// Query string for `/upcoming`: paging, search, 90-day/All window, watch
/// filter, and whether to show books without a usable release date.
#[derive(Debug, Deserialize)]
pub struct UpcomingQuery {
    #[serde(flatten)]
    page: PageQuery,
    #[serde(default)]
    window: Option<String>,
    /// `watched`, `unwatched`, or empty for all.
    #[serde(default)]
    watched: Option<String>,
    /// `1` to include undated/bogus-dated books; hidden by default.
    #[serde(default)]
    undated: Option<String>,
}

/// `GET /upcoming`: releases with status `upcoming`, soonest first. Defaults
/// to the next 90 days; `window=all` shows everything. Undated (and bogus)
/// dates are hidden unless `undated=1`, in which case they sort last.
pub async fn upcoming(
    State(state): State<AppState>,
    Query(query): Query<UpcomingQuery>,
) -> Result<UpcomingTemplate, WebError> {
    let req = PageRequest::from_query(&query.page);
    let window = DateWindow::parse(query.window.as_deref());
    let watched = match query.watched.as_deref().map(str::trim) {
        Some("watched") => Some(true),
        Some("unwatched") => Some(false),
        _ => None,
    };
    let watched_filter = match watched {
        Some(true) => "watched",
        Some(false) => "unwatched",
        None => "",
    }
    .to_string();
    let show_undated = query
        .undated
        .as_deref()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "on"));
    let undated_value = if show_undated { "1" } else { "" };
    let today = Utc::now().date_naive();
    let (releases, total) = queries::list_upcoming_releases_page(
        &state.pool,
        req.like_pattern().as_deref(),
        window.is_all(),
        Some(super::paging::DEFAULT_WINDOW_DAYS),
        watched,
        show_undated,
        req.limit(),
        req.offset(),
        today,
    )
    .await?;
    let rows = release_rows(&state.pool, &releases).await?;
    let window_value = window.as_query_value();
    let extra = [
        ("window", window_value.as_str()),
        ("watched", watched_filter.as_str()),
        ("undated", undated_value),
    ];
    let pager = Pager::build("/upcoming", &req, total, &extra);
    Ok(UpcomingTemplate {
        rows,
        pager,
        window_all: window.is_all(),
        window_default_href: list_href(
            "/upcoming",
            &req,
            &[
                ("window", "90"),
                ("watched", watched_filter.as_str()),
                ("undated", undated_value),
            ],
        ),
        window_all_href: list_href(
            "/upcoming",
            &req,
            &[
                ("window", "all"),
                ("watched", watched_filter.as_str()),
                ("undated", undated_value),
            ],
        ),
        watched_filter,
        show_undated,
    })
}

/// New-releases page.
#[derive(Template, WebTemplate)]
#[template(path = "new.html")]
pub struct NewTemplate {
    rows: Vec<ReleaseRow>,
    pager: Pager,
    window_all: bool,
    window_default_href: String,
    window_all_href: String,
}

/// Query string for `/new`: paging, search, and 90-day/All window.
#[derive(Debug, Deserialize)]
pub struct NewQuery {
    #[serde(flatten)]
    page: PageQuery,
    #[serde(default)]
    window: Option<String>,
}

/// `GET /new`: releases with status `released`, newest first. Defaults to the
/// last 90 days; undated released books stay in that default window.
pub async fn new_releases(
    State(state): State<AppState>,
    Query(query): Query<NewQuery>,
) -> Result<NewTemplate, WebError> {
    let req = PageRequest::from_query(&query.page);
    let window = DateWindow::parse(query.window.as_deref());
    let today = Utc::now().date_naive();
    let (releases, total) = queries::list_new_releases_page(
        &state.pool,
        req.like_pattern().as_deref(),
        window.is_all(),
        Some(super::paging::DEFAULT_WINDOW_DAYS),
        req.limit(),
        req.offset(),
        today,
    )
    .await?;
    let rows = release_rows(&state.pool, &releases).await?;
    let window_value = window.as_query_value();
    let pager = Pager::build("/new", &req, total, &[("window", window_value.as_str())]);
    Ok(NewTemplate {
        rows,
        pager,
        window_all: window.is_all(),
        window_default_href: list_href("/new", &req, &[("window", "90")]),
        window_all_href: list_href("/new", &req, &[("window", "all")]),
    })
}

/// Builds a list URL that resets to page 1, keeping search and page size.
fn list_href(path: &str, req: &PageRequest, extra: &[(&str, &str)]) -> String {
    Pager::build(
        path,
        &PageRequest {
            page: 1,
            per_page: req.per_page,
            q: req.q.clone(),
        },
        0,
        extra,
    )
    .per_page_50_href
    .replacen("per_page=50", &format!("per_page={}", req.per_page), 1)
}

/// Builds display rows for a list of releases, resolving each `series_id` to
/// its ABS name and owned-book authors via one series scan (the table is
/// small).
async fn release_rows(
    pool: &sqlx::SqlitePool,
    releases: &[KnownRelease],
) -> Result<Vec<ReleaseRow>, WebError> {
    let series_info: HashMap<i64, (String, Option<String>)> = queries::list_series(pool)
        .await?
        .into_iter()
        .map(|series| (series.id, (series.abs_name, series.hardcover_slug)))
        .collect();
    let authors = queries::authors_by_series(pool).await?;
    let watched = queries::watched_release_ids(pool).await?;
    let watched_authors = queries::watched_author_keys(pool).await?;

    let today = Utc::now().date_naive();
    Ok(releases
        .iter()
        .map(|release| {
            let (series, slug) = series_info
                .get(&release.series_id)
                .cloned()
                .unwrap_or_else(|| (format!("series #{}", release.series_id), None));
            ReleaseRow {
                id: release.id,
                watched: watched.contains(&release.id),
                series,
                series_url: local_series_url(release.series_id),
                hardcover_url: hardcover_series_url(slug.as_deref()),
                author: authors
                    .get(&release.series_id)
                    .map(|joined| fmt_authors(joined))
                    .unwrap_or_default(),
                authors: series_author_links(&authors, release.series_id, &watched_authors),
                title: release.title.clone(),
                book_url: book_url(release.asin.as_deref()),
                position: fmt_position(release.position),
                release_date: fmt_release_date(release.release_date),
                when: fmt_when(today, release.release_date),
            }
        })
        .collect())
}

/// In-app series detail page for a known series id.
fn local_series_url(series_id: i64) -> String {
    format!("/series/{series_id}")
}

/// Hardcover series page URL, or empty when no slug is stored.
fn hardcover_series_url(slug: Option<&str>) -> String {
    slug.map(|slug| format!("https://hardcover.app/series/{slug}"))
        .unwrap_or_default()
}

/// Audible product page URL for an ASIN, or empty when none is known.
fn book_url(asin: Option<&str>) -> String {
    asin.map(|asin| format!("https://www.audible.com/pd/{asin}"))
        .unwrap_or_default()
}

/// Splits SQL's comma-joined author list ("A,B") into display links, each
/// pointing at that author's page in this app. A name is starred when its
/// normalized author key is in `watched`.
fn author_links(joined: &str, watched: &HashSet<String>) -> Vec<AuthorLink> {
    joined
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| AuthorLink {
            watched: watched.contains(&crate::authors::normalize_author_key(name)),
            url: author_href(name),
            name: name.to_string(),
        })
        .collect()
}

/// Author links for one series, or an empty list when it has no owned-book
/// authors.
fn series_author_links(
    authors: &HashMap<i64, String>,
    series_id: i64,
    watched: &HashSet<String>,
) -> Vec<AuthorLink> {
    authors
        .get(&series_id)
        .map(|joined| author_links(joined, watched))
        .unwrap_or_default()
}

/// In-app page for one author. The name is percent-encoded so spaces and
/// punctuation survive the path.
fn author_href(name: &str) -> String {
    format!("/authors/{}", percent_encode(name))
}

/// Audible author search, kept on the author page as an outbound link.
fn audible_author_url(name: &str) -> String {
    reqwest::Url::parse_with_params("https://www.audible.com/search", [("searchAuthor", name)])
        .map(|url| url.to_string())
        .unwrap_or_default()
}

/// Percent-encodes a path segment. Unreserved characters stay raw.
fn percent_encode(value: &str) -> String {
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

/// Watchlist page: releases the user asked to be reminded about.
#[derive(Template, WebTemplate)]
#[template(path = "watchlist.html")]
pub struct WatchlistTemplate {
    /// Pending reminders (not yet sent).
    rows: Vec<WatchRow>,
    /// Reminders that have already fired.
    history: Vec<WatchRow>,
}

/// One watched release, pre-formatted for the watchlist table. The signed
/// reminder offset is split into magnitude + direction for the edit form's
/// number input and before/after select.
struct WatchRow {
    id: i64,
    series: String,
    series_url: String,
    hardcover_url: String,
    authors: Vec<AuthorLink>,
    title: String,
    position: String,
    release_date: String,
    when: String,
    /// True when the release has no usable date; the reminder cannot fire yet.
    date_unknown: bool,
    remind_days: i64,
    remind_after: bool,
    reminded: bool,
}

/// `GET /watchlist`: pending watches first, then already-sent history.
pub async fn watchlist(State(state): State<AppState>) -> Result<WatchlistTemplate, WebError> {
    let mut watches = queries::list_watched_releases(&state.pool).await?;
    let authors = queries::authors_by_series(&state.pool).await?;
    let watched_authors = queries::watched_author_keys(&state.pool).await?;

    let today = Utc::now().date_naive();
    let mut rows = Vec::new();
    let mut history = Vec::new();
    // SQL orders by raw dates; re-sort so year-0013-style noise lands last.
    watches.sort_by(|a, b| {
        cmp_date_asc(
            plausible_date(a.release_date),
            plausible_date(b.release_date),
        )
    });
    for watch in watches {
        let date_unknown = plausible_date(watch.release_date).is_none();
        let row = WatchRow {
            id: watch.known_release_id,
            series: watch.series_name,
            series_url: local_series_url(watch.series_id),
            hardcover_url: hardcover_series_url(watch.hardcover_slug.as_deref()),
            authors: series_author_links(&authors, watch.series_id, &watched_authors),
            title: watch.title,
            position: fmt_position(watch.position),
            release_date: fmt_release_date(watch.release_date),
            when: fmt_when(today, watch.release_date),
            date_unknown,
            remind_days: watch.remind_offset_days.abs(),
            remind_after: watch.remind_offset_days > 0,
            reminded: watch.reminder_notified_at.is_some(),
        };
        if row.reminded {
            history.push(row);
        } else {
            rows.push(row);
        }
    }
    Ok(WatchlistTemplate { rows, history })
}

/// Form body for `POST /watch` and `POST /watch/remove`. `back` names the
/// page the button lives on so the redirect returns there.
#[derive(Debug, Deserialize)]
pub struct WatchForm {
    pub release_id: i64,
    /// Days from the release date the reminder should fire (magnitude).
    #[serde(default)]
    pub remind_days: Option<i64>,
    /// "before" (default) or "after" the release date.
    #[serde(default)]
    pub remind_when: Option<String>,
    #[serde(default)]
    pub back: String,
}

/// Only return to pages the watch buttons actually live on; anything else
/// lands on the watchlist.
fn watch_back(back: &str) -> &str {
    match back {
        "/upcoming" | "/new" | "/watchlist" => back,
        _ if is_series_detail_path(back) => back,
        _ => "/watchlist",
    }
}

/// Redirects back to `path` with `?error=` set; `base.html` shows it as a
/// popover on that page instead of navigating to a bare error body.
fn error_redirect(path: &str, message: &str) -> Response {
    let query = reqwest::Url::parse_with_params("http://localhost/", [("error", message)])
        .ok()
        .and_then(|url| url.query().map(str::to_string))
        .unwrap_or_default();
    Redirect::to(&format!("{path}?{query}")).into_response()
}

/// True for `/series/{numeric id}`, the detail pages that host watch and
/// override forms.
fn is_series_detail_path(path: &str) -> bool {
    path.strip_prefix("/series/")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// `POST /watch`: adds a release to the watch list (or updates its reminder
/// window). Rejects unknown release ids, out-of-range windows, and bad
/// directions. The signed offset stored is negative for "before" (default)
/// and positive for "after".
pub async fn add_watch(
    State(state): State<AppState>,
    Form(form): Form<WatchForm>,
) -> Result<Response, WebError> {
    let back = watch_back(&form.back);
    let days = form.remind_days.unwrap_or(1);
    if !(0..=365).contains(&days) {
        return Ok(error_redirect(
            back,
            "Reminder days must be between 0 and 365.",
        ));
    }
    let offset = match form.remind_when.as_deref().unwrap_or("before") {
        "before" => -days,
        "after" => days,
        _ => {
            return Ok(error_redirect(
                back,
                "Reminder must be \"before\" or \"after\" the release.",
            ));
        }
    };
    if queries::get_known_release(&state.pool, form.release_id)
        .await?
        .is_none()
    {
        return Ok(error_redirect(back, "That release no longer exists."));
    }

    queries::add_watch(&state.pool, form.release_id, offset).await?;
    Ok(Redirect::to(back).into_response())
}

/// `POST /watch/remove`: drops a release from the watch list.
pub async fn remove_watch(
    State(state): State<AppState>,
    Form(form): Form<WatchForm>,
) -> Result<Response, WebError> {
    queries::remove_watch(&state.pool, form.release_id).await?;
    Ok(Redirect::to(watch_back(&form.back)).into_response())
}

/// Form body for `POST /new/dismiss`.
#[derive(Debug, Deserialize)]
pub struct DismissForm {
    pub release_id: i64,
    #[serde(default)]
    pub back: String,
}

/// `POST /new/dismiss`: stamps `dismissed_at` so the release stays off `/new`
/// across later syncs. Upserts leave that stamp alone.
pub async fn dismiss_new_release(
    State(state): State<AppState>,
    Form(form): Form<DismissForm>,
) -> Result<Response, WebError> {
    if queries::get_known_release(&state.pool, form.release_id)
        .await?
        .is_none()
    {
        return Ok(error_redirect("/new", "That release no longer exists."));
    }
    queries::dismiss_release(&state.pool, form.release_id).await?;
    Ok(Redirect::to("/new").into_response())
}

/// Authors page: every author Audiobookshelf stored on an owned book.
#[derive(Template, WebTemplate)]
#[template(path = "authors.html")]
pub struct AuthorsTemplate {
    rows: Vec<AuthorRow>,
    pager: Pager,
}

/// One author on the authors page.
struct AuthorRow {
    name: String,
    href: String,
    series_count: i64,
    watched: bool,
}

/// `GET /authors`: distinct owned-book authors, with a watch toggle.
pub async fn authors(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> Result<AuthorsTemplate, WebError> {
    let req = PageRequest::from_query(&query);
    let needle = req.q.trim();
    let (rows, total) = queries::list_authors_page(
        &state.pool,
        (!needle.is_empty()).then_some(needle),
        req.limit(),
        req.offset(),
    )
    .await?;
    let pager = Pager::build("/authors", &req, total, &[]);
    Ok(AuthorsTemplate {
        rows: rows
            .into_iter()
            .map(|row| AuthorRow {
                href: author_href(&row.name),
                series_count: row.series_count,
                watched: row.watched,
                name: row.name,
            })
            .collect(),
        pager,
    })
}

/// One author's tracked books, split into upcoming and current.
#[derive(Template, WebTemplate)]
#[template(path = "author.html")]
pub struct AuthorTemplate {
    name: String,
    href: String,
    audible_url: String,
    watched: bool,
    upcoming: Vec<AuthorBookRow>,
    current: Vec<AuthorBookRow>,
}

/// One book on the author page.
struct AuthorBookRow {
    series: String,
    series_url: String,
    hardcover_url: String,
    title: String,
    book_url: String,
    position: String,
    release_date: String,
    when: String,
    /// The series has at least one release on the watch list.
    series_watched: bool,
    owned: bool,
}

/// `GET /authors/{name}`: current and upcoming books in series that list
/// this author. Books in a series with a watch are highlighted.
pub async fn author_detail(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<AuthorTemplate, WebError> {
    let name = name.trim().to_string();
    let books = queries::author_books(&state.pool, &name).await?;
    let watched = queries::watched_author_keys(&state.pool)
        .await?
        .contains(&crate::authors::normalize_author_key(&name));
    let series_slugs: HashMap<i64, Option<String>> = queries::list_series(&state.pool)
        .await?
        .into_iter()
        .map(|series| (series.id, series.hardcover_slug))
        .collect();
    let today = Utc::now().date_naive();

    let mut upcoming_books = Vec::new();
    let mut current_books = Vec::new();
    for book in books {
        match book.status {
            ReleaseStatus::Upcoming => upcoming_books.push(book),
            ReleaseStatus::Released | ReleaseStatus::Owned => current_books.push(book),
        }
    }
    upcoming_books.sort_by(|a, b| cmp_date_asc(a.release_date, b.release_date));
    current_books.sort_by(|a, b| cmp_date_desc(a.release_date, b.release_date));

    let to_row = |book: crate::db::models::AuthorBook| AuthorBookRow {
        series_url: local_series_url(book.series_id),
        hardcover_url: hardcover_series_url(
            series_slugs
                .get(&book.series_id)
                .and_then(|slug| slug.as_deref()),
        ),
        series: book.series_name,
        book_url: book_url(book.asin.as_deref()),
        position: fmt_position(book.position),
        release_date: fmt_release_date(book.release_date),
        when: fmt_when(today, book.release_date),
        series_watched: book.series_watched,
        owned: book.status == ReleaseStatus::Owned,
        title: book.title,
    };

    Ok(AuthorTemplate {
        href: author_href(&name),
        audible_url: audible_author_url(&name),
        watched,
        upcoming: upcoming_books.into_iter().map(&to_row).collect(),
        current: current_books.into_iter().map(to_row).collect(),
        name,
    })
}

/// Form body for watching or unwatching an author.
#[derive(Debug, Deserialize)]
pub struct AuthorWatchForm {
    pub author: String,
    #[serde(default)]
    pub back: String,
}

/// Only return to the authors list or an author page.
fn author_back(back: &str) -> &str {
    if back == "/authors" || is_author_path(back) {
        back
    } else {
        "/authors"
    }
}

/// True for `/authors/{name}` with a single path segment.
fn is_author_path(path: &str) -> bool {
    path.strip_prefix("/authors/")
        .is_some_and(|name| !name.is_empty() && !name.contains('/') && !name.contains(['?', '#']))
}

/// `POST /authors/watch`: flags an author. Blank names are rejected.
pub async fn watch_author(
    State(state): State<AppState>,
    Form(form): Form<AuthorWatchForm>,
) -> Result<Response, WebError> {
    let back = author_back(&form.back);
    let name = form.author.trim();
    if name.is_empty() {
        return Ok(error_redirect(back, "Author name is required."));
    }
    queries::watch_author(&state.pool, name).await?;
    Ok(Redirect::to(back).into_response())
}

/// `POST /authors/unwatch`: clears an author flag. An unknown name is a no-op.
pub async fn unwatch_author(
    State(state): State<AppState>,
    Form(form): Form<AuthorWatchForm>,
) -> Result<Response, WebError> {
    let back = author_back(&form.back);
    queries::unwatch_author(&state.pool, &form.author).await?;
    Ok(Redirect::to(back).into_response())
}

/// Upcoming dates sort soonest first, unknown dates last.
fn cmp_date_asc(a: Option<NaiveDate>, b: Option<NaiveDate>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(a), Some(b)) => a.cmp(&b),
    }
}

/// Released dates sort newest first, unknown dates last.
fn cmp_date_desc(a: Option<NaiveDate>, b: Option<NaiveDate>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(a), Some(b)) => b.cmp(&a),
    }
}

/// Series overview page: every tracked series with its release outlook and
/// ignore/unignore actions.
#[derive(Template, WebTemplate)]
#[template(path = "series.html")]
pub struct SeriesTemplate {
    rows: Vec<SeriesRow>,
    pager: Pager,
    state: String,
    hide_unscheduled: bool,
}

/// Query string for `/series`: paging, search, status filter, scheduled toggle.
#[derive(Debug, Deserialize)]
pub struct SeriesQuery {
    #[serde(flatten)]
    page: PageQuery,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    hide_unscheduled: Option<String>,
}

/// One series on the overview page, pre-formatted. When a next release is
/// scheduled, `next_*` describe it; otherwise `last_release` carries the most
/// recent past release date (the "nothing coming" case the page must always
/// show a last date for, when one is known).
struct SeriesRow {
    id: i64,
    abs_name: String,
    /// Full author list, for the cell tooltip and the text filter.
    authors: String,
    /// One in-app link per author. The cell clips this to one line.
    author_links: Vec<AuthorLink>,
    status: &'static str,
    ignored: bool,
    /// No longer listed in ABS; hidden unless the archived filter is chosen.
    archived: bool,
    /// Hardcover marks the series complete; de-emphasized on the list.
    completed: bool,
    next_title: String,
    next_date: String,
    next_when: String,
    last_release: String,
}

/// `GET /series`: tracked series with authors, next scheduled release, and
/// last release date. Supports search, status filter, and pagination.
pub async fn series(
    State(state): State<AppState>,
    Query(query): Query<SeriesQuery>,
) -> Result<SeriesTemplate, WebError> {
    let today = Utc::now().date_naive();
    let req = PageRequest::from_query(&query.page);
    let state_filter = queries::SeriesStateFilter::parse(query.state.as_deref());
    let hide_unscheduled = query.hide_unscheduled.as_deref().is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
    });
    let (overview, total) = queries::list_series_overview_page(
        &state.pool,
        today,
        req.like_pattern().as_deref(),
        state_filter,
        hide_unscheduled,
        req.limit(),
        req.offset(),
    )
    .await?;
    let watched_authors = queries::watched_author_keys(&state.pool).await?;
    let state_value = state_filter.as_query_value().to_string();
    let hide_value = if hide_unscheduled { "1" } else { "" };
    let pager = Pager::build(
        "/series",
        &req,
        total,
        &[
            ("state", state_value.as_str()),
            ("hide_unscheduled", hide_value),
        ],
    );

    Ok(SeriesTemplate {
        rows: overview
            .into_iter()
            .map(|row| {
                let next_date = plausible_date(row.next_release_date);
                let has_next = next_date.is_some();
                let authors = row.authors.as_deref().map(fmt_authors).unwrap_or_default();
                SeriesRow {
                    id: row.id,
                    authors: authors.clone(),
                    author_links: author_links(&authors, &watched_authors),
                    status: series_status_label(row.match_status, row.archived_at.is_some()),
                    ignored: row.match_status == MatchStatus::Ignored,
                    archived: row.archived_at.is_some(),
                    completed: row.is_completed,
                    next_title: if has_next {
                        row.next_title.unwrap_or_default()
                    } else {
                        String::new()
                    },
                    next_date: next_date.map(|date| date.to_string()).unwrap_or_default(),
                    next_when: fmt_when(today, row.next_release_date),
                    // Only shown when nothing is scheduled; a dash when the
                    // series has no known past release either.
                    last_release: if has_next {
                        String::new()
                    } else {
                        match plausible_date(row.last_release_date) {
                            Some(date) => date.to_string(),
                            None if row.last_release_date.is_some() => "unknown".to_string(),
                            None => "—".to_string(),
                        }
                    },
                    abs_name: row.abs_name,
                }
            })
            .collect(),
        pager,
        state: state_value,
        hide_unscheduled,
    })
}

/// Series detail page: every known book of one series, split into released
/// and upcoming, with watch buttons on upcoming books and a form to change
/// the Hardcover match.
#[derive(Template, WebTemplate)]
#[template(path = "series_detail.html")]
pub struct SeriesDetailTemplate {
    id: i64,
    abs_name: String,
    status: &'static str,
    ignored: bool,
    archived: bool,
    completed: bool,
    /// Hardcover series page; empty when no slug is stored.
    hardcover_url: String,
    /// Currently matched Hardcover id, or the pending override id; prefills
    /// the change-match form.
    hardcover_id: String,
    authors: Vec<AuthorLink>,
    released: Vec<BookRow>,
    upcoming: Vec<BookRow>,
    flash: String,
    /// Pre-built Hardcover search link for this series.
    search_href: String,
    /// Other active series offered as merge targets (id + name).
    merge_targets: Vec<MergeTargetRow>,
}

/// One other series the detail page can merge into this keeper.
struct MergeTargetRow {
    id: i64,
    name: String,
}

/// One primary book on the series detail page, optionally with collapsed
/// variants (translations / editions / box sets) nested underneath.
struct BookRow {
    id: i64,
    title: String,
    /// Audible product page; empty when no ASIN is known.
    book_url: String,
    position: String,
    release_date: String,
    when: String,
    owned: bool,
    watched: bool,
    variants: Vec<VariantRow>,
}

/// A collapsed variant shown under a primary book on series detail.
struct VariantRow {
    title: String,
    position: String,
    release_date: String,
    reason: String,
}

/// Optional `?flash=` on series detail (e.g. after a merge).
#[derive(Debug, Deserialize)]
pub struct SeriesDetailQuery {
    flash: Option<String>,
}

/// `GET /series/{id}`: one series' released and upcoming books. 404 for an
/// unknown id.
pub async fn series_detail(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<SeriesDetailQuery>,
) -> Result<Response, WebError> {
    let Some(series) = queries::get_series(&state.pool, id).await? else {
        return Ok((StatusCode::NOT_FOUND, "no such series").into_response());
    };
    let releases = queries::list_series_releases(&state.pool, id).await?;
    let watched = queries::watched_release_ids(&state.pool).await?;
    let author_map = queries::authors_by_series(&state.pool).await?;
    let watched_authors = queries::watched_author_keys(&state.pool).await?;
    let hardcover_id = match &series.hardcover_series_id {
        Some(id) => id.clone(),
        None => override_id(&state.pool, &series.abs_name).await?,
    };
    let merge_targets: Vec<MergeTargetRow> = queries::list_series(&state.pool)
        .await?
        .into_iter()
        .filter(|s| s.id != id && s.archived_at.is_none())
        .map(|s| MergeTargetRow {
            id: s.id,
            name: s.abs_name,
        })
        .collect();
    let flash = match query.flash.as_deref() {
        Some("merged") => {
            "Series merged. Owned books, releases, and watches were moved onto this keeper."
                .to_string()
        }
        _ => String::new(),
    };

    let today = Utc::now().date_naive();
    let mut upcoming_books = Vec::new();
    let mut released_books = Vec::new();
    for release in releases {
        if release.status == ReleaseStatus::Upcoming {
            upcoming_books.push(release);
        } else {
            released_books.push(release);
        }
    }
    // Upcoming: soonest release first, unknown/bogus dates last (not series
    // position). Released keeps reading order from the query.
    upcoming_books.sort_by(|a, b| {
        cmp_date_asc(
            plausible_date(a.release_date),
            plausible_date(b.release_date),
        )
    });

    let group_rows = |books: Vec<KnownRelease>| -> Vec<BookRow> {
        let mut variants_by_primary: HashMap<String, Vec<KnownRelease>> = HashMap::new();
        let mut primaries = Vec::new();
        for book in books {
            match book.primary_source_book_id.clone() {
                Some(primary_id) => {
                    variants_by_primary
                        .entry(primary_id)
                        .or_default()
                        .push(book);
                }
                None => primaries.push(book),
            }
        }
        primaries
            .into_iter()
            .map(|release| {
                let variants = variants_by_primary
                    .remove(&release.source_book_id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|variant| VariantRow {
                        title: variant.title,
                        position: fmt_position(variant.position),
                        release_date: fmt_release_date(variant.release_date),
                        reason: variant
                            .collapse_reason
                            .unwrap_or_else(|| "variant".to_string())
                            .replace('_', " "),
                    })
                    .collect();
                BookRow {
                    id: release.id,
                    title: release.title,
                    book_url: book_url(release.asin.as_deref()),
                    position: fmt_position(release.position),
                    release_date: fmt_release_date(release.release_date),
                    when: fmt_when(today, release.release_date),
                    owned: release.status == ReleaseStatus::Owned,
                    watched: watched.contains(&release.id),
                    variants,
                }
            })
            .collect()
    };

    Ok(SeriesDetailTemplate {
        id: series.id,
        status: series_status_label(series.match_status, series.archived_at.is_some()),
        ignored: series.match_status == MatchStatus::Ignored,
        archived: series.archived_at.is_some(),
        completed: series.is_completed,
        hardcover_url: hardcover_series_url(series.hardcover_slug.as_deref()),
        hardcover_id,
        authors: series_author_links(&author_map, id, &watched_authors),
        search_href: hardcover_search_href(&series.abs_name, &format!("/series/{id}")),
        abs_name: series.abs_name,
        released: group_rows(released_books),
        upcoming: group_rows(upcoming_books),
        flash,
        merge_targets,
    }
    .into_response())
}

/// The Hardcover id stored in the override for `abs_name`, or empty when
/// there is none.
async fn override_id(pool: &sqlx::SqlitePool, abs_name: &str) -> Result<String, WebError> {
    Ok(
        queries::get_series_override(pool, &normalize_series_name(abs_name))
            .await?
            .and_then(|row| row.hardcover_series_id)
            .unwrap_or_default(),
    )
}

/// Form body for `POST /series/ignore`.
#[derive(Debug, Deserialize)]
pub struct IgnoreForm {
    pub abs_name: String,
    /// "ignore" or "unignore".
    pub action: String,
}

/// `POST /series/ignore`: toggles the ignore override for a series by ABS
/// name. Ignoring stores an ignore override (so it survives re-syncs) and
/// marks matching rows ignored immediately; unignoring clears the override
/// and resets the rows to `unmatched` so the next check re-matches them.
pub async fn set_ignore(
    State(state): State<AppState>,
    Form(form): Form<IgnoreForm>,
) -> Result<Response, WebError> {
    let ignore = match form.action.as_str() {
        "ignore" => true,
        "unignore" => false,
        _ => {
            return Ok(error_redirect(
                "/series",
                "Action must be ignore or unignore.",
            ));
        }
    };

    let normalized = normalize_series_name(&form.abs_name);
    queries::set_series_override(&state.pool, &normalized, None, ignore).await?;

    // Reflect the decision immediately instead of waiting for the next check.
    // Normalization happens in Rust, not SQL, so scan the (small) series
    // table for rows whose normalized name matches the override key.
    let status = if ignore {
        MatchStatus::Ignored
    } else {
        MatchStatus::Unmatched
    };
    for series in queries::list_series(&state.pool).await? {
        if normalize_series_name(&series.abs_name) == normalized {
            queries::set_series_match(&state.pool, series.id, None, None, None, status, None)
                .await?;
        }
    }

    Ok(Redirect::to("/series").into_response())
}

/// Unmatched-series page with one override form per row.
#[derive(Template, WebTemplate)]
#[template(path = "unmatched.html")]
pub struct UnmatchedTemplate {
    rows: Vec<UnmatchedRow>,
    pager: Pager,
}

/// One series awaiting a manual match decision, or one matched by hand
/// (overridden) so a wrong id can be corrected.
struct UnmatchedRow {
    id: i64,
    abs_name: String,
    authors: Vec<AuthorLink>,
    status: &'static str,
    /// Override id already entered for this series; prefills the form.
    hardcover_id: String,
    /// Pre-built `/hardcover/search?...` link with encoded ABS name.
    search_href: String,
}

/// `GET /unmatched`: series the matcher could not resolve, plus series
/// matched by manual override so the id can be changed. Ignored series are
/// hidden here (unignore them from the series page).
pub async fn unmatched(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> Result<UnmatchedTemplate, WebError> {
    let req = PageRequest::from_query(&query);
    let (series, total) = queries::list_unmatched_page(
        &state.pool,
        req.like_pattern().as_deref(),
        req.limit(),
        req.offset(),
    )
    .await?;
    let author_map = queries::authors_by_series(&state.pool).await?;
    let watched_authors = queries::watched_author_keys(&state.pool).await?;

    let mut rows = Vec::with_capacity(series.len());
    for series in series {
        let hardcover_id = match series.hardcover_series_id {
            Some(id) => id,
            None => override_id(&state.pool, &series.abs_name).await?,
        };
        let search_href = hardcover_search_href(&series.abs_name, "/unmatched");
        rows.push(UnmatchedRow {
            id: series.id,
            authors: series_author_links(&author_map, series.id, &watched_authors),
            status: match_status_label(series.match_status),
            abs_name: series.abs_name,
            hardcover_id,
            search_href,
        });
    }
    let pager = Pager::build("/unmatched", &req, total, &[]);
    Ok(UnmatchedTemplate { rows, pager })
}

/// Builds `/hardcover/search?abs_name=...&back=...` with query encoding.
fn hardcover_search_href(abs_name: &str, back: &str) -> String {
    reqwest::Url::parse_with_params(
        "http://localhost/hardcover/search",
        [("abs_name", abs_name), ("back", back)],
    )
    .map(|url| format!("/hardcover/search?{}", url.query().unwrap_or_default()))
    .unwrap_or_else(|_| "/hardcover/search".to_string())
}

/// Form body for `POST /overrides`. `ignore` is a checkbox, so it's absent
/// entirely when unchecked. `hardcover_series_id` takes either a numeric id
/// or a pasted Hardcover series page URL. `back` names the page to return
/// to (the unmatched list or a series detail page).
#[derive(Debug, Deserialize)]
pub struct OverrideForm {
    pub abs_name: String,
    #[serde(default)]
    pub hardcover_series_id: String,
    #[serde(default)]
    pub ignore: Option<String>,
    #[serde(default)]
    pub back: String,
}

/// What the override form's id box holds.
#[derive(Debug, PartialEq, Eq)]
enum SeriesRef<'a> {
    /// A numeric Hardcover series id.
    Id(&'a str),
    /// The slug from a pasted `hardcover.app/series/{slug}` URL.
    Slug(&'a str),
}

/// Parses the override form's id box: digits are an id; anything containing
/// `hardcover.app/series/` is a series page URL whose slug follows (scheme,
/// `www.`, trailing path, query, and fragment are ignored). `None` for
/// anything else.
fn parse_series_ref(input: &str) -> Option<SeriesRef<'_>> {
    let input = input.trim();
    if !input.is_empty() && input.bytes().all(|b| b.is_ascii_digit()) {
        return Some(SeriesRef::Id(input));
    }
    let (_, rest) = input.split_once("hardcover.app/series/")?;
    let slug = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (!slug.is_empty()).then_some(SeriesRef::Slug(slug))
}

/// `POST /overrides`: stores a manual series override keyed by normalized ABS
/// name, resets any series with that name back to `unmatched`, then (for an
/// id override with a metadata source) syncs those series with Hardcover
/// right away and redirects back. A pasted series URL is resolved to its id
/// first, so a bad URL fails here instead of on the next check. Validation
/// and sync failures return to the form's page with an error popover.
pub async fn save_override(
    State(state): State<AppState>,
    Form(form): Form<OverrideForm>,
) -> Result<Response, WebError> {
    let back = if is_series_detail_path(&form.back) {
        form.back.as_str()
    } else {
        "/unmatched"
    };
    let ignore = form.ignore.is_some();
    let input = form.hardcover_series_id.trim();
    if !ignore && input.is_empty() {
        return Ok(error_redirect(
            back,
            "Enter a Hardcover series id or URL, or tick ignore.",
        ));
    }

    // ignore=1 wins in the checker, so don't store a dangling id next to it.
    let stored_id = if ignore {
        None
    } else {
        match parse_series_ref(input) {
            Some(SeriesRef::Id(id)) => Some(id.to_string()),
            Some(SeriesRef::Slug(slug)) => {
                let Some(metadata) = state.metadata.as_ref() else {
                    return Ok(error_redirect(
                        back,
                        "Series URLs need the daemon's Hardcover client; enter the numeric id.",
                    ));
                };
                match metadata.series_id_by_slug(slug).await {
                    Ok(Some(id)) => Some(id),
                    Ok(None) => {
                        return Ok(error_redirect(
                            back,
                            &format!("No Hardcover series found for slug {slug:?}."),
                        ));
                    }
                    Err(e) => {
                        tracing::error!(error = %e, slug, "Hardcover slug lookup failed");
                        return Ok(error_redirect(
                            back,
                            &format!("Hardcover lookup failed: {e}"),
                        ));
                    }
                }
            }
            None => {
                return Ok(error_redirect(
                    back,
                    "Expected a numeric Hardcover series id or a hardcover.app/series/... URL.",
                ));
            }
        }
    };
    let normalized = normalize_series_name(&form.abs_name);
    queries::set_series_override(&state.pool, &normalized, stored_id.as_deref(), ignore).await?;

    // Normalization happens in Rust, not SQL, so scan the (small) series
    // table for rows whose normalized name matches the override key.
    let mut affected = Vec::new();
    for series in queries::list_series(&state.pool).await? {
        if normalize_series_name(&series.abs_name) == normalized {
            // Re-pointed at a different Hardcover series: the old match's
            // books would otherwise linger on the detail page.
            if let (Some(old), Some(new)) = (&series.hardcover_series_id, &stored_id)
                && old != new
            {
                queries::delete_known_releases_for_series(&state.pool, series.id).await?;
            }
            queries::set_series_match(
                &state.pool,
                series.id,
                None,
                None,
                None,
                MatchStatus::Unmatched,
                None,
            )
            .await?;
            affected.push(series.id);
        }
    }

    // A new id syncs straight away so the books appear without waiting for
    // the next check. Without a metadata source the next check picks it up.
    if stored_id.is_some()
        && let Some(metadata) = state.metadata.as_ref()
    {
        let today = Utc::now().date_naive();
        for id in affected {
            // Archived series have no owned books; the next sync that sees
            // them in ABS restores them and picks up the new match then.
            let Some(series) = queries::get_series(&state.pool, id)
                .await?
                .filter(|series| series.archived_at.is_none())
            else {
                continue;
            };
            let name = series.abs_name.clone();
            if let Err(e) =
                checker::sync_series(&state.pool, metadata.as_ref(), today, series).await
            {
                tracing::error!(error = %e, series = %name, "Hardcover sync after override failed");
                return Ok(error_redirect(
                    back,
                    &format!("Saved, but the Hardcover sync for {name} failed: {e}"),
                ));
            }
        }
    }

    Ok(Redirect::to(back).into_response())
}

/// Hardcover search results for picking a series match.
#[derive(Template, WebTemplate)]
#[template(path = "hardcover_search.html")]
pub struct HardcoverSearchTemplate {
    abs_name: String,
    query: String,
    back: String,
    /// Empty when metadata search is unavailable.
    search_disabled: bool,
    error: String,
    hits: Vec<SearchHitRow>,
}

/// One Hardcover `find_series` candidate for the search results page.
struct SearchHitRow {
    source_id: String,
    name: String,
    slug_url: String,
    readers: String,
    completed: bool,
}

/// Query string for `GET /hardcover/search`.
#[derive(Debug, Deserialize)]
pub struct HardcoverSearchQuery {
    /// ABS series name the override will key on.
    pub abs_name: String,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub back: Option<String>,
}

/// `GET /hardcover/search`: runs Hardcover `find_series` for `q` (defaulting
/// to the ABS series name) and lists Apply buttons that POST to `/overrides`.
pub async fn hardcover_search(
    State(state): State<AppState>,
    Query(query): Query<HardcoverSearchQuery>,
) -> Result<Response, WebError> {
    let abs_name = query.abs_name.trim().to_string();
    if abs_name.is_empty() {
        return Ok((StatusCode::BAD_REQUEST, "abs_name is required").into_response());
    }
    let back = match query.back.as_deref() {
        Some(path) if is_series_detail_path(path) => path.to_string(),
        Some("/unmatched") | None => "/unmatched".to_string(),
        Some(other) if other.starts_with('/') => other.to_string(),
        _ => "/unmatched".to_string(),
    };
    let q = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(abs_name.as_str())
        .to_string();

    let Some(metadata) = state.metadata.as_ref() else {
        return Ok(HardcoverSearchTemplate {
            abs_name,
            query: q,
            back,
            search_disabled: true,
            error: String::new(),
            hits: Vec::new(),
        }
        .into_response());
    };

    match metadata.find_series(&q).await {
        Ok(candidates) => Ok(HardcoverSearchTemplate {
            abs_name,
            query: q,
            back,
            search_disabled: false,
            error: String::new(),
            hits: candidates
                .into_iter()
                .map(|c| SearchHitRow {
                    source_id: c.source_id,
                    name: c.name,
                    slug_url: hardcover_series_url(c.slug.as_deref()),
                    readers: if c.readers_count == 0 {
                        String::new()
                    } else {
                        format!("{}", c.readers_count)
                    },
                    completed: c.is_completed,
                })
                .collect(),
        }
        .into_response()),
        Err(e) => {
            tracing::error!(error = %e, query = %q, "Hardcover series search failed");
            Ok(HardcoverSearchTemplate {
                abs_name,
                query: q,
                back,
                search_disabled: false,
                error: format!("Hardcover search failed: {e}"),
                hits: Vec::new(),
            }
            .into_response())
        }
    }
}

/// Merge confirmation page: pick which series to keep, then confirm.
#[derive(Template, WebTemplate)]
#[template(path = "merge_series.html")]
pub struct MergeSeriesTemplate {
    keeper_id: i64,
    keeper_name: String,
    discard_id: i64,
    discard_name: String,
    flash: String,
    error: String,
}

/// Query string for `GET /series/merge`.
#[derive(Debug, Deserialize)]
pub struct MergeSeriesQuery {
    pub keeper: i64,
    pub other: i64,
}

/// Form body for `POST /series/merge`.
#[derive(Debug, Deserialize)]
pub struct MergeSeriesForm {
    pub keeper_id: i64,
    pub discard_id: i64,
    /// Must be present ("1") or the merge is rejected.
    #[serde(default)]
    pub confirm: Option<String>,
}

/// `GET /series/merge`: shows both series and asks for an explicit confirm.
pub async fn merge_series_form(
    State(state): State<AppState>,
    Query(query): Query<MergeSeriesQuery>,
) -> Result<Response, WebError> {
    if query.keeper == query.other {
        return Ok(error_redirect(
            &format!("/series/{}", query.keeper),
            "Pick two different series to merge.",
        ));
    }
    let Some(keeper) = queries::get_series(&state.pool, query.keeper).await? else {
        return Ok((StatusCode::NOT_FOUND, "keeper series not found").into_response());
    };
    let Some(discard) = queries::get_series(&state.pool, query.other).await? else {
        return Ok((StatusCode::NOT_FOUND, "other series not found").into_response());
    };
    Ok(MergeSeriesTemplate {
        keeper_id: keeper.id,
        keeper_name: keeper.abs_name,
        discard_id: discard.id,
        discard_name: discard.abs_name,
        flash: String::new(),
        error: String::new(),
    }
    .into_response())
}

/// `POST /series/merge`: merges `discard_id` into `keeper_id` after confirm.
pub async fn merge_series(
    State(state): State<AppState>,
    Form(form): Form<MergeSeriesForm>,
) -> Result<Response, WebError> {
    let back = format!(
        "/series/merge?keeper={}&other={}",
        form.keeper_id, form.discard_id
    );
    if form.confirm.as_deref() != Some("1") {
        return Ok(error_redirect(
            &back,
            "Tick the confirmation box before merging.",
        ));
    }
    if form.keeper_id == form.discard_id {
        return Ok(error_redirect(
            &format!("/series/{}", form.keeper_id),
            "Cannot merge a series into itself.",
        ));
    }
    match queries::merge_series(&state.pool, form.keeper_id, form.discard_id).await {
        Ok(result) => {
            tracing::info!(
                keeper = result.keeper_id,
                discarded = result.discarded_id,
                moved_owned = result.moved_owned,
                moved_releases = result.moved_releases,
                merged_releases = result.merged_releases,
                "merged series"
            );
            Ok(Redirect::to(&format!("/series/{}?flash=merged", result.keeper_id)).into_response())
        }
        Err(QueryError::Sqlx(sqlx::Error::RowNotFound)) => Ok(error_redirect(
            &back,
            "One of those series no longer exists.",
        )),
        Err(e) => {
            tracing::error!(error = %e, "series merge failed");
            Ok(error_redirect(&back, &format!("Merge failed: {e}")))
        }
    }
}

/// Form body for `POST /check`. `mode` defaults to a partial scan; the full
/// scan button posts `mode=full`.
#[derive(Debug, Deserialize)]
pub struct CheckForm {
    #[serde(default)]
    pub mode: String,
}

/// `POST /check`: signals the scheduler to run a check now, partial by
/// default or full when requested. A full channel means a check is already
/// running or queued; surface that as a flash message instead of queueing
/// further runs.
pub async fn run_now(State(state): State<AppState>, Form(form): Form<CheckForm>) -> Redirect {
    let mode = if form.mode == "full" {
        ScanMode::Full
    } else {
        ScanMode::Partial
    };
    match state.run_tx.try_send(mode) {
        Ok(()) => Redirect::to("/status"),
        Err(_) => Redirect::to(&format!("/status?flash={FLASH_ALREADY_RUNNING}")),
    }
}

/// Settings page: every `config.toml` field as a form. Secrets are never
/// echoed back; `*_set` flags only drive the "currently set" placeholder.
#[derive(Template, WebTemplate)]
#[template(path = "settings.html")]
pub struct SettingsTemplate {
    flash: String,
    /// Validation problems to show in an error banner; empty on success.
    errors: Vec<String>,
    /// Form field ids that failed validation, for inline highlighting.
    error_fields: std::collections::HashSet<String>,
    config_path: String,
    abs_base_url: String,
    abs_api_key_set: bool,
    abs_library_ids: String,
    abs_startup_timeout_secs: u64,
    hc_token_set: bool,
    hc_min_request_interval_ms: u64,
    hc_max_retries: u32,
    hc_language: String,
    audnexus_enabled: bool,
    audnexus_region: String,
    interval_options: Vec<IntervalOption>,
    check_db_path: String,
    check_run_timeout_mins: u64,
    dashboard_enabled: bool,
    dashboard_bind: String,
    dashboard_timezone: String,
    notify_new_books: bool,
    ntfy_enabled: bool,
    ntfy_server: String,
    ntfy_topic: String,
    ntfy_token_set: bool,
    email_enabled: bool,
    email_smtp_host: String,
    email_smtp_port: u16,
    email_username: String,
    email_password_set: bool,
    email_from: String,
    email_to: String,
}

/// Flash token appended to `/settings` after a successful save (and live apply).
const FLASH_SETTINGS_SAVED: &str = "saved";
/// Flash token after reloading live fields from the on-disk config without saving.
const FLASH_SETTINGS_RELOADED: &str = "reloaded";

/// Applies the hot-reloadable subset of `config` to the running daemon
/// (interval, timezone, library ids, run timeout, Hardcover language,
/// new-book notifications).
async fn apply_live_settings(state: &AppState, config: &config::Config) {
    let live = super::live::LiveSettings::from_config(config);
    if let Some(hc) = state.hardcover.as_ref() {
        hc.set_language(live.hardcover_language.clone());
    }
    *state.live.write().await = live;
}

/// One entry in the check-frequency dropdown.
struct IntervalOption {
    value: u64,
    label: String,
    selected: bool,
}

/// Human-friendly interval presets (in days) offered by the settings
/// dropdown and used to phrase the status page.
const INTERVAL_PRESETS: &[(u64, &str)] = &[
    (1, "Every day"),
    (2, "Every 2 days"),
    (3, "Every 3 days"),
    (7, "Every week"),
    (14, "Every 2 weeks"),
    (30, "Every month"),
];

/// Builds the dropdown options, marking `current` selected. A non-preset
/// current value is preserved as its own leading option so an out-of-band
/// edit to `config.toml` isn't silently overwritten on the next save.
fn interval_options(current: u64) -> Vec<IntervalOption> {
    let mut options: Vec<IntervalOption> = INTERVAL_PRESETS
        .iter()
        .map(|(value, label)| IntervalOption {
            value: *value,
            label: (*label).to_string(),
            selected: *value == current,
        })
        .collect();
    if !INTERVAL_PRESETS.iter().any(|(value, _)| *value == current) {
        options.insert(
            0,
            IntervalOption {
                value: current,
                label: format!("Every {current} days"),
                selected: true,
            },
        );
    }
    options
}

/// Phrases a day interval for the status page, e.g. "every week".
fn fmt_interval_days(days: u64) -> String {
    match days {
        0 | 1 => "every day".to_string(),
        7 => "every week".to_string(),
        14 => "every 2 weeks".to_string(),
        30 => "every month".to_string(),
        d => format!("every {d} days"),
    }
}

/// Maps validation problem messages (which start with the dotted config
/// path) to the form field ids they came from, so those inputs can be
/// highlighted. Unmapped problems still show in the error banner.
fn error_field_ids(problems: &[String]) -> std::collections::HashSet<String> {
    const MAP: &[(&str, &str)] = &[
        ("audiobookshelf.base_url", "abs_base_url"),
        ("audiobookshelf.api_key", "abs_api_key"),
        ("hardcover.token", "hc_token"),
        ("notify.ntfy.server", "ntfy_server"),
        ("notify.ntfy.topic", "ntfy_topic"),
        ("notify.email.smtp_host", "email_smtp_host"),
        ("notify.email.password", "email_password"),
        ("notify.email.from", "email_from"),
        ("notify.email.to", "email_to"),
        ("dashboard.timezone", "dashboard_timezone"),
    ];
    let mut fields = std::collections::HashSet::new();
    for problem in problems {
        if let Some((_, field)) = MAP.iter().find(|(prefix, _)| problem.starts_with(prefix)) {
            fields.insert((*field).to_string());
        }
    }
    fields
}

/// Builds the settings view from the config file's contents (not the running
/// daemon's config, which may differ until restart). `errors`/`error_fields`
/// carry validation feedback when re-rendering after a rejected save.
fn settings_view(
    config: &config::Config,
    config_path: &str,
    flash: String,
    errors: Vec<String>,
    error_fields: std::collections::HashSet<String>,
) -> SettingsTemplate {
    SettingsTemplate {
        flash,
        errors,
        error_fields,
        config_path: config_path.to_string(),
        abs_base_url: config.audiobookshelf.base_url.clone(),
        abs_api_key_set: !config.audiobookshelf.api_key.trim().is_empty(),
        abs_library_ids: config.audiobookshelf.library_ids.join(", "),
        abs_startup_timeout_secs: config.audiobookshelf.startup_timeout_secs,
        hc_token_set: !config.hardcover.token.trim().is_empty(),
        hc_min_request_interval_ms: config.hardcover.min_request_interval_ms,
        hc_max_retries: config.hardcover.max_retries,
        hc_language: config.hardcover.language.clone(),
        audnexus_enabled: config.audnexus.enabled,
        audnexus_region: config.audnexus.region.clone(),
        interval_options: interval_options(config.check.interval_days),
        check_db_path: config.check.db_path.clone(),
        check_run_timeout_mins: config.check.run_timeout_mins,
        dashboard_enabled: config.dashboard.enabled,
        dashboard_bind: config.dashboard.bind.clone(),
        dashboard_timezone: config.dashboard.timezone.clone(),
        notify_new_books: config.notify.new_books,
        ntfy_enabled: config.notify.ntfy.enabled,
        ntfy_server: config.notify.ntfy.server.clone(),
        ntfy_topic: config.notify.ntfy.topic.clone(),
        ntfy_token_set: !config.notify.ntfy.token.trim().is_empty(),
        email_enabled: config.notify.email.enabled,
        email_smtp_host: config.notify.email.smtp_host.clone(),
        email_smtp_port: config.notify.email.smtp_port,
        email_username: config.notify.email.username.clone(),
        email_password_set: !config.notify.email.password.trim().is_empty(),
        email_from: config.notify.email.from.clone(),
        email_to: config.notify.email.to.clone(),
    }
}

/// Optional `?flash=` token on the settings page (set by `POST /settings`).
#[derive(Debug, Deserialize)]
pub struct SettingsQuery {
    flash: Option<String>,
}

/// `GET /settings`: renders the config file as an editable form.
pub async fn settings(
    State(state): State<AppState>,
    Query(query): Query<SettingsQuery>,
) -> Result<SettingsTemplate, WebError> {
    let config = config::load_file(&state.config_path)?;
    let flash = match query.flash.as_deref() {
        Some(FLASH_SETTINGS_SAVED) => {
            "Settings saved. Interval, timezone, library ids, run timeout, Hardcover language, and new-book notifications are live now. Bind address, dashboard enabled, API tokens/keys, Audnexus, notification channels, and database path still need a daemon restart."
                .to_string()
        }
        Some(FLASH_SETTINGS_RELOADED) => {
            "Live settings reloaded from the config file (interval, timezone, library ids, run timeout, Hardcover language, new-book notifications). Fields that need a restart were not changed in the running process."
                .to_string()
        }
        _ => String::new(),
    };
    Ok(settings_view(
        &config,
        &state.config_path.display().to_string(),
        flash,
        Vec::new(),
        std::collections::HashSet::new(),
    ))
}

/// Form body for `POST /settings`. Checkboxes are absent when unchecked;
/// secret fields left blank mean "keep the current value".
#[derive(Debug, Deserialize)]
pub struct SettingsForm {
    pub abs_base_url: String,
    #[serde(default)]
    pub abs_api_key: String,
    #[serde(default)]
    pub abs_library_ids: String,
    pub abs_startup_timeout_secs: u64,
    #[serde(default)]
    pub hc_token: String,
    pub hc_min_request_interval_ms: u64,
    pub hc_max_retries: u32,
    #[serde(default)]
    pub hc_language: String,
    #[serde(default)]
    pub audnexus_enabled: Option<String>,
    pub audnexus_region: String,
    pub check_interval_days: u64,
    pub check_db_path: String,
    /// Absent in older form posts; keeps the current value then.
    #[serde(default)]
    pub check_run_timeout_mins: Option<u64>,
    #[serde(default)]
    pub dashboard_enabled: Option<String>,
    pub dashboard_bind: String,
    #[serde(default)]
    pub dashboard_timezone: String,
    #[serde(default)]
    pub notify_new_books: Option<String>,
    #[serde(default)]
    pub ntfy_enabled: Option<String>,
    #[serde(default)]
    pub ntfy_server: String,
    #[serde(default)]
    pub ntfy_topic: String,
    #[serde(default)]
    pub ntfy_token: String,
    #[serde(default)]
    pub email_enabled: Option<String>,
    #[serde(default)]
    pub email_smtp_host: String,
    pub email_smtp_port: u16,
    #[serde(default)]
    pub email_username: String,
    #[serde(default)]
    pub email_password: String,
    #[serde(default)]
    pub email_from: String,
    #[serde(default)]
    pub email_to: String,
}

/// Overlays a submitted settings form onto `config`. Blank secret fields keep
/// their stored values; everything else is replaced. Shared by the save and
/// test-email handlers so both interpret the form identically.
fn apply_settings_form(config: &mut config::Config, form: &SettingsForm) {
    config.audiobookshelf.base_url = form.abs_base_url.trim().to_string();
    if !form.abs_api_key.trim().is_empty() {
        config.audiobookshelf.api_key = form.abs_api_key.trim().to_string();
    }
    config.audiobookshelf.library_ids = form
        .abs_library_ids
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    config.audiobookshelf.startup_timeout_secs = form.abs_startup_timeout_secs;

    if !form.hc_token.trim().is_empty() {
        config.hardcover.token = form.hc_token.trim().to_string();
    }
    config.hardcover.min_request_interval_ms = form.hc_min_request_interval_ms;
    config.hardcover.max_retries = form.hc_max_retries;
    config.hardcover.language = form.hc_language.trim().to_string();

    config.audnexus.enabled = form.audnexus_enabled.is_some();
    config.audnexus.region = form.audnexus_region.trim().to_string();

    config.check.interval_days = form.check_interval_days.max(1);
    config.check.db_path = form.check_db_path.trim().to_string();
    if let Some(mins) = form.check_run_timeout_mins {
        config.check.run_timeout_mins = mins;
    }

    config.dashboard.enabled = form.dashboard_enabled.is_some();
    config.dashboard.bind = form.dashboard_bind.trim().to_string();
    config.dashboard.timezone = form.dashboard_timezone.trim().to_string();

    config.notify.new_books = form.notify_new_books.is_some();
    config.notify.ntfy.enabled = form.ntfy_enabled.is_some();
    config.notify.ntfy.server = form.ntfy_server.trim().to_string();
    config.notify.ntfy.topic = form.ntfy_topic.trim().to_string();
    if !form.ntfy_token.trim().is_empty() {
        config.notify.ntfy.token = form.ntfy_token.trim().to_string();
    }

    config.notify.email.enabled = form.email_enabled.is_some();
    config.notify.email.smtp_host = form.email_smtp_host.trim().to_string();
    config.notify.email.smtp_port = form.email_smtp_port;
    config.notify.email.username = form.email_username.trim().to_string();
    if !form.email_password.trim().is_empty() {
        config.notify.email.password = form.email_password.trim().to_string();
    }
    config.notify.email.from = form.email_from.trim().to_string();
    config.notify.email.to = form.email_to.trim().to_string();
}

/// `POST /settings`: overlays the form onto the current config file (blank
/// secrets keep their stored values), validates the effective result (env
/// overrides still count), and rewrites `config.toml` atomically. Live fields
/// (interval, timezone, library ids, run timeout, Hardcover language,
/// new-book notifications) are applied to the running process immediately;
/// bind/credentials/notification channels still need a daemon restart. On
/// validation failure the settings page is
/// re-rendered in place with an error banner.
pub async fn save_settings(
    State(state): State<AppState>,
    Form(form): Form<SettingsForm>,
) -> Result<Response, WebError> {
    let mut config = config::load_file(&state.config_path)?;
    apply_settings_form(&mut config, &form);

    if let Err(crate::config::ConfigError::Validation(problems)) =
        config::validate_effective(&config)
    {
        let error_fields = error_field_ids(&problems);
        let view = settings_view(
            &config,
            &state.config_path.display().to_string(),
            String::new(),
            problems,
            error_fields,
        );
        return Ok((StatusCode::BAD_REQUEST, view).into_response());
    }

    config::save(&config, &state.config_path)?;
    apply_live_settings(&state, &config).await;
    Ok(Redirect::to(&format!("/settings?flash={FLASH_SETTINGS_SAVED}")).into_response())
}

/// `POST /settings/reload`: re-reads `config.toml` and applies live fields to
/// the running process without writing the form. Useful after editing the
/// file by hand. Does not rebuild ABS/Hardcover clients or notifiers.
pub async fn reload_settings(State(state): State<AppState>) -> Result<Response, WebError> {
    let config = config::load_file(&state.config_path)?;
    if let Err(crate::config::ConfigError::Validation(problems)) =
        config::validate_effective(&config)
    {
        let error_fields = error_field_ids(&problems);
        let view = settings_view(
            &config,
            &state.config_path.display().to_string(),
            String::new(),
            problems,
            error_fields,
        );
        return Ok((StatusCode::BAD_REQUEST, view).into_response());
    }
    apply_live_settings(&state, &config).await;
    Ok(Redirect::to(&format!("/settings?flash={FLASH_SETTINGS_RELOADED}")).into_response())
}

/// `POST /settings/test-email`: overlays the submitted form (so the user can
/// test what they typed without saving first) and sends a fixed test message
/// via the resulting SMTP settings. Nothing is written to disk; the outcome
/// is reported by re-rendering the settings page with a success flash or an
/// error banner.
pub async fn test_email(
    State(state): State<AppState>,
    Form(form): Form<SettingsForm>,
) -> Result<Response, WebError> {
    let mut config = config::load_file(&state.config_path)?;
    apply_settings_form(&mut config, &form);

    let email = &config.notify.email;
    let notifier = crate::notify::email::EmailNotifier::new(
        email.smtp_host.clone(),
        email.smtp_port,
        email.username.clone(),
        email.password.clone(),
        email.from.clone(),
        email.to.clone(),
    );

    let (flash, errors) = match notifier.send_test().await {
        Ok(()) => (
            "Test email sent. Check the destination inbox.".to_string(),
            Vec::new(),
        ),
        Err(e) => (String::new(), vec![format!("Test email failed: {e}")]),
    };

    let view = settings_view(
        &config,
        &state.config_path.display().to_string(),
        flash,
        errors,
        std::collections::HashSet::new(),
    );
    Ok(view.into_response())
}

/// `POST /settings/test-ntfy`: overlays the submitted form (so the user can
/// test what they typed without saving first) and posts a fixed test message
/// to the resulting ntfy topic. Nothing is written to disk. The enabled
/// checkbox is not required.
pub async fn test_ntfy(
    State(state): State<AppState>,
    Form(form): Form<SettingsForm>,
) -> Result<Response, WebError> {
    let mut config = config::load_file(&state.config_path)?;
    apply_settings_form(&mut config, &form);

    let ntfy = &config.notify.ntfy;
    let problem = if ntfy.server.trim().is_empty() {
        Some("ntfy server is required".to_string())
    } else if ntfy.topic.trim().is_empty() {
        Some("ntfy topic is required".to_string())
    } else {
        None
    };

    let (flash, errors) = if let Some(problem) = problem {
        (
            String::new(),
            vec![format!("Test notification failed: {problem}")],
        )
    } else {
        match reqwest::Url::parse(&ntfy.server) {
            Ok(server) => {
                let token = (!ntfy.token.trim().is_empty()).then(|| ntfy.token.clone());
                let notifier =
                    crate::notify::ntfy::NtfyNotifier::new(server, ntfy.topic.clone(), token);
                match notifier.send_test().await {
                    Ok(()) => (
                        "Test notification sent. Check your ntfy topic.".to_string(),
                        Vec::new(),
                    ),
                    Err(e) => (
                        String::new(),
                        vec![format!("Test notification failed: {e}")],
                    ),
                }
            }
            Err(e) => (
                String::new(),
                vec![format!(
                    "Test notification failed: invalid ntfy server: {e}"
                )],
            ),
        }
    };

    let view = settings_view(
        &config,
        &state.config_path.display().to_string(),
        flash,
        errors,
        std::collections::HashSet::new(),
    );
    Ok(view.into_response())
}

/// Relative "when" phrasing is only useful near today; beyond this window the
/// absolute date is clearer (and avoids nonsense like "735569 days ago").
const RELATIVE_DATE_WINDOW_DAYS: i64 = 60;

/// Years before this are treated as unknown/bogus metadata (e.g. a German
/// edition stamped `0013-01-01`) rather than real release dates.
const MIN_PLAUSIBLE_RELEASE_YEAR: i32 = 1000;

/// Whole days from `today` until `release` (negative once past).
fn days_until(today: NaiveDate, release: NaiveDate) -> i64 {
    (release - today).num_days()
}

/// Drops absurdly old dates that Hardcover/ABS sometimes store; keeps None.
fn plausible_date(date: Option<NaiveDate>) -> Option<NaiveDate> {
    date.filter(|d| d.year() >= MIN_PLAUSIBLE_RELEASE_YEAR)
}

/// Absolute release date for tables, or "unknown" when missing/bogus.
fn fmt_release_date(date: Option<NaiveDate>) -> String {
    plausible_date(date)
        .map(|date| date.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Human phrasing for a day delta: "today", "in 3 days", "2 days ago".
fn fmt_days_until(days: i64) -> String {
    match days {
        0 => "today".to_string(),
        1 => "in 1 day".to_string(),
        -1 => "1 day ago".to_string(),
        d if d > 1 => format!("in {d} days"),
        d => format!("{} days ago", -d),
    }
}

/// Relative date within ~60 days; absolute date farther out; empty when
/// unknown/bogus (the Release date column already says "unknown").
fn fmt_when(today: NaiveDate, date: Option<NaiveDate>) -> String {
    let Some(date) = plausible_date(date) else {
        return String::new();
    };
    let days = days_until(today, date);
    if days.abs() <= RELATIVE_DATE_WINDOW_DAYS {
        fmt_days_until(days)
    } else {
        date.to_string()
    }
}

/// Phrases the next scheduled check from the most recent run and interval.
fn next_check_label(
    runs: &[crate::db::models::CheckRun],
    interval: std::time::Duration,
    timezone: &str,
) -> String {
    match runs.first() {
        Some(run) if run.status == CheckRunStatus::Running => "in progress".to_string(),
        Some(run) => {
            let secs = i64::try_from(interval.as_secs()).unwrap_or(i64::MAX);
            let next = run.started_at + chrono::Duration::seconds(secs);
            fmt_time(&next, timezone)
        }
        None => "pending first check".to_string(),
    }
}

/// Reformats SQL's comma-joined author list ("A,B") for display ("A, B").
fn fmt_authors(joined: &str) -> String {
    joined.split(',').collect::<Vec<_>>().join(", ")
}

/// Renders a series position without a spurious ".0" for whole numbers.
fn fmt_position(position: Option<f64>) -> String {
    match position {
        None => "-".to_string(),
        Some(p) if p.fract() == 0.0 => format!("{}", p as i64),
        Some(p) => p.to_string(),
    }
}

/// Formats a timestamp for the dashboard in the configured timezone.
/// Empty `timezone` uses the host's local zone; otherwise an IANA name.
fn fmt_time(time: &DateTime<Utc>, timezone: &str) -> String {
    let timezone = timezone.trim();
    if timezone.is_empty() {
        let local = time.with_timezone(&Local);
        return format!("{} {}", local.format("%Y-%m-%d %H:%M"), local.format("%Z"));
    }
    match timezone.parse::<chrono_tz::Tz>() {
        Ok(tz) => {
            let stamped = time.with_timezone(&tz);
            format!("{} {}", stamped.format("%Y-%m-%d %H:%M"), tz.name())
        }
        Err(_) => format!("{} UTC", time.format("%Y-%m-%d %H:%M")),
    }
}

/// Decodes the `check_runs.errors` JSON array into one readable line;
/// falls back to the raw string if it isn't valid JSON.
fn fmt_errors(errors: Option<&str>) -> String {
    match errors {
        None => String::new(),
        Some(raw) => serde_json::from_str::<Vec<String>>(raw)
            .map(|list| list.join("; "))
            .unwrap_or_else(|_| raw.to_string()),
    }
}

/// `check_runs.status` display label (doubles as a CSS class suffix).
fn run_status_label(status: CheckRunStatus) -> &'static str {
    match status {
        CheckRunStatus::Running => "running",
        CheckRunStatus::Ok => "ok",
        CheckRunStatus::Partial => "partial",
        CheckRunStatus::Failed => "failed",
        CheckRunStatus::TimedOut => "timed_out",
    }
}

/// `series.match_status` display label for the unmatched page.
/// Status badge for a series: "archived" outranks the match status, since an
/// archived series isn't checked regardless of how it was matched.
fn series_status_label(status: MatchStatus, archived: bool) -> &'static str {
    if archived {
        "archived"
    } else {
        match_status_label(status)
    }
}

fn match_status_label(status: MatchStatus) -> &'static str {
    match status {
        MatchStatus::Unmatched => "unmatched",
        MatchStatus::Matched => "matched",
        MatchStatus::Overridden => "overridden",
        MatchStatus::Ignored => "ignored",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::Series;
    use crate::db::queries::{
        finalize_check_run, get_series_override, insert_check_run, set_series_match,
        upsert_known_release, upsert_owned_book, upsert_series,
    };
    use crate::web::live::{LiveSettings, LiveSettingsHandle};
    use crate::web::{AppState, router};
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, header};
    use chrono::Duration as ChronoDuration;
    use sqlx::SqlitePool;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{RwLock, mpsc};
    use tower::ServiceExt;

    /// Shared live-settings handle for handler tests.
    fn test_live() -> LiveSettingsHandle {
        Arc::new(RwLock::new(LiveSettings {
            interval: Duration::from_secs(7 * 86_400),
            timezone: String::new(),
            library_ids: Vec::new(),
            run_timeout: None,
            hardcover_language: Some("en".to_string()),
            notify_new_books: true,
        }))
    }

    /// Builds AppState with the Phase 4 live/hardcover fields filled in.
    fn test_state(
        pool: SqlitePool,
        run_tx: mpsc::Sender<ScanMode>,
        config_path: std::path::PathBuf,
        metadata: Option<std::sync::Arc<dyn crate::metadata::MetadataSource>>,
    ) -> AppState {
        AppState {
            pool,
            run_tx,
            config_path,
            live: test_live(),
            metadata,
            hardcover: None,
        }
    }

    /// In-memory app with a seeded DB: one matched series (with an owned,
    /// authored book) with one upcoming (today + 3) and one released
    /// (today - 2) book, one unmatched series, and one finished ok check run.
    async fn seeded_app() -> (Router, SqlitePool, mpsc::Receiver<ScanMode>) {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let today = Utc::now().date_naive();

        let matched = upsert_series(&pool, "abs-1", "The Wandering Inn", false)
            .await
            .expect("seed matched series");
        set_series_match(
            &pool,
            matched.id,
            Some("hc-1"),
            Some("The Wandering Inn"),
            Some("the-wandering-inn"),
            MatchStatus::Matched,
            None,
        )
        .await
        .expect("mark matched");
        upsert_owned_book(
            &pool,
            matched.id,
            "item-1",
            "Book One",
            Some(1.0),
            None,
            None,
            Some("pirateaba"),
            None,
        )
        .await
        .expect("seed owned book");
        upsert_series(&pool, "abs-2", "Mother of Learning", false)
            .await
            .expect("seed unmatched series");

        upsert_known_release(
            &pool,
            matched.id,
            "hc-b2",
            "Book Two",
            Some(2.0),
            Some(today + ChronoDuration::days(3)),
            ReleaseStatus::Upcoming,
            Some("B0UPCOMING1"),
            None,
            None,
        )
        .await
        .expect("seed upcoming release");
        upsert_known_release(
            &pool,
            matched.id,
            "hc-b1",
            "Book One",
            Some(1.0),
            Some(today - ChronoDuration::days(2)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("seed released release");

        let run_id = insert_check_run(&pool).await.expect("insert run");
        finalize_check_run(&pool, run_id, CheckRunStatus::Ok, 2, 1, &[])
            .await
            .expect("finalize run");

        let (run_tx, run_rx) = mpsc::channel(1);
        let state = test_state(pool.clone(), run_tx, write_settings_config(), None);
        (router(state), pool, run_rx)
    }

    /// A complete, valid config file body for settings-page tests. Secrets are
    /// set so validation passes without env vars.
    const TEST_CONFIG: &str = r#"
[audiobookshelf]
base_url = "https://abs.example.com"
api_key = "abs-secret-key"
library_ids = ["lib-1"]

[hardcover]
token = "hc-secret-token"
min_request_interval_ms = 1100
max_retries = 3
language = "en"

[audnexus]
enabled = true
region = "us"

[check]
interval_days = 7
db_path = "test.db"

[dashboard]
enabled = true
bind = "127.0.0.1:8091"

[notify]
new_books = true

[notify.ntfy]
enabled = false
server = ""
topic = ""
token = ""

[notify.email]
enabled = false
smtp_host = ""
smtp_port = 587
username = ""
password = ""
from = ""
to = ""
"#;

    /// Writes [`TEST_CONFIG`] to a persisted temp file and returns its path.
    /// `keep()` detaches auto-deletion so the save handler can rename over it.
    fn write_settings_config() -> std::path::PathBuf {
        let file = tempfile::Builder::new()
            .suffix(".toml")
            .tempfile()
            .expect("create temp config");
        std::fs::write(file.path(), TEST_CONFIG).expect("write temp config");
        let (_file, path) = file.keep().expect("persist temp config");
        path
    }

    /// App plus the config path its settings page edits (DB is empty; settings
    /// tests don't touch it). Also returns the live-settings handle so reload
    /// tests can assert the running process picked up file changes.
    async fn settings_app() -> (Router, std::path::PathBuf, LiveSettingsHandle) {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let (run_tx, _run_rx) = mpsc::channel(1);
        let path = write_settings_config();
        let live = test_live();
        let state = AppState {
            pool,
            run_tx,
            config_path: path.clone(),
            live: live.clone(),
            metadata: None,
            hardcover: None,
        };
        (router(state), path, live)
    }

    /// A valid urlencoded settings form matching [`TEST_CONFIG`], with the
    /// check interval changed to 14 days and secrets left blank (= keep).
    const SETTINGS_FORM: &str = "abs_base_url=https%3A%2F%2Fabs.example.com&abs_api_key=&\
        abs_library_ids=lib-1%2C+lib-2&abs_startup_timeout_secs=120&\
        hc_token=&hc_min_request_interval_ms=1100&\
        hc_max_retries=3&hc_language=en&audnexus_enabled=1&audnexus_region=us&\
        check_interval_days=14&check_db_path=test.db&check_run_timeout_mins=45&\
        dashboard_enabled=1&dashboard_bind=127.0.0.1%3A8091&dashboard_timezone=&\
        notify_new_books=1&\
        ntfy_server=&ntfy_topic=&\
        ntfy_token=&email_smtp_host=&email_smtp_port=587&email_username=&\
        email_password=&email_from=&email_to=";

    /// Runs one request through the router and returns (status, body).
    async fn get_page(app: &Router, uri: &str) -> (StatusCode, String) {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .expect("request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        (
            status,
            String::from_utf8(bytes.to_vec()).expect("utf8 body"),
        )
    }

    /// Posts a urlencoded form to the router and returns the raw response.
    async fn post_form(app: &Router, uri: &str, body: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .expect("request")
    }

    #[tokio::test]
    async fn root_redirects_to_watchlist() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, _) = get_page(&app, "/").await;

        assert_eq!(status, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn favicon_is_served_and_linked() {
        let (app, _pool, _rx) = seeded_app().await;

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/favicon.svg")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");

        let (_, body) = get_page(&app, "/watchlist").await;
        assert!(body.contains(r#"<link rel="icon" type="image/svg+xml" href="/favicon.svg">"#));
    }

    #[tokio::test]
    async fn nav_lists_watchlist_first_and_status_before_settings() {
        let (app, _pool, _rx) = seeded_app().await;

        let (_, body) = get_page(&app, "/watchlist").await;

        let nav_start = body.find("<nav").expect("nav");
        let nav = &body[nav_start..body[nav_start..].find("</nav>").unwrap() + nav_start];
        let order: Vec<&str> = nav
            .split("href=\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert_eq!(
            order,
            [
                "/watchlist",
                "/series",
                "/authors",
                "/upcoming",
                "/new",
                "/unmatched",
                "/status",
                "/settings"
            ]
        );
    }

    #[tokio::test]
    async fn index_shows_runs_counts_and_interval() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/status").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Checking every week"), "{body}");
        assert!(body.contains("Next scheduled check:"), "{body}");
        assert!(
            body.contains(r#"<a href="/series"><div class="figure">2</div>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<a href="/upcoming"><div class="figure">1</div>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<a href="/new"><div class="figure">1</div>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<a href="/unmatched"><div class="figure">1</div>"#),
            "{body}"
        );
        assert!(
            body.contains("confirm('Run a partial check now?')"),
            "{body}"
        );
        assert!(body.contains("status-ok"), "{body}");
    }

    #[tokio::test]
    async fn index_splits_unmatched_and_overridden_counts() {
        let (app, pool, _rx) = seeded_app().await;
        let manual = upsert_series(&pool, "abs-3", "Cradle", false)
            .await
            .expect("seed series");
        set_series_match(
            &pool,
            manual.id,
            Some("777"),
            None,
            None,
            MatchStatus::Overridden,
            None,
        )
        .await
        .expect("mark overridden");

        let (status, body) = get_page(&app, "/status").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("1 unmatched, 1 overridden"), "{body}");
    }

    #[tokio::test]
    async fn index_renders_flash_message() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/status?flash=check-already-running").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("already running"), "{body}");
    }

    #[tokio::test]
    async fn upcoming_page_lists_release_with_days_until() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/upcoming").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Book Two"), "{body}");
        assert!(body.contains("The Wandering Inn"), "{body}");
        assert!(body.contains("in 3 days"), "{body}");
    }

    #[tokio::test]
    async fn new_page_lists_released_book() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/new").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Book One"), "{body}");
        assert!(body.contains("2 days ago"), "{body}");
        assert!(body.contains("watch-open"), "{body}");
        assert!(body.contains(r#"action="/new/dismiss""#), "{body}");
    }

    #[tokio::test]
    async fn unmatched_page_lists_series_with_override_form() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/unmatched").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Mother of Learning"), "{body}");
        assert!(body.contains(r#"action="/overrides""#), "{body}");
        assert!(body.contains("Search Hardcover"), "{body}");
        assert!(body.contains("/hardcover/search?"), "{body}");
        // The matched series must not appear in the review queue.
        assert!(!body.contains("The Wandering Inn"), "{body}");
    }

    #[tokio::test]
    async fn override_post_persists_and_resets_series() {
        let (app, pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=The+Wandering+Inn&hardcover_series_id=99",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/unmatched"
        );

        // Stored under the normalized name (leading article stripped).
        let row = get_series_override(&pool, "wandering inn")
            .await
            .expect("lookup override")
            .expect("override present");
        assert_eq!(row.hardcover_series_id.as_deref(), Some("99"));
        assert!(!row.ignore);

        // The previously matched series is reset for the next check.
        let series = sqlx::query_as::<_, Series>("SELECT * FROM series WHERE abs_series_id = ?")
            .bind("abs-1")
            .fetch_one(&pool)
            .await
            .expect("fetch series");
        assert_eq!(series.match_status, MatchStatus::Unmatched);
        assert_eq!(series.hardcover_series_id, None);
    }

    #[tokio::test]
    async fn override_post_with_ignore_stores_ignore_flag() {
        let (app, pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=&ignore=1",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let row = get_series_override(&pool, "mother of learning")
            .await
            .expect("lookup override")
            .expect("override present");
        assert!(row.ignore);
        assert_eq!(row.hardcover_series_id, None);
    }

    #[tokio::test]
    async fn override_post_without_id_or_ignore_is_rejected() {
        let (app, pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=",
        )
        .await;

        assert_error_redirect(&response, "/unmatched");
        assert!(
            get_series_override(&pool, "mother of learning")
                .await
                .expect("lookup override")
                .is_none()
        );
    }

    #[tokio::test]
    async fn series_page_shows_next_release_authors_and_last_release() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/series").await;

        assert_eq!(status, StatusCode::OK);
        // Matched series: author, and the scheduled next book with its date.
        assert!(body.contains("The Wandering Inn"), "{body}");
        assert!(body.contains("pirateaba"), "{body}");
        assert!(body.contains("Book Two"), "{body}");
        assert!(body.contains("in 3 days"), "{body}");
        // Unmatched series with no known releases: a dash for last release.
        assert!(body.contains("Mother of Learning"), "{body}");
        assert!(body.contains("—"), "{body}");
        // Every row offers an ignore action.
        assert!(body.contains(r#"action="/series/ignore""#), "{body}");
    }

    #[tokio::test]
    async fn ignore_post_marks_series_ignored_and_persists_override() {
        let (app, pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/series/ignore",
            "abs_name=The+Wandering+Inn&action=ignore",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/series");

        // Override persisted under the normalized name, ignore set.
        let row = get_series_override(&pool, "wandering inn")
            .await
            .expect("lookup override")
            .expect("override present");
        assert!(row.ignore);

        // The series row reflects it immediately.
        let series = sqlx::query_as::<_, Series>("SELECT * FROM series WHERE abs_series_id = ?")
            .bind("abs-1")
            .fetch_one(&pool)
            .await
            .expect("fetch series");
        assert_eq!(series.match_status, MatchStatus::Ignored);

        // Ignored series are hidden by the default "active" filter; open that view.
        let (_, body) = get_page(&app, "/series?state=ignored").await;
        assert!(body.contains("Unignore"), "{body}");
    }

    #[tokio::test]
    async fn unignore_post_resets_series_to_unmatched() {
        let (app, pool, _rx) = seeded_app().await;

        post_form(
            &app,
            "/series/ignore",
            "abs_name=The+Wandering+Inn&action=ignore",
        )
        .await;
        let response = post_form(
            &app,
            "/series/ignore",
            "abs_name=The+Wandering+Inn&action=unignore",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let row = get_series_override(&pool, "wandering inn")
            .await
            .expect("lookup override")
            .expect("override present");
        assert!(!row.ignore);

        let series = sqlx::query_as::<_, Series>("SELECT * FROM series WHERE abs_series_id = ?")
            .bind("abs-1")
            .fetch_one(&pool)
            .await
            .expect("fetch series");
        assert_eq!(series.match_status, MatchStatus::Unmatched);
    }

    #[tokio::test]
    async fn ignore_post_rejects_unknown_action() {
        let (app, _pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/series/ignore",
            "abs_name=The+Wandering+Inn&action=explode",
        )
        .await;

        assert_error_redirect(&response, "/series");
    }

    #[tokio::test]
    async fn upcoming_page_includes_author_column() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/upcoming").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("pirateaba"), "{body}");
        // Server-side search form posts back to /upcoming.
        assert!(body.contains(r#"action="/upcoming""#), "{body}");
        assert!(body.contains(r#"name="q""#), "{body}");
    }

    /// Id of the seeded release with the given Hardcover book id.
    async fn release_id(pool: &SqlitePool, source_book_id: &str) -> i64 {
        let (id,): (i64,) =
            sqlx::query_as("SELECT id FROM known_releases WHERE source_book_id = ?")
                .bind(source_book_id)
                .fetch_one(pool)
                .await
                .expect("seeded release present");
        id
    }

    #[tokio::test]
    async fn upcoming_page_hides_undated_books_unless_toggled() {
        let (app, pool, _rx) = seeded_app().await;
        let series_id: i64 = sqlx::query_scalar(
            "SELECT series_id FROM known_releases WHERE source_book_id = 'hc-b2'",
        )
        .fetch_one(&pool)
        .await
        .expect("series id");
        upsert_known_release(
            &pool,
            series_id,
            "hc-undated",
            "Mystery Undated Book",
            Some(9.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("seed undated release");

        let (_, hidden) = get_page(&app, "/upcoming").await;
        assert!(hidden.contains("Book Two"), "{hidden}");
        assert!(!hidden.contains("Mystery Undated Book"), "{hidden}");
        assert!(hidden.contains(r#"name="undated""#), "{hidden}");
        assert!(!hidden.contains(r#"value="1" checked"#), "{hidden}");

        let (_, shown) = get_page(&app, "/upcoming?undated=1").await;
        assert!(shown.contains("Mystery Undated Book"), "{shown}");
        assert!(shown.contains(r#"value="1" checked"#), "{shown}");
        assert!(
            shown.contains("undated=1"),
            "window links keep the toggle: {shown}"
        );
    }

    #[tokio::test]
    async fn upcoming_page_highlights_watched_rows_and_offers_state_filter() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;
        post_form(&app, "/watch", &format!("release_id={id}&remind_days=1")).await;

        let (_, body) = get_page(&app, "/upcoming").await;

        assert!(body.contains(r#"class="row-watched""#), "{body}");
        assert!(body.contains(r#"<option value="watched""#), "{body}");
        assert!(body.contains(r#"<option value="unwatched""#), "{body}");
        assert!(body.contains("Next 90 days"), "{body}");
        assert!(body.contains(">All</a>"), "{body}");
    }

    #[tokio::test]
    async fn series_page_highlights_ignored_rows_and_hides_them_by_default() {
        let (app, _pool, _rx) = seeded_app().await;
        post_form(
            &app,
            "/series/ignore",
            "abs_name=Mother+of+Learning&action=ignore",
        )
        .await;

        let (_, active) = get_page(&app, "/series").await;
        // Default state=active hides ignored series server-side.
        assert!(!active.contains("Mother of Learning"), "{active}");
        assert!(
            active.contains(r#"<option value="active" selected"#)
                || active.contains(r#"value="active" selected"#),
            "{active}"
        );

        let (_, ignored) = get_page(&app, "/series?state=ignored").await;
        assert!(ignored.contains("Mother of Learning"), "{ignored}");
        assert!(ignored.contains(r#"class="row-ignored""#), "{ignored}");
    }

    #[tokio::test]
    async fn archived_series_is_tagged_on_series_page_and_left_off_unmatched() {
        let (app, pool, _rx) = seeded_app().await;
        // Only "The Wandering Inn" is still in ABS; "Mother of Learning" goes.
        queries::archive_missing_series(&pool, &["abs-1".to_string()])
            .await
            .expect("archive");

        let (_, body) = get_page(&app, "/series?state=archived").await;
        assert!(body.contains(r#"class="row-ignored""#), "{body}");
        assert!(body.contains(r#"<option value="archived""#), "{body}");
        assert!(body.contains("status-archived"), "{body}");
        assert!(body.contains("Mother of Learning"), "{body}");

        let (_, body) = get_page(&app, "/unmatched").await;
        assert!(!body.contains("Mother of Learning"), "{body}");
    }

    #[tokio::test]
    async fn upcoming_page_offers_watch_form() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/upcoming").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"action="/watch""#), "{body}");
        assert!(body.contains(r#"name="remind_days""#), "{body}");
        assert!(body.contains(r#"name="remind_when""#), "{body}");
    }

    #[tokio::test]
    async fn upcoming_page_links_series_author_and_book() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/upcoming").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"href="/series/1""#), "{body}");
        assert!(
            body.contains(r#"href="https://hardcover.app/series/the-wandering-inn""#),
            "{body}"
        );
        assert!(body.contains(r#"href="/authors/pirateaba""#), "{body}");
        assert!(
            body.contains(r#"href="https://www.audible.com/pd/B0UPCOMING1""#),
            "{body}"
        );
    }

    /// True when the visible page stars the pirateaba author link, or the
    /// heading on the author page. The shared script also contains the star
    /// markup, so only the document before the first script counts.
    fn stars_pirateaba(body: &str) -> bool {
        let visible = body.split("<script>").next().unwrap_or(body);
        let compact: String = visible.split_whitespace().collect();
        compact.contains(r#"Watchedauthor</span></span><ahref="/authors/pirateaba""#)
            || compact.contains("Watchedauthor</span></span>pirateaba")
    }

    #[tokio::test]
    async fn authors_page_watch_adds_a_star_on_upcoming_and_new() {
        let (app, pool, _rx) = seeded_app().await;

        let (unmatched_id,): (i64,) =
            sqlx::query_as("SELECT id FROM series WHERE abs_name = 'Mother of Learning'")
                .fetch_one(&pool)
                .await
                .expect("unmatched series");
        upsert_owned_book(
            &pool,
            unmatched_id,
            "item-unmatched",
            "Arc 1",
            None,
            None,
            None,
            Some("pirateaba"),
            None,
        )
        .await
        .expect("author on unmatched series");
        let (series_id,): (i64,) =
            sqlx::query_as("SELECT id FROM series WHERE abs_name = 'The Wandering Inn'")
                .fetch_one(&pool)
                .await
                .expect("matched series");

        let (status, body) = get_page(&app, "/authors").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("pirateaba"), "{body}");
        assert!(body.contains(r#"href="/authors/pirateaba""#), "{body}");
        assert!(body.contains(r#"action="/authors/watch""#), "{body}");

        let response = post_form(&app, "/authors/watch", "author=pirateaba&back=/authors").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        let (_, authors) = get_page(&app, "/authors").await;
        assert!(
            authors.contains(r#"action="/authors/unwatch""#),
            "{authors}"
        );

        let release = release_id(&pool, "hc-b2").await;
        post_form(
            &app,
            "/watch",
            &format!("release_id={release}&remind_days=1&back=/upcoming"),
        )
        .await;

        for path in [
            "/series",
            &format!("/series/{series_id}"),
            "/upcoming",
            "/new",
            "/authors/pirateaba",
            "/watchlist",
            "/unmatched",
        ] {
            let (_, page) = get_page(&app, path).await;
            assert!(stars_pirateaba(&page), "{path}: {page}");
        }

        post_form(&app, "/authors/unwatch", "author=pirateaba&back=/authors").await;
        let (_, upcoming) = get_page(&app, "/upcoming").await;
        assert!(!stars_pirateaba(&upcoming), "{upcoming}");
        let (_, series) = get_page(&app, "/series").await;
        assert!(!stars_pirateaba(&series), "{series}");
    }

    #[tokio::test]
    async fn authors_page_watch_stays_on_the_page() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/authors").await;
        assert_eq!(status, StatusCode::OK);
        // The list stays put: the page intercepts the watch form instead of
        // following the redirect that would jump back to the top.
        assert!(body.contains("Could not update this author."), "{body}");
        assert!(body.contains("applyAuthorWatch"), "{body}");

        let (status, detail) = get_page(&app, "/authors/pirateaba").await;
        assert_eq!(status, StatusCode::OK);
        assert!(detail.contains("applyAuthorWatch"), "{detail}");
    }

    #[tokio::test]
    async fn author_page_highlights_books_in_a_watched_series() {
        let (app, pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/authors/pirateaba").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Book Two"), "{body}");
        assert!(body.contains("Book One"), "{body}");
        assert!(body.contains("Search on Audible"), "{body}");
        assert!(!body.contains("Watched series"), "{body}");

        let id = release_id(&pool, "hc-b2").await;
        post_form(
            &app,
            "/watch",
            &format!("release_id={id}&remind_days=1&back=/upcoming"),
        )
        .await;

        let (_, body) = get_page(&app, "/authors/pirateaba").await;
        assert!(body.contains("Watched series"), "{body}");
        assert!(body.contains("row-watched"), "{body}");
    }

    #[tokio::test]
    async fn upcoming_page_uses_watch_dialog_button() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/upcoming").await;

        assert_eq!(status, StatusCode::OK);
        // A single Watch button per row, plus one shared dialog it opens.
        assert!(body.contains(r#"<dialog id="watch-dialog">"#), "{body}");
        assert!(body.contains("watch-open"), "{body}");
        // Dates render in a no-wrap cell so they stay on one line.
        assert!(body.contains(r#"class="date""#), "{body}");
    }

    #[tokio::test]
    async fn watch_post_adds_watch_and_redirects_back() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;

        let response = post_form(
            &app,
            "/watch",
            &format!("release_id={id}&remind_days=3&remind_when=before&back=%2Fupcoming"),
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/upcoming"
        );

        let watches = crate::db::queries::list_watched_releases(&pool)
            .await
            .expect("list watches");
        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].known_release_id, id);
        assert_eq!(watches[0].remind_offset_days, -3);

        // The upcoming page now shows Unwatch for that row.
        let (_, body) = get_page(&app, "/upcoming").await;
        assert!(body.contains("Unwatch"), "{body}");
    }

    #[tokio::test]
    async fn watch_post_rejects_unknown_release_and_bad_window() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;

        let missing = post_form(&app, "/watch", "release_id=9999&remind_days=1").await;
        assert_error_redirect(&missing, "/watchlist");

        let bad_window =
            post_form(&app, "/watch", &format!("release_id={id}&remind_days=-1")).await;
        assert_error_redirect(&bad_window, "/watchlist");

        let bad_direction = post_form(
            &app,
            "/watch",
            &format!("release_id={id}&remind_days=1&remind_when=during"),
        )
        .await;
        assert_error_redirect(&bad_direction, "/watchlist");

        assert!(
            crate::db::queries::list_watched_releases(&pool)
                .await
                .expect("list watches")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn watch_post_supports_after_release_reminders() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;

        let response = post_form(
            &app,
            "/watch",
            &format!("release_id={id}&remind_days=7&remind_when=after&back=%2Fupcoming"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        let watches = crate::db::queries::list_watched_releases(&pool)
            .await
            .expect("list watches");
        assert_eq!(watches[0].remind_offset_days, 7);

        // The watchlist edit form pre-selects "after".
        let (_, body) = get_page(&app, "/watchlist").await;
        assert!(
            body.contains(r#"<option value="after" selected>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn watch_remove_post_drops_watch() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;
        crate::db::queries::add_watch(&pool, id, -1)
            .await
            .expect("seed watch");

        let response = post_form(&app, "/watch/remove", &format!("release_id={id}")).await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/watchlist"
        );
        assert!(
            crate::db::queries::list_watched_releases(&pool)
                .await
                .expect("list watches")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn watchlist_page_lists_watched_release() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;
        crate::db::queries::add_watch(&pool, id, -2)
            .await
            .expect("seed watch");

        let (status, body) = get_page(&app, "/watchlist").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Book Two"), "{body}");
        assert!(body.contains("The Wandering Inn"), "{body}");
        assert!(body.contains(r#"value="2""#), "{body}");
        assert!(
            body.contains(r#"class="muted nowrap" data-label="When""#),
            "{body}"
        );
        assert!(body.contains(r#"class="inline nowrap""#), "{body}");
        assert!(body.contains(r#"action="/watch/remove""#), "{body}");
        assert!(body.contains(r#"aria-label="Remove""#), "{body}");
        assert!(body.contains("class=\"quiet danger\""), "{body}");
        assert!(body.contains("Remove</button>"), "{body}");
        assert!(body.contains("Remind me"), "{body}");
    }

    #[tokio::test]
    async fn watchlist_page_empty_state() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/watchlist").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Nothing watched yet"), "{body}");
    }

    #[tokio::test]
    async fn index_shows_watched_count() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;
        crate::db::queries::add_watch(&pool, id, -1)
            .await
            .expect("seed watch");

        let (status, body) = get_page(&app, "/status").await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<a href="/watchlist"><div class="figure">1</div>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn series_page_marks_scheduled_rows_and_offers_toggle() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/series").await;

        assert_eq!(status, StatusCode::OK);
        // Server-side hide-unscheduled checkbox and pager controls.
        assert!(body.contains(r#"name="hide_unscheduled""#), "{body}");
        assert!(body.contains("Per page"), "{body}");
        assert!(body.contains("Showing "), "{body}");
    }

    #[tokio::test]
    async fn upcoming_page_paginates_and_defaults_to_ninety_day_window() {
        let (app, pool, _rx) = seeded_app().await;
        let today = Utc::now().date_naive();
        // Outside the default 90-day window.
        upsert_known_release(
            &pool,
            1,
            "hc-far",
            "Far Away Book",
            Some(10.0),
            Some(today + ChronoDuration::days(120)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("seed far release");

        let (_, default_body) = get_page(&app, "/upcoming").await;
        assert!(default_body.contains("Book Two"), "{default_body}");
        assert!(!default_body.contains("Far Away Book"), "{default_body}");
        assert!(default_body.contains("Next 90 days"), "{default_body}");

        let (_, all_body) = get_page(&app, "/upcoming?window=all").await;
        assert!(all_body.contains("Far Away Book"), "{all_body}");
        assert!(
            all_body.contains("per_page=50") || all_body.contains("Per page"),
            "{all_body}"
        );

        // Flattened query structs must accept page/per_page (serde_urlencoded
        // cannot decode u32 through flatten; PageQuery keeps them as strings).
        let (page_status, page_body) =
            get_page(&app, "/upcoming?page=1&per_page=25&window=90").await;
        assert_eq!(page_status, StatusCode::OK, "{page_body}");
        assert!(page_body.contains("Per page"), "{page_body}");
        assert!(page_body.contains("page=1&per_page=25"), "{page_body}");
    }

    #[tokio::test]
    async fn series_search_filters_by_name() {
        let (app, _pool, _rx) = seeded_app().await;

        let (_, body) = get_page(&app, "/series?q=Mother").await;
        assert!(body.contains("Mother of Learning"), "{body}");
        assert!(!body.contains("The Wandering Inn"), "{body}");
    }

    #[tokio::test]
    async fn series_and_new_accept_page_query_integers() {
        let (app, _pool, _rx) = seeded_app().await;

        let (series_status, series_body) =
            get_page(&app, "/series?page=1&per_page=25&q=Mother").await;
        assert_eq!(series_status, StatusCode::OK, "{series_body}");
        assert!(series_body.contains("Mother of Learning"), "{series_body}");
        assert!(series_body.contains("page=1&per_page=25"), "{series_body}");

        let (new_status, new_body) = get_page(&app, "/new?page=1&per_page=100&window=all").await;
        assert_eq!(new_status, StatusCode::OK, "{new_body}");
        assert!(new_body.contains("Per page"), "{new_body}");
    }

    #[tokio::test]
    async fn check_post_signals_scheduler_and_redirects() {
        let (app, _pool, mut rx) = seeded_app().await;

        let response = post_form(&app, "/check", "").await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/status");
        // No explicit mode means a partial scan.
        assert_eq!(
            rx.try_recv().expect("run-now signal delivered"),
            ScanMode::Partial
        );
    }

    #[tokio::test]
    async fn check_post_full_mode_signals_full_scan() {
        let (app, _pool, mut rx) = seeded_app().await;

        let response = post_form(&app, "/check", "mode=full").await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            rx.try_recv().expect("run-now signal delivered"),
            ScanMode::Full
        );
    }

    #[tokio::test]
    async fn check_post_flashes_when_run_already_queued() {
        let (app, _pool, _rx) = seeded_app().await;

        // First press fills the capacity-1 channel (receiver never drains it).
        let first = post_form(&app, "/check", "").await;
        assert_eq!(first.status(), StatusCode::SEE_OTHER);

        let second = post_form(&app, "/check", "").await;
        assert_eq!(second.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            second.headers().get(header::LOCATION).unwrap(),
            "/status?flash=check-already-running"
        );
    }

    #[tokio::test]
    async fn settings_page_shows_values_and_masks_secrets() {
        let (app, _path, _live) = settings_app().await;

        let (status, body) = get_page(&app, "/settings").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("https://abs.example.com"), "{body}");
        // Weekly interval preset is selected in the frequency dropdown.
        assert!(body.contains(r#"<option value="7" selected>"#), "{body}");
        assert!(body.contains("lib-1"), "{body}");
        // Secrets never appear in the page; masked placeholders do.
        assert!(!body.contains("abs-secret-key"), "{body}");
        assert!(!body.contains("hc-secret-token"), "{body}");
        assert!(
            body.contains("currently set; leave blank to keep"),
            "{body}"
        );
        assert!(body.contains("https://hardcover.app/"), "{body}");
        assert!(
            body.contains(r#"formaction="/settings/test-ntfy""#),
            "{body}"
        );
        assert!(body.contains(r#"formaction="/settings/reload""#), "{body}");
        assert!(body.contains("Some settings apply live"), "{body}");
    }

    #[tokio::test]
    async fn settings_post_rewrites_file_and_keeps_blank_secrets() {
        let (app, path, _live) = settings_app().await;

        let response = post_form(&app, "/settings", SETTINGS_FORM).await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/settings?flash=saved"
        );

        let saved = crate::config::load_file(&path).expect("reload saved config");
        assert_eq!(saved.check.interval_days, 14);
        assert_eq!(saved.check.run_timeout_mins, 45);
        assert_eq!(saved.audiobookshelf.library_ids, vec!["lib-1", "lib-2"]);
        assert_eq!(saved.audiobookshelf.startup_timeout_secs, 120);
        // Blank secret fields keep the stored values.
        assert_eq!(saved.audiobookshelf.api_key, "abs-secret-key");
        assert_eq!(saved.hardcover.token, "hc-secret-token");
        // Absent checkboxes mean disabled.
        assert!(!saved.notify.ntfy.enabled);
        assert!(saved.audnexus.enabled);
        assert!(saved.notify.new_books);
    }

    #[tokio::test]
    async fn settings_post_can_disable_new_book_notifications() {
        let (app, path, live) = settings_app().await;

        let body = SETTINGS_FORM.replace("notify_new_books=1&", "");
        let response = post_form(&app, "/settings", &body).await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let saved = crate::config::load_file(&path).expect("reload saved config");
        assert!(!saved.notify.new_books);
        assert!(!live.read().await.notify_new_books);
    }

    #[tokio::test]
    async fn settings_post_updates_secret_when_provided() {
        let (app, path, _live) = settings_app().await;

        let body = SETTINGS_FORM.replace("abs_api_key=&", "abs_api_key=new-key&");
        let response = post_form(&app, "/settings", &body).await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let saved = crate::config::load_file(&path).expect("reload saved config");
        assert_eq!(saved.audiobookshelf.api_key, "new-key");
    }

    #[tokio::test]
    async fn settings_post_rejects_invalid_config_and_leaves_file_alone() {
        let (app, path, _live) = settings_app().await;

        let body = SETTINGS_FORM.replace(
            "abs_base_url=https%3A%2F%2Fabs.example.com&",
            "abs_base_url=not+a+url&",
        );
        let response = post_form(&app, "/settings", &body).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let text = String::from_utf8(bytes.to_vec()).expect("utf8 body");
        // Re-renders the settings form in place (not a bare error page) with an
        // error banner, the offending field highlighted, and the bad value kept.
        assert!(text.contains("Settings not saved"), "{text}");
        assert!(text.contains("base_url"), "{text}");
        assert!(text.contains(r#"name="abs_base_url""#), "{text}");
        assert!(text.contains(r#"aria-invalid="true""#), "{text}");
        assert!(text.contains(r#"value="not a url""#), "{text}");

        // The file still holds the original values.
        let saved = crate::config::load_file(&path).expect("reload config");
        assert_eq!(saved.check.interval_days, 7);
    }

    #[tokio::test]
    async fn test_email_reports_failure_without_saving() {
        let (app, path, _live) = settings_app().await;

        // Blank from/to (email disabled in TEST_CONFIG) makes the send fail;
        // the handler re-renders the page with an error banner, not a 500.
        let response = post_form(&app, "/settings/test-email", SETTINGS_FORM).await;

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let text = String::from_utf8(bytes.to_vec()).expect("utf8 body");
        assert!(text.contains("Test email failed"), "{text}");

        // The config file is untouched by a test send.
        let saved = crate::config::load_file(&path).expect("reload config");
        assert_eq!(saved.check.interval_days, 7);
    }

    #[tokio::test]
    async fn test_ntfy_reports_missing_topic_without_saving() {
        let (app, path, _live) = settings_app().await;
        let body = SETTINGS_FORM.replace("ntfy_server=&", "ntfy_server=https%3A%2F%2Fntfy.sh&");

        let response = post_form(&app, "/settings/test-ntfy", &body).await;

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let text = String::from_utf8(bytes.to_vec()).expect("utf8 body");
        assert!(text.contains("ntfy topic is required"), "{text}");

        let saved = crate::config::load_file(&path).expect("reload config");
        assert_eq!(saved.check.interval_days, 7);
        assert!(saved.notify.ntfy.server.is_empty());
    }

    #[tokio::test]
    async fn test_ntfy_posts_and_reports_success() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/demo-topic"))
            .and(header("Title", "book-release-tracker test"))
            .and(header("Priority", "default"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let (app, path, _live) = settings_app().await;
        let body = SETTINGS_FORM
            .replace(
                "ntfy_server=&",
                &format!("ntfy_server={}&", percent_encode(&server.uri())),
            )
            .replace("ntfy_topic=&", "ntfy_topic=demo-topic&");
        let response = post_form(&app, "/settings/test-ntfy", &body).await;

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let text = String::from_utf8(bytes.to_vec()).expect("utf8 body");
        assert!(text.contains("Test notification sent"), "{text}");

        let saved = crate::config::load_file(&path).expect("reload config");
        assert_eq!(saved.check.interval_days, 7);
        assert!(saved.notify.ntfy.topic.is_empty());
    }

    #[test]
    fn days_until_counts_whole_days() {
        let today = NaiveDate::from_ymd_opt(2026, 7, 21).unwrap();
        assert_eq!(days_until(today, today), 0);
        assert_eq!(
            days_until(today, NaiveDate::from_ymd_opt(2026, 7, 24).unwrap()),
            3
        );
        assert_eq!(
            days_until(today, NaiveDate::from_ymd_opt(2026, 7, 19).unwrap()),
            -2
        );
    }

    #[test]
    fn fmt_days_until_phrases_each_direction() {
        assert_eq!(fmt_days_until(0), "today");
        assert_eq!(fmt_days_until(1), "in 1 day");
        assert_eq!(fmt_days_until(5), "in 5 days");
        assert_eq!(fmt_days_until(-1), "1 day ago");
        assert_eq!(fmt_days_until(-4), "4 days ago");
    }

    #[test]
    fn fmt_when_uses_relative_near_term_and_absolute_far_out() {
        let today = NaiveDate::from_ymd_opt(2026, 7, 21).unwrap();
        assert_eq!(
            fmt_when(today, Some(NaiveDate::from_ymd_opt(2026, 7, 24).unwrap())),
            "in 3 days"
        );
        assert_eq!(
            fmt_when(today, Some(NaiveDate::from_ymd_opt(2026, 7, 19).unwrap())),
            "2 days ago"
        );
        assert_eq!(
            fmt_when(today, Some(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap())),
            "2026-12-01"
        );
        assert_eq!(
            fmt_when(today, Some(NaiveDate::from_ymd_opt(13, 1, 1).unwrap())),
            ""
        );
        assert_eq!(fmt_when(today, None), "");
    }

    #[test]
    fn fmt_release_date_treats_bogus_years_as_unknown() {
        assert_eq!(
            fmt_release_date(Some(NaiveDate::from_ymd_opt(2011, 6, 15).unwrap())),
            "2011-06-15"
        );
        assert_eq!(
            fmt_release_date(Some(NaiveDate::from_ymd_opt(13, 1, 1).unwrap())),
            "unknown"
        );
        assert_eq!(fmt_release_date(None), "unknown");
    }

    #[test]
    fn link_builders_format_and_encode() {
        assert_eq!(local_series_url(42), "/series/42");
        assert_eq!(
            hardcover_series_url(Some("the-expanse")),
            "https://hardcover.app/series/the-expanse"
        );
        assert_eq!(hardcover_series_url(None), "");
        assert_eq!(book_url(Some("B0ABC")), "https://www.audible.com/pd/B0ABC");
        assert_eq!(book_url(None), "");

        let watched = HashSet::from(["ann leckie".to_string()]);
        let links = author_links("James S. A. Corey,Ann Leckie", &watched);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].name, "James S. A. Corey");
        assert!(!links[0].watched);
        assert_eq!(links[0].url, "/authors/James%20S.%20A.%20Corey");
        assert_eq!(links[1].name, "Ann Leckie");
        assert!(links[1].watched);
        assert_eq!(links[1].url, "/authors/Ann%20Leckie");
        assert_eq!(
            audible_author_url("James S. A. Corey"),
            "https://www.audible.com/search?searchAuthor=James+S.+A.+Corey"
        );
        assert!(author_links("", &watched).is_empty());
    }

    #[test]
    fn fmt_position_drops_trailing_zero() {
        assert_eq!(fmt_position(Some(2.0)), "2");
        assert_eq!(fmt_position(Some(1.5)), "1.5");
        assert_eq!(fmt_position(None), "-");
    }

    #[test]
    fn fmt_errors_decodes_json_list() {
        assert_eq!(fmt_errors(None), "");
        assert_eq!(
            fmt_errors(Some(r#"["a: boom","b: bust"]"#)),
            "a: boom; b: bust"
        );
        assert_eq!(fmt_errors(Some("not json")), "not json");
    }

    /// Metadata stub for the override tests: resolves only the "the-expanse"
    /// slug, to id 101. Series 101 has one upcoming book; series 500 fails.
    struct SlugStub;

    #[async_trait::async_trait]
    impl crate::metadata::MetadataSource for SlugStub {
        async fn find_series(
            &self,
            name: &str,
        ) -> Result<Vec<crate::metadata::SeriesCandidate>, crate::metadata::MetadataError> {
            if name.to_ascii_lowercase().contains("expanse") {
                Ok(vec![crate::metadata::SeriesCandidate {
                    source_id: "101".to_string(),
                    name: "The Expanse".to_string(),
                    slug: Some("the-expanse".to_string()),
                    is_completed: false,
                    readers_count: 42,
                }])
            } else {
                Ok(Vec::new())
            }
        }

        async fn series_books(
            &self,
            id: &str,
        ) -> Result<Vec<crate::metadata::RemoteBook>, crate::metadata::MetadataError> {
            match id {
                "101" => Ok(vec![crate::metadata::RemoteBook {
                    source_book_id: "hc-x1".to_string(),
                    title: "Leviathan Wakes".to_string(),
                    position: Some(1.0),
                    release_date: NaiveDate::from_ymd_opt(2999, 1, 1),
                    asin: None,
                    languages: Vec::new(),
                }]),
                "500" => Err(crate::metadata::MetadataError::Api("boom".to_string())),
                _ => Ok(Vec::new()),
            }
        }

        async fn series_slug(
            &self,
            _id: &str,
        ) -> Result<Option<String>, crate::metadata::MetadataError> {
            Ok(None)
        }

        async fn series_meta(
            &self,
            _id: &str,
        ) -> Result<Option<crate::metadata::SeriesMeta>, crate::metadata::MetadataError> {
            Ok(None)
        }

        async fn series_id_by_slug(
            &self,
            slug: &str,
        ) -> Result<Option<String>, crate::metadata::MetadataError> {
            Ok((slug == "the-expanse").then(|| "101".to_string()))
        }
    }

    /// The seeded app, but with [`SlugStub`] as its metadata source.
    async fn seeded_app_with_metadata() -> (Router, SqlitePool) {
        let (_app, pool, _rx) = seeded_app().await;
        let (run_tx, _run_rx) = mpsc::channel(1);
        let state = test_state(
            pool.clone(),
            run_tx,
            write_settings_config(),
            Some(std::sync::Arc::new(SlugStub)),
        );
        (router(state), pool)
    }

    #[test]
    fn parse_series_ref_accepts_ids_and_urls() {
        assert_eq!(parse_series_ref(" 123 "), Some(SeriesRef::Id("123")));
        assert_eq!(
            parse_series_ref("https://hardcover.app/series/the-expanse"),
            Some(SeriesRef::Slug("the-expanse"))
        );
        assert_eq!(
            parse_series_ref("hardcover.app/series/the-expanse/books?x=1#top"),
            Some(SeriesRef::Slug("the-expanse"))
        );
        assert_eq!(
            parse_series_ref("https://www.hardcover.app/series/dune"),
            Some(SeriesRef::Slug("dune"))
        );
        assert_eq!(parse_series_ref("https://hardcover.app/series/"), None);
        assert_eq!(parse_series_ref("hc-99"), None);
        assert_eq!(parse_series_ref("https://example.com/series/x"), None);
    }

    #[tokio::test]
    async fn override_post_resolves_pasted_url_to_id() {
        let (app, pool) = seeded_app_with_metadata().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=https%3A%2F%2Fhardcover.app%2Fseries%2Fthe-expanse",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let row = get_series_override(&pool, "mother of learning")
            .await
            .expect("lookup override")
            .expect("override present");
        assert_eq!(row.hardcover_series_id.as_deref(), Some("101"));
    }

    #[tokio::test]
    async fn override_post_unknown_slug_is_rejected() {
        let (app, pool) = seeded_app_with_metadata().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=https%3A%2F%2Fhardcover.app%2Fseries%2Fnope",
        )
        .await;

        assert_error_redirect(&response, "/unmatched");
        assert!(
            get_series_override(&pool, "mother of learning")
                .await
                .expect("lookup override")
                .is_none()
        );
    }

    #[tokio::test]
    async fn override_post_url_without_metadata_source_is_rejected() {
        let (app, _pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=https%3A%2F%2Fhardcover.app%2Fseries%2Fthe-expanse",
        )
        .await;

        assert_error_redirect(&response, "/unmatched");
    }

    #[tokio::test]
    async fn override_post_rejects_non_numeric_id() {
        let (app, _pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=not-an-id",
        )
        .await;

        assert_error_redirect(&response, "/unmatched");
    }

    #[tokio::test]
    async fn override_post_returns_to_series_detail_page() {
        let (app, _pool, _rx) = seeded_app().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=The+Wandering+Inn&hardcover_series_id=5&back=%2Fseries%2F1",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/series/1"
        );
    }

    /// Asserts `response` redirects to `path` with an `?error=` popover
    /// message instead of rendering an error body.
    fn assert_error_redirect(response: &Response, path: &str) {
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()[header::LOCATION].to_str().unwrap();
        assert!(
            location.starts_with(&format!("{path}?error=")),
            "{location}"
        );
    }

    #[test]
    fn error_redirect_percent_encodes_the_message() {
        let response = error_redirect("/series/3", "No match for \"a&b\"?");
        assert_eq!(
            response.headers()[header::LOCATION],
            "/series/3?error=No+match+for+%22a%26b%22%3F"
        );
    }

    #[tokio::test]
    async fn override_post_syncs_new_id_and_drops_old_books() {
        let (app, pool) = seeded_app_with_metadata().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=The+Wandering+Inn&hardcover_series_id=101&back=%2Fseries%2F1",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/series/1");
        let series = crate::db::queries::get_series(&pool, 1)
            .await
            .expect("lookup series")
            .expect("series present");
        assert_eq!(series.match_status, MatchStatus::Overridden);
        assert_eq!(series.hardcover_series_id.as_deref(), Some("101"));
        // The old match's books are gone; the new series' book is stored but
        // left unstamped for the next check to announce.
        let known = crate::db::queries::known_releases_for_series(&pool, 1)
            .await
            .expect("known releases");
        assert_eq!(known.len(), 1, "{known:?}");
        assert_eq!(known[0].source_book_id, "hc-x1");
        assert!(known[0].upcoming_notified_at.is_none());
    }

    #[tokio::test]
    async fn override_post_sync_failure_returns_with_error() {
        let (app, pool) = seeded_app_with_metadata().await;

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=The+Wandering+Inn&hardcover_series_id=500&back=%2Fseries%2F1",
        )
        .await;

        assert_error_redirect(&response, "/series/1");
        // The override itself is still saved for the next check to retry.
        let row = get_series_override(&pool, "wandering inn")
            .await
            .expect("lookup override")
            .expect("override present");
        assert_eq!(row.hardcover_series_id.as_deref(), Some("500"));
    }

    #[tokio::test]
    async fn unmatched_page_keeps_overridden_series_editable_and_hides_ignored() {
        let (app, pool, _rx) = seeded_app().await;
        // A hand-matched series stays on the page with its id prefilled.
        let manual = upsert_series(&pool, "abs-3", "Cradle", false)
            .await
            .expect("seed series");
        set_series_match(
            &pool,
            manual.id,
            Some("777"),
            None,
            None,
            MatchStatus::Overridden,
            None,
        )
        .await
        .expect("mark overridden");
        let ignored = upsert_series(&pool, "abs-4", "Hidden Saga", false)
            .await
            .expect("seed series");
        set_series_match(
            &pool,
            ignored.id,
            None,
            None,
            None,
            MatchStatus::Ignored,
            None,
        )
        .await
        .expect("mark ignored");

        let (status, body) = get_page(&app, "/unmatched").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Cradle"), "{body}");
        assert!(body.contains(r#"value="777""#), "{body}");
        assert!(!body.contains("Hidden Saga"), "{body}");
    }

    #[tokio::test]
    async fn ignored_series_are_hidden_from_upcoming_and_new() {
        let (app, pool, _rx) = seeded_app().await;
        set_series_match(&pool, 1, None, None, None, MatchStatus::Ignored, None)
            .await
            .expect("mark ignored");

        let (_, upcoming) = get_page(&app, "/upcoming").await;
        let (_, new) = get_page(&app, "/new").await;

        assert!(!upcoming.contains("Book Two"), "{upcoming}");
        assert!(!new.contains("Book One"), "{new}");
    }

    #[tokio::test]
    async fn new_page_keeps_when_column_on_one_line() {
        let (app, _pool, _rx) = seeded_app().await;

        let (_, body) = get_page(&app, "/new").await;

        assert!(
            body.contains(r#"class="muted nowrap" data-label="When">2 days ago</td>"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn series_detail_shows_released_and_upcoming_with_watch() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, body) = get_page(&app, "/series/1").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("The Wandering Inn"), "{body}");
        assert!(body.contains("Book Two"), "{body}");
        assert!(body.contains("Book One"), "{body}");
        assert!(body.contains("watch-open"), "{body}");
        assert!(body.contains(r#"value="/series/1""#), "{body}");
        // Change-match form prefilled with the current Hardcover id.
        assert!(body.contains(r#"value="hc-1""#), "{body}");
    }

    #[tokio::test]
    async fn upcoming_page_sorts_bogus_dates_last() {
        let (app, pool, _rx) = seeded_app().await;
        upsert_known_release(
            &pool,
            1,
            "hc-bogus",
            "Bogus Dated Book",
            Some(9.0),
            Some(NaiveDate::from_ymd_opt(13, 1, 1).unwrap()),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("seed bogus");

        let (_, body) = get_page(&app, "/upcoming?undated=1").await;
        let two = body.find("Book Two").expect("book two");
        let bogus = body.find("Bogus Dated Book").expect("bogus");
        assert!(two < bogus, "plausible dates before unknown: {body}");
        assert!(body.contains(">unknown</td>"), "{body}");
    }

    #[tokio::test]
    async fn series_detail_sorts_upcoming_by_release_date_not_position() {
        let (app, pool, _rx) = seeded_app().await;
        let today = Utc::now().date_naive();
        // Higher series position but sooner date should appear first.
        upsert_known_release(
            &pool,
            1,
            "hc-b9",
            "Book Nine Soon",
            Some(9.0),
            Some(today + ChronoDuration::days(1)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("seed sooner upcoming");
        upsert_known_release(
            &pool,
            1,
            "hc-b3",
            "Book Three Later",
            Some(3.0),
            Some(today + ChronoDuration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("seed later upcoming");

        let (_, body) = get_page(&app, "/series/1").await;
        let nine = body.find("Book Nine Soon").expect("nine present");
        let three = body.find("Book Three Later").expect("three present");
        let two = body.find("Book Two").expect("two present");
        assert!(nine < two && two < three, "soonest date first: {body}");
    }

    #[tokio::test]
    async fn watchlist_moves_sent_reminders_to_history() {
        let (app, pool, _rx) = seeded_app().await;
        let id = release_id(&pool, "hc-b2").await;
        queries::add_watch(&pool, id, -1).await.expect("seed watch");
        queries::stamp_watch_reminded(&pool, id)
            .await
            .expect("stamp reminded");

        let (status, body) = get_page(&app, "/watchlist").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>History</h2>"), "{body}");
        assert!(body.contains("status-ok"), "{body}");
        assert!(body.contains(r#"href="/series/1""#), "{body}");
    }

    #[tokio::test]
    async fn series_detail_unknown_id_is_404() {
        let (app, _pool, _rx) = seeded_app().await;

        let (status, _) = get_page(&app, "/series/999").await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn series_page_links_to_detail() {
        let (app, _pool, _rx) = seeded_app().await;

        let (_, body) = get_page(&app, "/series").await;

        assert!(body.contains(r#"href="/series/1""#), "{body}");
    }

    #[tokio::test]
    async fn watch_from_series_detail_redirects_back() {
        let (app, _pool, _rx) = seeded_app().await;

        let response = post_form(&app, "/watch", "release_id=1&back=%2Fseries%2F1").await;

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/series/1"
        );
    }

    #[test]
    fn series_detail_path_requires_numeric_id() {
        assert!(is_series_detail_path("/series/12"));
        assert!(!is_series_detail_path("/series/"));
        assert!(!is_series_detail_path("/series/x"));
        assert!(!is_series_detail_path("//evil.com"));
    }

    #[tokio::test]
    async fn dismiss_new_release_hides_it_from_new_page() {
        let (app, pool, _rx) = seeded_app().await;
        let (_, before) = get_page(&app, "/new").await;
        assert!(before.contains("Book One"), "{before}");

        let response = post_form(&app, "/new/dismiss", "release_id=2&back=%2Fnew").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/new");

        let release = queries::get_known_release(&pool, 2)
            .await
            .expect("load")
            .expect("release 2");
        assert!(release.dismissed_at.is_some());

        let (_, after) = get_page(&app, "/new").await;
        assert!(!after.contains("Book One"), "{after}");
    }

    #[tokio::test]
    async fn watch_from_new_redirects_back() {
        let (app, _pool, _rx) = seeded_app().await;
        let response = post_form(
            &app,
            "/watch",
            "release_id=2&remind_days=30&remind_when=after&back=%2Fnew",
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/new");
    }

    #[tokio::test]
    async fn hardcover_search_lists_candidates_and_apply_posts_override() {
        let (app, pool) = seeded_app_with_metadata().await;
        let (status, body) = get_page(
            &app,
            "/hardcover/search?abs_name=Mother%20of%20Learning&q=Expanse&back=%2Funmatched",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("The Expanse"), "{body}");
        assert!(body.contains(r#"value="101""#), "{body}");
        assert!(body.contains(r#"action="/overrides""#), "{body}");

        let response = post_form(
            &app,
            "/overrides",
            "abs_name=Mother+of+Learning&hardcover_series_id=101&back=%2Funmatched",
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let ov = get_series_override(&pool, &normalize_series_name("Mother of Learning"))
            .await
            .expect("override")
            .expect("present");
        assert_eq!(ov.hardcover_series_id.as_deref(), Some("101"));
    }

    #[tokio::test]
    async fn merge_requires_confirm_then_keeps_keeper() {
        let (app, pool, _rx) = seeded_app().await;
        let (status, body) = get_page(&app, "/series/merge?keeper=1&other=2").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("The Wandering Inn"), "{body}");
        assert!(body.contains("Mother of Learning"), "{body}");
        assert!(body.contains(r#"name="confirm""#), "{body}");

        let rejected = post_form(&app, "/series/merge", "keeper_id=1&discard_id=2").await;
        assert_error_redirect(&rejected, "/series/merge?keeper=1&other=2");

        let applied = post_form(&app, "/series/merge", "keeper_id=1&discard_id=2&confirm=1").await;
        assert_eq!(applied.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            applied.headers().get(header::LOCATION).unwrap(),
            "/series/1?flash=merged"
        );
        assert!(
            queries::get_series(&pool, 2)
                .await
                .expect("query")
                .is_none()
        );
        assert!(
            queries::get_series(&pool, 1)
                .await
                .expect("query")
                .is_some()
        );
    }

    #[tokio::test]
    async fn settings_reload_applies_live_interval() {
        let (app, path, live) = settings_app().await;
        // Bump interval on disk, then reload without posting the form values.
        let mut config = crate::config::load_file(&path).expect("load");
        config.check.interval_days = 3;
        crate::config::save(&config, &path).expect("save");

        let response = post_form(&app, "/settings/reload", "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/settings?flash=reloaded"
        );
        assert_eq!(live.read().await.interval, Duration::from_secs(3 * 86_400));

        let (_, body) = get_page(&app, "/settings?flash=reloaded").await;
        assert!(body.contains("Live settings reloaded"), "{body}");
    }

    #[tokio::test]
    async fn settings_save_applies_live_and_updates_flash() {
        let (app, _path, _live) = settings_app().await;
        let response = post_form(&app, "/settings", SETTINGS_FORM).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let (_, body) = get_page(&app, "/settings?flash=saved").await;
        assert!(body.contains("are live now"), "{body}");
        assert!(body.contains("still need a daemon restart"), "{body}");
    }
}
