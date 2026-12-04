# book-release-tracker

Watches your [Audiobookshelf](https://www.audiobookshelf.org/) series, matches them against [Hardcover](https://hardcover.app/), and alerts you when a new book in a series you're following gets released or announced. Alerts go out via log, [ntfy](https://ntfy.sh/), and/or email, and a web dashboard shows what's upcoming, what's new, and which series still need a manual match.

[Project page on sleepymagpie.com](https://sleepymagpie.com/tools/book-release-tracker.html)

## Requirements

- Rust (stable toolchain)
- An Audiobookshelf API key: log into ABS as an admin, go to **Settings -> Users**, open your user, and generate an API key.
- A Hardcover API token: log into [hardcover.app](https://hardcover.app/), go to **Account Settings -> API** (https://hardcover.app/account/api), and copy your token.

## Setup

Copy the example config and fill in your values:

```sh
cp config.example.toml config.toml
```

At minimum, set `audiobookshelf.base_url`, `audiobookshelf.api_key`, and `hardcover.token`. Secrets can also be supplied via environment variables instead of the config file, which take precedence over whatever is in `config.toml`:

- `BRT_ABS_API_KEY` overrides `audiobookshelf.api_key`
- `BRT_HARDCOVER_TOKEN` overrides `hardcover.token`
- `BRT_NTFY_TOKEN` overrides `notify.ntfy.token`
- `BRT_SMTP_PASSWORD` overrides `notify.email.password`

The config file defaults to `./config.toml`. Point it elsewhere with `--config /path/to/config.toml` or the `BRT_CONFIG_PATH` env var. The flag wins if both are set. In Docker, put the config and its `db_path` on a mounted volume so the database survives rebuilds.

Config is validated on load; every problem (missing/invalid fields) is reported at once rather than one at a time.

## Config reference

```toml
[audiobookshelf]
base_url = "https://audiobook.pi4.us"  # required, must be a valid URL
api_key = ""                            # required; or env BRT_ABS_API_KEY
library_ids = []                        # optional; empty = check all libraries
startup_timeout_secs = 300              # daemon mode: wait up to this long for ABS
                                        # to answer /ping before the first check
                                        # (covers ABS starting after the daemon in
                                        # the same container). 0 = no wait.

[hardcover]
token = ""                       # required; or env BRT_HARDCOVER_TOKEN
min_request_interval_ms = 1100   # client-side throttle between requests
max_retries = 3                  # retries on 429/5xx with exponential backoff
language = ""                    # ISO 639-1 override (e.g. "en"). Empty = auto:
                                 # derive from the majority language tagged on
                                 # owned Audiobookshelf books. If none are
                                 # tagged, filtering is off. Explicit values win.
                                 # Drops series books whose editions are all in
                                 # other languages; untagged Hardcover books stay.

[audnexus]
enabled = true      # optional enrichment (narrator/runtime/summary) via Audnexus
region = "us"        # Audnexus storefront region

[check]
interval_days = 7             # daemon mode only: days between scheduled checks
                              # (dashboard offers daily/weekly/monthly presets)
db_path = "book-tracker.db"   # SQLite file (or ":memory:")
run_timeout_mins = 120        # cancel a check that runs longer than this and record
                              # it as timed_out on the dashboard. 0 = no limit.

[dashboard]
enabled = true               # daemon mode only
bind = "127.0.0.1:8091"
timezone = ""                # IANA name for Status timestamps (e.g. "America/Denver");
                             # empty = system local time

[notify.ntfy]
enabled = false
server = "https://ntfy.sh"
topic = ""                # required if enabled
token = ""                # optional; or env BRT_NTFY_TOKEN

[notify.email]
enabled = false
smtp_host = ""     # required if enabled
smtp_port = 587
username = ""      # required if enabled
password = ""      # required if enabled; or env BRT_SMTP_PASSWORD
from = ""          # required if enabled
to = ""            # required if enabled
```

A log notifier is always active regardless of the `[notify.*]` settings, so every release event shows up in the process log even with ntfy and email both disabled.

## Usage

### `check`: one-shot mode

Runs a single check and exits. Exit codes are cron-friendly: `0` all series checked cleanly, `1` some series had errors (partial), `2` the run failed outright (e.g. Audiobookshelf was unreachable).

```sh
book-release-tracker --config /path/to/config.toml check
book-release-tracker --config /path/to/config.toml check --partial
```

`--partial` skips series that already have a book scheduled for a future release date; there's nothing new to learn about them until that date passes. On an empty database nothing is scheduled yet, so a partial check naturally covers everything.

Crontab example (every 6 hours):

```cron
0 */6 * * * cd /opt/book-release-tracker && ./book-release-tracker check >> check.log 2>&1
```

macOS `launchd` example (`~/Library/LaunchAgents/com.example.book-release-tracker.plist`):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.example.book-release-tracker</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/book-release-tracker/book-release-tracker</string>
        <string>--config</string>
        <string>/opt/book-release-tracker/config.toml</string>
        <string>check</string>
    </array>
    <key>StartInterval</key>
    <integer>21600</integer>
    <key>StandardOutPath</key>
    <string>/opt/book-release-tracker/check.log</string>
    <key>StandardErrorPath</key>
    <string>/opt/book-release-tracker/check.log</string>
</dict>
</plist>
```

Load it with `launchctl load ~/Library/LaunchAgents/com.example.book-release-tracker.plist`.

### `daemon`: continuous mode

Runs a full check immediately, then a partial check every `check.interval_days` (series with a book already scheduled for a future date are skipped until that date passes), and serves the web dashboard (if `dashboard.enabled`) at `dashboard.bind` (default `http://127.0.0.1:8091`) until it receives ctrl-c, at which point it finishes any in-flight check before exiting.

```sh
book-release-tracker --config /path/to/config.toml daemon
```

On startup it prints the check interval and the dashboard URL. Logs default to `info` level; set `RUST_LOG` (e.g. `RUST_LOG=debug`) to change verbosity.

Dashboard pages:

- `/` : redirects to `/watchlist`, the default page
- `/status` : recent check-run history (timestamps in `dashboard.timezone` or system local), headline counts (unmatched vs overridden called out separately), next scheduled check estimate, and "Run check" (partial) / "Run full scan" buttons with a confirm step (skipped if a check is already running or queued)
- `/series` : every tracked series sorted by next release date (soonest first, unscheduled last) with author, match status, Hardcover completed badge, the next scheduled release, and (when nothing is scheduled) its last release date; each series name links to its detail page, each author links to that author's page (watched authors are starred), each row has an ignore/unignore button. Server-side search (`?q=`), status filter (`?state=active|completed|ignored|archived|all`, default active), hide-unscheduled (`?hide_unscheduled=1`), and pagination (`?page=&per_page=`, default 50, options 25/100) live in the query string. Next-release picks ignore collapsed variants (translations/editions/box sets)
- `/authors` : every author Audiobookshelf stored on a book you own in a tracked series, deduped by a conservative punctuation/spacing-normalized identity, with a Watch button and the same search/pagination query params. Watching an author puts a star next to their name on Series, Upcoming, New, the series and author pages, the watchlist, and Unmatched
- `/authors/{name}` : that author's current and upcoming books in series you track. A watched author is starred in the heading. Books in a series that has a watch are highlighted. The page also links to an Audible search for the author
- `/upcoming` : upcoming books, soonest first. Defaults to the next 90 days (`?window=90`); `?window=all` shows the full list. Books with no usable release date (undated or bogus-dated) are hidden by default; tick Show undated (`?undated=1`) to include them, sorted last. Collapsed variants and duplicate Hardcover book ids across overlapping series are hidden (one row per Hardcover book id). Server-side search covers series, author, and title; watch filter and pagination use the same query-string style as Series. Each row links the series to its local detail page (with a secondary Hardcover icon when a slug is known), the author to their page in this app, and (when an ASIN is known) the title to its Audible page
- `/series/{id}` : one series' upcoming books (sorted by release date, soonest first) and released books (owned ones marked), with expandable collapsed variants under each primary title, the series' authors (watched ones starred) under the title, Watch buttons on upcoming books, a form (or Hardcover search) to change its match, and a merge control that folds another tracked series into this keeper after an explicit confirm page
- `/new` : released books you don't own yet, newest first. Defaults to the last 90 days (`?window=90`), includes undated released books in that default window, and offers `?window=all` plus the same search/pagination/collapse/dedupe rules as Upcoming. Each row has Watch (same reminder dialog as Upcoming; defaults to after release) and Dismiss (persists across later syncs via `dismissed_at`)
- `/watchlist` : pending reminders and a separate History section for ones already sent; series name and title link to the local series page (Hardcover is a secondary icon). Reminder controls read "Remind me N day(s) before/after release"; undated books explain that the reminder waits for a date. Remove asks for confirmation
- `/unmatched` : series the matcher couldn't resolve, plus series you matched by hand (so a wrong id can be corrected), with each series' authors (watched ones starred) and a form that takes a Hardcover series id or a pasted `https://hardcover.app/series/{slug}` URL (resolved to its id on save), or tick "ignore" to stop trying; each row also links to `/hardcover/search` so you can pick a Hardcover candidate and Apply through the same override path. Saving an id syncs that series with Hardcover right away (dropping books from a previous match), and new books are announced on the next check. Search and pagination use `?q=&page=&per_page=`
- `/hardcover/search` : Hardcover `find_series` results for an ABS series name; Apply posts to `/overrides`
- `/series/merge` : confirm-then-merge UI for folding one series into a keeper (moves owned books/releases/watches, merges duplicate Hardcover book ids, drops the discarder and its name-keyed override)
- `/settings` : edit every `config.toml` field from the browser; saving validates and rewrites the file atomically (comments are not preserved). Interval, timezone, library ids, run timeout, and Hardcover language apply live to the running daemon; bind address, dashboard enabled, API tokens/keys, Audnexus, notification channels, and database path still need a process restart. A "Reload live settings" button re-reads the file for those live fields without rewriting the form. Disabling the dashboard requires confirmation (it only locks you out after restart). Secret fields never display their stored value; leave one blank to keep it, or type a new value to replace it. Env var overrides (`BRT_*`) still win at startup. The ntfy and email sections each have a button that sends a test message with the values currently in the form, without saving

Form errors (a bad id, a failed Hardcover lookup or sync) return you to the same page with a dismissable popover rather than an error page.

Ignoring a series (from `/series` or `/unmatched`) stores an override keyed by normalized name, so it sticks across library re-syncs; ignored series are never matched or checked again until unignored, and their books are hidden from `/upcoming`, `/new`, and `/unmatched`.

When a check's ABS sync no longer lists a series, it's archived: its owned books are deleted, but the series row, its Hardcover match, and the known releases (including which alerts already went out, and any watches) are kept. Archived series only show on `/series` under the Archived filter, and their books stay off `/upcoming` and `/new` until the series is back. If the series shows up in ABS again, the next check un-archives it and pulls its owned books back in without repeating alerts that were already sent. The same holds when Audiobookshelf gives a series a new id: a book already notified under the old id is not announced again. A sync that returns no series at all archives nothing, so an empty or misconfigured ABS can't wipe the database. Narrowing `library_ids` counts as removal, so series from libraries you drop get archived too.

### `update`: self-update

```sh
book-release-tracker update --check   # just report whether a newer release exists
book-release-tracker update           # download and install it over the current binary
```

Checks the latest [GitHub release](https://github.com/faulker/book-release-tracker/releases), downloads the tarball for your platform (macOS ARM64, Linux x86_64, Linux ARM64), verifies it against `checksums-sha256.txt`, and replaces the running binary in place. No config file is needed. The binary's directory must be writable by the user running the command (use `sudo` for system paths like `/usr/local/bin`). Restart a running daemon afterwards to pick up the new version.

## Build & test

```sh
cargo build            # debug build
cargo build --release   # release build
cargo test              # full test suite (offline; no network or real API keys needed)
cargo clippy -- -D warnings
```

### Releasing

`.github/workflows/release.yml` builds, tests, and publishes a GitHub Release with tarballs for macOS ARM64, Linux x86_64, and Linux ARM64 (Linux builds are static musl binaries, so they run in Alpine/scratch containers; each holds the binary, `config.example.toml`, and this README), plus a `checksums-sha256.txt`.

- **From the Actions tab:** run the Release workflow and pick `patch`, `minor`, or `major`. It bumps from the latest `v*` tag, builds every target, then commits the new version to `Cargo.toml`/`Cargo.lock` on `main` and pushes the tag. Nothing is committed if a build fails.
- **From a tag:** set the version in `Cargo.toml` yourself, then `git tag v1.2.3 && git push origin v1.2.3`.

If `main` is branch-protected, add a `RELEASE_PAT` secret that can push to it. macOS signing and notarization are optional and turn on when the `APPLE_CERTIFICATE_P12`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, and `APPLE_NOTARY_KEY`/`_KEY_ID`/`_ISSUER_ID` secrets are set; without them the macOS binary ships unsigned.

### Building for Linux (from macOS)

The dependency tree is fully static-friendly (rustls for TLS, bundled SQLite), so you can cross-compile a self-contained musl binary that runs on any Linux distro with no runtime dependencies:

```sh
brew install zig
cargo install cargo-zigbuild

scripts/build-linux.sh            # x86_64
scripts/build-linux.sh aarch64    # arm64 (Raspberry Pi, Graviton, etc.)
```

The script wraps `cargo zigbuild`, which you can also run directly:

```sh
cargo zigbuild --release --target x86_64-unknown-linux-musl   # static binary (what the script builds)
cargo zigbuild --release --target x86_64-unknown-linux-gnu    # glibc binary
```

Don't use a plain `cargo build --target ...-linux-...` on macOS. It links with Apple's `ld`, which fails with `ld: unknown options: --as-needed -Bstatic ...`.

The binary lands in `target/<arch>-unknown-linux-musl/release/book-release-tracker` (or `-linux-gnu` for the glibc build). Copy it to the target machine along with your `config.toml` (the `migrations/` directory and web templates are embedded in the binary at compile time). Building natively on a Linux box also works with a plain `cargo build --release`.

## How it works

Each check syncs libraries/series/items from Audiobookshelf, matches each series against Hardcover by normalized name (falling back to a manual override if one exists), diffs Hardcover's book list against what you own and what's already been seen to classify each book as owned/new/upcoming, enriches events that have an ASIN via Audnexus (narrator, runtime, summary), and notifies every enabled channel. A book is only notified once per state (once as upcoming, once as released), and a book only counts as a new release if it came out in the last 30 days (older unowned books are recorded silently, so a fresh database or newly matched series doesn't announce years-old releases), and a notification is only recorded as sent once at least one channel delivered it, so a total outage retries on the next run. Series that can't be confidently matched are left for review on the `/unmatched` dashboard page rather than guessed at.

## Notes / limitations

- Hardcover's API is in beta and its rate limits aren't documented publicly. The client throttles requests client-side (`hardcover.min_request_interval_ms`) and retries 429/5xx responses with exponential backoff, but you may still need to tune these if you hit limits.
- Series matching is by normalized name (case/punctuation/whitespace-insensitive, articles and a trailing "series" stripped). Hardcover's catalog contains duplicate same-name series entries, so among normalized-equal candidates the one with a uniquely highest reader count wins; a genuine tie or missing match is never guessed and instead lands on `/unmatched` for a manual Hardcover series id override.
- `audnexus.region` controls which Audnexus storefront is queried for enrichment; enrichment is best-effort and never blocks a notification if it fails.
