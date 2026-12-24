//! The FxTwitter client, the fallback source and free profiles, against a mock server.

mod common;

use anyhow::{Context, Result};
use common::{HttpMock, MNEMONIC, MockPublisher, Request, Response};
use nostrweet::config::Config;
use nostrweet::format::{KnownAccounts, format_note};
use nostrweet::keys::Mnemonic;
use nostrweet::media::MediaUploader;
use nostrweet::model::{CanonicalPost, PostReference, TimelineQuery};
use nostrweet::source::PostSource;
use nostrweet::source::fxtwitter::FxTwitterClient;
use nostrweet::store::Store;
use nostrweet::sync::{Outbox, ingest_account, refresh_profiles};
use serde_json::{Value, json};
use tokio::sync::watch;

const NOW: i64 = 1_768_100_000;
const DAY: i64 = 24 * 3600;

/// Serves the fixture, which has the exact shape of live answers with made-up content.
fn respond(request: &Request) -> Response {
    let answers: Value =
        serde_json::from_str(include_str!("fixtures/fxtwitter.json")).unwrap_or_default();
    match answers.get(&request.path) {
        Some(answer) => Response::new(200, answer.to_string()),
        None => Response::new(404, r#"{"code": 404, "message": "Not found"}"#),
    }
}

fn query(limit: usize) -> TimelineQuery {
    TimelineQuery {
        handle: "orbitlab_demo".to_owned(),
        author_id: None,
        since_timestamp: None,
        since_id: None,
        limit,
    }
}

fn ids(posts: &[CanonicalPost]) -> Vec<&str> {
    posts.iter().map(|post| post.id.as_str()).collect()
}

fn render(post: &CanonicalPost) -> String {
    let media: Vec<_> = post.media.iter().map(Into::into).collect();
    let quoted: Vec<_> = post.quoted_media().iter().map(Into::into).collect();
    format_note(post, &media, &quoted, &KnownAccounts::new()).content
}

#[tokio::test]
async fn posts_of_every_kind_become_notes() -> Result<()> {
    let server = HttpMock::start(|request, _| respond(request)).await?;
    let client = FxTwitterClient::new(&server.url)?;
    let url = "https://x.com/orbitlab_demo/status";
    let other = "https://x.com/cometclub_demo/status";
    let photo = "https://pbs.twimg.com/media";
    let video = "https://video.twimg.com/demo";
    let title = "How a flight log works";
    for (id, expected) in [
        (
            "5001",
            format!(
                "Crew & friends with @CometClub_Demo: https://orbitlab.example/a?b=1&lt=2\n\n\
                 {photo}/F1.jpg?name=orig\n{photo}/F2.jpg?name=orig\n\n{url}/5001"
            ),
        ),
        // The direct MP4, or else the one with the highest bitrate.
        (
            "5002",
            format!("Engine test\n\n{video}/direct.mp4?tag=14\n{video}/large.mp4\n\n{url}/5002"),
        ),
        (
            "5003",
            format!(
                "Well said\n\n💬 Quote of @cometclub_demo {other}/6001\nComets & tails\n\
                 {photo}/F3.jpg?name=orig\n\n{url}/5003"
            ),
        ),
        // The quoted post was deleted.
        (
            "5004",
            format!("Too bad\n\n💬 Quote of https://x.com/i/status/6002\n\n{url}/5004"),
        ),
        (
            "5005",
            format!(
                "↩️ Reply to @cometclub_demo {other}/6001\n\n@CometClub_Demo Agreed\n\n{url}/5005"
            ),
        ),
        // Entities in an article are part of its text.
        (
            "5006",
            format!(
                "{title}\n\nPart one\n\nWrite &lt; for a smaller-than sign, R&D says.\n\n\
                 {url}/5006"
            ),
        ),
        (
            "5007",
            format!("{title}\n\nA log has two parts & an end.\n\n{url}/5007"),
        ),
        (
            "5008",
            format!(
                "Read this\n\n💬 Quote of @orbitlab_demo {url}/5006\n{title}\n\n\
                 A log has two parts & an end.\n\n{url}/5008"
            ),
        ),
    ] {
        let (post, author) = client.fetch_status(id).await?;
        assert_eq!(render(&post), expected);
        assert_eq!(post.author_id.as_deref(), Some("900000001"));
        assert_eq!(post.created_at, 1_768_046_400);
        let bio = author.and_then(|author| author.bio);
        assert_eq!(bio.as_deref(), Some("Simulated flights &amp; logs"));
    }
    let (post, _) = client.fetch_status("5001").await?;
    assert_eq!(post.mentions, ["cometclub_demo"]);

    for request in server.requests() {
        assert_eq!(request.method, "GET");
        assert_eq!(request.headers["user-agent"], "nostrweet/2.0");
    }
    Ok(())
}

#[tokio::test]
async fn threads_skip_deleted_posts() -> Result<()> {
    let server = HttpMock::start(|request, _| respond(request)).await?;
    let client = FxTwitterClient::new(&server.url)?;
    let thread = client.fetch_thread("5010").await?;
    let (thread, authors): (Vec<_>, Vec<_>) = thread.into_iter().unzip();
    assert_eq!(ids(&thread), ["5010", "5011"]);
    assert!(authors.iter().all(Option::is_some));
    let Some(PostReference::Reply(original)) = &thread[1].reference else {
        anyhow::bail!("not a reply: {thread:?}");
    };
    assert_eq!(original.id.as_deref(), Some("5010"));

    let single = client.fetch_thread("5005").await?;
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].0.id, "5005");
    Ok(())
}

