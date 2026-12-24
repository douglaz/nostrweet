//! The engine: ingest posts into the outbox, then publish what is queued.

use crate::config::Config;
use crate::format::{KnownAccounts, Note, PublishedMedia, format_note, format_profile};
use crate::keys::Mnemonic;
use crate::media::MediaUploader;
use crate::model::{AuthorProfile, CanonicalPost, MediaItem, TimelineQuery};
use crate::nostr::NostrPublisher;
use crate::source::PostSource;
use crate::source::fxtwitter::FxTwitterClient;
use crate::store::{Account, QueuedPost, Store};
use anyhow::{Context, Result};
use jiff::Timestamp;
use nostr_sdk::prelude::Keys;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

/// Most posts requested at once when catching up with a timeline.
const MAX_CATCH_UP: usize = 1000;
const PROFILE_MAX_AGE_SECS: i64 = 24 * 3600;
const PROFILE_RETRY_SECS: i64 = 3600;
/// Stop a publish run after this many first attempts fail in a row: the relays are probably
/// down, and the remaining posts keep their place in the queue. Retries do not count, so a few
/// posts that can never be published do not block the ones behind them.
const MAX_FAILED_FIRST_ATTEMPTS: usize = 3;
/// Leave the other retries for a later run after this many failed, but still try new posts.
const MAX_FAILED_RETRIES: usize = 10;
/// Leave the other queued profiles for a later run after this many failed: posts come after them.
const MAX_FAILED_PROFILES: usize = 3;
/// Stop a publish run after this many failures of any kind: each can take many seconds, and the
/// daemon has to get back to polling.
const MAX_FAILURES: usize = 20;
const DAEMON_TICK: Duration = Duration::from_secs(15);

/// Everything needed to turn a queued post into a published note.
pub struct Outbox {
    publisher: Box<dyn NostrPublisher>,
    media: MediaUploader,
    /// Where to look for profiles that the source does not have.
    profiles: Option<FxTwitterClient>,
    mnemonic: Mnemonic,
    known: KnownAccounts,
    relays: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PublishReport {
    pub published: usize,
    pub failed: usize,
}

/// Time since a given start. Failures are recorded with the time they happened: a slow one would
/// otherwise use up its own backoff.
struct Clock {
    start: i64,
    started: Instant,
}

impl Clock {
    fn start(now: i64) -> Self {
        Self {
            start: now,
            started: Instant::now(),
        }
    }

    fn now(&self) -> i64 {
        self.start + i64::try_from(self.started.elapsed().as_secs()).unwrap_or(0)
    }
}

impl Outbox {
    pub fn new(
        config: &Config,
        publisher: Box<dyn NostrPublisher>,
        media: MediaUploader,
    ) -> Result<Self> {
        let mnemonic = config.mnemonic()?;
        let profiles = config.fxtwitter.enabled.then(|| config.fxtwitter_client());
        Ok(Self {
            publisher,
            media,
            profiles: profiles.transpose()?,
            known: known_accounts(config, &mnemonic)?,
            mnemonic,
            relays: config.relays.clone(),
        })
    }

    /// Publish the queued profiles, then every due post until none is left, `stop` turns true or
    /// publishing keeps failing. The report counts posts only.
    pub async fn publish_pending(
        &self,
        store: &Store,
        now: i64,
        stop: &watch::Receiver<bool>,
    ) -> Result<PublishReport> {
        let clock = Clock::start(now);
        self.publish_pending_profiles(store, now, &clock, stop)
            .await?;
        let mut report = PublishReport::default();
        let mut failed_first_attempts = 0;
        let mut failed_retries = 0;
        for queued in store.pending_posts(now)? {
            if *stop.borrow() {
                break;
            }
            let is_retry = queued.attempts > 0;
            if is_retry && failed_retries >= MAX_FAILED_RETRIES {
                continue;
            }
            let post_id = &queued.post_id;
            match self.publish_post(store, &queued, now).await {
                Ok(event_id) => {
                    store.mark_published(post_id, &event_id, clock.now())?;
                    info!("Published post {post_id} as {event_id}");
                    report.published += 1;
                    failed_first_attempts = 0;
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    warn!("Failed to publish post {post_id}, will retry: {error}");
                    store.mark_failed(post_id, &error, clock.now())?;
                    report.failed += 1;
                    if is_retry {
                        failed_retries += 1;
                    } else {
                        failed_first_attempts += 1;
                    }
                    if failed_first_attempts >= MAX_FAILED_FIRST_ATTEMPTS
                        || report.failed >= MAX_FAILURES
                    {
                        warn!("Publishing keeps failing; leaving the rest queued");
                        break;
                    }
                }
            }
        }
        Ok(report)
    }

