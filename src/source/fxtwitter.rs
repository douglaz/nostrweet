//! Posts and profiles from the free FxTwitter API (v2).

use super::{PostSource, Timeline, parse};
use crate::model::{
    AuthorProfile, CanonicalPost, ExpandedLink, MediaItem, PostReference, ReferencedPost,
    TimelineQuery, normalize_handle, parse_x_timestamp, post_url,
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::time::Duration;
use tracing::{debug, info};

pub const DEFAULT_BASE_URL: &str = "https://api.fxtwitter.com";

const NAME: &str = "fxtwitter";
/// The API blocks the user agents of browsers.
const USER_AGENT: &str = "nostrweet/2.0";
const TIMEOUT: Duration = Duration::from_secs(30);
/// The largest page the API serves.
const MAX_PAGE_SIZE: usize = 100;

/// A post with the profile of its author, if the answer held one.
pub type FetchedPost = (CanonicalPost, Option<AuthorProfile>);

pub struct FxTwitterClient {
    base_url: String,
    http: Client,
}

impl FxTwitterClient {
    pub fn new(base_url: &str) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(TIMEOUT)
            .build()
            .context("Failed to build the FxTwitter HTTP client")?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            http,
        })
    }

    pub async fn fetch_status(&self, id: &str) -> Result<FetchedPost> {
        let answer = self.get(&format!("/2/status/{id}"), &[]).await?;
        fetched_post(&answer["status"]).with_context(|| format!("Post {id} is not available"))
    }

    /// The thread around a post, or just the post if it is not part of one.
    pub async fn fetch_thread(&self, id: &str) -> Result<Vec<FetchedPost>> {
        let answer = self.get(&format!("/2/thread/{id}"), &[]).await?;
        let thread = match answer["thread"].as_array() {
            Some(thread) if !thread.is_empty() => thread.as_slice(),
            _ => std::slice::from_ref(&answer["status"]),
        };
        let posts = parse::usable(NAME, thread.iter().filter(|s| !is_tombstone(s)), |status| {
            fetched_post(status)
        })?;
        ensure!(!posts.is_empty(), "Post {id} is not available");
        Ok(posts)
    }

    pub async fn fetch_profile_by_id(&self, author_id: &str) -> Result<Option<AuthorProfile>> {
        self.fetch_user(&format!("id:{author_id}")).await
    }

    /// `account` is a handle or `id:<numeric id>`.
    async fn fetch_user(&self, account: &str) -> Result<Option<AuthorProfile>> {
        let answer = self.get(&format!("/2/profile/{account}"), &[]).await?;
        Ok(profile(&answer["user"]))
    }

    /// The JSON answer. Errors can look like empty results, so both the HTTP status and the code
    /// in the body must say that all went well.
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let base_url = &self.base_url;
        debug!("Requesting {path} from FxTwitter");
        let response = self
            .http
            .get(format!("{base_url}{path}"))
            .query(query)
            .send()
            .await
            .with_context(|| format!("FxTwitter request for {path} failed"))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .with_context(|| format!("Failed to read the FxTwitter response (HTTP {status})"))?;
        let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
        let code = &answer["code"];
        if status != StatusCode::OK || code != 200 {
            let message = answer["message"].as_str().unwrap_or("no details");
            bail!("FxTwitter refused {path} (HTTP {status}, code {code}): {message}");
        }
        Ok(answer)
    }
}

#[async_trait]
impl PostSource for FxTwitterClient {
    fn name(&self) -> &str {
        NAME
    }

