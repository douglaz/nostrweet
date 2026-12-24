//! Apify requests, error classification and payload mapping for the three presets.

mod common;

use anyhow::{Context, Result};
use common::{HttpMock, Response};
use nostrweet::format::{KnownAccounts, format_note};
use nostrweet::model::{CanonicalPost, MediaItem, PostReference, ReferencedPost, TimelineQuery};
use nostrweet::source::PostSource;
use nostrweet::source::apify::{ApifyPreset, ApifySource};
use nostrweet::source::fixture::FixtureSource;
use serde_json::{Value, json};

fn parse(preset: ApifyPreset, json: &str) -> Result<Vec<CanonicalPost>> {
    let items: Vec<Value> = serde_json::from_str(json)?;
    preset.parse_posts(&items, Some("nasa"))
}

fn urls(media: &[MediaItem]) -> Vec<&str> {
    media.iter().map(|item| item.url.as_str()).collect()
}

fn reference(id: Option<&str>, handle: &str, text: &str) -> ReferencedPost {
    ReferencedPost {
        id: id.map(str::to_owned),
        author_handle: Some(handle.to_owned()),
        text: text.to_owned(),
        media: Vec::new(),
    }
}

#[test]
fn automation_lab_payload() -> Result<()> {
    let posts = parse(
        ApifyPreset::AutomationLab,
        include_str!("fixtures/automation-lab.json"),
    )?;
    let [text, media_only, repost] = &posts[..] else {
        anyhow::bail!("the item without a date must be skipped, the others kept: {posts:?}");
    };
    assert_eq!(text.id, "1901");
    assert_eq!(text.author_handle, "nasa");
    assert_eq!(text.created_at, 1_768_046_400);
    assert_eq!(text.url, "https://x.com/nasa/status/1901");
    assert!(text.text.contains("🚀") && text.text.contains("世界"));
    assert_eq!(text.mentions, ["nasahubble"]);
    assert_eq!(text.raw_json["likeCount"], 10);

    assert_eq!(media_only.text, "");
    assert_eq!(
        urls(&media_only.media),
        [
            "https://pbs.twimg.com/media/A1.jpg",
            "https://pbs.twimg.com/media/A2?format=png&name=orig"
        ]
    );

    assert_eq!(repost.text, "Lift-off! 🎉");
    let expected = PostReference::Repost(reference(None, "esa", ""));
    assert_eq!(repost.reference, Some(expected));
    Ok(())
}

#[test]
fn apidojo_lite_payload() -> Result<()> {
    let posts = parse(
        ApifyPreset::ApidojoLite,
        include_str!("fixtures/apidojo-lite.json"),
    )?;
    let [quote, repost, reply] = &posts[..] else {
        anyhow::bail!("expected three posts: {posts:?}");
    };
    let text = "Ariane &amp; friends https://t.co/pic0";
    let expected = PostReference::Quote(ReferencedPost {
        media: quote.quoted_media().to_vec(),
        ..reference(Some("555"), "esa", text)
    });
    assert_eq!(quote.reference, Some(expected));
    assert_eq!(
        urls(quote.quoted_media()),
        ["https://pbs.twimg.com/media/Q1.jpg"]
    );
    assert!(quote.media.is_empty());
    assert_eq!(
        quote.links[0].expanded_url,
        "https://twitter.com/esa/status/555"
    );

    // The untruncated original text and the best video, not the thumbnail.
    assert!(
        repost
            .text
            .starts_with("A long text that gets cut off without")
    );
    assert_eq!(repost.created_at, 1_768_050_000);
    assert_eq!(urls(&repost.media), ["https://video.twimg.com/high.mp4"]);
    let expected = PostReference::Repost(reference(Some("556"), "esa", ""));
    assert_eq!(repost.reference, Some(expected));

    let expected = PostReference::Reply(reference(Some("444"), "nasahubble", ""));
    assert_eq!(reply.reference, Some(expected));
    assert_eq!(urls(&reply.media), ["https://pbs.twimg.com/media/B1.jpg"]);
    Ok(())
}

