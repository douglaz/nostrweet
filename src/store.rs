//! SQLite outbox: every ingested post stays here until it has been published.

use crate::model::{AuthorProfile, CanonicalPost};
use anyhow::{Context, Result, bail};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use std::path::Path;
use std::time::Duration;

const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = "
CREATE TABLE accounts (
    handle               TEXT PRIMARY KEY,
    last_post_id         TEXT,
    last_post_ts         INTEGER,
    last_poll_at         INTEGER,
    last_profile_hash    TEXT,
    last_profile_sync_at INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    next_poll_at         INTEGER NOT NULL DEFAULT 0,
    author_id            TEXT,
    last_relay_list_hash TEXT,
    -- A fetched or imported profile that no relay has accepted yet.
    pending_profile_json     TEXT,
    pending_profile_retry_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE posts (
    post_id        TEXT PRIMARY KEY,
    handle         TEXT NOT NULL REFERENCES accounts(handle),
    source         TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    canonical_json TEXT NOT NULL,
    raw_json       TEXT NOT NULL,
    -- 'skipped' is never set by nostrweet: it lets an operator park a post by hand.
    status         TEXT NOT NULL DEFAULT 'pending'
                   CHECK (status IN ('pending', 'published', 'failed', 'skipped')),
    attempts       INTEGER NOT NULL DEFAULT 0,
    next_retry_at  INTEGER NOT NULL DEFAULT 0,
    last_error     TEXT,
    nostr_event_id TEXT,
    fetched_at     INTEGER NOT NULL,
    published_at   INTEGER
);
CREATE INDEX posts_queue ON posts (status, next_retry_at, created_at);
CREATE INDEX posts_handle ON posts (handle);
CREATE TABLE media_cache (
    source_url  TEXT PRIMARY KEY,
    sha256      TEXT NOT NULL,
    mime_type   TEXT,
    size_bytes  INTEGER NOT NULL,
    blossom_url TEXT NOT NULL,
    uploaded_at INTEGER NOT NULL
);
CREATE INDEX media_cache_sha256 ON media_cache (sha256);
";

const MIGRATE_1_TO_2: &str = "
ALTER TABLE accounts ADD COLUMN author_id TEXT;
ALTER TABLE accounts ADD COLUMN last_relay_list_hash TEXT;
ALTER TABLE accounts ADD COLUMN pending_profile_json TEXT;
ALTER TABLE accounts ADD COLUMN pending_profile_retry_at INTEGER NOT NULL DEFAULT 0;
";

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub last_post_id: Option<String>,
    pub last_post_ts: Option<i64>,
    pub last_profile_hash: Option<String>,
    pub last_profile_sync_at: Option<i64>,
    pub next_poll_at: i64,
    pub author_id: Option<String>,
    pub last_relay_list_hash: Option<String>,
    pub pending_profile_json: Option<String>,
}

