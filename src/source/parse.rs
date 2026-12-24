//! Tolerant mapping from scraper dataset items to the canonical model.
//!
//! Scrapers name the same fields differently and change names without notice, so every field
//! is looked up under all the names seen in the wild instead of one struct per actor.

use crate::model::{
    AuthorProfile, CanonicalPost, ExpandedLink, MediaItem, PostReference, ReferencedPost,
    is_numeric_id, normalize_handle, parse_x_timestamp, post_url,
};
use anyhow::{Context, Result};
use serde_json::Value;
use tracing::warn;

const HANDLE: &[&str] = &[
    "/author/userName",
    "/author/username",
    "/author/screen_name",
    "/user/screen_name",
    "/authorUsername",
    "/username",
    "/userName",
    "/screen_name",
];

pub fn posts(source: &str, items: &[Value], handle: Option<&str>) -> Result<Vec<CanonicalPost>> {
    // Some actors return a marker item instead of an empty dataset.
    let is_marker = |item: &&Value| item["noResults"] == true;
    let items = items.iter().filter(|item| !is_marker(item));
    usable(source, items, |item| post(source, item, handle))
}

/// Parse every item, dropping bad ones with a warning. Fails only if nothing was usable,
/// which means the format changed.
pub fn usable<'a, T>(
    source: &str,
    items: impl IntoIterator<Item = &'a Value>,
    parse: impl Fn(&Value) -> Result<T>,
) -> Result<Vec<T>> {
    let mut usable = Vec::new();
    let mut first_error = None;
    for item in items {
        match parse(item) {
            Ok(parsed) => usable.push(parsed),
            Err(error) => {
                warn!("Skipping an unparseable item from {source}: {error:#}");
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) if usable.is_empty() => {
            Err(error.context(format!("No item from {source} could be parsed")))
        }
        _ => Ok(usable),
    }
}

fn post(source: &str, item: &Value, fallback_handle: Option<&str>) -> Result<CanonicalPost> {
    let id = post_id(item).context("Item has no post id")?;
    let author_handle = author_handle(item)
        .or_else(|| fallback_handle.map(str::to_owned))
        .with_context(|| format!("Post {id} has no author"))?;
    let created_at = string(item, &["/createdAt", "/created_at", "/timestamp"])
        .with_context(|| format!("Post {id} has no creation time"))?;
    let created_at =
        parse_x_timestamp(&created_at).with_context(|| format!("Post {id} has a bad date"))?;

    let mut text = text(item);
    let mut links = links(item);
    let mut media = media(item);
    let mut mentions = mentions(item);
    let reference = if let Some(original) = object(
        item,
        &[
            "/retweetedTweet",
            "/retweet",
            "/retweeted_tweet",
            "/retweeted",
        ],
    ) {
        // A repost shows the original, because the outer text is cut off ("RT @user: ...").
        text = self::text(original);
        links = self::links(original);
        mentions = self::mentions(original);
        let original_media = self::media(original);
        if !original_media.is_empty() {
            media = original_media;
        }
        Some(PostReference::Repost(ReferencedPost {
            text: String::new(),
            media: Vec::new(),
            ..referenced(original)
        }))
    } else if let Some((handle, original)) = legacy_repost(item, &text) {
        text = original;
        Some(PostReference::Repost(ReferencedPost {
            author_handle: Some(handle),
            ..Default::default()
        }))
    } else if let Some(quoted) = object(
        item,
        &["/quotedTweet", "/quote", "/quoted_tweet", "/quoted"],
    ) {
        links.extend(self::links(quoted));
        Some(PostReference::Quote(referenced(quoted)))
    } else if let Some(id) = string(
        item,
        &["/quotedTweetId", "/quoteId", "/quoted_status_id_str"],
    ) {
        Some(PostReference::Quote(ReferencedPost {
            id: Some(id),
            ..Default::default()
        }))
    } else {
        reply(item)
    };

    Ok(CanonicalPost {
        url: post_url(Some(&author_handle), &id),
        id,
        source: source.to_owned(),
        author_handle,
        author_name: string(item, &["/author/name", "/user/name", "/authorName"]),
        author_id: author_id(item),
        created_at,
        text,
        links,
        media,
        mentions,
        reference,
        raw_json: item.clone(),
    })
}

/// Parse a profile item; `None` if it does not look like one.
pub fn profile(item: &Value) -> Option<AuthorProfile> {
    // Media-only posts can come without a text. A creation date alone says nothing: accounts
    // have one too.
    let is_post = [
        "text",
        "fullText",
        "full_text",
        "tweet_id",
        "tweetId",
        "media",
        "mediaUrls",
        "extendedEntities",
        "extended_entities",
        "author",
    ]
    .iter()
    .any(|key| item.get(key).is_some())
        || item.pointer("/entities/media").is_some();
    if is_post || status_url_parts(item).is_some() {
        return None;
    }
    let profile = AuthorProfile {
        handle: author_handle(item)?,
        display_name: string(item, &["/name", "/displayName"]),
        bio: string(item, &["/bio", "/description"]),
        avatar_url: string(item, &["/profilePicture", "/profileImageUrl", "/avatar"]),
        banner_url: string(item, &["/coverPicture", "/profileBannerUrl", "/bannerUrl"]),
        website: string(item, &["/website"]),
        raw_json: item.clone(),
    };
    // An error item can name the account and nothing else.
    let has_content =
        profile.display_name.is_some() || profile.bio.is_some() || profile.avatar_url.is_some();
    has_content.then_some(profile)
}

/// First non-empty string (or number) under any of the JSON pointers.
pub fn string(value: &Value, pointers: &[&str]) -> Option<String> {
    pointers
        .iter()
        .find_map(|pointer| match value.pointer(pointer)? {
            Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
}

fn object<'a>(value: &'a Value, pointers: &[&str]) -> Option<&'a Value> {
    pointers
        .iter()
        .filter_map(|pointer| value.pointer(pointer))
        .find(|value| value.as_object().is_some_and(|object| !object.is_empty()))
}

/// Elements of every array found under the pointers.
pub fn elements<'a>(value: &'a Value, pointers: &'a [&str]) -> impl Iterator<Item = &'a Value> {
    pointers
        .iter()
        .filter_map(|pointer| value.pointer(pointer)?.as_array())
        .flatten()
}

fn text(item: &Value) -> String {
    string(item, &["/fullText", "/full_text", "/text"]).unwrap_or_default()
}

/// The id field, or the one in the post's URL. String fields come first because numeric ids
/// can have been rounded by JavaScript.
pub fn post_id(item: &Value) -> Option<String> {
    string(item, &["/id_str", "/tweet_id", "/tweetId", "/id"])
        .or_else(|| Some(status_url_parts(item)?.1))
        .filter(|id| is_numeric_id(id))
}

fn author_handle(item: &Value) -> Option<String> {
    string(item, HANDLE)
        .or_else(|| Some(status_url_parts(item)?.0))
        .and_then(|handle| normalize_handle(&handle).ok())
}

pub fn author_id(item: &Value) -> Option<String> {
    string(
        item,
        &[
            "/author/rest_id",
            "/author/id_str",
            "/author/id",
            "/user/id_str",
        ],
    )
    .filter(|id| is_numeric_id(id))
}

/// `(handle, id)` from `https://x.com/<handle>/status/<id>`.
fn status_url_parts(item: &Value) -> Option<(String, String)> {
    let url = string(item, &["/url", "/tweetUrl", "/twitterUrl"])?;
    let (head, tail) = url.split_once("/status/")?;
    let id = tail.chars().take_while(char::is_ascii_digit).collect();
    Some((head.rsplit('/').next()?.to_owned(), id))
}

fn referenced(item: &Value) -> ReferencedPost {
    ReferencedPost {
        id: post_id(item),
        author_handle: author_handle(item),
        text: text(item),
        media: media(item),
    }
}

/// Split `RT @user: text`, unless the source says the post is not a repost.
fn legacy_repost(item: &Value, text: &str) -> Option<(String, String)> {
    if item.get("isRetweet").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let (handle, original) = text.strip_prefix("RT @")?.split_once(':')?;
    let handle = normalize_handle(handle).ok()?;
    Some((handle, original.trim_start().to_owned()))
}

fn reply(item: &Value) -> Option<PostReference> {
    let id = string(
        item,
        &[
            "/inReplyToTweetId",
            "/inReplyToId",
            "/inReplyToStatusId",
            "/in_reply_to_status_id_str",
        ],
    );
    let author_handle = string(
        item,
        &[
            "/inReplyToUsername",
            "/inReplyToUserName",
            "/inReplyToUser/userName",
            "/in_reply_to_screen_name",
        ],
    )
    .and_then(|handle| normalize_handle(&handle).ok());
    if id.is_none() && author_handle.is_none() {
        return None;
    }
    Some(PostReference::Reply(ReferencedPost {
        id,
        author_handle,
        ..Default::default()
    }))
}

fn links(item: &Value) -> Vec<ExpandedLink> {
    let mut links: Vec<ExpandedLink> = Vec::new();
    for entity in elements(
        item,
        &[
            "/entities/urls",
            "/entities/media",
            "/extendedEntities/media",
            "/extended_entities/media",
            "/media",
        ],
    ) {
        let short_url = string(entity, &["/url"]);
        let expanded_url = string(entity, &["/expanded_url", "/expandedUrl"]);
        if let (Some(short_url), Some(expanded_url)) = (short_url, expanded_url)
            && !links.iter().any(|link| link.short_url == short_url)
        {
            links.push(ExpandedLink {
                short_url,
                expanded_url,
            });
        }
    }
    links
}

fn mentions(item: &Value) -> Vec<String> {
    let mut mentions = Vec::new();
    for mention in elements(item, &["/entities/user_mentions", "/mentions"]) {
        let handle = string(mention, &["", "/screen_name", "/userName", "/username"])
            .and_then(|handle| normalize_handle(&handle).ok());
        if let Some(handle) = handle
            && !mentions.contains(&handle)
        {
            mentions.push(handle);
        }
    }
    mentions
}

/// Media from the most detailed place that has any. Plain `media` arrays can hold only video
/// thumbnails, so they come after the extended entities.
fn media(item: &Value) -> Vec<MediaItem> {
    [
        "/extendedEntities/media",
        "/extended_entities/media",
        "/media",
        "/mediaUrls",
        "/entities/media",
    ]
    .iter()
    .filter_map(|pointer| item.pointer(pointer))
    .map(media_list)
    .find(|media| !media.is_empty())
    .unwrap_or_default()
}

fn media_list(value: &Value) -> Vec<MediaItem> {
    let mut media: Vec<MediaItem> = Vec::new();
    let found: Vec<MediaItem> = match value {
        Value::Array(items) => items.iter().filter_map(media_item).collect(),
        // Grouped by type: {"photo": [...], "video": [...]}
        Value::Object(groups) => groups
            .values()
            .filter(|group| group.is_array())
            .flat_map(media_list)
            .collect(),
        _ => Vec::new(),
    };
    for item in found {
        if !media.iter().any(|known| known.url == item.url) {
            media.push(item);
        }
    }
    media
}

fn media_item(value: &Value) -> Option<MediaItem> {
    let best_video = elements(
        value,
        &["/video_info/variants", "/videoInfo/variants", "/variants"],
    )
    .filter_map(|variant| {
        let url = string(variant, &["/url", "/src"])?;
        let content_type = string(variant, &["/content_type", "/contentType", "/type"]);
        let is_mp4 = content_type.as_deref() == Some("video/mp4") || url.contains(".mp4");
        let bitrate = variant.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
        is_mp4.then_some((bitrate, url))
    })
    .max_by_key(|(bitrate, _)| *bitrate);
    if let Some((_, url)) = best_video {
        return Some(MediaItem {
            url,
            mime_type: Some("video/mp4".to_owned()),
        });
    }
    let url = string(
        value,
        &[
            "",
            "/videoUrl",
            "/video_url",
            "/media_url_https",
            "/mediaUrlHttps",
            "/mediaUrl",
            "/url",
        ],
    )?;
    let parsed = url::Url::parse(&url).ok()?;
    let is_media = matches!(parsed.scheme(), "http" | "https") && parsed.host_str() != Some("t.co");
    is_media.then_some(MediaItem {
        url,
        mime_type: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_post_without_text_is_not_a_profile() -> Result<()> {
        let date = "Sat Jan 10 12:00:00 +0000 2026";
        let media = json!([{ "media_url_https": "https://pbs.twimg.com/media/A1.jpg" }]);
        for item in [
            json!({ "tweet_id": "1", "created_at": date, "screen_name": "NASA", "name": "NASA",
                    "media": media }),
            json!({ "id": "1", "created_at": date, "username": "NASA", "name": "NASA",
                    "media": media }),
            json!({ "id": "1", "createdAt": date, "username": "NASA", "name": "NASA",
                    "url": "https://x.com/NASA/status/1" }),
            json!({ "id": "1", "created_at": date, "username": "NASA", "name": "NASA",
                    "extended_entities": { "media": media } }),
            json!({ "id": "1", "created_at": date, "username": "NASA", "name": "NASA",
                    "extendedEntities": { "media": media } }),
            json!({ "id": "1", "created_at": date, "username": "NASA", "name": "NASA",
                    "entities": { "media": media } }),
        ] {
            assert_eq!(profile(&item), None, "{item}");
            assert_eq!(post("test", &item, None)?.id, "1");
        }
        // Accounts have an id, a creation date and a URL as well.
        let account = json!({ "id": "1", "created_at": date, "screen_name": "NASA",
                              "name": "NASA", "url": "https://x.com/NASA" });
        assert!(profile(&account).is_some());
        Ok(())
    }
}