#[tokio::test]
async fn profiles_have_no_empty_fields_and_the_right_handle() -> Result<()> {
    let server = HttpMock::start(|request, _| respond(request)).await?;
    let client = FxTwitterClient::new(&server.url)?;
    let profile = client.fetch_profile_by_id("900000001").await?;
    let profile = profile.context("no profile")?;
    assert_eq!(profile.handle, "orbitlab_demo");
    assert_eq!(profile.display_name.as_deref(), Some("Orbit Lab Demo"));
    assert_eq!(profile.website.as_deref(), Some("https://orbitlab.example"));
    assert_eq!(
        profile.avatar_url.as_deref(),
        Some("https://pbs.twimg.com/profile_images/900000001/demo_200x200.jpg")
    );
    assert_eq!(
        profile.banner_url.as_deref(),
        Some("https://pbs.twimg.com/profile_banners/900000001/1")
    );

    let empty = client.fetch_profile("cometclub_demo", None).await?;
    let empty = empty.context("no profile")?;
    assert_eq!(
        [empty.bio, empty.avatar_url, empty.banner_url, empty.website],
        [None, None, None, None]
    );

    // The account behind the id was renamed: its profile belongs to another key.
    let renamed = client.fetch_profile("old_handle", Some("900000001")).await;
    assert!(format!("{renamed:?}").contains("is now @orbitlab_demo"));
    Ok(())
}

fn status(id: i64, created_at: i64) -> Value {
    json!({
        "type": "status", "id": id.to_string(), "text": "Hello", "created_timestamp": created_at,
        "author": { "id": "900000001", "screen_name": "OrbitLab_Demo", "name": "Orbit Lab Demo" },
        "reposted_by": null,
    })
}

#[tokio::test]
async fn timelines_are_read_page_by_page() -> Result<()> {
    // Three pages; an empty one with yet another cursor marks the end.
    let server = HttpMock::start(|request, _| {
        let (results, next) = match request.path.split_once("cursor=").map(|(_, c)| c) {
            None => {
                let mut repost = status(1, 10);
                repost["reposted_by"] = json!({ "id": "1", "screen_name": "OrbitLab_Demo" });
                (vec![status(9, 5), repost, status(8, 800)], "p%2F2")
            }
            Some("p%252F2") => (vec![status(7, 700), status(6, 600)], "p3"),
            Some("p3") => (vec![status(5, 500)], "p4"),
            _ => (Vec::new(), "p5"),
        };
        let page = json!({ "code": 200, "results": results,
                           "cursor": { "top": null, "bottom": next } });
        Response::new(200, page.to_string())
    })
    .await?;
    let client = FxTwitterClient::new(&server.url)?;

    let all = client.fetch_timeline(&query(50)).await?;
    assert_eq!(ids(&all.posts), ["9", "8", "7", "6", "5"], "no repost");
    assert!(!all.truncated);
    assert_eq!(server.requests().len(), 4);
    let path = "/2/profile/orbitlab_demo/statuses";
    assert_eq!(server.requests()[0].path, format!("{path}?count=50"));

    let limited = client.fetch_timeline(&query(4)).await?;
    assert_eq!(ids(&limited.posts), ["9", "8", "7", "6"]);
    assert!(limited.truncated);
    assert_eq!(server.requests().len(), 6);

    // The pinned old post on the first page does not end the search.
    let since = TimelineQuery {
        author_id: Some("900000001".to_owned()),
        since_timestamp: Some(650),
        ..query(50)
    };
    let recent = client.fetch_timeline(&since).await?;
    assert_eq!(ids(&recent.posts), ["9", "8", "7", "6"]);
    assert_eq!(server.requests().len(), 8);
    let path = &server.requests()[6].path;
    assert!(path.starts_with("/2/profile/id:900000001/statuses?"));

    // An error, so that a fallback gets its chance.
    let renamed = TimelineQuery {
        handle: "old_handle".to_owned(),
        ..since
    };
    let renamed = client.fetch_timeline(&renamed).await;
    assert!(format!("{renamed:?}").contains("is now @orbitlab_demo"));
    Ok(())
}