/// A post waiting to be published. The JSON is decoded by the publisher, so one unreadable
/// row fails on its own instead of blocking the whole queue.
#[derive(Debug, Clone)]
pub struct QueuedPost {
    pub post_id: String,
    pub handle: String,
    pub canonical_json: String,
    pub attempts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedMedia {
    pub sha256: String,
    pub mime_type: Option<String>,
    pub size_bytes: i64,
    pub blossom_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountStatus {
    pub handle: String,
    pub last_post_id: Option<String>,
    pub last_post_ts: Option<i64>,
    pub last_poll_at: Option<i64>,
    pub consecutive_failures: i64,
    pub pending: i64,
    pub published: i64,
    pub failed: i64,
    pub last_error: Option<String>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open database {path}", path = path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("Failed to enable WAL mode")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory().context("Failed to open in-memory database")?)
    }

    /// In-memory copy of the database at `path` (empty if there is none), for dry runs.
    pub fn snapshot(path: &Path) -> Result<Self> {
        let mut conn = Connection::open_in_memory().context("Failed to open in-memory database")?;
        if path.exists() {
            let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| {
                    format!("Failed to open database {path}", path = path.display())
                })?;
            Backup::new(&source, &mut conn)
                .and_then(|backup| backup.run_to_completion(1000, Duration::ZERO, None))
                .context("Failed to copy the database")?;
        }
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))
            .context("Failed to set the busy timeout")?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .context("Failed to enable foreign keys")?;
        // An immediate transaction, so two processes cannot both create or migrate the schema.
        conn.execute_batch("BEGIN IMMEDIATE")
            .context("Failed to lock the database")?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .context("Failed to read the schema version")?;
        let changes = match version {
            0 => SCHEMA,
            1 => MIGRATE_1_TO_2,
            SCHEMA_VERSION => "",
            _ => bail!("Database schema version {version} is not supported by this build"),
        };
        conn.execute_batch(&format!(
            "{changes} PRAGMA user_version = {SCHEMA_VERSION};"
        ))
        .with_context(|| format!("Failed to update the schema from version {version}"))?;
        conn.execute_batch("COMMIT")
            .context("Failed to commit the schema")?;
        Ok(Self { conn })
    }

    pub fn account(&self, handle: &str) -> Result<Account> {
        self.conn
            .query_row(
                "SELECT last_post_id, last_post_ts, last_profile_hash, last_profile_sync_at,
                        next_poll_at, author_id, last_relay_list_hash,
                        pending_profile_json
                 FROM accounts WHERE handle = ?1",
                [handle],
                |row| {
                    Ok(Account {
                        last_post_id: row.get(0)?,
                        last_post_ts: row.get(1)?,
                        last_profile_hash: row.get(2)?,
                        last_profile_sync_at: row.get(3)?,
                        next_poll_at: row.get(4)?,
                        author_id: row.get(5)?,
                        last_relay_list_hash: row.get(6)?,
                        pending_profile_json: row.get(7)?,
                    })
                },
            )
            .optional()
            .map(Option::unwrap_or_default)
            .with_context(|| format!("Failed to load account @{handle}"))
    }

    fn ensure_account(&self, handle: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO accounts (handle) VALUES (?1)",
                [handle],
            )
            .with_context(|| format!("Failed to create account @{handle}"))?;
        Ok(())
    }

    /// Queue a post unless it is already known, and remember the id of its author.
    /// Returns whether it was new.
    pub fn upsert_post(&self, post: &CanonicalPost, now: i64) -> Result<bool> {
        let id = &post.id;
        self.ensure_account(&post.author_handle)?;
        if let Some(author_id) = &post.author_id {
            self.conn
                .execute(
                    "UPDATE accounts SET author_id = ?2 WHERE handle = ?1 AND author_id IS NOT ?2",
                    params![post.author_handle, author_id],
                )
                .with_context(|| format!("Failed to store the author id of post {id}"))?;
        }
        let canonical = serde_json::to_string(post)
            .with_context(|| format!("Failed to serialize post {id}"))?;
        let inserted = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO posts
                     (post_id, handle, source, created_at, canonical_json, raw_json, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    post.author_handle,
                    post.source,
                    post.created_at,
                    canonical,
                    post.raw_json.to_string(),
                    now
                ],
            )
            .with_context(|| format!("Failed to store post {id}"))?;
        Ok(inserted > 0)
    }

    /// Store one successful poll: its posts and the moved cursor, atomically.
    /// The cursor only moves forward. Returns how many posts were new.
    pub fn record_poll(
        &self,
        handle: &str,
        posts: &[CanonicalPost],
        now: i64,
        next_poll_at: i64,
    ) -> Result<usize> {
        let tx = self
            .conn
            .unchecked_transaction()
            .context("Failed to start a transaction")?;
        self.ensure_account(handle)?;
        let mut inserted = 0;
        for post in posts {
            inserted += usize::from(self.upsert_post(post, now)?);
        }
        if let Some(newest) = posts.iter().max_by_key(|post| post.created_at) {
            tx.execute(
                "UPDATE accounts SET last_post_id = ?2, last_post_ts = ?3
                 WHERE handle = ?1 AND (last_post_ts IS NULL OR last_post_ts < ?3)",
                params![handle, newest.id, newest.created_at],
            )
            .with_context(|| format!("Failed to move the cursor of @{handle}"))?;
        }
        tx.execute(
            "UPDATE accounts
             SET last_poll_at = ?2, next_poll_at = ?3, consecutive_failures = 0
             WHERE handle = ?1",
            params![handle, now, next_poll_at],
        )
        .with_context(|| format!("Failed to record the poll of @{handle}"))?;
        tx.commit()
            .with_context(|| format!("Failed to commit the poll of @{handle}"))?;
        Ok(inserted)
    }

    pub fn record_poll_failure(&self, handle: &str, now: i64) -> Result<()> {
        self.ensure_account(handle)?;
        self.conn
            .execute(
                "UPDATE accounts
                 SET last_poll_at = ?2,
                     next_poll_at = ?2 + MIN(3600, 60 << MIN(consecutive_failures, 6)),
                     consecutive_failures = consecutive_failures + 1
                 WHERE handle = ?1",
                params![handle, now],
            )
            .with_context(|| format!("Failed to record the failed poll of @{handle}"))?;
        Ok(())
    }

    pub fn record_profile_sync(&self, handle: &str, hash: &str, now: i64) -> Result<()> {
        self.ensure_account(handle)?;
        self.conn
            .execute(
                "UPDATE accounts SET last_profile_hash = ?2, last_profile_sync_at = ?3
                 WHERE handle = ?1",
                params![handle, hash, now],
            )
            .with_context(|| format!("Failed to record the profile sync of @{handle}"))?;
        Ok(())
    }

    pub fn record_relay_list(&self, handle: &str, hash: &str) -> Result<()> {
        self.ensure_account(handle)?;
        self.conn
            .execute(
                "UPDATE accounts SET last_relay_list_hash = ?2 WHERE handle = ?1",
                params![handle, hash],
            )
            .with_context(|| format!("Failed to record the relay list of @{handle}"))?;
        Ok(())
    }

    /// Set when the last profile sync counts as done, without recording a published profile.
    pub fn backdate_profile_sync(&self, handle: &str, synced_at: i64) -> Result<()> {
        self.ensure_account(handle)?;
        self.conn
            .execute(
                "UPDATE accounts SET last_profile_sync_at = ?2 WHERE handle = ?1",
                params![handle, synced_at],
            )
            .with_context(|| format!("Failed to delay the profile sync of @{handle}"))?;
        Ok(())
    }

    /// Queue a profile for the next publish run, in place of an older one.
    pub fn save_pending_profile(&self, profile: &AuthorProfile) -> Result<()> {
        let handle = &profile.handle;
        self.ensure_account(handle)?;
        let json = serde_json::to_string(profile)
            .with_context(|| format!("Failed to serialize the profile of @{handle}"))?;
        self.conn
            .execute(
                "UPDATE accounts SET pending_profile_json = ?2, pending_profile_retry_at = 0
                 WHERE handle = ?1",
                params![handle, json],
            )
            .with_context(|| format!("Failed to queue the profile of @{handle}"))?;
        Ok(())
    }

    /// Handles of the accounts whose queued profile is due, those that waited longest first.
    pub fn pending_profiles(&self, now: i64) -> Result<Vec<String>> {
        self.query(
            "SELECT handle FROM accounts
             WHERE pending_profile_json IS NOT NULL AND pending_profile_retry_at <= ?1
             ORDER BY pending_profile_retry_at, handle",
            [now],
            |row| row.get(0),
        )
        .context("Failed to load pending profiles")
    }

    pub fn delay_pending_profile(&self, handle: &str, retry_at: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE accounts SET pending_profile_retry_at = ?2 WHERE handle = ?1",
                params![handle, retry_at],
            )
            .with_context(|| format!("Failed to delay the queued profile of @{handle}"))?;
        Ok(())
    }

    /// Take a published profile off the queue, unless another one has replaced it meanwhile.
    pub fn clear_pending_profile(&self, handle: &str, json: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE accounts SET pending_profile_json = NULL
                 WHERE handle = ?1 AND pending_profile_json = ?2",
                params![handle, json],
            )
            .with_context(|| format!("Failed to clear the queued profile of @{handle}"))?;
        Ok(())
    }

    /// Unpublished posts that are due: first the retries, those that waited longest in front so
    /// that all get their turn, then the new posts, oldest first.
    pub fn pending_posts(&self, now: i64) -> Result<Vec<QueuedPost>> {
        self.query(
            "SELECT post_id, handle, canonical_json, attempts FROM posts
             WHERE status IN ('pending', 'failed') AND next_retry_at <= ?1
             ORDER BY attempts = 0, next_retry_at, created_at, post_id",
            [now],
            |row| {
                Ok(QueuedPost {
                    post_id: row.get(0)?,
                    handle: row.get(1)?,
                    canonical_json: row.get(2)?,
                    attempts: row.get(3)?,
                })
            },
        )
        .context("Failed to load pending posts")
    }

    pub fn mark_published(&self, post_id: &str, event_id: &str, now: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE posts
                 SET status = 'published', nostr_event_id = ?2, published_at = ?3, last_error = NULL
                 WHERE post_id = ?1",
                params![post_id, event_id, now],
            )
            .with_context(|| format!("Failed to mark post {post_id} as published"))?;
        Ok(())
    }

    /// Record a failed attempt and schedule the retry: 60s, 120s, ... capped at one hour.
    pub fn mark_failed(&self, post_id: &str, error: &str, now: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE posts
                 SET status = 'failed', last_error = ?2,
                     next_retry_at = ?3 + MIN(3600, 60 << MIN(attempts, 6)),
                     attempts = attempts + 1
                 WHERE post_id = ?1",
                params![post_id, error, now],
            )
            .with_context(|| format!("Failed to mark post {post_id} as failed"))?;
        Ok(())
    }

    /// Make every failed post due immediately. Returns how many there were.
    pub fn retry_failed(&self) -> Result<usize> {
        self.conn
            .execute(
                "UPDATE posts SET next_retry_at = 0 WHERE status = 'failed'",
                [],
            )
            .context("Failed to reset failed posts")
    }

    /// Cached upload of this exact source URL.
    pub fn media_by_url(&self, source_url: &str) -> Result<Option<CachedMedia>> {
        self.cached_media("source_url", source_url)
    }

    /// Cached upload of the same bytes under any source URL.
    pub fn media_by_sha256(&self, sha256: &str) -> Result<Option<CachedMedia>> {
        self.cached_media("sha256", sha256)
    }

    fn cached_media(&self, column: &str, value: &str) -> Result<Option<CachedMedia>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT sha256, mime_type, size_bytes, blossom_url FROM media_cache
                     WHERE {column} = ?1 LIMIT 1"
                ),
                [value],
                |row| {
                    Ok(CachedMedia {
                        sha256: row.get(0)?,
                        mime_type: row.get(1)?,
                        size_bytes: row.get(2)?,
                        blossom_url: row.get(3)?,
                    })
                },
            )
            .optional()
            .with_context(|| format!("Failed to look up cached media {value}"))
    }

    pub fn cache_media(&self, source_url: &str, media: &CachedMedia, now: i64) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO media_cache
                     (source_url, sha256, mime_type, size_bytes, blossom_url, uploaded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    source_url,
                    media.sha256,
                    media.mime_type,
                    media.size_bytes,
                    media.blossom_url,
                    now
                ],
            )
            .with_context(|| format!("Failed to cache media {source_url}"))?;
        Ok(())
    }

    pub fn status_summary(&self) -> Result<Vec<AccountStatus>> {
        self.query(
            "SELECT a.handle, a.last_post_id, a.last_post_ts, a.last_poll_at,
                    a.consecutive_failures,
                    COUNT(*) FILTER (WHERE p.status = 'pending'),
                    COUNT(*) FILTER (WHERE p.status = 'published'),
                    COUNT(*) FILTER (WHERE p.status = 'failed'),
                    (SELECT last_error FROM posts
                     WHERE handle = a.handle AND status = 'failed'
                     ORDER BY next_retry_at DESC LIMIT 1)
             FROM accounts a LEFT JOIN posts p ON p.handle = a.handle
             GROUP BY a.handle ORDER BY a.handle",
            [],
            |row| {
                Ok(AccountStatus {
                    handle: row.get(0)?,
                    last_post_id: row.get(1)?,
                    last_post_ts: row.get(2)?,
                    last_poll_at: row.get(3)?,
                    consecutive_failures: row.get(4)?,
                    pending: row.get(5)?,
                    published: row.get(6)?,
                    failed: row.get(7)?,
                    last_error: row.get(8)?,
                })
            },
        )
        .context("Failed to load the status summary")
    }

    fn query<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<Vec<T>> {
        self.conn.prepare(sql)?.query_map(params, map)?.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn post(id: &str, created_at: i64) -> Result<CanonicalPost> {
        Ok(serde_json::from_value(json!({
            "id": id, "source": "test", "author_handle": "nasa", "created_at": created_at,
            "url": "https://x.com/nasa/status/1",
        }))?)
    }

    fn pending_ids(store: &Store, now: i64) -> Result<Vec<String>> {
        let posts = store.pending_posts(now)?;
        Ok(posts.into_iter().map(|post| post.post_id).collect())
    }

    #[test]
    fn known_posts_are_never_queued_again() -> Result<()> {
        let store = Store::open_in_memory()?;
        assert!(store.upsert_post(&post("2", 200)?, 0)?);
        assert!(store.upsert_post(&post("1", 100)?, 0)?);
        assert_eq!(pending_ids(&store, 0)?, ["1", "2"], "oldest first");

        store.mark_published("1", "event", 0)?;
        assert!(!store.upsert_post(&post("1", 100)?, 0)?);
        assert_eq!(pending_ids(&store, 0)?, ["2"]);
        Ok(())
    }

    #[test]
    fn failed_posts_back_off_up_to_an_hour_and_stay_queued() -> Result<()> {
        let store = Store::open_in_memory()?;
        store.upsert_post(&post("1", 100)?, 0)?;
        let mut now = 0;
        for delay in [60, 120, 240, 480, 960, 1920, 3600, 3600, 3600] {
            store.mark_failed("1", "boom", now)?;
            assert!(pending_ids(&store, now + delay - 1)?.is_empty(), "{delay}");
            assert_eq!(pending_ids(&store, now + delay)?, ["1"], "{delay}");
            now += delay;
        }
        store.mark_failed("1", "boom", now)?;
        assert_eq!(store.retry_failed()?, 1);
        assert_eq!(pending_ids(&store, now)?, ["1"]);
        Ok(())
    }

    #[test]
    fn cursor_and_status() -> Result<()> {
        let store = Store::open_in_memory()?;
        store.record_poll("nasa", &[post("2", 200)?, post("1", 100)?], 1000, 1900)?;
        // A late page of older posts must not move the cursor back.
        store.record_poll("nasa", &[post("0", 50)?], 2000, 2900)?;
        assert_eq!(store.account("nasa")?.last_post_ts, Some(200));

        store.record_poll_failure("nasa", 3000)?;
        store.record_poll_failure("nasa", 3060)?;
        assert_eq!(store.account("nasa")?.next_poll_at, 3180);

        store.mark_published("0", "event", 0)?;
        store.mark_failed("1", "boom", 0)?;
        let expected = AccountStatus {
            handle: "nasa".to_owned(),
            last_post_id: Some("2".to_owned()),
            last_post_ts: Some(200),
            last_poll_at: Some(3060),
            consecutive_failures: 2,
            pending: 1,
            published: 1,
            failed: 1,
            last_error: Some("boom".to_owned()),
        };
        assert_eq!(store.status_summary()?, [expected]);
        Ok(())
    }

    #[test]
    fn migrates_version_1_without_losing_anything() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        let old = Connection::open(&path)?;
        old.execute_batch(include_str!("../tests/fixtures/schema-v1.sql"))?;
        old.execute_batch(
            "INSERT INTO accounts VALUES ('nasa', '2', 200, 1000, 'hash', 900, 3, 1900);
             INSERT INTO posts (post_id, handle, source, created_at, canonical_json, raw_json,
                                status, attempts, next_retry_at, last_error, fetched_at)
             VALUES ('1', 'nasa', 'test', 100, '{\"id\":\"1\"}', 'null',
                     'failed', 2, 50, 'boom', 10),
                    ('2', 'nasa', 'test', 200, '{}', 'null', 'published', 0, 0, NULL, 10);
             INSERT INTO media_cache VALUES ('https://a.example/a', 'ab', NULL, 1, 'https://b', 5);",
        )?;
        drop(old);

        // A dry run reads a copy, which must be migrated as well.
        assert_eq!(pending_ids(&Store::snapshot(&path)?, 50)?, ["1"]);
        // Opening twice: the migration must not run again.
        for _ in 0..2 {
            let store = Store::open(&path)?;
            let expected = Account {
                last_post_id: Some("2".to_owned()),
                last_post_ts: Some(200),
                last_profile_hash: Some("hash".to_owned()),
                last_profile_sync_at: Some(900),
                next_poll_at: 1900,
                author_id: None,
                last_relay_list_hash: None,
                pending_profile_json: None,
            };
            assert_eq!(store.account("nasa")?, expected);
            let queued = store.pending_posts(50)?;
            assert_eq!((queued.len(), queued[0].attempts), (1, 2));
            assert_eq!(queued[0].canonical_json, r#"{"id":"1"}"#);
            let status = &store.status_summary()?[0];
            assert_eq!((status.published, status.failed), (1, 1));
            assert_eq!(status.last_error.as_deref(), Some("boom"));
            assert!(store.media_by_url("https://a.example/a")?.is_some());
        }

        // The migrated database works like a new one.
        let store = Store::open(&path)?;
        let mut known = post("2", 200)?;
        known.author_id = Some("900000001".to_owned());
        assert!(!store.upsert_post(&known, 0)?);
        store.upsert_post(&post("3", 300)?, 0)?;
        let author_id = store.account("nasa")?.author_id;
        assert_eq!(author_id.as_deref(), Some("900000001"), "kept by post 3");
        store.save_pending_profile(&AuthorProfile {
            handle: "nasa".to_owned(),
            ..Default::default()
        })?;
        assert_eq!(store.pending_profiles(0)?, ["nasa"]);
        Ok(())
    }

    #[test]
    fn reopening_keeps_the_queue_and_a_snapshot_never_writes_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.db");
        Store::open(&path)?.upsert_post(&post("1", 100)?, 0)?;

        let snapshot = Store::snapshot(&path)?;
        snapshot.mark_published("1", "event", 0)?;
        assert!(pending_ids(&snapshot, 0)?.is_empty());
        assert_eq!(pending_ids(&Store::open(&path)?, 0)?, ["1"]);
        Ok(())
    }
}
