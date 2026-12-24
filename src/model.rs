//! Source-agnostic model shared by every post source.

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalPost {
    pub id: String,
    pub source: String,
    /// Lowercase, without the leading `@`.
    pub author_handle: String,
    #[serde(default)]
    pub author_name: Option<String>,
    /// Numeric X user id, which survives a change of handle.
    #[serde(default)]
    pub author_id: Option<String>,
    /// UTC Unix seconds.
    pub created_at: i64,
    /// Text as the source returned it (HTML entities included). Empty for media-only posts.
    #[serde(default)]
    pub text: String,
    pub url: String,
    #[serde(default)]
    pub links: Vec<ExpandedLink>,
    #[serde(default)]
    pub media: Vec<MediaItem>,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub reference: Option<PostReference>,
    /// Original payload. Stored in its own column, so it is left out of the canonical JSON.
    #[serde(default, skip_serializing)]
    pub raw_json: Value,
}

impl CanonicalPost {
    pub fn quoted_media(&self) -> &[MediaItem] {
        match &self.reference {
            Some(PostReference::Quote(quoted)) => &quoted.media,
            _ => &[],
        }
    }
}

/// A shortened link and what it points to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandedLink {
    pub short_url: String,
    pub expanded_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItem {
    pub url: String,
    #[serde(default)]
    pub mime_type: Option<String>,
}

/// How a post relates to another post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostReference {
    Reply(ReferencedPost),
    Quote(ReferencedPost),
    Repost(ReferencedPost),
}

/// What is known about the other post; sources often return only part of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReferencedPost {
    pub id: Option<String>,
    pub author_handle: Option<String>,
    pub text: String,
    /// Only set for quotes: the media of a repost is the media of the post itself.
    pub media: Vec<MediaItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthorProfile {
    pub handle: String,
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub avatar_url: Option<String>,
    pub banner_url: Option<String>,
    pub website: Option<String>,
    pub raw_json: Value,
}

#[derive(Debug, Clone)]
pub struct TimelineQuery {
    pub handle: String,
    /// Numeric X user id, once a post of the account has been seen.
    pub author_id: Option<String>,
    pub since_timestamp: Option<i64>,
    pub since_id: Option<String>,
    pub limit: usize,
}

/// URL of a post on X. `i` is X's own placeholder for an unknown author.
pub fn post_url(handle: Option<&str>, id: &str) -> String {
    let handle = handle.unwrap_or("i");
    format!("https://x.com/{handle}/status/{id}")
}

/// The id in the URL of a post on X, or the id itself.
pub fn parse_post_id(value: &str) -> Result<String> {
    let value = value.trim();
    let id = if is_numeric_id(value) {
        Some(value.to_owned())
    } else {
        status_url_id(value)
    };
    id.with_context(|| format!("Not a post id or the URL of a post on X: {value:?}"))
}

fn status_url_id(value: &str) -> Option<String> {
    let url = match value.split_once("://") {
        Some(_) => Url::parse(value),
        None => Url::parse(&format!("https://{value}")),
    }
    .ok()?;
    let host = url.host_str()?;
    let host = ["www.", "mobile."]
        .iter()
        .find_map(|prefix| host.strip_prefix(prefix))
        .unwrap_or(host);
    if !matches!(host, "x.com" | "twitter.com") {
        return None;
    }
    let segments = url.path_segments()?;
    segments
        .clone()
        .zip(segments.skip(1))
        .find(|(name, id)| *name == "status" && is_numeric_id(id))
        .map(|(_, id)| id.to_owned())
}

pub fn is_numeric_id(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_digit())
}

/// Parse an RFC 3339 timestamp or the legacy `Fri Jan 26 15:44:36 +0000 2024` format.
pub fn parse_x_timestamp(value: &str) -> Result<i64> {
    let value = value.trim();
    value
        .parse::<Timestamp>()
        .or_else(|_| Timestamp::strptime("%a %b %d %H:%M:%S %z %Y", value))
        .map(Timestamp::as_second)
        .with_context(|| format!("Unrecognized timestamp: {value:?}"))
}

/// Normalize `" @NASA "` to `"nasa"`, rejecting anything that is not a plain handle.
pub fn normalize_handle(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let handle = trimmed
        .strip_prefix('@')
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    ensure!(!handle.is_empty(), "Handle is empty");
    ensure!(
        handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "Handle {value:?} may only contain letters, digits and underscores"
    );
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_timestamp_formats() -> Result<()> {
        let expected = 1_706_283_876;
        for value in [
            "2024-01-26T15:44:36Z",
            "2024-01-26T15:44:36.000Z",
            "2024-01-26T12:44:36-03:00",
            "Fri Jan 26 15:44:36 +0000 2024",
            "Fri Jan 26 12:44:36 -0300 2024",
        ] {
            assert_eq!(parse_x_timestamp(value)?, expected, "{value}");
        }
        assert!(parse_x_timestamp("yesterday").is_err());
        Ok(())
    }

    #[test]
    fn finds_the_post_id() -> Result<()> {
        for value in [
            " 123 ",
            "https://x.com/alice/status/123",
            "https://twitter.com/alice/status/123?s=20&t=abc",
            "http://www.x.com/i/web/status/123/",
            "mobile.twitter.com/alice/status/123/photo/1",
            "https://x.com/status/status/123",
        ] {
            assert_eq!(parse_post_id(value)?, "123", "{value}");
        }
        for value in [
            "",
            "alice",
            "12a",
            "-1",
            "https://x.com/alice",
            "https://x.com/alice/status/",
            "https://x.com/alice/status/12a",
            "https://notx.com/alice/status/123",
            "https://example.com/?u=https://x.com/alice/status/123",
        ] {
            assert!(parse_post_id(value).is_err(), "{value:?}");
        }
        Ok(())
    }

    #[test]
    fn normalizes_and_validates_handles() -> Result<()> {
        assert_eq!(normalize_handle("  @NASA_Hubble ")?, "nasa_hubble");
        for value in ["", " @ ", "a b", "../etc", "naïve", "@@x"] {
            assert!(normalize_handle(value).is_err(), "{value:?}");
        }
        Ok(())
    }
}
