//! All SQL lives here, behind typed functions. Uses the non-macro sqlx API
//! (`sqlx::query`/`sqlx::query_as::<_, T>`) per PLAN.md section 1.

use chrono::{NaiveDate, Utc};
use sqlx::SqlitePool;
use thiserror::Error;

use super::models::{
    AuthorBook, AuthorSummary, CheckRun, CheckRunStatus, KnownRelease, MatchStatus, OwnedBook,
    Series, SeriesOverride, Watch, WatchedRelease,
};

/// Errors produced while running a query. Wraps `sqlx::Error` so callers keep
/// the underlying cause without every call site matching on `sqlx` directly.
#[derive(Debug, Error)]
pub enum QueryError {
    #[error("database query failed: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("could not serialize check_run errors: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Which notification a `known_releases` row is being stamped for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifiedKind {
    Upcoming,
    Released,
}

/// Inserts a series, or updates its ABS-sourced fields (name, completed flag)
/// if `abs_series_id` already exists. Never touches match/Hardcover fields,
/// so a re-sync doesn't undo prior matching work. Seeing a series in ABS
/// again un-archives it.
pub async fn upsert_series(
    pool: &SqlitePool,
    abs_series_id: &str,
    abs_name: &str,
    is_completed: bool,
) -> Result<Series, QueryError> {
    let series = sqlx::query_as::<_, Series>(
        r#"
        INSERT INTO series (abs_series_id, abs_name, is_completed)
        VALUES (?, ?, ?)
        ON CONFLICT(abs_series_id) DO UPDATE SET
            abs_name = excluded.abs_name,
            is_completed = excluded.is_completed,
            archived_at = NULL
        RETURNING *
        "#,
    )
    .bind(abs_series_id)
    .bind(abs_name)
    .bind(is_completed)
    .fetch_one(pool)
    .await?;

    Ok(series)
}

/// Inserts an owned book, or updates it if `abs_item_id` already exists.
#[allow(clippy::too_many_arguments)] // one arg per column; a params struct would just move the noise
pub async fn upsert_owned_book(
    pool: &SqlitePool,
    series_id: i64,
    abs_item_id: &str,
    title: &str,
    sequence: Option<f64>,
    asin: Option<&str>,
    isbn: Option<&str>,
    author: Option<&str>,
    language: Option<&str>,
) -> Result<OwnedBook, QueryError> {
    let book = sqlx::query_as::<_, OwnedBook>(
        r#"
        INSERT INTO owned_books (series_id, abs_item_id, title, sequence, asin, isbn, author, language)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(abs_item_id) DO UPDATE SET
            series_id = excluded.series_id,
            title = excluded.title,
            sequence = excluded.sequence,
            asin = excluded.asin,
            isbn = excluded.isbn,
            author = excluded.author,
            language = excluded.language
        RETURNING *
        "#,
    )
    .bind(series_id)
    .bind(abs_item_id)
    .bind(title)
    .bind(sequence)
    .bind(asin)
    .bind(isbn)
    .bind(author)
    .bind(language)
    .fetch_one(pool)
    .await?;

    Ok(book)
}

/// Most common language tag among owned books (trimmed, lowercased). Used
/// when Settings leaves Hardcover language empty (auto-derive from the
/// library). Returns `None` when no owned book has a language set.
pub async fn majority_owned_language(pool: &SqlitePool) -> Result<Option<String>, QueryError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT lower(trim(language)) AS lang, COUNT(*) AS n
        FROM owned_books
        WHERE language IS NOT NULL AND trim(language) != ''
        GROUP BY lang
        ORDER BY n DESC, lang ASC
        LIMIT 1
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().next().map(|(lang, _)| lang))
}

