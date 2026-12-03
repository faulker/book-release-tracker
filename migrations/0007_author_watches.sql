-- Authors the user asked to flag. Names match the trimmed author strings
-- stored on owned books (case-insensitive). A star on Upcoming and New
-- means one of that series' owned-book authors is in this table.
CREATE TABLE author_watches (
  author TEXT PRIMARY KEY COLLATE NOCASE,
  created_at TEXT NOT NULL
);