    /// A profile that cannot be published stays queued and never holds up the posts.
    async fn publish_pending_profiles(
        &self,
        store: &Store,
        now: i64,
        clock: &Clock,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        let mut failed = 0;
        for handle in store.pending_profiles(now)? {
            if *stop.borrow() || failed >= MAX_FAILED_PROFILES {
                break;
            }
            let result = async {
                match queued_profile(&store.account(&handle)?)? {
                    Some(profile) => self.sync_profile(store, &profile, now).await,
                    None => Ok(()),
                }
            }
            .await;
            if let Err(error) = result {
                warn!("Failed to publish the queued profile of @{handle}, will retry: {error:#}");
                store.delay_pending_profile(&handle, clock.now() + PROFILE_RETRY_SECS)?;
                failed += 1;
            }
        }
        Ok(())
    }

    async fn publish_post(&self, store: &Store, queued: &QueuedPost, now: i64) -> Result<String> {
        let post: CanonicalPost =
            serde_json::from_str(&queued.canonical_json).context("Stored post is unreadable")?;
        let keys = self.mnemonic.derive_keys(&queued.handle)?;
        // A previous run may have been killed after a relay took the note but before that
        // was recorded.
        let existing = self
            .publisher
            .find_note_by_source_url(&keys.public_key(), &post.url)
            .await?;
        if let Some(event_id) = existing {
            debug!("Post {id} is already on a relay", id = post.id);
            return Ok(event_id.to_hex());
        }
        let media = self.publish_media(store, &keys, &post.media, now).await?;
        let quoted_media = self
            .publish_media(store, &keys, post.quoted_media(), now)
            .await?;
        let note = format_note(&post, &media, &quoted_media, &self.known);
        let event_id = self.publisher.publish_note(&keys, &note).await?;
        Ok(event_id.to_hex())
    }

    async fn publish_media(
        &self,
        store: &Store,
        keys: &Keys,
        items: &[MediaItem],
        now: i64,
    ) -> Result<Vec<PublishedMedia>> {
        let mut media = Vec::with_capacity(items.len());
        for item in items {
            media.push(self.media.publish(store, keys, item, now).await?);
        }
        Ok(media)
    }

    /// Publish the relay list if it changed, or regardless when `resend` is set.
    async fn sync_relay_list(&self, store: &Store, handle: &str, resend: bool) -> Result<()> {
        let relays = &self.relays;
        let hash = hex::encode(Sha256::digest(format!("{relays:?}")));
        if !resend && store.account(handle)?.last_relay_list_hash.as_ref() == Some(&hash) {
            return Ok(());
        }
        let keys = self.mnemonic.derive_keys(handle)?;
        self.publisher
            .publish_relay_list(&keys, relays)
            .await
            .with_context(|| format!("Failed to publish the relay list of @{handle}"))?;
        store.record_relay_list(handle, &hash)?;
        info!("Published the relay list of @{handle}");
        Ok(())
    }

    /// Publish the profile and relay list if they changed or were last sent over a day ago. Once
    /// both are out, nothing is left of a profile that was queued before.
    async fn sync_profile(&self, store: &Store, profile: &AuthorProfile, now: i64) -> Result<()> {
        let handle = &profile.handle;
        let metadata = format_profile(profile);
        let hash = hex::encode(Sha256::digest(&metadata));
        let account = store.account(handle)?;
        let is_unchanged = account.last_profile_hash.as_ref() == Some(&hash);
        let is_due = !is_unchanged || is_stale(account.last_profile_sync_at, now);
        if is_due {
            let keys = self.mnemonic.derive_keys(handle)?;
            self.publisher
                .publish_profile(&keys, &metadata)
                .await
                .with_context(|| format!("Failed to publish the profile of @{handle}"))?;
            store.record_profile_sync(handle, &hash, now)?;
            info!("Published the profile of @{handle}");
        }
        self.sync_relay_list(store, handle, is_due && is_unchanged)
            .await?;
        if let Some(json) = &account.pending_profile_json {
            store.clear_pending_profile(handle, json)?;
        }
        Ok(())
    }

