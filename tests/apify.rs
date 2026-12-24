//! Apify requests, error classification and payload mapping for the three presets.

mod common;

use anyhow::{Context, Result};
use common::{HttpMock, Response};
use nostrweet::model::{CanonicalPost, MediaItem, PostReference, ReferencedPost, TimelineQuery};
use nostrweet::source::PostSource;
use nostrweet::source::apify::{ApifyPreset, ApifySource};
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
    let expected = PostReference::Quote(reference(Some("555"), "esa", "Ariane &amp; friends"));
    assert_eq!(quote.reference, Some(expected));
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

#[test]
fn danek_payload() -> Result<()> {
    let posts = parse(
        ApifyPreset::DanekTimeline,
        include_str!("fixtures/danek.json"),
    )?;
    let [mixed, media_only] = &posts[..] else {
        anyhow::bail!("expected two posts: {posts:?}");
    };
    assert_eq!(mixed.id, "3001");
    assert_eq!(mixed.author_name.as_deref(), Some("NASA"));
    assert_eq!(
        urls(&mixed.media),
        [
            "https://pbs.twimg.com/media/C1.jpg",
            "https://video.twimg.com/c.mp4"
        ]
    );
    assert_eq!(media_only.text, "");
    assert_eq!(
        urls(&media_only.media),
        ["https://pbs.twimg.com/media/C2.jpg"]
    );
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
    let profile = source.fetch_profile("nasa").await?.context("no profile")?;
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