#[tokio::test]
async fn failures_are_never_empty_results() -> Result<()> {
    let empty = r#""results": [], "cursor": { "top": null, "bottom": null }"#;
    for (status, body) in [
        (404, format!(r#"{{ "code": 404, {empty} }}"#)),
        (500, format!(r#"{{ "code": 500, {empty} }}"#)),
        // The status and the code can contradict each other.
        (200, format!(r#"{{ "code": 500, {empty} }}"#)),
        (500, format!(r#"{{ "code": 200, {empty} }}"#)),
        (200, r#"{ "code": 200 }"#.to_owned()),
        (200, "<html>".to_owned()),
        (204, String::new()),
    ] {
        let answer = body.clone();
        let server = HttpMock::start(move |_, _| Response::new(status, answer.clone())).await?;
        let client = FxTwitterClient::new(&server.url)?;
        let context = format!("HTTP {status}: {body}");
        assert!(client.fetch_timeline(&query(5)).await.is_err(), "{context}");
        assert!(client.fetch_status("1").await.is_err(), "{context}");
        assert!(client.fetch_thread("1").await.is_err(), "{context}");
    }
    Ok(())
}

/// Mock Apify actor that knows one post and no profile.
async fn danek() -> Result<HttpMock> {
    HttpMock::start(|_, _| {
        let items = json!([{
            "tweet_id": "3001", "created_at": "Sat Jan 10 12:00:00 +0000 2026", "text": "Hello",
            "author": { "rest_id": "900000001", "screen_name": "OrbitLab_Demo" },
        }]);
        Response::new(201, items.to_string())
    })
    .await
}

fn config(toml: &str) -> Result<Config> {
    let toml = format!("accounts = ['orbitlab_demo']\nrelays = ['wss://relay.example']\n{toml}");
    Config::parse(&toml, |name| match name {
        "NOSTRWEET_MNEMONIC" => Some(MNEMONIC.to_owned()),
        "APIFY_TOKEN" => Some("token".to_owned()),
        _ => None,
    })
}

fn outbox(config: &Config, relay: &MockPublisher) -> Result<Outbox> {
    let uploader = MediaUploader::new(&[], false, 1024)?;
    Outbox::new(config, Box::new(relay.clone()), uploader)
}

#[tokio::test]
async fn the_fallback_answers_when_fxtwitter_fails() -> Result<()> {
    for status in [404, 500] {
        let fxtwitter = HttpMock::start(move |_, _| {
            let body = json!({ "code": status, "results": [], "cursor": null });
            Response::new(status, body.to_string())
        })
        .await?;
        let danek = danek().await?;
        let source = config(&format!(
            "[source]\ntype = 'fallback'\nprimary = {{ type = 'fxtwitter' }}\n\
             fallback = {{ type = 'apify', preset = 'danek', base_url = '{danek}' }}\n\
             [fxtwitter]\nbase_url = '{fxtwitter}'",
            danek = danek.url,
            fxtwitter = fxtwitter.url
        ))?
        .build_source()?;
        assert_eq!(source.name(), "fxtwitter or apify:danek");
        let timeline = source.fetch_timeline(&query(5)).await?;
        assert_eq!(ids(&timeline.posts), ["3001"]);
        assert_eq!(timeline.posts[0].source, "apify:danek");
        assert_eq!(fxtwitter.requests().len(), 1);
        // Neither has a profile, but only one of them because it failed.
        assert!(source.fetch_profile("orbitlab_demo", None).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn the_fallback_costs_nothing_while_fxtwitter_works() -> Result<()> {
    let fxtwitter = HttpMock::start(|request, _| {
        if request.path.contains("/statuses") {
            let page = json!({ "code": 200, "results": [status(1, 100)], "cursor": null });
            return Response::new(200, page.to_string());
        }
        respond(request)
    })
    .await?;
    let danek = danek().await?;
    let source = config(&format!(
        "[source]\ntype = 'fallback'\nprimary = {{ type = 'fxtwitter' }}\n\
         fallback = {{ type = 'apify', preset = 'danek', base_url = '{danek}' }}\n\
         [fxtwitter]\nbase_url = '{fxtwitter}'",
        danek = danek.url,
        fxtwitter = fxtwitter.url
    ))?
    .build_source()?;
    let timeline = source.fetch_timeline(&query(5)).await?;
    assert_eq!(ids(&timeline.posts), ["1"]);
    let id = Some("900000001");
    let profile = source.fetch_profile("orbitlab_demo", id).await?;
    assert!(profile.is_some());
    assert!(danek.requests().is_empty());
    Ok(())
}

/// danek knows only the author's id; FxTwitter turns it into a full profile.
#[tokio::test]
async fn a_timeline_only_source_gets_full_profiles_for_free() -> Result<()> {
    // The first request fails.
    let fxtwitter = HttpMock::start(|request, served| match served {
        0 => Response::new(500, r#"{"code": 500}"#),
        _ => respond(request),
    })
    .await?;
    let danek = danek().await?;
    let config = config(&format!(
        "[source]\ntype = 'apify'\npreset = 'danek'\nbase_url = '{danek}'\n\
         [fxtwitter]\nbase_url = '{fxtwitter}'",
        danek = danek.url,
        fxtwitter = fxtwitter.url
    ))?;
    let source = config.build_source()?;
    let store = Store::open_in_memory()?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    let handle = "orbitlab_demo";

    ingest_account(&config, &store, source.as_ref(), handle, NOW).await?;
    let author_id = store.account(handle)?.author_id;
    assert_eq!(author_id.as_deref(), Some("900000001"));
    let (_sender, stop) = watch::channel(false);
    let report = outbox.publish_pending(&store, NOW, &stop).await?;
    assert_eq!((report.published, report.failed), (1, 0));

    // A minimal profile until the full one arrives an hour later, which then stays for a day.
    for after in [0, 1800, 3600, 7200, 3600 + DAY] {
        refresh_profiles(&config, &store, source.as_ref(), &outbox, NOW + after).await;
    }
    let paths: Vec<_> = fxtwitter.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, ["/2/profile/id:900000001"; 3]);

    let accepted = relay.accepted();
    let key = Mnemonic::parse(MNEMONIC)?.derive_keys(handle)?.public_key();
    assert_eq!(accepted.notes.len(), 1);
    assert_eq!(accepted.notes[0].0, key);
    assert!(accepted.profiles.iter().all(|(author, _)| *author == key));
    let profiles: Vec<Value> = accepted
        .profiles
        .iter()
        .map(|(_, metadata)| serde_json::from_str(metadata))
        .collect::<Result<_, _>>()?;
    let disclaimer = "Mirrored from https://x.com/orbitlab_demo via nostrweet";
    let [minimal, full, again] = &profiles[..] else {
        anyhow::bail!("expected three profiles: {profiles:?}");
    };
    assert_eq!(minimal["about"], disclaimer);
    assert_eq!(
        full["about"],
        format!("Simulated flights & logs\n\n{disclaimer}")
    );
    assert_eq!(full["website"], "https://orbitlab.example");
    assert!(full["picture"].is_string() && full["banner"].is_string());
    assert_eq!(again, full);
    // Once when it was new, and again with the daily profile.
    assert_eq!(accepted.relay_lists.len(), 2);
    Ok(())
}

#[tokio::test]
async fn free_profiles_can_be_switched_off() -> Result<()> {
    let fxtwitter = HttpMock::start(|request, _| respond(request)).await?;
    let danek = danek().await?;
    let config = config(&format!(
        "[source]\ntype = 'apify'\npreset = 'danek'\nbase_url = '{danek}'\n\
         [fxtwitter]\nenabled = false\nbase_url = '{fxtwitter}'",
        danek = danek.url,
        fxtwitter = fxtwitter.url
    ))?;
    let source = config.build_source()?;
    let store = Store::open_in_memory()?;
    let relay = MockPublisher::default();
    let outbox = outbox(&config, &relay)?;
    ingest_account(&config, &store, source.as_ref(), "orbitlab_demo", NOW).await?;
    refresh_profiles(&config, &store, source.as_ref(), &outbox, NOW).await;
    assert!(fxtwitter.requests().is_empty());
    assert_eq!(relay.accepted().profiles.len(), 1);
    Ok(())
}