/// The fixture has the exact shape of live output, with made-up content.
#[test]
fn danek_payload() -> Result<()> {
    let posts = parse(
        ApifyPreset::DanekTimeline,
        include_str!("fixtures/danek.json"),
    )?;
    assert_eq!(posts[0].id, "3001");
    assert_eq!(posts[0].author_handle, "orbitlab_demo");
    assert_eq!(posts[0].author_name.as_deref(), Some("Orbit Lab Demo"));
    assert_eq!(posts[0].author_id.as_deref(), Some("900000001"));
    assert_eq!(posts[0].created_at, 1_768_046_400);
    assert!(posts[0].text.len() > 280 && posts[0].text.ends_with("End of the log."));
    assert_eq!(posts[1].mentions, ["cometclub_demo"]);

    let notes: Vec<String> = posts[1..]
        .iter()
        .map(|post| {
            let media: Vec<_> = post.media.iter().map(Into::into).collect();
            let quoted: Vec<_> = post.quoted_media().iter().map(Into::into).collect();
            format_note(post, &media, &quoted, &KnownAccounts::new()).content
        })
        .collect();
    let url = "https://x.com/orbitlab_demo/status";
    let quote = "💬 Quote of @cometclub_demo https://x.com/cometclub_demo/status";
    let photo = "https://pbs.twimg.com/media";
    assert_eq!(
        notes,
        [
            format!("Crew arrival with @CometClub_Demo 👩‍🚀\n\n{photo}/D1.jpg\n\n{url}/3002"),
            format!("{photo}/D2.jpg\n\n{url}/3003"),
            format!(
                "Read the report: https://orbitlab.example/report\n\n{photo}/D3.jpg\n\n{url}/3004"
            ),
            // The best MP4 rather than the HLS playlist, which has no bitrate.
            format!(
                "Engine test\n\n{photo}/D4.jpg\n\
                 https://video.twimg.com/demo/D5-high.mp4\n\n{url}/3005"
            ),
            format!("Well said\n\n{quote}/4001\nComets & tails\n{photo}/D6.jpg\n\n{url}/3006"),
            // Without media, the short link in the quoted text is not a media link.
            format!(
                "Agreed #demo\n\n{quote}/4002\nMore on this: https://t.co/demoLink02\n\n{url}/3007"
            ),
        ]
    );
    Ok(())
}

