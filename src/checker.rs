//! Orchestrates one full check run (PLAN.md section 5): ABS sync, per-series
//! matching, diff/classify, Audnexus enrichment, notification, and
//! `check_runs` bookkeeping. Each phase lives in its own helper; per-series
//! failures are isolated in the report so one bad series never sinks the run.
//! Only ABS fetch and database access are run-fatal, and an ABS failure is
//! still recorded in `check_runs` before returning.

use std::collections::HashMap;

use chrono::NaiveDate;
use sqlx::SqlitePool;
use thiserror::Error;
use tracing::{error, info, warn};

use crate::abs::{AbsClient, AbsError, ItemMetadata};
use crate::db::models::{CheckRunStatus, KnownRelease, MatchStatus, OwnedBook, Series};
use crate::db::queries::{self, NotifiedKind, QueryError};
use crate::diff::{ReleaseEvent, ReleaseEventData, diff_and_classify};
use crate::matching::{MatchOutcome, normalize_series_name, pick_series_match};
use crate::metadata::audnexus::AudnexusClient;
use crate::metadata::{MetadataError, MetadataSource};
use crate::notify::{Notifier, dispatch_all};

/// Errors that abort a check run entirely. Everything else (ABS outage,
/// per-series metadata failures) is captured in the [`CheckReport`] instead.
#[derive(Debug, Error)]
pub enum CheckError {
    /// A database query failed; without the DB there is nothing to record
    /// against, so the run cannot proceed or even be finalized.
    #[error("database error during check run: {0}")]
    Db(#[from] QueryError),
}

/// How much of the library one check run covers.
///
/// `Partial` skips series that already have an upcoming release scheduled for
/// a future date: the next book is known and hasn't arrived, so re-querying
/// Hardcover teaches us nothing until that date passes. Series with no
/// scheduled book, or whose scheduled date has passed, are still checked.
/// On an empty database nothing is scheduled yet, so the first partial scan
/// naturally covers everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Full,
    Partial,
}

/// Outcome of one `run_check` invocation, mirroring the finalized
/// `check_runs` row. `status` drives the `check` subcommand's exit code.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckReport {
    pub status: CheckRunStatus,
    pub series_checked: i64,
    pub events_found: i64,
    pub errors: Vec<String>,
}

impl CheckReport {
    /// Cron-friendly exit code: 0 ok, 1 partial, 2 failed.
    pub fn exit_code(&self) -> i32 {
        match self.status {
            CheckRunStatus::Ok => 0,
            CheckRunStatus::Partial => 1,
            CheckRunStatus::Failed | CheckRunStatus::TimedOut | CheckRunStatus::Running => 2,
        }
    }
}