    async fn fetch_timeline(&self, query: &TimelineQuery) -> Result<Timeline> {
        let account = account(&query.handle, query.author_id.as_deref());
        let path = format!("/2/profile/{account}/statuses");
        let mut timeline = Timeline::default();
        let mut fetched = 0;
        let mut cursor: Option<String> = None;
        while fetched < query.limit {
            let count = (query.limit - fetched).min(MAX_PAGE_SIZE).to_string();
            let mut params = vec![("count", count.as_str())];
            params.extend(cursor.as_deref().map(|cursor| ("cursor", cursor)));
            let page = self.get(&path, &params).await?;
            let results = page["results"]
                .as_array()
                .context("FxTwitter returned no list of posts")?;
            // A repost comes with the id and date of the original instead of its own, so it can
            // neither be put in order nor be told from the original.
            let (reposts, own): (Vec<_>, Vec<_>) = results
                .iter()
                .filter(|status| !is_tombstone(status))
                .partition(|status| status["reposted_by"].is_object());
            if !reposts.is_empty() {
                let count = reposts.len();
                info!("Skipping {count} reposts in the timeline of {account}");
            }
            timeline.posts.extend(parse::usable(NAME, own, post)?);
            fetched += results.len();

            let next = parse::string(&page, &["/cursor/bottom"]);
            let is_last = results.is_empty() || next.is_none() || next == cursor;
            timeline.truncated = !is_last;
            cursor = next;
            // One older post proves nothing: it can be the pinned one.
            let is_older = |post: &&CanonicalPost| {
                query
                    .since_timestamp
                    .is_some_and(|since| post.created_at < since)
            };
            if is_last || timeline.posts.iter().filter(is_older).count() > 1 {
                break;
            }
        }
        if let Some(CanonicalPost { author_handle, .. }) = timeline.posts.first() {
            ensure_same_handle(&query.handle, author_handle)?;
        }
        Ok(timeline)
    }

    async fn fetch_profile(
        &self,
        handle: &str,
        author_id: Option<&str>,
    ) -> Result<Option<AuthorProfile>> {
        let profile = match author_id {
            Some(id) => self.fetch_profile_by_id(id).await?,
            None => self.fetch_user(handle).await?,
        };
        if let Some(profile) = &profile {
            ensure_same_handle(handle, &profile.handle)?;
        }
        Ok(profile)
    }
}

/// An id still finds an account that was renamed, but its handle may be somebody else's now.
fn ensure_same_handle(handle: &str, found: &str) -> Result<()> {
    ensure!(found == handle, "The account of @{handle} is now @{found}");
    Ok(())
}

fn account(handle: &str, author_id: Option<&str>) -> String {
    author_id.map_or_else(|| handle.to_owned(), |id| format!("id:{id}"))
}

/// Placeholder for a post that was deleted or is not public.
fn is_tombstone(status: &Value) -> bool {
    status["type"] == "tombstone"
}

fn fetched_post(status: &Value) -> Result<FetchedPost> {
    // An author with nothing but a name must not replace a full profile.
    let author = profile(&status["author"])
        .filter(|profile| profile.bio.is_some() || profile.avatar_url.is_some());
    Ok((post(status)?, author))
}

fn post(status: &Value) -> Result<CanonicalPost> {
    let id = parse::post_id(status).context("Status has no post id")?;
    let author_handle =
        handle(&status["author"]).with_context(|| format!("Post {id} has no author"))?;
    let created_at = match status["created_timestamp"].as_i64() {
        Some(timestamp) => timestamp,
        None => parse::string(status, &["/created_at"])
            .context("No creation time")
            .and_then(|date| parse_x_timestamp(&date))
            .with_context(|| format!("Post {id} has a bad date"))?,
    };
    let mut links = links(status);
    let quote = &status["quote"];
    let reference = if quote.is_object() {
        links.extend(self::links(quote));
        Some(PostReference::Quote(ReferencedPost {
            id: parse::post_id(quote),
            author_handle: handle(&quote["author"]),
            text: article(quote, false).unwrap_or_else(|| text(quote)),
            media: media(quote),
        }))
    } else {
        reply(&status["replying_to"])
    };
    Ok(CanonicalPost {
        url: post_url(Some(&author_handle), &id),
        id,
        source: NAME.to_owned(),
        author_handle,
        author_name: parse::string(status, &["/author/name"]),
        author_id: parse::author_id(status),
        created_at,
        text: article(status, true).unwrap_or_else(|| text(status)),
        links,
        media: media(status),
        mentions: facets(status, "mention")
            .filter_map(|facet| normalize_handle(facet["original"].as_str()?).ok())
            .collect(),
        reference,
        raw_json: status.clone(),
    })
}