/// All active (non-archived) series with the given `match_status`, e.g.
/// `Unmatched` for the dashboard's review queue.
pub async fn get_series_by_match_status(
    pool: &SqlitePool,
    status: MatchStatus,
) -> Result<Vec<Series>, QueryError> {
    let rows = sqlx::query_as::<_, Series>(
        "SELECT * FROM series WHERE match_status = ? AND archived_at IS NULL",
    )
    .bind(status)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// One tracked series by id, if it exists (`GET /series/{id}`).
pub async fn get_series(pool: &SqlitePool, id: i64) -> Result<Option<Series>, QueryError> {
    let row = sqlx::query_as::<_, Series>("SELECT * FROM series WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;

    Ok(row)
}

/// Every known release of one series in reading order (position, then
/// date; unpositioned books last), for the series detail page.
pub async fn list_series_releases(
    pool: &SqlitePool,
    series_id: i64,
) -> Result<Vec<KnownRelease>, QueryError> {
    let rows = sqlx::query_as::<_, KnownRelease>(
        r#"
        SELECT * FROM known_releases
        WHERE series_id = ?
        ORDER BY position IS NULL, position ASC,
                 release_date IS NULL, release_date ASC
        "#,
    )
    .bind(series_id)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// All tracked series, sorted by ABS name. The dashboard uses this to map
/// `series_id`s to names and to find rows affected by a new override.
pub async fn list_series(pool: &SqlitePool) -> Result<Vec<Series>, QueryError> {
    let rows = sqlx::query_as::<_, Series>("SELECT * FROM series ORDER BY abs_name")
        .fetch_all(pool)
        .await?;

    Ok(rows)
}

/// Records the outcome of matching a series against Hardcover (or an
/// override/ignore decision) and stamps `last_checked_at`. When
/// `is_completed` is `Some`, Hardcover's completion flag is stored too.
pub async fn set_series_match(
    pool: &SqlitePool,
    series_id: i64,
    hardcover_series_id: Option<&str>,
    hardcover_name: Option<&str>,
    hardcover_slug: Option<&str>,
    match_status: MatchStatus,
    is_completed: Option<bool>,
) -> Result<(), QueryError> {
    sqlx::query(
        r#"
        UPDATE series SET
            hardcover_series_id = ?,
            hardcover_name = ?,
            hardcover_slug = ?,
            match_status = ?,
            is_completed = COALESCE(?, is_completed),
            last_checked_at = ?
        WHERE id = ?
        "#,
    )
    .bind(hardcover_series_id)
    .bind(hardcover_name)
    .bind(hardcover_slug)
    .bind(match_status)
    .bind(is_completed)
    .bind(Utc::now())
    .bind(series_id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Inserts a newly-seen remote book, or updates its title/position/date/
/// status/asin if `(series_id, source_book_id)` already exists (the `UNIQUE`
/// constraint dedupes re-fetches). `first_seen_at` and the notified-at
/// columns are set only on first insert and never overwritten.
///
/// A brand-new row copies notification stamps from any earlier row with the
/// same Hardcover book id. That happens when Audiobookshelf assigns a series
/// a new id (an app or library rebuild): the book is new to this series row
/// but the user was already told about it, so it must not notify again.
#[allow(clippy::too_many_arguments)] // one arg per column; a params struct would just move the noise
pub async fn upsert_known_release(
    pool: &SqlitePool,
    series_id: i64,
    source_book_id: &str,
    title: &str,
    position: Option<f64>,
    release_date: Option<NaiveDate>,
    status: super::models::ReleaseStatus,
    asin: Option<&str>,
    primary_source_book_id: Option<&str>,
    collapse_reason: Option<&str>,
) -> Result<KnownRelease, QueryError> {
    let release = sqlx::query_as::<_, KnownRelease>(
        r#"
        INSERT INTO known_releases (
            series_id, source_book_id, title, position, release_date, status, asin,
            first_seen_at, upcoming_notified_at, released_notified_at, dismissed_at,
            primary_source_book_id, collapse_reason
        )
        VALUES (
            ?, ?, ?, ?, ?, ?, ?, ?,
            (SELECT upcoming_notified_at FROM known_releases
              WHERE source_book_id = ? AND upcoming_notified_at IS NOT NULL
              ORDER BY upcoming_notified_at LIMIT 1),
            (SELECT released_notified_at FROM known_releases
              WHERE source_book_id = ? AND released_notified_at IS NOT NULL
              ORDER BY released_notified_at LIMIT 1),
            (SELECT dismissed_at FROM known_releases
              WHERE source_book_id = ? AND dismissed_at IS NOT NULL
              ORDER BY dismissed_at LIMIT 1),
            ?, ?
        )
        ON CONFLICT(series_id, source_book_id) DO UPDATE SET
            title = excluded.title,
            position = excluded.position,
            release_date = excluded.release_date,
            status = excluded.status,
            asin = excluded.asin,
            primary_source_book_id = excluded.primary_source_book_id,
            collapse_reason = excluded.collapse_reason
        RETURNING *
        "#,
    )
    .bind(series_id)
    .bind(source_book_id)
    .bind(title)
    .bind(position)
    .bind(release_date)
    .bind(status)
    .bind(asin)
    .bind(Utc::now())
    .bind(source_book_id)
    .bind(source_book_id)
    .bind(source_book_id)
    .bind(primary_source_book_id)
    .bind(collapse_reason)
    .fetch_one(pool)
    .await?;

    Ok(release)
}

/// All `known_releases` rows for one series, as prior state for the
/// checker's diff phase.
pub async fn known_releases_for_series(
    pool: &SqlitePool,
    series_id: i64,
) -> Result<Vec<KnownRelease>, QueryError> {
    let rows =
        sqlx::query_as::<_, KnownRelease>("SELECT * FROM known_releases WHERE series_id = ?")
            .bind(series_id)
            .fetch_all(pool)
            .await?;

    Ok(rows)
}

/// All `owned_books` rows for one series, for re-diffing a series without
/// re-reading ABS.
pub async fn owned_books_for_series(
    pool: &SqlitePool,
    series_id: i64,
) -> Result<Vec<OwnedBook>, QueryError> {
    let rows = sqlx::query_as::<_, OwnedBook>("SELECT * FROM owned_books WHERE series_id = ?")
        .bind(series_id)
        .fetch_all(pool)
        .await?;

    Ok(rows)
}

/// Archives every active series whose ABS id is not in `seen_abs_ids` and
/// deletes its owned books, all in one transaction. Known releases and
/// watches stay: they hold notification stamps, and dropping them made every
/// alert fire again the next time the series showed up (a rebuild that
/// briefly hides series from ABS, or a new ABS series id). The series row
/// and its match survive so a later sync that sees it again can restore it.
/// Returns the number of series archived.
pub async fn archive_missing_series(
    pool: &SqlitePool,
    seen_abs_ids: &[String],
) -> Result<u64, QueryError> {
    let mut tx = pool.begin().await?;
    let archived = sqlx::query(
        r#"
        UPDATE series SET archived_at = ?
        WHERE archived_at IS NULL
          AND abs_series_id NOT IN (SELECT value FROM json_each(?))
        "#,
    )
    .bind(Utc::now())
    // One JSON array param instead of an IN list, so large libraries can't
    // hit sqlite's bound-parameter limit.
    .bind(serde_json::to_string(seen_abs_ids)?)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    // Owned books are a mirror of ABS, so drop them for anything archived.
    // Known releases are not: their notified-at stamps are what stops a
    // later sync from sending every alert again.
    sqlx::query(
        "DELETE FROM owned_books WHERE series_id IN \
         (SELECT id FROM series WHERE archived_at IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(archived)
}

/// Deletes every `known_releases` row for one series (watches cascade).
/// Used when a series is re-pointed at a different Hardcover series, so
/// books from the old match don't linger.
pub async fn delete_known_releases_for_series(
    pool: &SqlitePool,
    series_id: i64,
) -> Result<(), QueryError> {
    sqlx::query("DELETE FROM known_releases WHERE series_id = ?")
        .bind(series_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Releases due an "upcoming" notification: a future `release_date`, not yet
/// stamped, not already owned.
pub async fn releases_needing_upcoming_notification(
    pool: &SqlitePool,
    today: NaiveDate,
) -> Result<Vec<KnownRelease>, QueryError> {
    let rows = sqlx::query_as::<_, KnownRelease>(
        r#"
        SELECT * FROM known_releases
        WHERE release_date IS NOT NULL
          AND release_date > ?
          AND upcoming_notified_at IS NULL
          AND status != 'owned'
        "#,
    )
    .bind(today)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Releases due a "released" notification: `release_date` today or in the
/// past, not yet stamped, not already owned.
pub async fn releases_needing_released_notification(
    pool: &SqlitePool,
    today: NaiveDate,
) -> Result<Vec<KnownRelease>, QueryError> {
    let rows = sqlx::query_as::<_, KnownRelease>(
        r#"
        SELECT * FROM known_releases
        WHERE release_date IS NOT NULL
          AND release_date <= ?
          AND released_notified_at IS NULL
          AND status != 'owned'
        "#,
    )
    .bind(today)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Stamps a `known_releases` row as notified for `kind`. Called only after at
/// least one notifier has succeeded, so a total outage lets the next run
/// retry (see PLAN.md section 4).
pub async fn stamp_notified(
    pool: &SqlitePool,
    known_release_id: i64,
    kind: NotifiedKind,
) -> Result<(), QueryError> {
    let column = match kind {
        NotifiedKind::Upcoming => "upcoming_notified_at",
        NotifiedKind::Released => "released_notified_at",
    };
    let sql = format!("UPDATE known_releases SET {column} = ? WHERE id = ?");

    sqlx::query(&sql)
        .bind(Utc::now())
        .bind(known_release_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Looks up a manual series override by normalized ABS name, if one exists.
pub async fn get_series_override(
    pool: &SqlitePool,
    abs_name_normalized: &str,
) -> Result<Option<SeriesOverride>, QueryError> {
    let row = sqlx::query_as::<_, SeriesOverride>(
        "SELECT * FROM series_overrides WHERE abs_name_normalized = ?",
    )
    .bind(abs_name_normalized)
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

/// Creates or replaces a manual series override (dashboard `POST /overrides`).
pub async fn set_series_override(
    pool: &SqlitePool,
    abs_name_normalized: &str,
    hardcover_series_id: Option<&str>,
    ignore: bool,
) -> Result<SeriesOverride, QueryError> {
    let row = sqlx::query_as::<_, SeriesOverride>(
        r#"
        INSERT INTO series_overrides (abs_name_normalized, hardcover_series_id, ignore)
        VALUES (?, ?, ?)
        ON CONFLICT(abs_name_normalized) DO UPDATE SET
            hardcover_series_id = excluded.hardcover_series_id,
            ignore = excluded.ignore
        RETURNING *
        "#,
    )
    .bind(abs_name_normalized)
    .bind(hardcover_series_id)
    .bind(ignore)
    .fetch_one(pool)
    .await?;

    Ok(row)
}

/// Starts a new check run and returns its id. Status begins `running`;
/// finalize with [`finalize_check_run`].
pub async fn insert_check_run(pool: &SqlitePool) -> Result<i64, QueryError> {
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO check_runs (started_at, status) VALUES (?, 'running') RETURNING id",
    )
    .bind(Utc::now())
    .fetch_one(pool)
    .await?;

    Ok(id)
}

/// Marks a check run finished with its final status and tallies. `errors` is
/// serialized as a JSON array of per-series error strings.
pub async fn finalize_check_run(
    pool: &SqlitePool,
    id: i64,
    status: CheckRunStatus,
    series_checked: i64,
    events_found: i64,
    errors: &[String],
) -> Result<(), QueryError> {
    let errors_json = if errors.is_empty() {
        None
    } else {
        Some(serde_json::to_string(errors)?)
    };

    sqlx::query(
        r#"
        UPDATE check_runs SET
            finished_at = ?,
            status = ?,
            series_checked = ?,
            events_found = ?,
            errors = ?
        WHERE id = ?
        "#,
    )
    .bind(Utc::now())
    .bind(status)
    .bind(series_checked)
    .bind(events_found)
    .bind(errors_json)
    .bind(id)
    .execute(pool)
    .await?;

    Ok(())
}

/// Marks every check run still `running` as `timed_out`, stamping
/// `finished_at` and recording `message` as its only error. Called after a
/// run is cancelled for exceeding the configured timeout.
pub async fn time_out_running_check_runs(
    pool: &SqlitePool,
    message: &str,
) -> Result<u64, QueryError> {
    let errors_json = serde_json::to_string(&[message])?;
    let result = sqlx::query(
        "UPDATE check_runs SET finished_at = ?, status = 'timed_out', errors = ? WHERE status = 'running'",
    )
    .bind(Utc::now())
    .bind(errors_json)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

/// Most recent check runs, newest first, for the dashboard status page.
pub async fn recent_check_runs(pool: &SqlitePool, limit: i64) -> Result<Vec<CheckRun>, QueryError> {
    let rows =
        sqlx::query_as::<_, CheckRun>("SELECT * FROM check_runs ORDER BY started_at DESC LIMIT ?")
            .bind(limit)
            .fetch_all(pool)
            .await?;

    Ok(rows)
}

/// Releases with `status = 'upcoming'`, sorted by `release_date` ascending
/// with `NULL` dates last (`GET /upcoming`). Releases of ignored or archived
/// series are left out. Archived series keep their rows so a later sync does
/// not notify again, but those books stay off this list until the series is
/// back.
pub async fn list_upcoming_releases(pool: &SqlitePool) -> Result<Vec<KnownRelease>, QueryError> {
    let rows = sqlx::query_as::<_, KnownRelease>(&format!(
        r#"
        SELECT kr.* FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        WHERE kr.status = 'upcoming'
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
          AND ({primary})
          AND ({dedupe})
        ORDER BY kr.release_date IS NULL, kr.release_date ASC
        "#,
        primary = PRIMARY_ONLY_SQL,
        dedupe = cross_series_dedupe_sql("upcoming"),
    ))
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Releases with `status = 'released'`, newest first (`GET /new`).
/// Releases of ignored or archived series are left out.
pub async fn list_new_releases(pool: &SqlitePool) -> Result<Vec<KnownRelease>, QueryError> {
    let rows = sqlx::query_as::<_, KnownRelease>(&format!(
        r#"
        SELECT kr.* FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        WHERE kr.status = 'released'
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
          AND kr.dismissed_at IS NULL
          AND ({primary})
          AND ({dedupe})
        ORDER BY kr.release_date DESC
        "#,
        primary = PRIMARY_ONLY_SQL,
        dedupe = cross_series_dedupe_sql("released"),
    ))
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// SQL fragment: a release date is usable when present and year >= 1000.
/// Matches the dashboard's display floor for bogus Hardcover dates.
const PLAUSIBLE_DATE_SQL: &str =
    "kr.release_date IS NOT NULL AND CAST(strftime('%Y', kr.release_date) AS INTEGER) >= 1000";

/// List pages only show collapse primaries (variants expand on series detail).
const PRIMARY_ONLY_SQL: &str = "kr.primary_source_book_id IS NULL";

/// One list row per Hardcover book across overlapping tracked series: keep the
/// lowest `known_releases.id` among matching primary rows (stable identity).
fn cross_series_dedupe_sql(status: &str) -> String {
    format!(
        r#"kr.id = (
            SELECT krx.id FROM known_releases krx
            JOIN series sx ON sx.id = krx.series_id
            WHERE krx.source_book_id = kr.source_book_id
              AND krx.primary_source_book_id IS NULL
              AND krx.status = '{status}'
              AND sx.match_status != 'ignored'
              AND sx.archived_at IS NULL
            ORDER BY krx.id ASC
            LIMIT 1
        )"#,
        status = status
    )
}

/// Paginated upcoming releases for the dashboard. When `window_all` is false,
/// only books releasing within `today..=today+window_days` are included, plus
/// undated/bogus-dated books (so they stay reachable without switching to All).
/// `q` is an optional `LIKE` pattern (`%needle%`, already escaped).
/// `watched` filters to watched (`Some(true)`) or unwatched (`Some(false)`).
/// `include_undated` keeps undated/bogus-dated books; when false they are
/// dropped from both the windowed and All views.
#[allow(clippy::too_many_arguments)]
pub async fn list_upcoming_releases_page(
    pool: &SqlitePool,
    q: Option<&str>,
    window_all: bool,
    window_days: Option<i64>,
    watched: Option<bool>,
    include_undated: bool,
    limit: i64,
    offset: i64,
    today: NaiveDate,
) -> Result<(Vec<KnownRelease>, i64), QueryError> {
    let until = today + chrono::Duration::days(window_days.unwrap_or(90));
    let pattern = q.unwrap_or("");
    let has_q = q.is_some();
    let watch_filter = match watched {
        Some(true) => "watched",
        Some(false) => "unwatched",
        None => "",
    };

    let (total,): (i64,) = sqlx::query_as(&format!(
        r#"
        SELECT COUNT(*) FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        LEFT JOIN (
            SELECT series_id, GROUP_CONCAT(DISTINCT author) AS authors
            FROM owned_books WHERE author IS NOT NULL GROUP BY series_id
        ) a ON a.series_id = kr.series_id
        LEFT JOIN watches w ON w.known_release_id = kr.id
        WHERE kr.status = 'upcoming'
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
          AND ({primary})
          AND ({dedupe})
          AND (
            ?1
            OR (({plausible}) AND kr.release_date >= ?2 AND kr.release_date <= ?3)
            OR NOT ({plausible})
          )
          AND (
            NOT ?4
            OR s.abs_name LIKE ?5 ESCAPE '\'
            OR kr.title LIKE ?5 ESCAPE '\'
            OR IFNULL(a.authors, '') LIKE ?5 ESCAPE '\'
          )
          AND (
            ?6 = ''
            OR (?6 = 'watched' AND w.known_release_id IS NOT NULL)
            OR (?6 = 'unwatched' AND w.known_release_id IS NULL)
          )
          AND (?7 OR ({plausible}))
        "#,
        plausible = PLAUSIBLE_DATE_SQL,
        primary = PRIMARY_ONLY_SQL,
        dedupe = cross_series_dedupe_sql("upcoming"),
    ))
    .bind(window_all)
    .bind(today)
    .bind(until)
    .bind(has_q)
    .bind(pattern)
    .bind(watch_filter)
    .bind(include_undated)
    .fetch_one(pool)
    .await?;

    let rows = sqlx::query_as::<_, KnownRelease>(&format!(
        r#"
        SELECT kr.* FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        LEFT JOIN (
            SELECT series_id, GROUP_CONCAT(DISTINCT author) AS authors
            FROM owned_books WHERE author IS NOT NULL GROUP BY series_id
        ) a ON a.series_id = kr.series_id
        LEFT JOIN watches w ON w.known_release_id = kr.id
        WHERE kr.status = 'upcoming'
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
          AND ({primary})
          AND ({dedupe})
          AND (
            ?1
            OR (({plausible}) AND kr.release_date >= ?2 AND kr.release_date <= ?3)
            OR NOT ({plausible})
          )
          AND (
            NOT ?4
            OR s.abs_name LIKE ?5 ESCAPE '\'
            OR kr.title LIKE ?5 ESCAPE '\'
            OR IFNULL(a.authors, '') LIKE ?5 ESCAPE '\'
          )
          AND (
            ?6 = ''
            OR (?6 = 'watched' AND w.known_release_id IS NOT NULL)
            OR (?6 = 'unwatched' AND w.known_release_id IS NULL)
          )
          AND (?7 OR ({plausible}))
        ORDER BY CASE WHEN ({plausible}) THEN 0 ELSE 1 END,
                 kr.release_date ASC,
                 kr.title COLLATE NOCASE
        LIMIT ?8 OFFSET ?9
        "#,
        plausible = PLAUSIBLE_DATE_SQL,
        primary = PRIMARY_ONLY_SQL,
        dedupe = cross_series_dedupe_sql("upcoming"),
    ))
    .bind(window_all)
    .bind(today)
    .bind(until)
    .bind(has_q)
    .bind(pattern)
    .bind(watch_filter)
    .bind(include_undated)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok((rows, total))
}

/// Paginated new releases for the dashboard. When `window_all` is false, only
/// books released within `today-window_days..=today` are included, plus
/// undated/bogus-dated released books.
#[allow(clippy::too_many_arguments)]
pub async fn list_new_releases_page(
    pool: &SqlitePool,
    q: Option<&str>,
    window_all: bool,
    window_days: Option<i64>,
    limit: i64,
    offset: i64,
    today: NaiveDate,
) -> Result<(Vec<KnownRelease>, i64), QueryError> {
    let since = today - chrono::Duration::days(window_days.unwrap_or(90));
    let pattern = q.unwrap_or("");
    let has_q = q.is_some();

    let (total,): (i64,) = sqlx::query_as(&format!(
        r#"
        SELECT COUNT(*) FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        LEFT JOIN (
            SELECT series_id, GROUP_CONCAT(DISTINCT author) AS authors
            FROM owned_books WHERE author IS NOT NULL GROUP BY series_id
        ) a ON a.series_id = kr.series_id
        WHERE kr.status = 'released'
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
          AND kr.dismissed_at IS NULL
          AND ({primary})
          AND ({dedupe})
          AND (
            ?1
            OR (({plausible}) AND kr.release_date >= ?2 AND kr.release_date <= ?3)
            OR NOT ({plausible})
          )
          AND (
            NOT ?4
            OR s.abs_name LIKE ?5 ESCAPE '\'
            OR kr.title LIKE ?5 ESCAPE '\'
            OR IFNULL(a.authors, '') LIKE ?5 ESCAPE '\'
          )
        "#,
        plausible = PLAUSIBLE_DATE_SQL,
        primary = PRIMARY_ONLY_SQL,
        dedupe = cross_series_dedupe_sql("released"),
    ))
    .bind(window_all)
    .bind(since)
    .bind(today)
    .bind(has_q)
    .bind(pattern)
    .fetch_one(pool)
    .await?;

    let rows = sqlx::query_as::<_, KnownRelease>(&format!(
        r#"
        SELECT kr.* FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        LEFT JOIN (
            SELECT series_id, GROUP_CONCAT(DISTINCT author) AS authors
            FROM owned_books WHERE author IS NOT NULL GROUP BY series_id
        ) a ON a.series_id = kr.series_id
        WHERE kr.status = 'released'
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
          AND kr.dismissed_at IS NULL
          AND ({primary})
          AND ({dedupe})
          AND (
            ?1
            OR (({plausible}) AND kr.release_date >= ?2 AND kr.release_date <= ?3)
            OR NOT ({plausible})
          )
          AND (
            NOT ?4
            OR s.abs_name LIKE ?5 ESCAPE '\'
            OR kr.title LIKE ?5 ESCAPE '\'
            OR IFNULL(a.authors, '') LIKE ?5 ESCAPE '\'
          )
        ORDER BY CASE WHEN ({plausible}) THEN 0 ELSE 1 END,
                 kr.release_date DESC,
                 kr.title COLLATE NOCASE
        LIMIT ?6 OFFSET ?7
        "#,
        plausible = PLAUSIBLE_DATE_SQL,
        primary = PRIMARY_ONLY_SQL,
        dedupe = cross_series_dedupe_sql("released"),
    ))
    .bind(window_all)
    .bind(since)
    .bind(today)
    .bind(has_q)
    .bind(pattern)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok((rows, total))
}

/// One known release by id, if it exists. The dashboard uses this to
/// validate watch form posts before touching the watch list.
pub async fn get_known_release(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<KnownRelease>, QueryError> {
    let row = sqlx::query_as::<_, KnownRelease>("SELECT * FROM known_releases WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;

    Ok(row)
}

/// Marks a release dismissed so it stays off `/new` across subsequent syncs.
/// Idempotent; returns whether a row was updated.
pub async fn dismiss_release(pool: &SqlitePool, release_id: i64) -> Result<bool, QueryError> {
    let result = sqlx::query(
        r#"
        UPDATE known_releases
        SET dismissed_at = COALESCE(dismissed_at, ?)
        WHERE id = ?
        "#,
    )
    .bind(Utc::now())
    .bind(release_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Outcome of merging `discard_id` into `keeper_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesMergeResult {
    pub keeper_id: i64,
    pub discarded_id: i64,
    pub moved_owned: u64,
    pub moved_releases: u64,
    pub merged_releases: u64,
}

/// Merges `discard_id` into `keeper_id` inside one transaction: owned books
/// and known releases move (Hardcover book ids already on the keeper absorb
/// the discarder, keeping the earlier notification/dismiss stamps and any
/// watch), then the discarder series row is deleted. Series overrides keyed
/// by the discarder's normalized ABS name are removed; the keeper's match
/// and override are left alone. Caller must confirm both ids exist and differ.
pub async fn merge_series(
    pool: &SqlitePool,
    keeper_id: i64,
    discard_id: i64,
) -> Result<SeriesMergeResult, QueryError> {
    if keeper_id == discard_id {
        return Err(QueryError::Sqlx(sqlx::Error::Protocol(
            "cannot merge a series into itself".into(),
        )));
    }

    let mut tx = pool.begin().await?;

    let keeper = sqlx::query_as::<_, Series>("SELECT * FROM series WHERE id = ?")
        .bind(keeper_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| sqlx::Error::RowNotFound)?;
    let discard = sqlx::query_as::<_, Series>("SELECT * FROM series WHERE id = ?")
        .bind(discard_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| sqlx::Error::RowNotFound)?;

    // If the keeper has no Hardcover match yet, adopt the discarder's.
    if keeper.hardcover_series_id.is_none()
        && matches!(
            discard.match_status,
            MatchStatus::Matched | MatchStatus::Overridden
        )
        && let Some(hc_id) = discard.hardcover_series_id.as_deref()
    {
        sqlx::query(
            r#"
            UPDATE series SET
                hardcover_series_id = ?,
                hardcover_name = ?,
                hardcover_slug = ?,
                match_status = ?,
                is_completed = ?
            WHERE id = ?
            "#,
        )
        .bind(hc_id)
        .bind(discard.hardcover_name.as_deref())
        .bind(discard.hardcover_slug.as_deref())
        .bind(discard.match_status)
        .bind(discard.is_completed)
        .bind(keeper_id)
        .execute(&mut *tx)
        .await?;
    }

    // Owned books: reassign; drop discarder copies that collide on abs_item_id.
    let moved_owned = sqlx::query(
        r#"
        UPDATE owned_books SET series_id = ?
        WHERE series_id = ?
          AND abs_item_id NOT IN (SELECT abs_item_id FROM owned_books WHERE series_id = ?)
        "#,
    )
    .bind(keeper_id)
    .bind(discard_id)
    .bind(keeper_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("DELETE FROM owned_books WHERE series_id = ?")
        .bind(discard_id)
        .execute(&mut *tx)
        .await?;

    let discard_releases: Vec<KnownRelease> =
        sqlx::query_as("SELECT * FROM known_releases WHERE series_id = ?")
            .bind(discard_id)
            .fetch_all(&mut *tx)
            .await?;

    let mut moved_releases = 0u64;
    let mut merged_releases = 0u64;
    for release in discard_releases {
        let existing: Option<KnownRelease> = sqlx::query_as(
            "SELECT * FROM known_releases WHERE series_id = ? AND source_book_id = ?",
        )
        .bind(keeper_id)
        .bind(&release.source_book_id)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(keeper_release) = existing {
            // Prefer earliest notify/dismiss stamps; retarget watches.
            sqlx::query(
                r#"
                UPDATE known_releases SET
                    upcoming_notified_at = CASE
                        WHEN upcoming_notified_at IS NULL THEN ?
                        WHEN ? IS NOT NULL AND ? < upcoming_notified_at THEN ?
                        ELSE upcoming_notified_at END,
                    released_notified_at = CASE
                        WHEN released_notified_at IS NULL THEN ?
                        WHEN ? IS NOT NULL AND ? < released_notified_at THEN ?
                        ELSE released_notified_at END,
                    dismissed_at = CASE
                        WHEN dismissed_at IS NULL THEN ?
                        WHEN ? IS NOT NULL AND ? < dismissed_at THEN ?
                        ELSE dismissed_at END
                WHERE id = ?
                "#,
            )
            .bind(release.upcoming_notified_at)
            .bind(release.upcoming_notified_at)
            .bind(release.upcoming_notified_at)
            .bind(release.upcoming_notified_at)
            .bind(release.released_notified_at)
            .bind(release.released_notified_at)
            .bind(release.released_notified_at)
            .bind(release.released_notified_at)
            .bind(release.dismissed_at)
            .bind(release.dismissed_at)
            .bind(release.dismissed_at)
            .bind(release.dismissed_at)
            .bind(keeper_release.id)
            .execute(&mut *tx)
            .await?;

            // Move watches onto the keeper release when it has none yet.
            sqlx::query(
                r#"
                UPDATE watches SET known_release_id = ?
                WHERE known_release_id = ?
                  AND NOT EXISTS (
                    SELECT 1 FROM watches WHERE known_release_id = ?
                  )
                "#,
            )
            .bind(keeper_release.id)
            .bind(release.id)
            .bind(keeper_release.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM watches WHERE known_release_id = ?")
                .bind(release.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM known_releases WHERE id = ?")
                .bind(release.id)
                .execute(&mut *tx)
                .await?;
            merged_releases += 1;
        } else {
            sqlx::query("UPDATE known_releases SET series_id = ? WHERE id = ?")
                .bind(keeper_id)
                .bind(release.id)
                .execute(&mut *tx)
                .await?;
            moved_releases += 1;
        }
    }

    // Drop override keyed by the discarded ABS name so it cannot resurrect.
    let discarded_key = crate::matching::normalize_series_name(&discard.abs_name);
    sqlx::query("DELETE FROM series_overrides WHERE abs_name_normalized = ?")
        .bind(discarded_key)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(discard_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    Ok(SeriesMergeResult {
        keeper_id,
        discarded_id: discard_id,
        moved_owned,
        moved_releases,
        merged_releases,
    })
}

/// Adds a release to the watch list, or updates its reminder window if
/// already watched. `remind_offset_days` is signed: negative = days before
/// the release, positive = days after. Changing the window resets the
/// delivered stamp so the reminder fires again at the new time. Saving the
/// same window again leaves the stamp alone, so a repeated form post cannot
/// re-send a reminder that already went out.
pub async fn add_watch(
    pool: &SqlitePool,
    known_release_id: i64,
    remind_offset_days: i64,
) -> Result<Watch, QueryError> {
    let watch = sqlx::query_as::<_, Watch>(
        r#"
        INSERT INTO watches (known_release_id, remind_offset_days, created_at)
        VALUES (?, ?, ?)
        ON CONFLICT(known_release_id) DO UPDATE SET
            remind_offset_days = excluded.remind_offset_days,
            reminder_notified_at = CASE
                WHEN watches.remind_offset_days = excluded.remind_offset_days
                    THEN watches.reminder_notified_at
                ELSE NULL
            END
        RETURNING *
        "#,
    )
    .bind(known_release_id)
    .bind(remind_offset_days)
    .bind(Utc::now())
    .fetch_one(pool)
    .await?;

    Ok(watch)
}

/// Removes a release from the watch list. Removing an unwatched release is a
/// no-op.
pub async fn remove_watch(pool: &SqlitePool, known_release_id: i64) -> Result<(), QueryError> {
    sqlx::query("DELETE FROM watches WHERE known_release_id = ?")
        .bind(known_release_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Every watched release with its series name, soonest release date first,
/// unknown dates last (`GET /watchlist`).
pub async fn list_watched_releases(pool: &SqlitePool) -> Result<Vec<WatchedRelease>, QueryError> {
    let rows = sqlx::query_as::<_, WatchedRelease>(
        r#"
        SELECT
            kr.id AS known_release_id,
            kr.series_id,
            w.remind_offset_days,
            w.reminder_notified_at,
            s.abs_name AS series_name,
            s.hardcover_slug,
            kr.title,
            kr.position,
            kr.release_date,
            kr.asin
        FROM watches w
        JOIN known_releases kr ON kr.id = w.known_release_id
        JOIN series s ON s.id = kr.series_id
        ORDER BY kr.release_date IS NULL, kr.release_date ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Watched releases whose reminder fires today: a known release date,
/// `release_date + remind_offset_days` equal to `today`, and no reminder
/// delivered yet. A window that already passed is not due. Restarting the
/// app must not send reminders for days that are over, and a reminder that
/// was already delivered stays stamped so it is not sent again.
pub async fn watches_due_reminder(
    pool: &SqlitePool,
    today: NaiveDate,
) -> Result<Vec<WatchedRelease>, QueryError> {
    // SQLite date modifiers accept both "-3 days" and "7 days" (unsigned means
    // forward), so concatenating the signed offset directly works for both
    // before- and after-release windows.
    let rows = sqlx::query_as::<_, WatchedRelease>(
        r#"
        SELECT
            kr.id AS known_release_id,
            kr.series_id,
            w.remind_offset_days,
            w.reminder_notified_at,
            s.abs_name AS series_name,
            s.hardcover_slug,
            kr.title,
            kr.position,
            kr.release_date,
            kr.asin
        FROM watches w
        JOIN known_releases kr ON kr.id = w.known_release_id
        JOIN series s ON s.id = kr.series_id
        WHERE kr.release_date IS NOT NULL
          AND w.reminder_notified_at IS NULL
          AND DATE(kr.release_date, w.remind_offset_days || ' days') = DATE(?)
        ORDER BY kr.release_date ASC
        "#,
    )
    .bind(today)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Stamps a watch as reminded. Called only after at least one notifier
/// succeeded, so a total outage retries next time (same rule as
/// [`stamp_notified`]).
pub async fn stamp_watch_reminded(
    pool: &SqlitePool,
    known_release_id: i64,
) -> Result<(), QueryError> {
    sqlx::query("UPDATE watches SET reminder_notified_at = ? WHERE known_release_id = ?")
        .bind(Utc::now())
        .bind(known_release_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Ids of releases currently on the watch list, for the upcoming page's
/// watch/unwatch buttons.
pub async fn watched_release_ids(
    pool: &SqlitePool,
) -> Result<std::collections::HashSet<i64>, QueryError> {
    let rows: Vec<(i64,)> = sqlx::query_as("SELECT known_release_id FROM watches")
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// When the most recent completed check run finished (`ok` or `partial`;
/// failed runs don't count), or `None` if no run has ever completed. Drives
/// the scheduler's scan cooldown.
pub async fn latest_completed_check_run(
    pool: &SqlitePool,
) -> Result<Option<chrono::DateTime<Utc>>, QueryError> {
    let (finished_at,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT MAX(finished_at) FROM check_runs WHERE status IN ('ok', 'partial')")
            .fetch_one(pool)
            .await?;

    Ok(finished_at)
}

/// Series-list status filter for `GET /series?state=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesStateFilter {
    /// Default: not ignored and not archived.
    Active,
    /// Active series Hardcover marks completed.
    Completed,
    Ignored,
    Archived,
    /// Every series, including ignored and archived.
    All,
}

impl SeriesStateFilter {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("ignored") => Self::Ignored,
            Some("archived") => Self::Archived,
            Some("completed") => Self::Completed,
            Some("") | Some("all") => Self::All,
            // Absent or "active" (and anything unknown) keeps the historical
            // default: hide ignored/archived unless asked.
            _ => Self::Active,
        }
    }

    pub fn as_query_value(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Ignored => "ignored",
            Self::Archived => "archived",
            Self::All => "all",
        }
    }
}

/// Every tracked series with its release outlook, sorted by next release date
/// (soonest first, series with nothing scheduled after, then by name):
/// distinct owned-book authors, the soonest scheduled (future) upcoming
/// release, and the most recent release date on or before `today`
/// (`GET /series`).
pub async fn list_series_overview(
    pool: &SqlitePool,
    today: NaiveDate,
) -> Result<Vec<super::models::SeriesOverview>, QueryError> {
    let rows = sqlx::query_as::<_, super::models::SeriesOverview>(
        r#"
        SELECT
            s.id,
            s.abs_name,
            s.match_status,
            s.archived_at,
            s.is_completed,
            (SELECT GROUP_CONCAT(DISTINCT ob.author)
               FROM owned_books ob
              WHERE ob.series_id = s.id AND ob.author IS NOT NULL) AS authors,
            (SELECT kr.title FROM known_releases kr
              WHERE kr.series_id = s.id AND kr.status = 'upcoming'
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date IS NOT NULL AND kr.release_date > ?1
              ORDER BY kr.release_date ASC LIMIT 1) AS next_title,
            (SELECT kr.release_date FROM known_releases kr
              WHERE kr.series_id = s.id AND kr.status = 'upcoming'
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date IS NOT NULL AND kr.release_date > ?1
              ORDER BY kr.release_date ASC LIMIT 1) AS next_release_date,
            (SELECT MAX(kr.release_date) FROM known_releases kr
              WHERE kr.series_id = s.id
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date <= ?1) AS last_release_date
        FROM series s
        ORDER BY next_release_date IS NULL, next_release_date ASC,
                 s.abs_name COLLATE NOCASE
        "#,
    )
    .bind(today)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Paginated series overview for the dashboard. `q` is an optional escaped
/// `LIKE` pattern matched against series name, authors, and next-title.
/// `hide_unscheduled` keeps only series with a future dated next release.
#[allow(clippy::too_many_arguments)]
pub async fn list_series_overview_page(
    pool: &SqlitePool,
    today: NaiveDate,
    q: Option<&str>,
    state: SeriesStateFilter,
    hide_unscheduled: bool,
    limit: i64,
    offset: i64,
) -> Result<(Vec<super::models::SeriesOverview>, i64), QueryError> {
    let pattern = q.unwrap_or("");
    let has_q = q.is_some();
    let state_key = state.as_query_value();

    let select_body = r#"
        SELECT
            s.id,
            s.abs_name,
            s.match_status,
            s.archived_at,
            s.is_completed,
            (SELECT GROUP_CONCAT(DISTINCT ob.author)
               FROM owned_books ob
              WHERE ob.series_id = s.id AND ob.author IS NOT NULL) AS authors,
            (SELECT kr.title FROM known_releases kr
              WHERE kr.series_id = s.id AND kr.status = 'upcoming'
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date IS NOT NULL
                AND CAST(strftime('%Y', kr.release_date) AS INTEGER) >= 1000
                AND kr.release_date > ?1
              ORDER BY kr.release_date ASC LIMIT 1) AS next_title,
            (SELECT kr.release_date FROM known_releases kr
              WHERE kr.series_id = s.id AND kr.status = 'upcoming'
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date IS NOT NULL
                AND CAST(strftime('%Y', kr.release_date) AS INTEGER) >= 1000
                AND kr.release_date > ?1
              ORDER BY kr.release_date ASC LIMIT 1) AS next_release_date,
            (SELECT MAX(kr.release_date) FROM known_releases kr
              WHERE kr.series_id = s.id
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date IS NOT NULL
                AND CAST(strftime('%Y', kr.release_date) AS INTEGER) >= 1000
                AND kr.release_date <= ?1) AS last_release_date
        FROM series s
    "#;

    let where_sql = r#"
        WHERE (
            (?2 = 'all')
            OR (?2 = 'active' AND s.match_status != 'ignored' AND s.archived_at IS NULL)
            OR (?2 = 'completed' AND s.is_completed = 1 AND s.match_status != 'ignored' AND s.archived_at IS NULL)
            OR (?2 = 'ignored' AND s.match_status = 'ignored' AND s.archived_at IS NULL)
            OR (?2 = 'archived' AND s.archived_at IS NOT NULL)
          )
          AND (
            NOT ?3
            OR EXISTS (
              SELECT 1 FROM known_releases kr
              WHERE kr.series_id = s.id AND kr.status = 'upcoming'
                AND kr.primary_source_book_id IS NULL
                AND kr.release_date IS NOT NULL
                AND CAST(strftime('%Y', kr.release_date) AS INTEGER) >= 1000
                AND kr.release_date > ?1
            )
          )
          AND (
            NOT ?4
            OR s.abs_name LIKE ?5 ESCAPE '\'
            OR IFNULL((SELECT GROUP_CONCAT(DISTINCT ob.author)
                         FROM owned_books ob
                        WHERE ob.series_id = s.id AND ob.author IS NOT NULL), '')
                LIKE ?5 ESCAPE '\'
            OR IFNULL((SELECT kr.title FROM known_releases kr
                        WHERE kr.series_id = s.id AND kr.status = 'upcoming'
                          AND kr.primary_source_book_id IS NULL
                          AND kr.release_date IS NOT NULL
                          AND CAST(strftime('%Y', kr.release_date) AS INTEGER) >= 1000
                          AND kr.release_date > ?1
                        ORDER BY kr.release_date ASC LIMIT 1), '')
                LIKE ?5 ESCAPE '\'
          )
    "#;

    let (total,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM series s {where_sql}"))
        .bind(today)
        .bind(state_key)
        .bind(hide_unscheduled)
        .bind(has_q)
        .bind(pattern)
        .fetch_one(pool)
        .await?;

    let rows = sqlx::query_as::<_, super::models::SeriesOverview>(&format!(
        "{select_body}
         {where_sql}
         ORDER BY next_release_date IS NULL, next_release_date ASC,
                  s.abs_name COLLATE NOCASE
         LIMIT ?6 OFFSET ?7"
    ))
    .bind(today)
    .bind(state_key)
    .bind(hide_unscheduled)
    .bind(has_q)
    .bind(pattern)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok((rows, total))
}

/// Ids of series that have an upcoming release scheduled strictly after
/// `today`. A partial scan skips these: the next book is already known and
/// its date hasn't arrived, so there is nothing new to learn yet.
pub async fn series_ids_with_scheduled_release(
    pool: &SqlitePool,
    today: NaiveDate,
) -> Result<Vec<i64>, QueryError> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        r#"
        SELECT DISTINCT series_id FROM known_releases
        WHERE status = 'upcoming'
          AND release_date IS NOT NULL
          AND release_date > ?
        "#,
    )
    .bind(today)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Distinct owned-book authors per series, comma-joined, for the release
/// pages' author column and filter.
pub async fn authors_by_series(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<i64, String>, QueryError> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        r#"
        SELECT series_id, GROUP_CONCAT(DISTINCT author)
        FROM owned_books
        WHERE author IS NOT NULL
        GROUP BY series_id
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().collect())
}

/// Splits a comma-joined author string the same way the dashboard column does.
fn split_author_names(joined: &str) -> Vec<String> {
    crate::authors::split_author_names(joined)
}

/// Distinct authors across owned books, with how many series each appears in
/// and whether the user is watching them. A stored author of "A, B" counts
/// as two names, matching the author column. Sorted case-insensitively.
pub async fn list_authors(pool: &SqlitePool) -> Result<Vec<AuthorSummary>, QueryError> {
    let (authors, _) = list_authors_page(pool, None, 10_000, 0).await?;
    Ok(authors)
}

/// Authors list with optional name search and pagination. Author names are
/// split out of ABS's comma-joined `owned_books.author` values in Rust (same
/// as the dashboard column), then filtered/sorted/paginated. `q` is a plain
/// needle (not a LIKE pattern); matching is case-insensitive substring.
pub async fn list_authors_page(
    pool: &SqlitePool,
    q: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<AuthorSummary>, i64), QueryError> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        r#"
        SELECT series_id, author FROM owned_books
        WHERE author IS NOT NULL AND TRIM(author) != ''
        "#,
    )
    .fetch_all(pool)
    .await?;

    let watched = watched_author_keys(pool).await?;
    let needle = q
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());
    let mut grouped: std::collections::HashMap<String, (String, std::collections::HashSet<i64>)> =
        std::collections::HashMap::new();
    for (series_id, author) in rows {
        for name in split_author_names(&author) {
            let key = crate::authors::normalize_author_key(&name);
            if key.is_empty() {
                continue;
            }
            if let Some(needle) = needle.as_deref()
                && !name.to_lowercase().contains(needle)
                && !key.contains(needle)
            {
                continue;
            }
            let entry = grouped
                .entry(key)
                .or_insert_with(|| (name.clone(), std::collections::HashSet::new()));
            entry.0 = crate::authors::prefer_display_name(&entry.0, &name);
            entry.1.insert(series_id);
        }
    }

    let mut authors: Vec<AuthorSummary> = grouped
        .into_iter()
        .map(|(key, (name, series))| AuthorSummary {
            watched: watched.contains(&key),
            series_count: series.len() as i64,
            name,
        })
        .collect();
    authors.sort_by_key(|author| author.name.to_lowercase());
    let total = authors.len() as i64;
    let start = offset.max(0) as usize;
    let end = if limit == i64::MAX {
        authors.len()
    } else {
        start
            .saturating_add(limit.max(0) as usize)
            .min(authors.len())
    };
    let page = if start >= authors.len() {
        Vec::new()
    } else {
        authors.drain(start..end).collect()
    };
    Ok((page, total))
}

/// Paginated unmatched + overridden series for the review queue. `q` is an
/// optional escaped `LIKE` pattern matched against series name and authors.
pub async fn list_unmatched_page(
    pool: &SqlitePool,
    q: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<Series>, i64), QueryError> {
    let pattern = q.unwrap_or("");
    let has_q = q.is_some();

    let (total,): (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(*) FROM series s
        LEFT JOIN (
            SELECT series_id, GROUP_CONCAT(DISTINCT author) AS authors
            FROM owned_books WHERE author IS NOT NULL GROUP BY series_id
        ) a ON a.series_id = s.id
        WHERE s.archived_at IS NULL
          AND s.match_status IN ('unmatched', 'overridden')
          AND (
            NOT ?1
            OR s.abs_name LIKE ?2 ESCAPE '\'
            OR IFNULL(a.authors, '') LIKE ?2 ESCAPE '\'
          )
        "#,
    )
    .bind(has_q)
    .bind(pattern)
    .fetch_one(pool)
    .await?;

    let rows = sqlx::query_as::<_, Series>(
        r#"
        SELECT s.* FROM series s
        LEFT JOIN (
            SELECT series_id, GROUP_CONCAT(DISTINCT author) AS authors
            FROM owned_books WHERE author IS NOT NULL GROUP BY series_id
        ) a ON a.series_id = s.id
        WHERE s.archived_at IS NULL
          AND s.match_status IN ('unmatched', 'overridden')
          AND (
            NOT ?1
            OR s.abs_name LIKE ?2 ESCAPE '\'
            OR IFNULL(a.authors, '') LIKE ?2 ESCAPE '\'
          )
        ORDER BY CASE s.match_status WHEN 'unmatched' THEN 0 ELSE 1 END,
                 s.abs_name COLLATE NOCASE
        LIMIT ?3 OFFSET ?4
        "#,
    )
    .bind(has_q)
    .bind(pattern)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok((rows, total))
}

/// Normalized author keys currently on the author watch list.
pub async fn watched_author_keys(
    pool: &SqlitePool,
) -> Result<std::collections::HashSet<String>, QueryError> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT author_key FROM author_watches")
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(|(key,)| key).collect())
}

/// Recomputes `author_watches.author_key` with [`crate::authors::normalize_author_key`]
/// after migrations. Migration 0008 only copies the raw display name into the
/// new table; this merge step is what makes "J.K. Rowling" and "JK Rowling"
/// share one row. Duplicate keys keep [`crate::authors::prefer_display_name`]
/// and the earliest `created_at`.
pub async fn rewrite_author_watch_keys(pool: &SqlitePool) -> Result<(), QueryError> {
    let rows: Vec<(String, String, chrono::DateTime<Utc>)> =
        sqlx::query_as("SELECT author_key, display_name, created_at FROM author_watches")
            .fetch_all(pool)
            .await?;

    let mut merged: std::collections::HashMap<String, (String, chrono::DateTime<Utc>)> =
        std::collections::HashMap::new();
    for (_provisional_key, display_name, created_at) in rows {
        let key = crate::authors::normalize_author_key(&display_name);
        if key.is_empty() {
            continue;
        }
        match merged.get_mut(&key) {
            Some((display, created)) => {
                *display = crate::authors::prefer_display_name(display, &display_name);
                if created_at < *created {
                    *created = created_at;
                }
            }
            None => {
                merged.insert(key, (display_name, created_at));
            }
        }
    }

    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM author_watches")
        .execute(&mut *tx)
        .await?;
    for (key, (display_name, created_at)) in &merged {
        sqlx::query(
            r#"
            INSERT INTO author_watches (author_key, display_name, created_at)
            VALUES (?, ?, ?)
            "#,
        )
        .bind(key)
        .bind(display_name)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    Ok(())
}

/// Marks an author as watched under their normalized identity. A second watch
/// for a punctuation/spacing variant keeps the original row but may widen
/// `display_name` to the longer spelling. A blank name is ignored.
pub async fn watch_author(pool: &SqlitePool, author: &str) -> Result<(), QueryError> {
    let display = author.trim();
    let key = crate::authors::normalize_author_key(display);
    if key.is_empty() {
        return Ok(());
    }

    sqlx::query(
        r#"
        INSERT INTO author_watches (author_key, display_name, created_at)
        VALUES (?, ?, ?)
        ON CONFLICT(author_key) DO UPDATE SET
            display_name = CASE
                WHEN length(excluded.display_name) > length(author_watches.display_name)
                THEN excluded.display_name
                ELSE author_watches.display_name
            END
        "#,
    )
    .bind(key)
    .bind(display)
    .bind(Utc::now())
    .execute(pool)
    .await?;

    Ok(())
}

/// Removes an author from the watch list by normalized identity. Unwatching
/// an unknown name is a no-op.
pub async fn unwatch_author(pool: &SqlitePool, author: &str) -> Result<(), QueryError> {
    let key = crate::authors::normalize_author_key(author);
    if key.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM author_watches WHERE author_key = ?")
        .bind(key)
        .execute(pool)
        .await?;

    Ok(())
}

/// Known releases in non-ignored, non-archived series that list `author` on
/// an owned book. `series_watched` is true when that series has any release
/// on the watch list.
pub async fn author_books(pool: &SqlitePool, author: &str) -> Result<Vec<AuthorBook>, QueryError> {
    let wanted = crate::authors::normalize_author_key(author);
    if wanted.is_empty() {
        return Ok(Vec::new());
    }

    let pairs: Vec<(i64, String)> = sqlx::query_as(
        r#"
        SELECT ob.series_id, ob.author
        FROM owned_books ob
        JOIN series s ON s.id = ob.series_id
        WHERE ob.author IS NOT NULL AND TRIM(ob.author) != ''
          AND s.match_status != 'ignored'
          AND s.archived_at IS NULL
        "#,
    )
    .fetch_all(pool)
    .await?;

    let series_ids: std::collections::HashSet<i64> = pairs
        .into_iter()
        .filter(|(_, name)| {
            split_author_names(name)
                .iter()
                .any(|part| crate::authors::normalize_author_key(part) == wanted)
        })
        .map(|(id, _)| id)
        .collect();
    if series_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query_as::<_, AuthorBook>(
        r#"
        SELECT
            kr.id,
            kr.series_id,
            s.abs_name AS series_name,
            kr.title,
            kr.position,
            kr.release_date,
            kr.status,
            kr.asin,
            EXISTS (
                SELECT 1 FROM watches w
                JOIN known_releases kr2 ON kr2.id = w.known_release_id
                WHERE kr2.series_id = kr.series_id
            ) AS series_watched
        FROM known_releases kr
        JOIN series s ON s.id = kr.series_id
        WHERE s.match_status != 'ignored' AND s.archived_at IS NULL
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .filter(|book| series_ids.contains(&book.series_id))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::ReleaseStatus;

    async fn test_pool() -> SqlitePool {
        crate::db::init(":memory:").await.expect("init test db")
    }

    #[tokio::test]
    async fn upsert_series_is_idempotent() {
        let pool = test_pool().await;

        let first = upsert_series(&pool, "abs-1", "Original Name", false)
            .await
            .expect("first upsert");
        let second = upsert_series(&pool, "abs-1", "Renamed", true)
            .await
            .expect("second upsert");

        assert_eq!(first.id, second.id);
        assert_eq!(second.abs_name, "Renamed");
        assert!(second.is_completed);

        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM series")
            .fetch_one(&pool)
            .await
            .expect("count series");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn upsert_owned_book_is_idempotent() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        let first = upsert_owned_book(
            &pool,
            series.id,
            "item-1",
            "Book One",
            Some(1.0),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("first upsert");
        let second = upsert_owned_book(
            &pool,
            series.id,
            "item-1",
            "Book One (revised title)",
            Some(1.0),
            Some("ASIN123"),
            None,
            Some("Jane Author"),
            None,
        )
        .await
        .expect("second upsert");

        assert_eq!(first.id, second.id);
        assert_eq!(second.title, "Book One (revised title)");
        assert_eq!(second.author.as_deref(), Some("Jane Author"));

        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM owned_books")
            .fetch_one(&pool)
            .await
            .expect("count owned_books");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn known_releases_dedupe_on_series_and_source_book_id() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        let first = upsert_known_release(
            &pool,
            series.id,
            "hc-book-1",
            "Book One",
            Some(1.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("first upsert");
        let second = upsert_known_release(
            &pool,
            series.id,
            "hc-book-1",
            "Book One (renamed)",
            Some(1.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("second upsert");

        assert_eq!(first.id, second.id);
        assert_eq!(second.title, "Book One (renamed)");
        // first_seen_at must not move on re-upsert.
        assert_eq!(first.first_seen_at, second.first_seen_at);

        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM known_releases")
            .fetch_one(&pool)
            .await
            .expect("count known_releases");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn upsert_known_release_copies_notified_stamps_onto_a_new_series_row() {
        let pool = test_pool().await;
        let original = upsert_series(&pool, "abs-old", "Some Series", false)
            .await
            .expect("upsert original");
        let first = upsert_known_release(
            &pool,
            original.id,
            "hc-book-1",
            "Book One",
            Some(1.0),
            Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("first insert");
        stamp_notified(&pool, first.id, NotifiedKind::Upcoming)
            .await
            .expect("stamp upcoming");
        stamp_notified(&pool, first.id, NotifiedKind::Released)
            .await
            .expect("stamp released");

        // Same Hardcover book under a new ABS series id, as after a rebuild.
        let rebuilt = upsert_series(&pool, "abs-new", "Some Series", false)
            .await
            .expect("upsert rebuilt");
        let copied = upsert_known_release(
            &pool,
            rebuilt.id,
            "hc-book-1",
            "Book One",
            Some(1.0),
            Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("copied insert");

        assert_ne!(copied.id, first.id);
        assert!(copied.upcoming_notified_at.is_some());
        assert!(copied.released_notified_at.is_some());

        // Re-upserting that new row must not clear the copied stamps.
        let again = upsert_known_release(
            &pool,
            rebuilt.id,
            "hc-book-1",
            "Book One (retitled)",
            Some(1.0),
            Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("re-upsert");
        assert_eq!(again.id, copied.id);
        assert!(again.upcoming_notified_at.is_some());
        assert!(again.released_notified_at.is_some());
    }

    #[tokio::test]
    async fn known_releases_for_series_returns_only_that_series() {
        let pool = test_pool().await;
        let series_a = upsert_series(&pool, "abs-a", "Series A", false)
            .await
            .expect("upsert series a");
        let series_b = upsert_series(&pool, "abs-b", "Series B", false)
            .await
            .expect("upsert series b");

        upsert_known_release(
            &pool,
            series_a.id,
            "hc-a1",
            "Book A1",
            Some(1.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert a1");
        upsert_known_release(
            &pool,
            series_b.id,
            "hc-b1",
            "Book B1",
            Some(1.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert b1");

        let rows = known_releases_for_series(&pool, series_a.id)
            .await
            .expect("query series a releases");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_book_id, "hc-a1");
    }

    #[tokio::test]
    async fn notification_queries_exclude_already_stamped_rows() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        let today = chrono::Utc::now().date_naive();
        let past = today - chrono::Duration::days(1);
        let future = today + chrono::Duration::days(1);

        let upcoming = upsert_known_release(
            &pool,
            series.id,
            "hc-upcoming",
            "Upcoming Book",
            None,
            Some(future),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert upcoming");
        let released = upsert_known_release(
            &pool,
            series.id,
            "hc-released",
            "Released Book",
            None,
            Some(past),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("upsert released");

        let needing_upcoming = releases_needing_upcoming_notification(&pool, today)
            .await
            .expect("query upcoming");
        assert_eq!(needing_upcoming.len(), 1);
        assert_eq!(needing_upcoming[0].id, upcoming.id);

        let needing_released = releases_needing_released_notification(&pool, today)
            .await
            .expect("query released");
        assert_eq!(needing_released.len(), 1);
        assert_eq!(needing_released[0].id, released.id);

        // Stamp both, then confirm they no longer show up.
        stamp_notified(&pool, upcoming.id, NotifiedKind::Upcoming)
            .await
            .expect("stamp upcoming");
        stamp_notified(&pool, released.id, NotifiedKind::Released)
            .await
            .expect("stamp released");

        let needing_upcoming = releases_needing_upcoming_notification(&pool, today)
            .await
            .expect("query upcoming after stamp");
        let needing_released = releases_needing_released_notification(&pool, today)
            .await
            .expect("query released after stamp");
        assert!(needing_upcoming.is_empty());
        assert!(needing_released.is_empty());
    }

    #[tokio::test]
    async fn list_series_returns_all_sorted_by_name() {
        let pool = test_pool().await;
        upsert_series(&pool, "abs-b", "Zeta Series", false)
            .await
            .expect("upsert zeta");
        upsert_series(&pool, "abs-a", "Alpha Series", false)
            .await
            .expect("upsert alpha");

        let rows = list_series(&pool).await.expect("list series");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].abs_name, "Alpha Series");
        assert_eq!(rows[1].abs_name, "Zeta Series");
    }

    #[tokio::test]
    async fn series_override_get_and_set() {
        let pool = test_pool().await;

        assert!(
            get_series_override(&pool, "some series")
                .await
                .expect("lookup missing override")
                .is_none()
        );

        let created = set_series_override(&pool, "some series", Some("hc-42"), false)
            .await
            .expect("create override");
        assert_eq!(created.hardcover_series_id.as_deref(), Some("hc-42"));
        assert!(!created.ignore);

        let updated = set_series_override(&pool, "some series", None, true)
            .await
            .expect("update override");
        assert_eq!(updated.hardcover_series_id, None);
        assert!(updated.ignore);

        let fetched = get_series_override(&pool, "some series")
            .await
            .expect("lookup override")
            .expect("override present");
        assert_eq!(fetched, updated);
    }

    #[tokio::test]
    async fn series_overview_reports_next_and_last_releases() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();

        // Series A: one past release, one scheduled future release.
        let a = upsert_series(&pool, "abs-a", "Alpha Series", false)
            .await
            .expect("upsert a");
        upsert_owned_book(
            &pool,
            a.id,
            "item-a1",
            "Alpha One",
            Some(1.0),
            None,
            None,
            Some("Alice Writer"),
            None,
        )
        .await
        .expect("owned a1");
        upsert_known_release(
            &pool,
            a.id,
            "hc-a1",
            "Alpha One",
            Some(1.0),
            Some(today - chrono::Duration::days(30)),
            ReleaseStatus::Owned,
            None,
            None,
            None,
        )
        .await
        .expect("release a1");
        upsert_known_release(
            &pool,
            a.id,
            "hc-a2",
            "Alpha Two",
            Some(2.0),
            Some(today + chrono::Duration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("release a2");

        // Series B: only a past release, nothing scheduled.
        let b = upsert_series(&pool, "abs-b", "Beta Series", false)
            .await
            .expect("upsert b");
        upsert_known_release(
            &pool,
            b.id,
            "hc-b1",
            "Beta One",
            Some(1.0),
            Some(today - chrono::Duration::days(5)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("release b1");

        let rows = list_series_overview(&pool, today).await.expect("overview");
        assert_eq!(rows.len(), 2);

        let alpha = &rows[0];
        assert_eq!(alpha.abs_name, "Alpha Series");
        assert_eq!(alpha.authors.as_deref(), Some("Alice Writer"));
        assert_eq!(alpha.next_title.as_deref(), Some("Alpha Two"));
        assert_eq!(
            alpha.next_release_date,
            Some(today + chrono::Duration::days(10))
        );
        assert_eq!(
            alpha.last_release_date,
            Some(today - chrono::Duration::days(30))
        );

        let beta = &rows[1];
        assert_eq!(beta.next_title, None);
        assert_eq!(beta.next_release_date, None);
        assert_eq!(
            beta.last_release_date,
            Some(today - chrono::Duration::days(5))
        );
    }

    #[tokio::test]
    async fn scheduled_release_ids_only_include_future_upcoming() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();

        let scheduled = upsert_series(&pool, "abs-a", "Scheduled", false)
            .await
            .expect("upsert scheduled");
        let overdue = upsert_series(&pool, "abs-b", "Overdue", false)
            .await
            .expect("upsert overdue");
        let idle = upsert_series(&pool, "abs-c", "Idle", false)
            .await
            .expect("upsert idle");

        upsert_known_release(
            &pool,
            scheduled.id,
            "hc-s",
            "Future Book",
            None,
            Some(today + chrono::Duration::days(7)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("future release");
        // Upcoming status but the date already passed: must be re-scanned.
        upsert_known_release(
            &pool,
            overdue.id,
            "hc-o",
            "Overdue Book",
            None,
            Some(today - chrono::Duration::days(1)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("overdue release");
        let _ = idle;

        let ids = series_ids_with_scheduled_release(&pool, today)
            .await
            .expect("scheduled ids");
        assert_eq!(ids, vec![scheduled.id]);
    }

    #[tokio::test]
    async fn authors_by_series_joins_distinct_authors() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-a", "Some Series", false)
            .await
            .expect("upsert series");

        for (item, author) in [
            ("item-1", Some("Alice Writer")),
            ("item-2", Some("Alice Writer")),
            ("item-3", None),
        ] {
            upsert_owned_book(&pool, series.id, item, item, None, None, None, author, None)
                .await
                .expect("upsert book");
        }

        let map = authors_by_series(&pool).await.expect("authors map");
        assert_eq!(
            map.get(&series.id).map(String::as_str),
            Some("Alice Writer")
        );
    }

    #[tokio::test]
    async fn author_watch_lists_names_and_flags_watched_series() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let watched_series = upsert_series(&pool, "abs-a", "Watched Series", false)
            .await
            .expect("watched series");
        let other = upsert_series(&pool, "abs-b", "Other Series", false)
            .await
            .expect("other series");
        let ignored = upsert_series(&pool, "abs-c", "Ignored Series", false)
            .await
            .expect("ignored series");
        set_series_match(
            &pool,
            ignored.id,
            None,
            None,
            None,
            crate::db::models::MatchStatus::Ignored,
            None,
        )
        .await
        .expect("ignore series");

        for (series_id, item, author) in [
            (watched_series.id, "a1", Some("Ada Lovelace, Bob")),
            (other.id, "b1", Some("Ada Lovelace")),
            (ignored.id, "c1", Some("Ada Lovelace")),
        ] {
            upsert_owned_book(&pool, series_id, item, item, None, None, None, author, None)
                .await
                .expect("owned book");
        }
        let watched_release = upsert_known_release(
            &pool,
            watched_series.id,
            "hc-a",
            "Next Ada",
            Some(2.0),
            Some(today + chrono::Duration::days(4)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upcoming");
        upsert_known_release(
            &pool,
            other.id,
            "hc-b",
            "Old Ada",
            Some(1.0),
            Some(today - chrono::Duration::days(2)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("released");
        upsert_known_release(
            &pool,
            ignored.id,
            "hc-c",
            "Hidden Ada",
            None,
            Some(today + chrono::Duration::days(1)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("ignored release");
        add_watch(&pool, watched_release.id, -1)
            .await
            .expect("watch release");

        let authors = list_authors(&pool).await.expect("authors");
        let ada = authors
            .iter()
            .find(|author| author.name == "Ada Lovelace")
            .expect("ada");
        assert_eq!(ada.series_count, 3);
        assert!(!ada.watched);
        assert!(authors.iter().any(|author| author.name == "Bob"));

        watch_author(&pool, "ada lovelace").await.expect("watch");
        let authors = list_authors(&pool).await.expect("authors after watch");
        assert!(
            authors
                .iter()
                .find(|author| author.name == "Ada Lovelace")
                .expect("ada")
                .watched
        );
        // A second watch with different case does not add a row.
        watch_author(&pool, "Ada Lovelace")
            .await
            .expect("watch again");
        assert_eq!(watched_author_keys(&pool).await.expect("keys").len(), 1);

        let books = author_books(&pool, "Ada Lovelace").await.expect("books");
        assert_eq!(books.len(), 2, "ignored series stays off the author page");
        let next = books.iter().find(|book| book.title == "Next Ada").unwrap();
        assert!(next.series_watched);
        let old = books.iter().find(|book| book.title == "Old Ada").unwrap();
        assert!(!old.series_watched);

        unwatch_author(&pool, "nobody")
            .await
            .expect("unwatch missing");
        unwatch_author(&pool, "ADA LOVELACE")
            .await
            .expect("unwatch");
        assert!(watched_author_keys(&pool).await.expect("keys").is_empty());
    }

    #[tokio::test]
    async fn watch_lifecycle_add_update_remove() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");
        let release = upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Book One",
            Some(1.0),
            Some(chrono::Utc::now().date_naive() + chrono::Duration::days(30)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert release");

        let watch = add_watch(&pool, release.id, -3).await.expect("add watch");
        assert_eq!(watch.remind_offset_days, -3);
        assert!(watch.reminder_notified_at.is_none());

        // Stamp, then save the same window: the stamp stays, so the reminder
        // is not sent again. Changing the window clears it.
        stamp_watch_reminded(&pool, release.id)
            .await
            .expect("stamp watch");
        let same = add_watch(&pool, release.id, -3)
            .await
            .expect("save same window");
        assert!(same.reminder_notified_at.is_some());
        let updated = add_watch(&pool, release.id, 7).await.expect("update watch");
        assert_eq!(updated.id, watch.id);
        assert_eq!(updated.remind_offset_days, 7);
        assert!(updated.reminder_notified_at.is_none());

        let ids = watched_release_ids(&pool).await.expect("watched ids");
        assert!(ids.contains(&release.id));

        remove_watch(&pool, release.id).await.expect("remove watch");
        assert!(
            watched_release_ids(&pool)
                .await
                .expect("watched ids")
                .is_empty()
        );
        // Removing again is a no-op, not an error.
        remove_watch(&pool, release.id).await.expect("remove again");
    }

    #[tokio::test]
    async fn archive_missing_series_drops_books_and_upsert_restores() {
        let pool = test_pool().await;
        let kept = upsert_series(&pool, "abs-keep", "Kept", false)
            .await
            .expect("upsert kept");
        let gone = upsert_series(&pool, "abs-gone", "Gone", false)
            .await
            .expect("upsert gone");
        for (series_id, item) in [(kept.id, "li-keep"), (gone.id, "li-gone")] {
            upsert_owned_book(
                &pool,
                series_id,
                item,
                "Book",
                Some(1.0),
                None,
                None,
                None,
                None,
            )
            .await
            .expect("upsert book");
        }
        let release = upsert_known_release(
            &pool,
            gone.id,
            "hc-gone",
            "Gone 2",
            Some(2.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert release");
        add_watch(&pool, release.id, 0).await.expect("add watch");

        let archived = archive_missing_series(&pool, &["abs-keep".to_string()])
            .await
            .expect("archive");
        assert_eq!(archived, 1);

        let gone_row = get_series(&pool, gone.id).await.expect("get").expect("row");
        assert!(gone_row.archived_at.is_some());
        assert!(
            owned_books_for_series(&pool, gone.id)
                .await
                .expect("books")
                .is_empty()
        );
        // Notification state survives an archive, so the series coming back
        // does not announce the same books again.
        assert_eq!(
            known_releases_for_series(&pool, gone.id)
                .await
                .expect("kr")
                .len(),
            1
        );
        assert!(
            watched_release_ids(&pool)
                .await
                .expect("watches")
                .contains(&release.id)
        );
        let upcoming = list_upcoming_releases(&pool).await.expect("upcoming");
        assert!(upcoming.iter().all(|row| row.series_id != gone.id));
        // The kept series is untouched.
        let kept_row = get_series(&pool, kept.id).await.expect("get").expect("row");
        assert!(kept_row.archived_at.is_none());
        assert_eq!(
            owned_books_for_series(&pool, kept.id)
                .await
                .expect("books")
                .len(),
            1
        );

        // Re-running is a no-op for an already-archived series.
        let again = archive_missing_series(&pool, &["abs-keep".to_string()])
            .await
            .expect("archive again");
        assert_eq!(again, 0);

        // Seen in ABS again: same row comes back active.
        let restored = upsert_series(&pool, "abs-gone", "Gone", false)
            .await
            .expect("restore");
        assert_eq!(restored.id, gone.id);
        assert!(restored.archived_at.is_none());
    }

    #[tokio::test]
    async fn watches_due_reminder_honors_window_and_stamp() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        // Due: releases in 3 days, window is 3 days before.
        let due = upsert_known_release(
            &pool,
            series.id,
            "hc-due",
            "Due Book",
            None,
            Some(today + chrono::Duration::days(3)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert due");
        add_watch(&pool, due.id, -3).await.expect("watch due");

        // Not due yet: releases in 10 days, window is 2 days before.
        let later = upsert_known_release(
            &pool,
            series.id,
            "hc-later",
            "Later Book",
            None,
            Some(today + chrono::Duration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert later");
        add_watch(&pool, later.id, -2).await.expect("watch later");

        // No date: never due.
        let undated = upsert_known_release(
            &pool,
            series.id,
            "hc-undated",
            "Undated Book",
            None,
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert undated");
        add_watch(&pool, undated.id, -1)
            .await
            .expect("watch undated");

        let pending = watches_due_reminder(&pool, today).await.expect("due list");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].known_release_id, due.id);
        assert_eq!(pending[0].series_name, "Some Series");

        // Once stamped it drops out.
        stamp_watch_reminded(&pool, due.id).await.expect("stamp");
        assert!(
            watches_due_reminder(&pool, today)
                .await
                .expect("due list after stamp")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn watches_due_reminder_supports_after_release_offsets() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        // Due: released 7 days ago, reminder set to 7 days after.
        let due = upsert_known_release(
            &pool,
            series.id,
            "hc-after-due",
            "Week-Old Book",
            None,
            Some(today - chrono::Duration::days(7)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("upsert due");
        add_watch(&pool, due.id, 7).await.expect("watch due");

        // Not due yet: released yesterday, reminder set to 7 days after.
        let later = upsert_known_release(
            &pool,
            series.id,
            "hc-after-later",
            "Fresh Book",
            None,
            Some(today - chrono::Duration::days(1)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("upsert later");
        add_watch(&pool, later.id, 7).await.expect("watch later");

        let pending = watches_due_reminder(&pool, today).await.expect("due list");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].known_release_id, due.id);
        assert_eq!(pending[0].remind_offset_days, 7);
    }

    #[tokio::test]
    async fn watches_due_reminder_skips_a_window_that_already_passed() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        // Trigger was yesterday (release day itself).
        let past = upsert_known_release(
            &pool,
            series.id,
            "hc-past",
            "Yesterday",
            None,
            Some(today - chrono::Duration::days(1)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("upsert past");
        add_watch(&pool, past.id, 0).await.expect("watch past");

        assert!(
            watches_due_reminder(&pool, today)
                .await
                .expect("due list")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn list_watched_releases_sorts_by_date_with_unknown_last() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");

        let far = upsert_known_release(
            &pool,
            series.id,
            "hc-far",
            "Far Book",
            None,
            Some(today + chrono::Duration::days(60)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert far");
        let soon = upsert_known_release(
            &pool,
            series.id,
            "hc-soon",
            "Soon Book",
            None,
            Some(today + chrono::Duration::days(5)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert soon");
        let undated = upsert_known_release(
            &pool,
            series.id,
            "hc-undated",
            "Undated Book",
            None,
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert undated");
        for id in [far.id, soon.id, undated.id] {
            add_watch(&pool, id, -1).await.expect("watch");
        }

        let rows = list_watched_releases(&pool).await.expect("list watches");
        let titles: Vec<_> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Soon Book", "Far Book", "Undated Book"]);
    }

    #[tokio::test]
    async fn latest_completed_check_run_ignores_failed_and_running() {
        let pool = test_pool().await;

        assert!(
            latest_completed_check_run(&pool)
                .await
                .expect("empty history")
                .is_none()
        );

        // A failed run and a still-running run don't count.
        let failed = insert_check_run(&pool).await.expect("insert failed run");
        finalize_check_run(&pool, failed, CheckRunStatus::Failed, 0, 0, &[])
            .await
            .expect("finalize failed");
        insert_check_run(&pool).await.expect("insert running run");
        assert!(
            latest_completed_check_run(&pool)
                .await
                .expect("history")
                .is_none()
        );

        let ok = insert_check_run(&pool).await.expect("insert ok run");
        finalize_check_run(&pool, ok, CheckRunStatus::Ok, 1, 0, &[])
            .await
            .expect("finalize ok");
        assert!(
            latest_completed_check_run(&pool)
                .await
                .expect("history")
                .is_some()
        );
    }

    #[tokio::test]
    async fn series_overview_sorts_by_next_release_date() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();

        // Named so a name sort would give the wrong order.
        let no_next = upsert_series(&pool, "abs-a", "Aardvark Series", false)
            .await
            .expect("upsert a");
        let later = upsert_series(&pool, "abs-b", "Later Series", false)
            .await
            .expect("upsert b");
        let soon = upsert_series(&pool, "abs-c", "Zebra Series", false)
            .await
            .expect("upsert c");

        upsert_known_release(
            &pool,
            later.id,
            "hc-l",
            "Later Book",
            None,
            Some(today + chrono::Duration::days(30)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("later release");
        upsert_known_release(
            &pool,
            soon.id,
            "hc-s",
            "Soon Book",
            None,
            Some(today + chrono::Duration::days(3)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("soon release");
        let _ = no_next;

        let rows = list_series_overview(&pool, today).await.expect("overview");
        let names: Vec<_> = rows.iter().map(|r| r.abs_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Zebra Series", "Later Series", "Aardvark Series"]
        );
    }

    #[tokio::test]
    async fn get_known_release_returns_row_or_none() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("upsert series");
        let release = upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Book One",
            None,
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert release");

        let found = get_known_release(&pool, release.id)
            .await
            .expect("lookup existing");
        assert_eq!(found.map(|r| r.id), Some(release.id));
        assert!(
            get_known_release(&pool, 9999)
                .await
                .expect("lookup missing")
                .is_none()
        );
    }

    #[tokio::test]
    async fn check_run_lifecycle() {
        let pool = test_pool().await;

        let id = insert_check_run(&pool).await.expect("insert check_run");

        let running = recent_check_runs(&pool, 10).await.expect("recent runs");
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].status, CheckRunStatus::Running);
        assert!(running[0].finished_at.is_none());

        finalize_check_run(
            &pool,
            id,
            CheckRunStatus::Partial,
            3,
            2,
            &["series X failed".to_string()],
        )
        .await
        .expect("finalize check_run");

        let finished = recent_check_runs(&pool, 10).await.expect("recent runs");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].status, CheckRunStatus::Partial);
        assert!(finished[0].finished_at.is_some());
        assert_eq!(finished[0].series_checked, 3);
        assert_eq!(finished[0].events_found, 2);
        assert_eq!(
            finished[0].errors.as_deref(),
            Some(r#"["series X failed"]"#)
        );
    }

    #[tokio::test]
    async fn upcoming_page_window_includes_undated_and_excludes_far_future() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let series = upsert_series(&pool, "abs-1", "Window Series", false)
            .await
            .expect("series");
        set_series_match(
            &pool,
            series.id,
            Some("1"),
            None,
            None,
            MatchStatus::Matched,
            None,
        )
        .await
        .expect("match");
        upsert_known_release(
            &pool,
            series.id,
            "hc-near",
            "Near",
            Some(1.0),
            Some(today + chrono::Duration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("near");
        upsert_known_release(
            &pool,
            series.id,
            "hc-far",
            "Far",
            Some(2.0),
            Some(today + chrono::Duration::days(120)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("far");
        upsert_known_release(
            &pool,
            series.id,
            "hc-undated",
            "Undated",
            Some(3.0),
            None,
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("undated");

        let (rows, total) =
            list_upcoming_releases_page(&pool, None, false, Some(90), None, true, 50, 0, today)
                .await
                .expect("windowed");
        assert_eq!(total, 2);
        let titles: Vec<_> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Near", "Undated"]);

        let (all, all_total) =
            list_upcoming_releases_page(&pool, None, true, None, None, true, 50, 0, today)
                .await
                .expect("all");
        assert_eq!(all_total, 3);
        assert_eq!(all.len(), 3);

        let (dated, dated_total) =
            list_upcoming_releases_page(&pool, None, false, Some(90), None, false, 50, 0, today)
                .await
                .expect("windowed without undated");
        assert_eq!(dated_total, 1);
        let titles: Vec<_> = dated.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Near"]);

        let (all_dated, all_dated_total) =
            list_upcoming_releases_page(&pool, None, true, None, None, false, 50, 0, today)
                .await
                .expect("all without undated");
        assert_eq!(all_dated_total, 2);
        let titles: Vec<_> = all_dated.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Near", "Far"]);
    }

    #[tokio::test]
    async fn series_overview_page_searches_and_paginates() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        for (id, name) in [("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")] {
            upsert_series(&pool, id, name, false).await.expect("series");
        }

        let (rows, total) = list_series_overview_page(
            &pool,
            today,
            Some("%et%"),
            SeriesStateFilter::All,
            false,
            50,
            0,
        )
        .await
        .expect("search");
        assert_eq!(total, 1);
        assert_eq!(rows[0].abs_name, "Beta");

        let (page, total) =
            list_series_overview_page(&pool, today, None, SeriesStateFilter::All, false, 2, 0)
                .await
                .expect("page");
        assert_eq!(total, 3);
        assert_eq!(page.len(), 2);
    }

    #[tokio::test]
    async fn majority_owned_language_picks_most_common_tag() {
        let pool = test_pool().await;
        let series = upsert_series(&pool, "abs-1", "Some Series", false)
            .await
            .expect("series");
        for (item, lang) in [("a", "en"), ("b", "en"), ("c", "de")] {
            upsert_owned_book(
                &pool,
                series.id,
                item,
                item,
                None,
                None,
                None,
                None,
                Some(lang),
            )
            .await
            .expect("book");
        }
        let lang = majority_owned_language(&pool).await.expect("majority");
        assert_eq!(lang.as_deref(), Some("en"));
    }

    #[tokio::test]
    async fn upcoming_page_hides_collapsed_and_cross_series_duplicates() {
        let pool = test_pool().await;
        let today = chrono::Utc::now().date_naive();
        let a = upsert_series(&pool, "abs-a", "Series A", false)
            .await
            .expect("a");
        let b = upsert_series(&pool, "abs-b", "Series B", false)
            .await
            .expect("b");
        set_series_match(
            &pool,
            a.id,
            Some("1"),
            Some("Series A"),
            Some("a"),
            MatchStatus::Matched,
            Some(true),
        )
        .await
        .expect("match a");
        set_series_match(
            &pool,
            b.id,
            Some("2"),
            Some("Series B"),
            Some("b"),
            MatchStatus::Matched,
            None,
        )
        .await
        .expect("match b");

        // Same Hardcover book in two series: only the lower id row lists.
        upsert_known_release(
            &pool,
            a.id,
            "hc-shared",
            "Shared Book",
            Some(1.0),
            Some(today + chrono::Duration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("shared a");
        upsert_known_release(
            &pool,
            b.id,
            "hc-shared",
            "Shared Book",
            Some(1.0),
            Some(today + chrono::Duration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("shared b");
        // Collapsed variant must not appear on the list.
        upsert_known_release(
            &pool,
            a.id,
            "hc-variant",
            "Shared Book DE",
            Some(1.0),
            Some(today + chrono::Duration::days(10)),
            ReleaseStatus::Upcoming,
            None,
            Some("hc-shared"),
            Some("translation"),
        )
        .await
        .expect("variant");

        let (rows, total) =
            list_upcoming_releases_page(&pool, None, true, None, None, true, 50, 0, today)
                .await
                .expect("list");
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_book_id, "hc-shared");
        assert_eq!(rows[0].series_id, a.id);

        let (completed, _) = list_series_overview_page(
            &pool,
            today,
            None,
            SeriesStateFilter::Completed,
            false,
            50,
            0,
        )
        .await
        .expect("completed filter");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].abs_name, "Series A");
        assert!(completed[0].is_completed);
    }

    #[tokio::test]
    async fn dismiss_release_survives_upsert_and_hides_from_new_list() {
        let pool = crate::db::init(":memory:").await.expect("init");
        let today = Utc::now().date_naive();
        let series = upsert_series(&pool, "abs-1", "Series", false)
            .await
            .expect("series");
        let release = upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Book",
            Some(1.0),
            Some(today - chrono::Duration::days(1)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("release");

        assert!(dismiss_release(&pool, release.id).await.expect("dismiss"));
        let again = upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Book",
            Some(1.0),
            Some(today - chrono::Duration::days(1)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("upsert again");
        assert!(again.dismissed_at.is_some());

        let (rows, total) = list_new_releases_page(&pool, None, true, None, 50, 0, today)
            .await
            .expect("list");
        assert_eq!(total, 0);
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn merge_series_moves_owned_releases_and_watches() {
        let pool = crate::db::init(":memory:").await.expect("init");
        let today = Utc::now().date_naive();
        let keeper = upsert_series(&pool, "abs-k", "Keeper", false)
            .await
            .expect("keeper");
        let discard = upsert_series(&pool, "abs-d", "Discard", false)
            .await
            .expect("discard");
        set_series_match(
            &pool,
            discard.id,
            Some("hc-d"),
            Some("Discard HC"),
            Some("discard"),
            MatchStatus::Matched,
            Some(false),
        )
        .await
        .expect("match discard");

        upsert_owned_book(
            &pool, discard.id, "item-1", "Owned", None, None, None, None, None,
        )
        .await
        .expect("owned");
        let moved = upsert_known_release(
            &pool,
            discard.id,
            "hc-book-moved",
            "Only on discard",
            Some(1.0),
            Some(today + chrono::Duration::days(5)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("moved release");
        add_watch(&pool, moved.id, -1).await.expect("watch");

        let shared_keeper = upsert_known_release(
            &pool,
            keeper.id,
            "hc-shared",
            "Shared",
            Some(2.0),
            Some(today),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("keeper shared");
        let shared_discard = upsert_known_release(
            &pool,
            discard.id,
            "hc-shared",
            "Shared",
            Some(2.0),
            Some(today),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("discard shared");
        dismiss_release(&pool, shared_discard.id)
            .await
            .expect("dismiss discard copy");

        let result = merge_series(&pool, keeper.id, discard.id)
            .await
            .expect("merge");
        assert_eq!(result.moved_owned, 1);
        assert_eq!(result.moved_releases, 1);
        assert_eq!(result.merged_releases, 1);
        assert!(get_series(&pool, discard.id).await.expect("q").is_none());

        let keeper_row = get_series(&pool, keeper.id).await.expect("q").expect("k");
        assert_eq!(keeper_row.hardcover_series_id.as_deref(), Some("hc-d"));

        let releases = known_releases_for_series(&pool, keeper.id)
            .await
            .expect("releases");
        assert_eq!(releases.len(), 2);
        let shared = releases
            .iter()
            .find(|r| r.source_book_id == "hc-shared")
            .expect("shared");
        assert_eq!(shared.id, shared_keeper.id);
        assert!(shared.dismissed_at.is_some());

        let watches = list_watched_releases(&pool).await.expect("watches");
        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].series_id, keeper.id);
    }
}
