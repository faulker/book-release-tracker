-- Phase 4: persistent dismiss on New releases. Once set, upserts leave this
-- stamp alone so a dismissed book does not reappear after the next check.
ALTER TABLE known_releases ADD COLUMN dismissed_at TEXT;