fn handle(user: &Value) -> Option<String> {
    normalize_handle(user["screen_name"].as_str()?).ok()
}

/// The text as X stores it, which the links refer to. The plain `text` is already decoded.
fn text(status: &Value) -> String {
    parse::string(status, &["/raw_text/text"])
        .or_else(|| parse::string(status, &["/text"]).map(|text| encode(&text)))
        .unwrap_or_default()
}

/// Canonical text has HTML entities, so plain text must be encoded to come out unchanged.
fn encode(text: &str) -> String {
    text.replace('&', "&amp;")
}

/// Title and body of an X Article, whose post is only a link to it. A quoted article is cut down
/// to its preview.
fn article(status: &Value, with_body: bool) -> Option<String> {
    let article = status.get("article")?;
    let body = parse::elements(article, &["/content/blocks"])
        .filter(|_| with_body)
        .filter_map(|block| Some(block["text"].as_str()?.trim()))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let body = Some(body)
        .filter(|body| !body.is_empty())
        .or_else(|| parse::string(article, &["/preview_text"]));
    let sections: Vec<String> = parse::string(article, &["/title"])
        .into_iter()
        .chain(body)
        .collect();
    (!sections.is_empty()).then(|| encode(&sections.join("\n\n")))
}

fn facets<'a>(status: &'a Value, kind: &'static str) -> impl Iterator<Item = &'a Value> {
    parse::elements(status, &["/raw_text/facets"]).filter(move |facet| facet["type"] == kind)
}

fn links(status: &Value) -> Vec<ExpandedLink> {
    facets(status, "url")
        .chain(facets(status, "media"))
        .filter_map(|facet| {
            Some(ExpandedLink {
                short_url: parse::string(facet, &["/original"])?,
                expanded_url: parse::string(facet, &["/replacement"])?,
            })
        })
        .collect()
}

fn reply(replying_to: &Value) -> Option<PostReference> {
    let id = parse::string(replying_to, &["/post", "/status"]);
    let author_handle = handle(replying_to);
    (id.is_some() || author_handle.is_some()).then(|| {
        PostReference::Reply(ReferencedPost {
            id,
            author_handle,
            ..Default::default()
        })
    })
}

fn media(status: &Value) -> Vec<MediaItem> {
    let photos = parse::elements(status, &["/media/photos"]).filter_map(|photo| {
        Some(MediaItem {
            url: parse::string(photo, &["/url"])?,
            mime_type: None,
        })
    });
    let videos = parse::elements(status, &["/media/videos"]).filter_map(|video| {
        Some(MediaItem {
            url: best_mp4(video)?,
            mime_type: Some("video/mp4".to_owned()),
        })
    });
    photos.chain(videos).collect()
}

fn best_mp4(video: &Value) -> Option<String> {
    let is_mp4 = video["format"] == "video/mp4";
    let url = parse::string(video, &["/url"]);
    url.filter(|url| is_mp4 || url.contains(".mp4"))
        .or_else(|| {
            parse::elements(video, &["/formats"])
                .filter(|format| format["container"] == "mp4")
                .max_by_key(|format| format["bitrate"].as_u64())
                .and_then(|format| parse::string(format, &["/url"]))
        })
}

fn profile(user: &Value) -> Option<AuthorProfile> {
    Some(AuthorProfile {
        handle: handle(user)?,
        display_name: parse::string(user, &["/name"]),
        bio: parse::string(user, &["/description"]),
        // Profiles name the 48 pixel version, the authors of posts a larger one.
        avatar_url: parse::string(user, &["/avatar_url"])
            .map(|url| url.replace("_normal.", "_200x200.")),
        banner_url: parse::string(user, &["/banner_url"]),
        website: parse::string(user, &["/website/url"]),
        raw_json: user.clone(),
    })
}
