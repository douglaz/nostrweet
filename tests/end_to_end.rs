//! The whole pipeline against local mock services.

mod common;

use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use common::{HttpMock, MNEMONIC, MockPublisher, Request, Response, UNWANTED, post};
use futures_util::{SinkExt, StreamExt};
use nostr_sdk::prelude::{Event, EventBuilder, FinalizeEvent, Kind, MockRelay};
use nostrweet::config::Config;
use nostrweet::keys::Mnemonic;
use nostrweet::media::MediaUploader;
use nostrweet::model::{
    AuthorProfile, CanonicalPost, MediaItem, PostReference, ReferencedPost, TimelineQuery,
};
use nostrweet::nostr::{NostrPublisher, NostrSdkPublisher};
use nostrweet::source::fixture::FixtureSource;
use nostrweet::source::{PostSource, Timeline};
use nostrweet::store::Store;
use nostrweet::sync::{
    Outbox, PublishReport, ingest_account, ingest_all, refresh_profiles, run_daemon,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::accept_async;

const NOW: i64 = 1_768_100_000;
const IMAGE: &[u8] = b"not really a jpeg";

fn config(extra: &str) -> Result<Config> {
    let toml = format!(
        "accounts = ['nasa']\nrelays = ['wss://relay.example']\n{extra}\n\
         [fxtwitter]\nenabled = false"
    );
    Config::parse(&toml, |name| match name {
        "NOSTRWEET_MNEMONIC" => Some(MNEMONIC.to_owned()),
        "APIFY_TOKEN" => Some("token".to_owned()),
        _ => None,
    })
}

fn outbox(config: &Config, publisher: &MockPublisher) -> Result<Outbox> {
    let media = &config.media;
    let uploader = MediaUploader::new(&media.blossom_servers, media.require_blossom, 1024)?
        .with_retry_delay(Duration::from_millis(1));
    Outbox::new(config, Box::new(publisher.clone()), uploader)
}

async fn publish(outbox: &Outbox, store: &Store, now: i64) -> Result<PublishReport> {
    let (_sender, stop) = watch::channel(false);
    outbox.publish_pending(store, now, &stop).await
}

fn report(published: usize, failed: usize) -> PublishReport {
    PublishReport { published, failed }
}

/// Blossom server that accepts every upload and describes the blob like BUD-02.
fn accept_upload(request: &Request) -> Response {
    let sha256 = hex::encode(Sha256::digest(&request.body));
    let blob = json!({
        "url": format!("https://cdn.example/{sha256}.jpg"),
        "sha256": sha256,
        "size": request.body.len(),
        "type": "image/jpeg",
        "uploaded": NOW,
    });
    Response::new(200, blob.to_string())
}

fn profile_fetches(apify: &HttpMock) -> usize {
    let is_profile = |request: &Request| request.body.windows(8).any(|part| part == b"profiles");
    apify.requests().iter().filter(|r| is_profile(r)).count()
}

#[tokio::test]
async fn mirrors_a_post_and_survives_a_relay_outage() -> Result<()> {
    let images =
        HttpMock::start(|_, _| Response::new(200, IMAGE).header("content-type", "image/jpeg"))
            .await?;
    let blossom = HttpMock::start(|request, _| accept_upload(request)).await?;
    let image_url = format!("{url}/a.jpg", url = images.url);
    let apify = HttpMock::start(move |request, _| {
        let input: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let items = if input["mode"] == "profiles" {
            json!([{ "username": "NASA", "name": "NASA", "bio": "Exploring" }])
        } else {
            json!([{
                "id": "1", "text": "Hello &amp; welcome 🚀", "authorUsername": "NASA",
                "createdAt": "2026-01-10T12:00:00.000Z", "mediaUrls": [image_url],
            }])
        };
        Response::new(201, items.to_string())
    })
    .await?;
    let config = config(&format!(
        "[source]\ntype = 'apify'\npreset = 'automation-lab'\nbase_url = '{apify}'\n\
         [media]\nblossom_servers = ['{blossom}']\nrequire_blossom = true",
        apify = apify.url,
        blossom = blossom.url
    ))?;
    let source = config.build_source()?;
    let store = Store::open_in_memory()?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let keys = Mnemonic::parse(MNEMONIC)?.derive_keys("nasa")?;

    // Run 1: the relays are down. The post stays queued with its error.
    relay.set_offline(true);
    let inserted = ingest_account(&config, &store, source.as_ref(), "nasa", NOW).await?;
    assert_eq!(inserted, 1);
    refresh_profiles(&config, &store, source.as_ref(), &outbox, NOW).await;
    assert_eq!(publish(&outbox, &store, NOW).await?, report(0, 1));
    let status = store.status_summary()?;
    assert_eq!((status[0].failed, status[0].published), (1, 0));
    assert_eq!(status[0].last_error.as_deref(), Some("relay outage"));
    assert_eq!(publish(&outbox, &store, NOW + 59).await?, report(0, 0));

    // Run 2: the relays are back. The profile waits, because fetching it again costs money.
    relay.set_offline(false);
    let now = NOW + 60;
    ingest_account(&config, &store, source.as_ref(), "nasa", now).await?;
    refresh_profiles(&config, &store, source.as_ref(), &outbox, now).await;
    assert_eq!(profile_fetches(&apify), 1);
    assert_eq!(publish(&outbox, &store, now).await?, report(1, 0));

    // Run 3: nothing is left to do, not even after the overlap returned the post again.
    let now = NOW + 7200;
    let inserted = ingest_account(&config, &store, source.as_ref(), "nasa", now).await?;
    assert_eq!(inserted, 0);
    refresh_profiles(&config, &store, source.as_ref(), &outbox, now).await;
    refresh_profiles(&config, &store, source.as_ref(), &outbox, now + 7200).await;
    assert_eq!(profile_fetches(&apify), 2, "fresh after run 3");
    assert_eq!(publish(&outbox, &store, now).await?, report(0, 0));

    let sha256 = hex::encode(Sha256::digest(IMAGE));
    let notes = relay.accepted().notes;
    let [(author, note, _)] = &notes[..] else {
        anyhow::bail!("expected exactly one note: {notes:?}");
    };
    assert_eq!(*author, keys.public_key());
    assert_eq!(
        note.content,
        format!(
            "Hello & welcome 🚀\n\nhttps://cdn.example/{sha256}.jpg\n\nhttps://x.com/nasa/status/1"
        )
    );

    let profiles = relay.accepted().profiles;
    assert_eq!(profiles.len(), 1);
    assert!(profiles[0].1.contains("Exploring"));
    assert_eq!(
        relay.accepted().relay_lists,
        [(keys.public_key(), vec!["wss://relay.example".to_owned()])]
    );

    let uploads = blossom.requests();
    let [upload] = &uploads[..] else {
        anyhow::bail!("expected exactly one upload: {uploads:?}");
    };
    assert_eq!((&*upload.method, &*upload.path), ("PUT", "/upload"));
    assert_eq!(upload.headers["content-type"], "image/jpeg");
    assert_eq!(upload.body, IMAGE);
    let token = upload.headers["authorization"]
        .strip_prefix("Nostr ")
        .context("wrong authorization scheme")?;
    let auth: Event = serde_json::from_slice(&STANDARD.decode(token)?)?;
    auth.verify()?;
    assert_eq!(auth.kind, Kind::from(24242));
    assert_eq!(auth.pubkey, keys.public_key());
    let tag = |name: &str| {
        let tag = auth.tags.iter().find(|tag| tag.kind() == name);
        tag.and_then(|tag| tag.content()).unwrap_or_default()
    };
    assert_eq!(tag("t"), "upload");
    assert_eq!(tag("x"), sha256);
    let lifetime = tag("expiration").parse::<u64>()? - auth.created_at.as_secs();
    assert!((299..=300).contains(&lifetime), "{lifetime}");
    Ok(())
}

#[tokio::test]
async fn quoted_media_is_rehosted() -> Result<()> {
    let images = HttpMock::start(|_, _| Response::new(200, IMAGE)).await?;
    let blossom = HttpMock::start(|request, _| accept_upload(request)).await?;
    let config = config(&format!(
        "[media]\nblossom_servers = ['{blossom}']\nrequire_blossom = true",
        blossom = blossom.url
    ))?;
    let relay = MockPublisher::default();
    let store = Store::open_in_memory()?;
    let mut quote = post("1", "nasa", 100, "Hello");
    quote.reference = Some(PostReference::Quote(ReferencedPost {
        media: vec![MediaItem {
            url: format!("{url}/a.jpg", url = images.url),
            mime_type: None,
        }],
        ..Default::default()
    }));
    store.upsert_post(&quote, NOW)?;
    let outbox = outbox(&config, &relay)?;
    assert_eq!(publish(&outbox, &store, NOW).await?, report(1, 0));
    let sha256 = hex::encode(Sha256::digest(IMAGE));
    let content = &relay.accepted().notes[0].1.content;
    let expected = format!("💬 Quote of\nhttps://cdn.example/{sha256}.jpg");
    assert!(content.contains(&expected), "{content}");
    Ok(())
}

#[tokio::test]
async fn a_note_already_on_a_relay_is_not_published_twice() -> Result<()> {
    let config = config("")?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    // Two databases stand for a crash between publishing and recording it.
    for _ in 0..2 {
        let store = Store::open_in_memory()?;
        store.upsert_post(&post("1", "nasa", 100, "Hello"), NOW)?;
        assert_eq!(publish(&outbox, &store, NOW).await?, report(1, 0));
    }
    assert_eq!(relay.accepted().notes.len(), 1);
    Ok(())
}

#[tokio::test]
async fn an_outage_leaves_most_of_the_queue_untouched() -> Result<()> {
    let config = config("")?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let store = Store::open_in_memory()?;
    for id in 1..=9 {
        store.upsert_post(&post(&id.to_string(), "nasa", id, "Hello"), NOW)?;
    }
    relay.set_offline(true);
    assert_eq!(publish(&outbox, &store, NOW).await?, report(0, 3));
    // Three retries that fail again do not keep new posts from being tried.
    assert_eq!(publish(&outbox, &store, NOW + 60).await?, report(0, 6));
    relay.set_offline(false);
    assert_eq!(publish(&outbox, &store, NOW + 3600).await?, report(9, 0));
    Ok(())
}

#[tokio::test]
async fn a_run_gives_up_after_enough_failed_retries_but_starves_nobody() -> Result<()> {
    let config = config("")?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let store = Store::open_in_memory()?;
    for id in 100..130 {
        store.upsert_post(&post(&id.to_string(), "nasa", id, "Hello"), NOW)?;
        store.mark_failed(&id.to_string(), "relay outage", NOW)?;
    }
    store.upsert_post(&post("200", "nasa", 200, "Hello"), NOW)?;
    relay.set_offline(true);
    // Ten retries and the new post.
    let mut now = NOW + 3600;
    assert_eq!(publish(&outbox, &store, now).await?, report(0, 11));
    // The others get their turn, although the first ten are due again.
    let tried = |store: &Store, now| -> Result<usize> {
        let queue = store.pending_posts(now)?;
        Ok(queue.iter().filter(|post| post.attempts > 1).count())
    };
    for expected in [10, 20] {
        now += 3600;
        assert_eq!(tried(&store, now)?, expected);
        publish(&outbox, &store, now).await?;
    }
    assert!(tried(&store, now + 3600)? >= 30);
    relay.set_offline(false);
    assert_eq!(publish(&outbox, &store, now + 3600).await?, report(31, 0));
    Ok(())
}

#[tokio::test]
async fn failures_between_successes_are_limited_as_well() -> Result<()> {
    let config = config("")?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let store = Store::open_in_memory()?;
    // Every third post works, so there are never three failures in a row.
    for id in 0..99 {
        let text = if id % 3 == 0 { "Hello" } else { UNWANTED };
        store.upsert_post(&post(&id.to_string(), "nasa", id, text), NOW)?;
    }
    assert_eq!(publish(&outbox, &store, NOW).await?, report(10, 20));
    Ok(())
}

/// A failure that takes longer than the first backoff must still be followed by all of it.
#[tokio::test(start_paused = true)]
async fn backoff_starts_when_an_attempt_fails() -> Result<()> {
    let config = config("")?;
    let mut relay = MockPublisher::default();
    relay.timeout = Duration::from_secs(90);
    relay.set_offline(true);
    let outbox = outbox(&config, &relay)?;
    let store = Store::open_in_memory()?;
    store.upsert_post(&post("1", "nasa", 100, "Hello"), NOW)?;
    assert_eq!(publish(&outbox, &store, NOW).await?, report(0, 1));
    assert!(store.pending_posts(NOW + 149)?.is_empty());
    assert_eq!(store.pending_posts(NOW + 150)?.len(), 1);

    let config = Config::parse("accounts = ['nasa', 'esa']", |_| None)?;
    let failed = ingest_all(&config, &store, &SlowOutage, NOW).await?;
    assert_eq!(failed, 2);
    assert_eq!(store.account("nasa")?.next_poll_at, NOW + 150);
    assert_eq!(store.account("esa")?.next_poll_at, NOW + 240);
    Ok(())
}

#[tokio::test]
async fn a_new_relay_list_is_published_without_a_profile() -> Result<()> {
    let relay = MockPublisher::default();
    let store = Store::open_in_memory()?;
    let source = Timelines {
        posts: Vec::new(),
        limits: Mutex::default(),
    };
    let lists = [
        vec!["wss://relay.example"],
        vec!["wss://relay.example", "wss://new.example"],
    ];
    for (minutes, relays) in [(0, &lists[0]), (1, &lists[1]), (2, &lists[1])] {
        let toml = format!(
            "accounts = ['nasa']\nrelays = {relays:?}\nmnemonic = '{MNEMONIC}'\n\
                            [fxtwitter]\nenabled = false"
        );
        let config = Config::parse(&toml, |_| None)?;
        let outbox = outbox(&config, &relay)?;
        // The source has no profile, and the minimal one is not due again for a day.
        refresh_profiles(&config, &store, &source, &outbox, NOW + minutes * 60).await;
    }
    let accepted = relay.accepted();
    let published: Vec<_> = accepted.relay_lists.iter().map(|(_, list)| list).collect();
    assert_eq!(published, [&lists[0], &lists[1]]);
    assert_eq!(accepted.profiles.len(), 1);
    Ok(())
}

fn profile(handle: &str, bio: &str) -> AuthorProfile {
    AuthorProfile {
        handle: handle.to_owned(),
        bio: Some(bio.to_owned()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_refused_profile_or_relay_list_does_not_hold_up_the_notes() -> Result<()> {
    let config = config("")?;
    for refused in [Kind::Metadata, Kind::RelayList] {
        let relay = MockPublisher::default();
        let outbox = outbox(&config, &relay)?;
        let store = Store::open_in_memory()?;
        store.save_pending_profile(&profile("nasa", "Exploring"))?;
        store.upsert_post(&post("1", "nasa", 100, "Hello"), NOW)?;
        relay.set_refused(Some(refused));
        assert_eq!(publish(&outbox, &store, NOW).await?, report(1, 0));
        assert!(store.account("nasa")?.pending_profile_json.is_some());

        // It is tried again after an hour, and never again once both are out.
        relay.set_refused(None);
        assert!(store.pending_profiles(NOW + 3599)?.is_empty());
        for minutes in [61, 62] {
            publish(&outbox, &store, NOW + minutes * 60).await?;
        }
        assert_eq!(store.account("nasa")?.pending_profile_json, None);
        let accepted = relay.accepted();
        assert_eq!(
            (accepted.profiles.len(), accepted.relay_lists.len()),
            (1, 1)
        );
        assert!(accepted.profiles[0].1.contains("Exploring"));
    }
    Ok(())
}

#[tokio::test]
async fn an_outage_leaves_most_queued_profiles_for_the_next_run() -> Result<()> {
    let config = config("")?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let store = Store::open_in_memory()?;
    for handle in ["a", "b", "c", "d", "e"] {
        store.save_pending_profile(&profile(handle, "Exploring"))?;
    }
    relay.set_offline(true);
    publish(&outbox, &store, NOW).await?;
    assert_eq!(store.pending_profiles(NOW)?, ["d", "e"]);
    Ok(())
}

/// The refresh of a configured account comes before the queue is published.
#[tokio::test]
async fn a_refresh_and_a_queued_profile_do_not_undo_each_other() -> Result<()> {
    let config = config("")?;
    let without_profiles = Timelines {
        posts: Vec::new(),
        limits: Mutex::default(),
    };
    let with_newer = FixtureSource {
        posts: Vec::new(),
        profiles: vec![profile("nasa", "Newer")],
    };
    let sources: [(&dyn PostSource, &str); 2] =
        [(&without_profiles, "Queued"), (&with_newer, "Newer")];
    for (source, expected) in sources {
        let relay = MockPublisher::default();
        let outbox = outbox(&config, &relay)?;
        let store = Store::open_in_memory()?;
        store.save_pending_profile(&profile("nasa", "Queued"))?;
        // Only half of the refresh works, so something is left for the queue to do.
        relay.set_refused(Some(Kind::RelayList));
        refresh_profiles(&config, &store, source, &outbox, NOW).await;
        relay.set_refused(None);
        publish(&outbox, &store, NOW).await?;
        assert_eq!(relay.accepted().relay_lists.len(), 1);
        let profiles = relay.accepted().profiles;
        assert_eq!(profiles.len(), 1, "{profiles:?}");
        assert!(profiles[0].1.contains(expected), "{profiles:?}");
        assert_eq!(store.account("nasa")?.pending_profile_json, None);
    }
    Ok(())
}

struct SlowOutage;

#[async_trait]
impl PostSource for SlowOutage {
    fn name(&self) -> &str {
        "slow outage"
    }

    async fn fetch_timeline(&self, _query: &TimelineQuery) -> Result<Timeline> {
        tokio::time::sleep(Duration::from_secs(90)).await;
        anyhow::bail!("timed out")
    }
}

#[tokio::test]
async fn blossom_retries_falls_back_and_reuses_uploads() -> Result<()> {
    let images = HttpMock::start(|_, _| Response::new(200, IMAGE)).await?;
    let refusing = HttpMock::start(|_, _| Response::new(403, "")).await?;
    let busy = HttpMock::start(|request, served| match served {
        0 => Response::new(429, "").header("retry-after", "1"),
        1 => Response::new(503, ""),
        _ => accept_upload(request),
    })
    .await?;
    let store = Store::open_in_memory()?;
    let keys = Mnemonic::parse(MNEMONIC)?.derive_keys("nasa")?;
    let item = |name: &str| MediaItem {
        url: format!("{url}/{name}", url = images.url),
        mime_type: None,
    };
    let uploader = |servers: &[String], required| -> Result<MediaUploader> {
        Ok(MediaUploader::new(servers, required, 1024)?.with_retry_delay(Duration::from_millis(1)))
    };

    let servers = [refusing.url.clone(), busy.url.clone()];
    let started = std::time::Instant::now();
    let media = uploader(&servers, true)?
        .publish(&store, &keys, &item("a.png"), NOW)
        .await?;
    assert!(started.elapsed() >= Duration::from_secs(1), "Retry-After");
    assert!(media.url.starts_with("https://cdn.example/"));
    assert_eq!(media.mime_type.as_deref(), Some("image/png"));
    assert_eq!(refusing.requests().len(), 1, "403 is not worth a retry");
    assert_eq!(busy.requests().len(), 3);

    // The same URL is not downloaded again, and the same bytes are not uploaded again.
    let uploader_again = uploader(&servers, true)?;
    let same_url = uploader_again
        .publish(&store, &keys, &item("a.png"), NOW)
        .await?;
    let same_bytes = uploader_again
        .publish(&store, &keys, &item("b.png"), NOW)
        .await?;
    assert_eq!((&same_url.url, &same_bytes.url), (&media.url, &media.url));
    assert_eq!(images.requests().len(), 2);
    assert_eq!(busy.requests().len(), 3);

    // When nothing accepts the upload, `require_blossom` decides.
    let store = Store::open_in_memory()?;
    let servers = [refusing.url.clone()];
    let fallback = uploader(&servers, false)?
        .publish(&store, &keys, &item("a.png"), NOW)
        .await?;
    assert_eq!(fallback.url, item("a.png").url);
    let required = uploader(&servers, true)?
        .publish(&store, &keys, &item("a.png"), NOW)
        .await;
    assert!(required.is_err());
    // Neither does media over the size limit get uploaded.
    let tiny = MediaUploader::new(std::slice::from_ref(&busy.url), true, 4)?;
    let oversized = tiny.publish(&store, &keys, &item("c.png"), NOW).await;
    assert!(format!("{oversized:?}").contains("larger than 4 bytes"));
    assert_eq!(busy.requests().len(), 3);
    Ok(())
}

/// Serves the newest posts first and records the limits it was asked for.
struct Timelines {
    posts: Vec<CanonicalPost>,
    limits: Mutex<Vec<usize>>,
}

#[async_trait]
impl PostSource for Timelines {
    fn name(&self) -> &str {
        "timelines"
    }

    async fn fetch_timeline(&self, query: &TimelineQuery) -> Result<Timeline> {
        if let Ok(mut limits) = self.limits.lock() {
            limits.push(query.limit);
        }
        let posts: Vec<_> = self.posts.iter().take(query.limit).cloned().collect();
        let truncated = posts.len() >= query.limit;
        Ok(Timeline { posts, truncated })
    }
}

#[tokio::test]
async fn a_burst_larger_than_one_page_is_fetched_completely() -> Result<()> {
    let config = config("max_posts_per_poll = 10\noverlap_secs = 0")?;
    let store = Store::open_in_memory()?;
    store.record_poll("nasa", &[post("1000", "nasa", 1000, "last seen")], 0, 0)?;
    // A pinned old post and somebody else's post come along with thirty new ones.
    let mut posts = vec![post("5", "nasa", 5, "pinned"), post("6", "esa", 1031, "x")];
    posts.extend(
        (1000..=1030)
            .rev()
            .map(|at| post(&at.to_string(), "nasa", at, "new")),
    );
    posts.push(post("999", "nasa", 999, "before the cursor"));
    let source = Timelines {
        posts,
        limits: Mutex::default(),
    };
    let inserted = ingest_account(&config, &store, &source, "nasa", NOW).await?;
    assert_eq!(inserted, 30);
    let limits = source.limits.lock().map(|limits| limits.clone());
    assert_eq!(limits.unwrap_or_default(), [10, 40]);
    assert_eq!(store.account("nasa")?.last_post_ts, Some(1030));
    Ok(())
}

#[tokio::test]
async fn daemon_mirrors_and_stops_on_request() -> Result<()> {
    let config = config("")?;
    let store = Store::open_in_memory()?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let source = Timelines {
        posts: vec![post("1", "nasa", 100, "Hello")],
        limits: Mutex::default(),
    };
    let (sender, stop) = watch::channel(false);
    let watcher = relay.clone();
    tokio::spawn(async move {
        while watcher.accepted().notes.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sender.send_replace(true);
    });
    let daemon = run_daemon(&config, &store, &source, &outbox, stop);
    tokio::time::timeout(Duration::from_secs(10), daemon).await??;
    assert_eq!(store.status_summary()?[0].published, 1);
    Ok(())
}

/// The real client against an in-process relay: what it publishes can be found again.
#[tokio::test]
async fn sdk_publisher_round_trip() -> Result<()> {
    let relay = MockRelay::run().await?;
    let relays = [relay.url().await.to_string()];
    let publisher = NostrSdkPublisher::connect(&relays).await?;
    let mnemonic = Mnemonic::parse(MNEMONIC)?;
    let keys = mnemonic.derive_keys("nasa")?;
    let other = mnemonic.derive_keys("esa")?.public_key();
    let post = post("1", "nasa", 1_768_046_400, "Hello");
    let note = nostrweet::format::format_note(&post, &[], &[], &Default::default());

    let author = keys.public_key();
    let missing = publisher.find_note_by_source_url(&author, &post.url);
    assert_eq!(missing.await?, None);
    let id = publisher.publish_note(&keys, &note).await?;
    let found = publisher.find_note_by_source_url(&author, &post.url);
    assert_eq!(found.await?, Some(id));
    let foreign = publisher.find_note_by_source_url(&other, &post.url);
    assert_eq!(foreign.await?, None);
    publisher.publish_profile(&keys, "{}").await?;
    publisher.publish_relay_list(&keys, &relays).await?;

    relay.shutdown();
    assert!(publisher.publish_note(&keys, &note).await.is_err());
    Ok(())
}

/// Some relays ignore tag filters. Taking their answer at face value would mark a post as
/// published that no relay ever got.
#[tokio::test]
async fn an_unrelated_note_from_a_sloppy_relay_is_not_a_match() -> Result<()> {
    let keys = Mnemonic::parse(MNEMONIC)?.derive_keys("nasa")?;
    let mirrored = post("1", "nasa", 100, "Hello");
    let note = nostrweet::format::format_note(&mirrored, &[], &[], &Default::default());
    let event = EventBuilder::new(Kind::TextNote, note.content)
        .tags(note.tags)
        .finalize(&keys)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{address}", address = listener.local_addr()?);
    // Answers every query with the same note.
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = accept_async(stream).await?;
        while let Some(message) = socket.next().await {
            let request: Value = serde_json::from_slice(&message?.into_data()).unwrap_or_default();
            if request[0] == "REQ" {
                let found = json!(["EVENT", request[1], event]).to_string();
                socket.send(found.into()).await?;
                let end = json!(["EOSE", request[1]]).to_string();
                socket.send(end.into()).await?;
            }
        }
        anyhow::Ok(())
    });

    let publisher = NostrSdkPublisher::connect(&[url]).await?;
    let author = keys.public_key();
    let found = publisher.find_note_by_source_url(&author, &mirrored.url);
    assert!(found.await?.is_some());
    let other = publisher.find_note_by_source_url(&author, "https://x.com/nasa/status/2");
    assert_eq!(other.await?, None);
    Ok(())
}
