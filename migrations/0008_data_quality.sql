-- Phase 3 data quality: ABS language on owned books, collapse links on
-- known releases, and author watches keyed by a normalized identity.
--
-- author_key is filled with the raw display name here on purpose. The Rust
-- normalizer (`authors::normalize_author_key`) is not reimplemented in SQL;
-- `db::init` rewrites keys after migrations so "J.K. Rowling" / "JK Rowling"
-- share one row.

ALTER TABLE owned_books ADD COLUMN language TEXT;

-- NULL on the primary row for a Hardcover book within a series. Variants
-- (translations, alternate editions, box sets) point at the primary's
-- source_book_id so list pages can hide them while series detail expands them.
ALTER TABLE known_releases ADD COLUMN primary_source_book_id TEXT;
-- translation | edition | box_set when this row is collapsed under a primary.
ALTER TABLE known_releases ADD COLUMN collapse_reason TEXT;

-- Rebuild author_watches: keep the original display string; provisional
-- author_key is that same string until the post-migrate Rust rewrite.
CREATE TABLE author_watches_new (
  author_key TEXT PRIMARY KEY,
  display_name TEXT NOT NULL,
  created_at TEXT NOT NULL
);

INSERT INTO author_watches_new (author_key, display_name, created_at)
SELECT author, author, created_at FROM author_watches;

DROP TABLE author_watches;
ALTER TABLE author_watches_new RENAME TO author_watches;