/// Failures during the ABS sync phase, split so `run_check` can tell a
/// run-fatal DB error from an ABS outage (recorded as a failed run).
#[derive(Debug, Error)]
enum SyncError {
    #[error("audiobookshelf fetch failed: {0}")]
    Abs(#[from] AbsError),
    #[error(transparent)]
    Db(#[from] QueryError),
}

/// Failures while processing a single series. These are isolated: the error
/// string goes into the report and the loop moves on to the next series.
#[derive(Debug, Error)]
pub enum SeriesError {
    #[error("database error: {0}")]
    Db(#[from] QueryError),
    #[error("metadata error: {0}")]
    Metadata(#[from] MetadataError),
}

/// One ABS series after sync: its DB row plus the owned books just upserted
/// from ABS, ready for the matching and diff phases.
struct SyncedSeries {
    row: Series,
    owned: Vec<OwnedBook>,
}

/// Runs one full check. `today` is a parameter (not `Utc::now()` internally)
/// so tests are deterministic; the CLI passes `Utc::now().date_naive()`.
/// Returns `Err` only for database failures; an ABS outage or per-series
/// errors come back as a report with status `Failed` / `Partial`.
#[allow(clippy::too_many_arguments)] // one arg per collaborator; a context struct would just move the noise
pub async fn run_check(
    pool: &SqlitePool,
    abs: &AbsClient,
    metadata: &dyn MetadataSource,
    enricher: Option<&AudnexusClient>,
    notifiers: &[Box<dyn Notifier>],
    library_ids: &[String],
    today: NaiveDate,
    mode: ScanMode,
    notify_new_books: bool,
) -> Result<CheckReport, CheckError> {
    // Watch-list reminders fire first so they go out even if ABS is down.
    process_reminders(pool, notifiers, today).await?;

    let run_id = queries::insert_check_run(pool).await?;
    info!(
        ?mode,
        "check run started; syncing series from Audiobookshelf"
    );

    // Step 2: ABS sync. ABS being down is fatal for this run, but the run is
    // still finalized as failed so the dashboard's history shows it.
    let synced = match sync_abs(pool, abs, library_ids).await {
        Ok(synced) => synced,
        Err(SyncError::Db(e)) => return Err(e.into()),
        Err(e @ SyncError::Abs(_)) => {
            error!(error = %e, "ABS fetch failed; aborting check run");
            let report = CheckReport {
                status: CheckRunStatus::Failed,
                series_checked: 0,
                events_found: 0,
                errors: vec![e.to_string()],
            };
            finalize(pool, run_id, &report).await?;
            return Ok(report);
        }
    };

    // A partial scan skips series whose next book is already scheduled for a
    // future date; everything else (nothing scheduled, or date passed) is
    // checked as usual.
    let skip_scheduled: std::collections::HashSet<i64> = match mode {
        ScanMode::Full => Default::default(),
        ScanMode::Partial => queries::series_ids_with_scheduled_release(pool, today)
            .await?
            .into_iter()
            .collect(),
    };

    // Steps 3-6, one series at a time, each isolated in its own Result.
    let mut events_found = 0i64;
    let mut checked = 0i64;
    let mut errors = Vec::new();
    for series in &synced {
        if skip_scheduled.contains(&series.row.id) {
            info!(
                series = %series.row.abs_name,
                "partial scan: next release already scheduled; skipping"
            );
            continue;
        }
        checked += 1;
        match process_series(
            pool,
            metadata,
            enricher,
            notifiers,
            today,
            series,
            notify_new_books,
        )
        .await
        {
            Ok(events) => events_found += events as i64,
            Err(e) => {
                error!(series = %series.row.abs_name, error = %e, "series check failed; continuing with remaining series");
                errors.push(format!("{}: {e}", series.row.abs_name));
            }
        }
    }

    // Step 7: finalize.
    let status = if errors.is_empty() {
        CheckRunStatus::Ok
    } else {
        CheckRunStatus::Partial
    };
    let report = CheckReport {
        status,
        series_checked: checked,
        events_found,
        errors,
    };
    finalize(pool, run_id, &report).await?;

    info!(
        status = ?report.status,
        series_checked = report.series_checked,
        events_found = report.events_found,
        "check run finished"
    );
    Ok(report)
}

/// Runs `check` (a [`run_check`] future) under `timeout`. When the deadline
/// passes the run is cancelled (the future is dropped), every `check_runs`
/// row still marked `running` is stamped `timed_out`, and a `TimedOut`
/// report comes back. Runs are strictly serial, so the only running row is
/// the one just cancelled. `None` means no limit.
pub async fn with_timeout(
    pool: &SqlitePool,
    timeout: Option<std::time::Duration>,
    check: impl std::future::Future<Output = Result<CheckReport, CheckError>>,
) -> Result<CheckReport, CheckError> {
    let Some(limit) = timeout else {
        return check.await;
    };
    match tokio::time::timeout(limit, check).await {
        Ok(result) => result,
        Err(_) => {
            let message = format!("check run timed out after {}s", limit.as_secs());
            error!(
                timeout_secs = limit.as_secs(),
                "check run timed out; cancelled"
            );
            queries::time_out_running_check_runs(pool, &message).await?;
            Ok(CheckReport {
                status: CheckRunStatus::TimedOut,
                series_checked: 0,
                events_found: 0,
                errors: vec![message],
            })
        }
    }
}

/// Sends reminder notifications for watched releases whose reminder day is
/// today (`release_date + remind_offset_days`), stamping each watch once at
/// least one notifier delivered it. A reminder whose day has already passed
/// is left alone, so a restart cannot re-send it, and a stamp from an
/// earlier run keeps today's reminder from firing twice. Returns how many
/// reminders were sent. Called at the start of every check run so reminders
/// go out even when ABS is unreachable.
pub async fn process_reminders(
    pool: &SqlitePool,
    notifiers: &[Box<dyn Notifier>],
    today: NaiveDate,
) -> Result<usize, CheckError> {
    let due = queries::watches_due_reminder(pool, today).await?;
    let mut sent = 0;

    for watch in due {
        // The query guarantees a release date; skip defensively if absent.
        let Some(release_date) = watch.release_date else {
            continue;
        };
        let event = ReleaseEvent::Reminder(ReleaseEventData {
            series_name: watch.series_name.clone(),
            book_title: watch.title.clone(),
            position: watch.position,
            release_date,
            asin: watch.asin.clone(),
            narrators: None,
            runtime_minutes: None,
            summary: None,
        });

        if dispatch_all(notifiers, &event).await == 0 {
            warn!(
                book = %watch.title,
                "no notifier delivered this reminder; leaving it unstamped to retry"
            );
            continue;
        }
        queries::stamp_watch_reminded(pool, watch.known_release_id).await?;
        sent += 1;
    }

    if sent > 0 {
        info!(sent, "watch-list reminders delivered");
    }
    Ok(sent)
}

/// Writes the report back onto the `check_runs` row opened at the start.
async fn finalize(pool: &SqlitePool, run_id: i64, report: &CheckReport) -> Result<(), QueryError> {
    queries::finalize_check_run(
        pool,
        run_id,
        report.status,
        report.series_checked,
        report.events_found,
        &report.errors,
    )
    .await
}

/// Step 2: fetches libraries (filtered by `library_ids` when non-empty),
/// their series, and each series' items from ABS, upserting `series` and
/// `owned_books` rows as it goes. `is_completed` is passed as `false` since
/// ABS has no completion concept; Hardcover's flag is a matching-time detail.
/// Once every library has synced, series ABS no longer lists are archived
/// (owned books dropped; known releases and their notification stamps stay).
/// A sync that returns no series at all archives nothing, so an empty or
/// misconfigured ABS can't wipe the database.
async fn sync_abs(
    pool: &SqlitePool,
    abs: &AbsClient,
    library_ids: &[String],
) -> Result<Vec<SyncedSeries>, SyncError> {
    let mut libraries = abs.libraries().await?;
    if !library_ids.is_empty() {
        libraries.retain(|library| library_ids.contains(&library.id));
    }

    let mut synced = Vec::new();
    let mut seen_abs_ids = Vec::new();
    for library in &libraries {
        for abs_series in abs.series(&library.id).await? {
            seen_abs_ids.push(abs_series.id.clone());
            let row = queries::upsert_series(pool, &abs_series.id, &abs_series.name, false).await?;

            let items = abs.series_items(&library.id, &abs_series.id).await?;
            let mut owned = Vec::with_capacity(items.len());
            for item in items {
                let meta = &item.media.metadata;
                let book = queries::upsert_owned_book(
                    pool,
                    row.id,
                    &item.id,
                    &meta.title,
                    sequence_for_series(meta, &abs_series.id),
                    non_empty(meta.asin.as_deref()),
                    non_empty(meta.isbn.as_deref()),
                    non_empty(Some(meta.author_name.as_str())),
                    non_empty(meta.language.as_deref()),
                )
                .await?;
                owned.push(book);
            }
            synced.push(SyncedSeries { row, owned });
        }
    }

    if seen_abs_ids.is_empty() {
        warn!("ABS returned no series; skipping archive of missing series");
    } else {
        let archived = queries::archive_missing_series(pool, &seen_abs_ids).await?;
        if archived > 0 {
            info!(
                archived,
                "archived series no longer listed in Audiobookshelf"
            );
        }
    }
    Ok(synced)
}

/// Extracts an item's sequence within a specific ABS series. ABS stores
/// sequences as strings (e.g. "1", "2.5") and an item can belong to several
/// series, so pick the entry for this series and parse it as f64.
fn sequence_for_series(metadata: &ItemMetadata, abs_series_id: &str) -> Option<f64> {
    metadata
        .series
        .iter()
        .find(|s| s.id == abs_series_id)
        .and_then(|s| s.sequence.as_deref())
        .and_then(|seq| seq.trim().parse::<f64>().ok())
}

/// Maps empty/whitespace-only strings to `None`. ABS frequently sends
/// `"asin": ""` rather than omitting the field.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.trim().is_empty())
}

/// Re-syncs one series against the metadata source outside a check run.
/// The dashboard calls this after a match override changes so the new
/// Hardcover series' books show up immediately. Owned books come from the
/// database (no ABS call), and nothing is notified: new events stay
/// unstamped for the next scheduled check. Returns the number of events
/// found.
pub async fn sync_series(
    pool: &SqlitePool,
    metadata: &dyn MetadataSource,
    today: NaiveDate,
    series: Series,
) -> Result<usize, SeriesError> {
    let owned = queries::owned_books_for_series(pool, series.id).await?;
    let synced = SyncedSeries { row: series, owned };
    process_series(pool, metadata, None, &[], today, &synced, true).await
}

/// Steps 3-6 for one series: resolve its Hardcover match, diff remote books
/// against owned/known state, persist `known_releases`, then enrich, notify,
/// and stamp each event. Returns the number of events found.
///
/// When `notify_new_books` is false, events are still counted and stamped so
/// they do not fire later, but no channel is alerted. Watch-list reminders
/// are handled separately in [`process_reminders`].
async fn process_series(
    pool: &SqlitePool,
    metadata: &dyn MetadataSource,
    enricher: Option<&AudnexusClient>,
    notifiers: &[Box<dyn Notifier>],
    today: NaiveDate,
    series: &SyncedSeries,
    notify_new_books: bool,
) -> Result<usize, SeriesError> {
    // Step 3: matching. `None` means ignored or unmatched; nothing to diff.
    let Some(hardcover_series_id) = resolve_series_match(pool, metadata, &series.row).await? else {
        return Ok(0);
    };

    // Step 4: collapse variants, then diff + classify (pure) on primaries.
    // Variants are still upserted so series detail can expand them, but they
    // do not generate notification events of their own.
    let remote = metadata.series_books(&hardcover_series_id).await?;
    let collapsed = crate::collapse::collapse_remote_books(&remote);
    let primary_remote: Vec<_> = collapsed
        .iter()
        .filter(|c| c.primary_of.is_none())
        .map(|c| c.book.clone())
        .collect();
    let known = queries::known_releases_for_series(pool, series.row.id).await?;
    let (events, upserts) = diff_and_classify(
        today,
        series.row.id,
        &series.row.abs_name,
        &primary_remote,
        &series.owned,
        &known,
    );
    let upsert_by_id: HashMap<&str, _> = upserts
        .iter()
        .map(|u| (u.source_book_id.as_str(), u))
        .collect();

    // Persist every remote book's state up front, regardless of notification
    // outcome, and remember rows keyed by book identity so events (which
    // don't carry the source_book_id) can be stamped after notifiers run.
    // A row may already be stamped: the same Hardcover book was notified
    // under a previous series row, and the insert copied those stamps.
    let mut rows: HashMap<EventKey, KnownRelease> = HashMap::new();
    for collapsed_book in &collapsed {
        let book = &collapsed_book.book;
        let (status, asin) = if let Some(upsert) = upsert_by_id.get(book.source_book_id.as_str()) {
            (upsert.status, upsert.asin.clone())
        } else {
            // Variants are not classified by diff; inherit a conservative
            // status from their primary when possible, else upcoming.
            let inherited = collapsed_book
                .primary_of
                .as_deref()
                .and_then(|pid| upsert_by_id.get(pid))
                .map(|u| u.status)
                .unwrap_or(crate::db::models::ReleaseStatus::Upcoming);
            (inherited, book.asin.clone())
        };
        let row = queries::upsert_known_release(
            pool,
            series.row.id,
            &book.source_book_id,
            &book.title,
            book.position,
            book.release_date,
            status,
            asin.as_deref(),
            collapsed_book.primary_of.as_deref(),
            collapsed_book.reason.map(|r| r.as_str()),
        )
        .await?;
        if collapsed_book.primary_of.is_none() {
            rows.insert(
                EventKey::from_book(&book.title, book.release_date, book.position),
                row,
            );
        }
    }

    // Drop events this book was already notified for. diff_and_classify only
    // sees this series' rows, so a book carried over from an older series row
    // still looks new until we check the stamps the upsert just preserved.
    let events: Vec<_> = events
        .into_iter()
        .filter(|event| notification_still_due(event, &rows))
        .collect();

    // Steps 5-6: enrich, notify, and stamp only when >=1 notifier succeeded.
    let event_count = events.len();
    // No notifiers (a dashboard-triggered sync): leave every event unstamped
    // so the next scheduled check announces it.
    if notifiers.is_empty() {
        return Ok(event_count);
    }
    // Discovery alerts off: stamp so the same books are not rediscovered as
    // events next run, but do not enrich or notify.
    if !notify_new_books {
        if event_count > 0 {
            info!(
                series = %series.row.abs_name,
                event_count,
                "new-book notifications disabled; recording events without alerting"
            );
        }
        for event in &events {
            stamp_release_event(pool, event, &rows).await?;
        }
        return Ok(event_count);
    }
    for mut event in events {
        enrich_event(&mut event, enricher).await;

        let succeeded = dispatch_all(notifiers, &event).await;
        let data = match &event {
            ReleaseEvent::NewRelease(data) | ReleaseEvent::Upcoming(data) => data,
            // diff_and_classify never emits reminders; they come from the
            // watch list in process_reminders.
            ReleaseEvent::Reminder(_) => continue,
        };
        if succeeded == 0 {
            warn!(
                series = %data.series_name,
                book = %data.book_title,
                "no notifier delivered this event; leaving it unstamped to retry next run"
            );
            continue;
        }
        stamp_release_event(pool, &event, &rows).await?;
    }
    Ok(event_count)
}

/// Stamps the `known_releases` row for a new-release or upcoming event.
/// Reminders are ignored; they are stamped on the watch row instead.
async fn stamp_release_event(
    pool: &SqlitePool,
    event: &ReleaseEvent,
    rows: &HashMap<EventKey, KnownRelease>,
) -> Result<(), SeriesError> {
    let (kind, data) = match event {
        ReleaseEvent::NewRelease(data) => (NotifiedKind::Released, data),
        ReleaseEvent::Upcoming(data) => (NotifiedKind::Upcoming, data),
        ReleaseEvent::Reminder(_) => return Ok(()),
    };
    match rows.get(&EventKey::from_event(data)) {
        Some(row) => queries::stamp_notified(pool, row.id, kind).await?,
        // Every event comes from a remote book that was just upserted, so
        // a miss here is a bookkeeping bug; log it rather than panicking.
        None => error!(
            series = %data.series_name,
            book = %data.book_title,
            "event did not map back to a known_releases row; notification will repeat next run"
        ),
    }
    Ok(())
}

/// Step 3 for one series: manual override first (it wins over everything),
/// then reuse of a prior confident match, then a fresh Hardcover search
/// scored by `pick_series_match`. Ambiguous/NoMatch outcomes are stored as
/// `unmatched` for dashboard review; never guessed.
async fn resolve_series_match(
    pool: &SqlitePool,
    metadata: &dyn MetadataSource,
    series: &Series,
) -> Result<Option<String>, SeriesError> {
    let normalized = normalize_series_name(&series.abs_name);

    if let Some(override_row) = queries::get_series_override(pool, &normalized).await? {
        if override_row.ignore {
            queries::set_series_match(
                pool,
                series.id,
                None,
                None,
                None,
                MatchStatus::Ignored,
                None,
            )
            .await?;
            return Ok(None);
        }
        if let Some(hardcover_series_id) = override_row.hardcover_series_id {
            let meta = ensure_meta(metadata, series, &hardcover_series_id).await;
            queries::set_series_match(
                pool,
                series.id,
                Some(&hardcover_series_id),
                series.hardcover_name.as_deref(),
                meta.slug.as_deref(),
                MatchStatus::Overridden,
                Some(meta.is_completed),
            )
            .await?;
            return Ok(Some(hardcover_series_id));
        }
        // An override row with neither an id nor ignore=1 carries no
        // decision; fall through to normal matching.
    }

    if series.match_status == MatchStatus::Ignored {
        return Ok(None);
    }

    // Already matched: refresh last_checked_at and reuse the stored id
    // rather than re-searching Hardcover every run.
    if let Some(hardcover_series_id) = &series.hardcover_series_id
        && matches!(
            series.match_status,
            MatchStatus::Matched | MatchStatus::Overridden
        )
    {
        let meta = ensure_meta(metadata, series, hardcover_series_id).await;
        queries::set_series_match(
            pool,
            series.id,
            Some(hardcover_series_id),
            series.hardcover_name.as_deref(),
            meta.slug.as_deref(),
            series.match_status,
            Some(meta.is_completed),
        )
        .await?;
        return Ok(Some(hardcover_series_id.clone()));
    }

    let candidates = metadata.find_series(&series.abs_name).await?;
    match pick_series_match(&series.abs_name, &candidates) {
        MatchOutcome::Matched(candidate) => {
            queries::set_series_match(
                pool,
                series.id,
                Some(&candidate.source_id),
                Some(&candidate.name),
                candidate.slug.as_deref(),
                MatchStatus::Matched,
                Some(candidate.is_completed),
            )
            .await?;
            Ok(Some(candidate.source_id.clone()))
        }
        outcome @ (MatchOutcome::Ambiguous | MatchOutcome::NoMatch) => {
            info!(
                series = %series.abs_name,
                ?outcome,
                "no confident Hardcover match; left unmatched for dashboard review"
            );
            queries::set_series_match(
                pool,
                series.id,
                None,
                None,
                None,
                MatchStatus::Unmatched,
                None,
            )
            .await?;
            Ok(None)
        }
    }
}

/// Slug + completion flag for a matched series. Prefers the stored slug when
/// present and still refreshes `is_completed` from Hardcover when possible.
/// Fetch failures are logged and fall back to the stored slug / not-completed.
async fn ensure_meta(
    metadata: &dyn MetadataSource,
    series: &Series,
    source_series_id: &str,
) -> crate::metadata::SeriesMeta {
    match metadata.series_meta(source_series_id).await {
        Ok(Some(meta)) => crate::metadata::SeriesMeta {
            slug: meta.slug.or_else(|| series.hardcover_slug.clone()),
            is_completed: meta.is_completed,
        },
        Ok(None) => crate::metadata::SeriesMeta {
            slug: series.hardcover_slug.clone(),
            is_completed: series.is_completed,
        },
        Err(error) => {
            warn!(%source_series_id, %error, "could not fetch series meta; keeping stored values");
            crate::metadata::SeriesMeta {
                slug: series.hardcover_slug.clone(),
                is_completed: series.is_completed,
            }
        }
    }
}

/// Step 5: merges Audnexus narrator/runtime/summary into the event when it
/// has an ASIN and enrichment is enabled. Failure (or a 404) is logged and
/// the event proceeds unenriched; enrichment never fails a check.
async fn enrich_event(event: &mut ReleaseEvent, enricher: Option<&AudnexusClient>) {
    let data = match event {
        ReleaseEvent::NewRelease(data)
        | ReleaseEvent::Upcoming(data)
        | ReleaseEvent::Reminder(data) => data,
    };
    let (Some(enricher), Some(asin)) = (enricher, data.asin.clone()) else {
        return;
    };

    match enricher.book(&asin).await {
        Ok(Some(enrichment)) => {
            if !enrichment.narrators.is_empty() {
                data.narrators = Some(enrichment.narrators);
            }
            data.runtime_minutes = enrichment.runtime_minutes.map(i64::from);
            data.summary = enrichment.summary;
        }
        Ok(None) => info!(
            asin,
            "audnexus has no record for this ASIN; proceeding unenriched"
        ),
        Err(e) => warn!(asin, error = %e, "audnexus enrichment failed; proceeding unenriched"),
    }
}

/// Whether `event` still needs a notification. Already-stamped rows are
/// skipped, including stamps copied from an older series row for the same
/// Hardcover book. Reminders are never produced here.
fn notification_still_due(event: &ReleaseEvent, rows: &HashMap<EventKey, KnownRelease>) -> bool {
    let (upcoming, data) = match event {
        ReleaseEvent::Upcoming(data) => (true, data),
        ReleaseEvent::NewRelease(data) => (false, data),
        ReleaseEvent::Reminder(_) => return true,
    };
    match rows.get(&EventKey::from_event(data)) {
        Some(row) if upcoming => row.upcoming_notified_at.is_none(),
        Some(row) => row.released_notified_at.is_none(),
        None => true,
    }
}

/// Identity of a remote book, used to map a `ReleaseEvent` (which carries no
/// `source_book_id`) back to the `known_releases` row upserted for the same
/// book. Position is compared by exact f64 bits: both sides come from the
/// very same `RemoteBook` value within one run, so no epsilon is needed.
#[derive(Debug, PartialEq, Eq, Hash)]
struct EventKey {
    title: String,
    release_date: Option<NaiveDate>,
    position_bits: Option<u64>,
}

impl EventKey {
    fn from_book(title: &str, release_date: Option<NaiveDate>, position: Option<f64>) -> Self {
        Self {
            title: title.to_string(),
            release_date,
            position_bits: position.map(f64::to_bits),
        }
    }

    fn from_event(data: &ReleaseEventData) -> Self {
        // Events always carry a concrete release_date (no-date books never
        // fire events), hence the `Some` wrapping.
        Self::from_book(&data.book_title, Some(data.release_date), data.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abs::ItemSeries;
    use crate::db::models::ReleaseStatus;
    use crate::notify::LogNotifier;
    use chrono::{Duration, Utc};

    #[test]
    fn exit_code_maps_status_per_plan() {
        let report = |status| CheckReport {
            status,
            series_checked: 0,
            events_found: 0,
            errors: vec![],
        };
        assert_eq!(report(CheckRunStatus::Ok).exit_code(), 0);
        assert_eq!(report(CheckRunStatus::Partial).exit_code(), 1);
        assert_eq!(report(CheckRunStatus::Failed).exit_code(), 2);
    }

    #[test]
    fn sequence_for_series_picks_matching_series_and_parses_decimals() {
        let metadata = ItemMetadata {
            title: "Some Book".into(),
            series: vec![
                ItemSeries {
                    id: "other".into(),
                    name: "Other Series".into(),
                    sequence: Some("7".into()),
                },
                ItemSeries {
                    id: "ser_1".into(),
                    name: "Target Series".into(),
                    sequence: Some("2.5".into()),
                },
            ],
            ..Default::default()
        };

        assert_eq!(sequence_for_series(&metadata, "ser_1"), Some(2.5));
        assert_eq!(sequence_for_series(&metadata, "other"), Some(7.0));
        assert_eq!(sequence_for_series(&metadata, "missing"), None);
    }

    #[test]
    fn sequence_for_series_handles_missing_or_garbage_sequences() {
        let metadata = ItemMetadata {
            series: vec![ItemSeries {
                id: "ser_1".into(),
                name: "Target".into(),
                sequence: Some("not-a-number".into()),
            }],
            ..Default::default()
        };
        assert_eq!(sequence_for_series(&metadata, "ser_1"), None);

        let metadata = ItemMetadata {
            series: vec![ItemSeries {
                id: "ser_1".into(),
                name: "Target".into(),
                sequence: None,
            }],
            ..Default::default()
        };
        assert_eq!(sequence_for_series(&metadata, "ser_1"), None);
    }

    #[test]
    fn non_empty_filters_blank_strings() {
        assert_eq!(non_empty(Some("B0064CGH1W")), Some("B0064CGH1W"));
        assert_eq!(non_empty(Some("")), None);
        assert_eq!(non_empty(Some("   ")), None);
        assert_eq!(non_empty(None), None);
    }

    #[tokio::test]
    async fn process_reminders_sends_once_and_stamps() {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let today = Utc::now().date_naive();
        let series = queries::upsert_series(&pool, "abs-1", "The Expanse", false)
            .await
            .expect("upsert series");
        let release = queries::upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Leviathan Falls",
            Some(9.0),
            Some(today + Duration::days(2)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert release");
        // Release is in 2 days and the reminder is 2 days before, so the
        // trigger day is today. A window that already passed must not send.
        queries::add_watch(&pool, release.id, -2)
            .await
            .expect("add watch");

        // LogNotifier always succeeds, so the reminder is stamped.
        let notifiers: Vec<Box<dyn Notifier>> = vec![Box::new(LogNotifier)];
        let sent = process_reminders(&pool, &notifiers, today)
            .await
            .expect("process reminders");
        assert_eq!(sent, 1);

        // Second pass finds nothing pending.
        let sent = process_reminders(&pool, &notifiers, today)
            .await
            .expect("process reminders again");
        assert_eq!(sent, 0);
    }

    #[tokio::test]
    async fn process_reminders_skips_a_window_that_already_passed() {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let today = Utc::now().date_naive();
        let series = queries::upsert_series(&pool, "abs-1", "The Expanse", false)
            .await
            .expect("upsert series");
        // Released yesterday, remind on release day: the trigger was yesterday.
        let release = queries::upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Leviathan Falls",
            None,
            Some(today - Duration::days(1)),
            ReleaseStatus::Released,
            None,
            None,
            None,
        )
        .await
        .expect("upsert release");
        queries::add_watch(&pool, release.id, 0)
            .await
            .expect("add watch");

        let notifiers: Vec<Box<dyn Notifier>> = vec![Box::new(LogNotifier)];
        let sent = process_reminders(&pool, &notifiers, today)
            .await
            .expect("process reminders");
        assert_eq!(sent, 0);
    }

    #[tokio::test]
    async fn process_reminders_leaves_out_of_window_watches_alone() {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let today = Utc::now().date_naive();
        let series = queries::upsert_series(&pool, "abs-1", "The Expanse", false)
            .await
            .expect("upsert series");
        let release = queries::upsert_known_release(
            &pool,
            series.id,
            "hc-1",
            "Leviathan Falls",
            None,
            Some(today + Duration::days(30)),
            ReleaseStatus::Upcoming,
            None,
            None,
            None,
        )
        .await
        .expect("upsert release");
        queries::add_watch(&pool, release.id, -1)
            .await
            .expect("add watch");

        let notifiers: Vec<Box<dyn Notifier>> = vec![Box::new(LogNotifier)];
        let sent = process_reminders(&pool, &notifiers, today)
            .await
            .expect("process reminders");
        assert_eq!(sent, 0);
    }

    #[test]
    fn event_key_round_trips_between_book_and_event() {
        let date = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let data = ReleaseEventData {
            series_name: "Series".into(),
            book_title: "Book Two".into(),
            position: Some(2.0),
            release_date: date,
            asin: None,
            narrators: None,
            runtime_minutes: None,
            summary: None,
        };

        assert_eq!(
            EventKey::from_event(&data),
            EventKey::from_book("Book Two", Some(date), Some(2.0))
        );
    }

    #[test]
    fn already_stamped_rows_are_not_notified_again() {
        let date = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let now = Utc::now();
        let data = ReleaseEventData {
            series_name: "Series".into(),
            book_title: "Book Two".into(),
            position: Some(2.0),
            release_date: date,
            asin: None,
            narrators: None,
            runtime_minutes: None,
            summary: None,
        };
        let mut row = KnownRelease {
            id: 7,
            series_id: 1,
            source_book_id: "hc-1".into(),
            title: data.book_title.clone(),
            position: data.position,
            release_date: Some(date),
            status: ReleaseStatus::Upcoming,
            asin: None,
            first_seen_at: now,
            upcoming_notified_at: Some(now),
            released_notified_at: None,
            primary_source_book_id: None,
            collapse_reason: None,
            dismissed_at: None,
        };
        let mut rows = HashMap::new();
        rows.insert(EventKey::from_event(&data), row.clone());

        assert!(!notification_still_due(
            &ReleaseEvent::Upcoming(data.clone()),
            &rows
        ));

        row.upcoming_notified_at = None;
        row.released_notified_at = Some(now);
        row.status = ReleaseStatus::Released;
        rows.insert(EventKey::from_event(&data), row);
        assert!(!notification_still_due(
            &ReleaseEvent::NewRelease(data.clone()),
            &rows
        ));

        rows.clear();
        assert!(notification_still_due(
            &ReleaseEvent::NewRelease(data),
            &rows
        ));
    }

    #[tokio::test]
    async fn with_timeout_cancels_and_marks_run_timed_out() {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let run_id = queries::insert_check_run(&pool).await.expect("insert run");

        let report = with_timeout(
            &pool,
            Some(std::time::Duration::from_millis(20)),
            std::future::pending::<Result<CheckReport, CheckError>>(),
        )
        .await
        .expect("timeout report");

        assert_eq!(report.status, CheckRunStatus::TimedOut);
        assert_eq!(report.exit_code(), 2);
        let runs = queries::recent_check_runs(&pool, 5).await.expect("runs");
        assert_eq!(runs[0].id, run_id);
        assert_eq!(runs[0].status, CheckRunStatus::TimedOut);
        assert!(runs[0].finished_at.is_some());
        assert!(
            runs[0]
                .errors
                .as_deref()
                .unwrap_or_default()
                .contains("timed out")
        );
    }

    #[tokio::test]
    async fn with_timeout_passes_through_a_finished_run() {
        let pool = crate::db::init(":memory:").await.expect("init db");
        let done = CheckReport {
            status: CheckRunStatus::Ok,
            series_checked: 1,
            events_found: 0,
            errors: Vec::new(),
        };

        let report = with_timeout(&pool, Some(std::time::Duration::from_secs(5)), async {
            Ok(done.clone())
        })
        .await
        .expect("report");

        assert_eq!(report, done);
    }
}
