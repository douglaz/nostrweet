CREATE TABLE accounts (
    handle               TEXT PRIMARY KEY,
    last_post_id         TEXT,
    last_post_ts         INTEGER,
    last_poll_at         INTEGER,
    last_profile_hash    TEXT,
    last_profile_sync_at INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    next_poll_at         INTEGER NOT NULL DEFAULT 0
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
PRAGMA user_version = 1;
