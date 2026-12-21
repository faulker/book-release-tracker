# book-release-tracker config reference

Every config.toml field.

[Back to README](../README.md)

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

[notify]
new_books = true             # alerts when a check finds a new or upcoming book
                             # in a tracked series. Default true if omitted.
                             # Watch-list reminders still send when this is false.
                             # The dashboard still lists the books either way.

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

A log notifier is always active regardless of the `[notify.*]` settings, so every release event shows up in the process log even with ntfy and email both disabled. Set `notify.new_books = false` to skip those discovery alerts entirely (including the log line). Watch-list reminders are unaffected.