/// Exports mix posts and profiles, and a post without text looks much like a profile.
#[test]
fn an_import_keeps_media_only_posts() -> Result<()> {
    let image = "https://pbs.twimg.com/media/A1.jpg";
    let media = json!({ "media": [{ "media_url_https": image }] });
    let mut items = vec![json!({ "id": "9", "username": "NASA", "name": "NASA",
                                 "created_at": "2008-01-10T12:00:00Z" })];
    for (id, key) in [
        ("1", "extended_entities"),
        ("2", "extendedEntities"),
        ("3", "entities"),
    ] {
        items.push(json!({ "id": id, "username": "NASA", "name": "NASA",
                           "created_at": "2026-01-10T12:00:00Z", key: media }));
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("export.json");
    std::fs::write(&path, Value::from(items).to_string())?;
    let imported = FixtureSource::load(&path, Some(ApifyPreset::AutomationLab))?;
    assert_eq!(imported.profiles.len(), 1);
    let ids: Vec<_> = imported.posts.iter().map(|post| &*post.id).collect();
    assert_eq!(ids, ["1", "2", "3"]);
    for post in &imported.posts {
        assert_eq!(urls(&post.media), [image]);
    }
    Ok(())
}

#[test]
fn an_unusable_page_is_an_error_but_an_empty_one_is_not() -> Result<()> {
    for item in [
        json!({"error": "blocked"}),
        json!({"url": "https://x.com/nasa/status/", "createdAt": "2026-01-10T12:00:00Z"}),
    ] {
        let page = json!([item]).to_string();
        assert!(parse(ApifyPreset::DanekTimeline, &page).is_err(), "{page}");
    }
    assert!(parse(ApifyPreset::ApidojoLite, r#"[{"noResults": true}]"#)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn sends_each_actor_its_own_input() -> Result<()> {
    let day = Some(1_768_050_000);
    for (preset, since_timestamp, actor, input) in [
        (
            ApifyPreset::AutomationLab,
            day,
            "automation-lab~twitter-scraper",
            json!({"mode": "user-tweets", "usernames": ["nasa"], "maxResults": 5,
                   "sinceDate": "2026-01-10"}),
        ),
        (
            ApifyPreset::ApidojoLite,
            day,
            "apidojo~twitter-scraper-lite",
            json!({"searchTerms": ["from:nasa since:2026-01-10"], "sort": "Latest",
                   "maxItems": 5}),
        ),
        (
            ApifyPreset::ApidojoLite,
            None,
            "apidojo~twitter-scraper-lite",
            json!({"twitterHandles": ["nasa"], "sort": "Latest", "maxItems": 5}),
        ),
        (
            ApifyPreset::DanekTimeline,
            day,
            "danek~twitter-timeline-ppr",
            json!({"username": "nasa", "max_posts": 5}),
        ),
    ] {
        let server = HttpMock::start(|_, _| Response::new(201, "[]")).await?;
        let source = ApifySource::new(preset, &server.url, "token")?;
        let query = TimelineQuery {
            handle: "nasa".to_owned(),
            author_id: None,
            since_timestamp,
            since_id: None,
            limit: 5,
        };
        assert!(source.fetch_timeline(&query).await?.posts.is_empty());
        let requests = server.requests();
        let request = requests.first().context("no request")?;
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.path,
            format!("/v2/actors/{actor}/run-sync-get-dataset-items")
        );
        assert_eq!(request.headers["authorization"], "Bearer token");
        assert_eq!(request.headers["content-type"], "application/json");
        assert_eq!(serde_json::from_slice::<Value>(&request.body)?, input);
    }
    Ok(())
}

#[tokio::test]
async fn fetches_profiles() -> Result<()> {
    let server = HttpMock::start(|_, _| {
        let profile = json!([{
            "username": "NASA", "name": "NASA", "bio": "Exploring", "followers": 1,
            "profilePicture": "https://pbs.twimg.com/p.jpg",
            "coverPicture": "https://pbs.twimg.com/b.jpg", "website": "https://nasa.gov"
        }]);
        Response::new(201, profile.to_string())
    })
    .await?;
    let source = ApifySource::new(ApifyPreset::AutomationLab, &server.url, "token")?;
    let profile = source
        .fetch_profile("nasa", None)
        .await?
        .context("no profile")?;
    assert_eq!(profile.handle, "nasa");
    assert_eq!(profile.bio.as_deref(), Some("Exploring"));
    assert_eq!(
        profile.banner_url.as_deref(),
        Some("https://pbs.twimg.com/b.jpg")
    );
    Ok(())
}

#[tokio::test]
async fn classifies_http_errors() -> Result<()> {
    let query = TimelineQuery {
        handle: "nasa".to_owned(),
        author_id: None,
        since_timestamp: None,
        since_id: None,
        limit: 5,
    };
    for (status, expected) in [
        (401, "authentication failed"),
        (403, "authentication failed"),
        (402, "quota or credit exhausted"),
        (429, "rate limit reached"),
        (502, "server error"),
    ] {
        // An array body: only the status says that this is not a result. It echoes the token.
        let body = r#"["Bearer secret-token"]"#;
        let server = HttpMock::start(move |_, _| Response::new(status, body)).await?;
        let source = ApifySource::new(ApifyPreset::DanekTimeline, &server.url, "secret-token")?;
        let error = source.fetch_timeline(&query).await.err();
        let error = format!("{error:?}");
        assert!(error.contains(expected), "HTTP {status}: {error}");
        assert!(!error.contains("secret-token"), "{error}");
    }
    // Nothing listens on the discard port.
    let source = ApifySource::new(ApifyPreset::DanekTimeline, "http://127.0.0.1:9", "token")?;
    let error = source.fetch_timeline(&query).await.err();
    assert!(format!("{error:?}").contains("failed to reach the server"));
    Ok(())
}
