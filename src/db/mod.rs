//! Database pool initialization and migrations.
//!
//! `queries.rs` holds all typed query fns; `models.rs` mirrors the schema.

pub mod models;
pub mod queries;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use thiserror::Error;

/// Errors produced while opening the database or running migrations.
#[derive(Debug, Error)]
pub enum DbError {
    /// Failed to open/connect to the sqlite file (or in-memory db).
    #[error("could not open database at {path}: {source}")]
    Connect {
        path: String,
        #[source]
        source: sqlx::Error,
    },
    /// A migration failed to apply.
    #[error("migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// Post-migrate rewrite of author_watches keys failed.
    #[error("author watch key rewrite failed: {0}")]
    AuthorWatchRewrite(#[from] queries::QueryError),
}

/// Opens a sqlite pool for `path` (creating the file if it doesn't exist) and
/// applies all pending migrations. Pass `":memory:"` for an ephemeral,
/// process-local database (used by tests); a single connection is kept alive
/// in that case since each new sqlite in-memory connection is otherwise a
/// separate, empty database.
pub async fn init(path: &str) -> Result<SqlitePool, DbError> {
    let is_memory = path == ":memory:";

    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(if is_memory { 1 } else { 5 })
        .connect_with(options)
        .await
        .map_err(|source| DbError::Connect {
            path: path.to_string(),
            source,
        })?;

    sqlx::migrate!("./migrations").run(&pool).await?;
    // Migration 0008 copies raw author display names into author_watches;
    // recompute keys with the Rust normalizer so punctuation variants merge.
    queries::rewrite_author_watch_keys(&pool).await?;

    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sqlx::sqlite::SqliteConnectOptions;

    #[tokio::test]
    async fn migrations_apply_cleanly_in_memory() {
        let pool = init(":memory:").await.expect("init in-memory db");

        let tables: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .fetch_all(&pool)
                .await
                .expect("list tables");
        let names: Vec<_> = tables.into_iter().map(|(n,)| n).collect();

        assert!(names.contains(&"series".to_string()));
        assert!(names.contains(&"owned_books".to_string()));
        assert!(names.contains(&"known_releases".to_string()));
        assert!(names.contains(&"series_overrides".to_string()));
        assert!(names.contains(&"check_runs".to_string()));
        assert!(names.contains(&"author_watches".to_string()));
    }

    #[tokio::test]
    async fn migrations_apply_cleanly_against_tempfile() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("test.db");

        let pool = init(path.to_str().expect("utf8 path"))
            .await
            .expect("init file-backed db");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM series")
            .fetch_one(&pool)
            .await
            .expect("query series table");
        assert_eq!(count.0, 0);

        pool.close().await;
        assert!(path.exists());
    }

    /// Upgrade path: a watch stored under the pre-0008 schema as
    /// "J.K. Rowling" must still resolve after 0008 + the Rust key rewrite
    /// when looked up as "JK Rowling" / "J. K. Rowling".
    #[tokio::test]
    async fn author_watch_survives_upgrade_with_rust_key_rewrite() {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("open pre-upgrade db");

        // Apply migrations 0001–0007 by hand so author_watches still uses the
        // old `author` column, then seed a pre-normalization watch.
        for name in [
            "0001_init.sql",
            "0002_owned_books_author.sql",
            "0003_watches.sql",
            "0004_series_slug.sql",
            "0005_watch_offset.sql",
            "0006_series_archived.sql",
            "0007_author_watches.sql",
        ] {
            apply_migration_file(&pool, name).await;
        }

        sqlx::query("INSERT INTO author_watches (author, created_at) VALUES (?, ?)")
            .bind("J.K. Rowling")
            .bind(Utc::now())
            .execute(&pool)
            .await
            .expect("seed pre-normalization watch");

        // 0008 copies raw display names; rewrite applies normalize_author_key.
        apply_migration_file(&pool, "0008_data_quality.sql").await;
        queries::rewrite_author_watch_keys(&pool)
            .await
            .expect("rewrite keys");

        let keys = queries::watched_author_keys(&pool)
            .await
            .expect("watched keys");
        assert_eq!(
            keys.len(),
            1,
            "expected a single merged watch key: {keys:?}"
        );
        assert!(
            keys.contains("jk rowling"),
            "expected normalize_author_key output, got {keys:?}"
        );

        for variant in ["JK Rowling", "J. K. Rowling", "J.K. Rowling"] {
            let key = crate::authors::normalize_author_key(variant);
            assert!(
                keys.contains(&key),
                "{variant} should resolve to watched key {key}"
            );
        }

        let (display,): (String,) =
            sqlx::query_as("SELECT display_name FROM author_watches WHERE author_key = ?")
                .bind("jk rowling")
                .fetch_one(&pool)
                .await
                .expect("display name");
        assert_eq!(display, "J.K. Rowling");
    }

    #[tokio::test]
    async fn rewrite_merges_broken_sql_keys_from_display_names() {
        let pool = init(":memory:").await.expect("init");
        // Simulate rows left by the incorrect period→space SQL normalizer.
        sqlx::query("DELETE FROM author_watches")
            .execute(&pool)
            .await
            .expect("clear");
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO author_watches (author_key, display_name, created_at) VALUES (?, ?, ?)",
        )
        .bind("j k rowling")
        .bind("J.K. Rowling")
        .bind(now)
        .execute(&pool)
        .await
        .expect("broken key");
        sqlx::query(
            "INSERT INTO author_watches (author_key, display_name, created_at) VALUES (?, ?, ?)",
        )
        .bind("jk rowling")
        .bind("JK Rowling")
        .bind(now)
        .execute(&pool)
        .await
        .expect("partial key");

        queries::rewrite_author_watch_keys(&pool)
            .await
            .expect("rewrite");

        let keys = queries::watched_author_keys(&pool).await.expect("keys");
        assert_eq!(keys, std::collections::HashSet::from(["jk rowling".into()]));
        let (display,): (String,) =
            sqlx::query_as("SELECT display_name FROM author_watches WHERE author_key = ?")
                .bind("jk rowling")
                .fetch_one(&pool)
                .await
                .expect("display");
        // Longer spelling wins.
        assert_eq!(display, "J.K. Rowling");
    }

    async fn apply_migration_file(pool: &SqlitePool, name: &str) {
        let sql = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("migrations")
                .join(name),
        )
        .unwrap_or_else(|error| panic!("read {name}: {error}"));
        // Strip line comments, then run each statement. Migration files are
        // simple enough that splitting on ';' is reliable here.
        let without_comments: String = sql
            .lines()
            .map(|line| line.split("--").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        for statement in without_comments.split(';') {
            let statement = statement.trim();
            if statement.is_empty() {
                continue;
            }
            sqlx::query(statement)
                .execute(pool)
                .await
                .unwrap_or_else(|error| panic!("apply {name}: {error}\n{statement}"));
        }
    }
}