    /// Fetch and publish the profile once a day, or after an hour if that failed: each fetch can
    /// cost money, so a failure must not repeat it on every poll. FxTwitter fills in for a source
    /// without profiles.
    async fn refresh_profile(
        &self,
        store: &Store,
        source: &dyn PostSource,
        handle: &str,
        now: i64,
    ) -> Result<()> {
        // Apart from the profile, which may not be due or not be available.
        if let Err(error) = self.sync_relay_list(store, handle, false).await {
            warn!("{error:#}");
        }
        let account = store.account(handle)?;
        if !is_stale(account.last_profile_sync_at, now) {
            return Ok(());
        }
        let result = async {
            let author_id = account.author_id.as_deref();
            let mut found = source.fetch_profile(handle, author_id).await;
            if let (Ok(None), Some(client), Some(_)) = (&found, &self.profiles, author_id) {
                found = client.fetch_profile(handle, author_id).await;
            }
            if let Ok(Some(profile)) = &found {
                // An older queued profile must not replace this one later.
                if account.pending_profile_json.is_some() {
                    store.save_pending_profile(profile)?;
                }
                return self.sync_profile(store, profile, now).await;
            }
            // Without profile data, publish the queued profile or else the mirror disclaimer once,
            // and never over a fuller profile from an earlier source.
            if account.last_profile_hash.is_none() {
                let profile = queued_profile(&account)?.unwrap_or_else(|| AuthorProfile {
                    handle: handle.to_owned(),
                    ..Default::default()
                });
                self.sync_profile(store, &profile, now).await?;
            }
            found.map(|_| ())
        }
        .await;
        if result.is_err() {
            let synced_at = now - PROFILE_MAX_AGE_SECS + PROFILE_RETRY_SECS;
            store.backdate_profile_sync(handle, synced_at)?;
        }
        result
    }
}

fn queued_profile(account: &Account) -> Result<Option<AuthorProfile>> {
    account
        .pending_profile_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("Queued profile is unreadable")
}

fn is_stale(last_sync_at: Option<i64>, now: i64) -> bool {
    last_sync_at.is_none_or(|at| now - at >= PROFILE_MAX_AGE_SECS)
}

fn known_accounts(config: &Config, mnemonic: &Mnemonic) -> Result<KnownAccounts> {
    config
        .accounts
        .iter()
        .map(|handle| Ok((handle.clone(), mnemonic.derive_keys(handle)?.public_key())))
        .collect()
}

/// Poll one account into the outbox. Returns the number of new posts.
pub async fn ingest_account(
    config: &Config,
    store: &Store,
    source: &dyn PostSource,
    handle: &str,
    now: i64,
) -> Result<usize> {
    let clock = Clock::start(now);
    match fetch_new_posts(config, store, source, handle).await {
        Ok(posts) => {
            let next_poll_at = now + i64::from(config.poll_interval_secs);
            let inserted = store.record_poll(handle, &posts, now, next_poll_at)?;
            let source = source.name();
            info!("Ingested {inserted} new posts of @{handle} from {source}");
            Ok(inserted)
        }
        Err(error) => {
            store.record_poll_failure(handle, clock.now())?;
            Err(error.context(format!("Failed to fetch the timeline of @{handle}")))
        }
    }
}

async fn fetch_new_posts(
    config: &Config,
    store: &Store,
    source: &dyn PostSource,
    handle: &str,
) -> Result<Vec<CanonicalPost>> {
    let account = store.account(handle)?;
    let since = account
        .last_post_ts
        .map(|last| last - i64::from(config.overlap_secs));
    let mut query = TimelineQuery {
        handle: handle.to_owned(),
        author_id: account.author_id,
        since_timestamp: since,
        since_id: account.last_post_id,
        limit: config.max_posts_per_poll,
    };
    loop {
        let timeline = source.fetch_timeline(&query).await?;
        let mut posts = timeline.posts;
        let fetched = posts.len();
        // Never publish somebody else's post under this account's key.
        posts.retain(|post| post.author_handle == handle);
        let foreign = fetched - posts.len();
        if foreign > 0 {
            warn!("Ignoring {foreign} posts by other authors in the timeline of @{handle}");
        }
        let Some(since) = since else {
            return Ok(posts);
        };
        let total = posts.len();
        posts.retain(|post| post.created_at >= since);
        // A page that is full yet does not reach back to `since` has a gap behind it.
        // One older post proves nothing: it can be the pinned one.
        let has_gap = timeline.truncated && total - posts.len() <= 1;
        if !has_gap {
            return Ok(posts);
        }
        let limit = query.limit;
        if limit >= MAX_CATCH_UP {
            warn!("@{handle} has over {limit} posts since the last poll; older ones are missed");
            return Ok(posts);
        }
        query.limit = (limit * 4).min(MAX_CATCH_UP);
        info!("{limit} posts do not reach the last poll of @{handle}; fetching more");
    }
}

/// Poll every configured account once. Returns how many failed.
pub async fn ingest_all(
    config: &Config,
    store: &Store,
    source: &dyn PostSource,
    now: i64,
) -> Result<usize> {
    let clock = Clock::start(now);
    let mut failed = 0;
    for handle in &config.accounts {
        if let Err(error) = ingest_account(config, store, source, handle, clock.now()).await {
            error!("{error:#}");
            failed += 1;
        }
    }
    Ok(failed)
}

/// Refresh the profile of every configured account that is due. Failures only delay them.
pub async fn refresh_profiles(
    config: &Config,
    store: &Store,
    source: &dyn PostSource,
    outbox: &Outbox,
    now: i64,
) {
    for handle in &config.accounts {
        if let Err(error) = outbox.refresh_profile(store, source, handle, now).await {
            warn!("Failed to refresh the profile of @{handle}: {error:#}");
        }
    }
}

/// Render the queued posts without uploading or publishing anything.
pub fn preview_pending(config: &Config, store: &Store, now: i64) -> Result<Vec<Note>> {
    // Mentions can only be resolved with the mnemonic, which a preview does not need.
    let known = match config.mnemonic() {
        Ok(mnemonic) => known_accounts(config, &mnemonic)?,
        Err(_) => KnownAccounts::new(),
    };
    store
        .pending_posts(now)?
        .iter()
        .map(|queued| {
            let post: CanonicalPost = serde_json::from_str(&queued.canonical_json)
                .with_context(|| format!("Stored post {id} is unreadable", id = queued.post_id))?;
            let original = |items: &[MediaItem]| items.iter().map(Into::into).collect::<Vec<_>>();
            let (media, quoted_media) = (original(&post.media), original(post.quoted_media()));
            Ok(format_note(&post, &media, &quoted_media, &known))
        })
        .collect()
}

/// Poll and publish until `stop` turns true. A fetch in progress is abandoned at once; a post
/// being published is finished first.
pub async fn run_daemon(
    config: &Config,
    store: &Store,
    source: &dyn PostSource,
    outbox: &Outbox,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut stopped = stop.clone();
    loop {
        tokio::select! {
            _ = stopped.wait_for(|stop| *stop) => break,
            result = poll_due(config, store, source, outbox) => result?,
        }
        outbox
            .publish_pending(store, Timestamp::now().as_second(), &stop)
            .await?;
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => break,
            () = tokio::time::sleep(DAEMON_TICK) => {}
        }
    }
    info!("Stopped");
    Ok(())
}

async fn poll_due(
    config: &Config,
    store: &Store,
    source: &dyn PostSource,
    outbox: &Outbox,
) -> Result<()> {
    for handle in &config.accounts {
        let now = Timestamp::now().as_second();
        if store.account(handle)?.next_poll_at > now {
            continue;
        }
        if let Err(error) = ingest_account(config, store, source, handle, now).await {
            error!("{error:#}");
            continue;
        }
        if let Err(error) = outbox.refresh_profile(store, source, handle, now).await {
            warn!("Failed to refresh the profile of @{handle}: {error:#}");
        }
    }
    Ok(())
}
