//! Posts from Apify actors, run synchronously over HTTP.

use super::{PostSource, Timeline, parse};
use crate::model::{AuthorProfile, CanonicalPost, TimelineQuery};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use jiff::Timestamp;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tracing::debug;

pub const DEFAULT_BASE_URL: &str = "https://api.apify.com";

/// Apify ends a synchronous run after 300 seconds; wait slightly longer for its answer.
const TIMEOUT: Duration = Duration::from_secs(330);

/// Actors with a known input and output shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ApifyPreset {
    /// `automation-lab/twitter-scraper` (has profiles, but may find 0 posts without cookies)
    AutomationLab,
    /// `apidojo/twitter-scraper-lite`
    ApidojoLite,
    /// `danek/twitter-timeline-ppr` (default; timeline only, no profiles)
    #[serde(rename = "danek")]
    #[value(name = "danek")]
    DanekTimeline,
}

impl ApifyPreset {
    pub fn name(self) -> &'static str {
        match self {
            Self::AutomationLab => "apify:automation-lab",
            Self::ApidojoLite => "apify:apidojo-lite",
            Self::DanekTimeline => "apify:danek",
        }
    }

    fn actor(self) -> &'static str {
        match self {
            Self::AutomationLab => "automation-lab~twitter-scraper",
            Self::ApidojoLite => "apidojo~twitter-scraper-lite",
            Self::DanekTimeline => "danek~twitter-timeline-ppr",
        }
    }

    fn timeline_input(self, query: &TimelineQuery) -> Value {
        let TimelineQuery { handle, limit, .. } = query;
        // The actors filter by day; the exact cut-off is applied after parsing.
        let since = query
            .since_timestamp
            .and_then(|since| Timestamp::from_second(since).ok())
            .map(|since| since.strftime("%Y-%m-%d").to_string());
        match (self, since) {
            (Self::AutomationLab, Some(since)) => json!({
                "mode": "user-tweets", "usernames": [handle], "maxResults": limit,
                "sinceDate": since,
            }),
            (Self::AutomationLab, None) => json!({
                "mode": "user-tweets", "usernames": [handle], "maxResults": limit,
            }),
            // Only search terms take a date, and sending both inputs would bill both queries.
            (Self::ApidojoLite, Some(since)) => json!({
                "searchTerms": [format!("from:{handle} since:{since}")],
                "sort": "Latest", "maxItems": limit,
            }),
            (Self::ApidojoLite, None) => json!({
                "twitterHandles": [handle], "sort": "Latest", "maxItems": limit,
            }),
            // This actor has no date filter.
            (Self::DanekTimeline, _) => json!({ "username": handle, "max_posts": limit }),
        }
    }

    /// Parse dataset items, skipping the ones that make no sense.
    /// `handle` is the author of items that do not name one.
    pub fn parse_posts(self, items: &[Value], handle: Option<&str>) -> Result<Vec<CanonicalPost>> {
        parse::posts(self.name(), items, handle)
    }
}

pub struct ApifySource {
    preset: ApifyPreset,
    base_url: String,
    token: String,
    http: Client,
}

impl ApifySource {
    pub fn new(preset: ApifyPreset, base_url: &str, token: &str) -> Result<Self> {
        ensure!(!token.is_empty(), "The Apify token is empty");
        let http = Client::builder()
            .timeout(TIMEOUT)
            .build()
            .context("Failed to build the Apify HTTP client")?;
        Ok(Self {
            preset,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            http,
        })
    }

    async fn run_actor(&self, input: &Value) -> Result<Vec<Value>> {
        let actor = self.preset.actor();
        let base_url = &self.base_url;
        debug!("Running Apify actor {actor} with {input}");
        let response = self
            .http
            .post(format!(
                "{base_url}/v2/actors/{actor}/run-sync-get-dataset-items"
            ))
            .bearer_auth(&self.token)
            .json(input)
            .send()
            .await
            .map_err(|error| {
                let kind = if error.is_timeout() {
                    "timed out"
                } else {
                    "failed to reach the server"
                };
                anyhow::Error::new(error).context(format!("Apify request {kind}"))
            })?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .with_context(|| format!("Failed to read the Apify response (HTTP {status})"))?;
        if !status.is_success() {
            let kind = classify(status);
            let detail = error_detail(&body, &self.token);
            bail!("Apify {kind} (HTTP {status}): {detail}");
        }
        serde_json::from_slice(&body).context("Apify returned something other than a JSON array")
    }
}

fn classify(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 | 403 => "authentication failed",
        402 => "quota or credit exhausted",
        408 => "run timed out",
        429 => "rate limit reached",
        500..=599 => "server error",
        _ => "request rejected",
    }
}

/// Apify's own error message, or the start of whatever came back instead. The token is removed in
/// case the server or a proxy echoes the request.
fn error_detail(body: &[u8], token: &str) -> String {
    let text = String::from_utf8_lossy(body);
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| Some(value.pointer("/error/message")?.as_str()?.to_owned()));
    message
        .as_deref()
        .unwrap_or(&text)
        .replace(token, "<redacted>")
        .chars()
        .take(300)
        .collect()
}

#[async_trait]
impl PostSource for ApifySource {
    fn name(&self) -> &str {
        self.preset.name()
    }

    async fn fetch_timeline(&self, query: &TimelineQuery) -> Result<Timeline> {
        let items = self.run_actor(&self.preset.timeline_input(query)).await?;
        Ok(Timeline {
            posts: self.preset.parse_posts(&items, Some(&query.handle))?,
            truncated: items.len() >= query.limit,
        })
    }

    async fn fetch_profile(
        &self,
        handle: &str,
        _author_id: Option<&str>,
    ) -> Result<Option<AuthorProfile>> {
        if self.preset != ApifyPreset::AutomationLab {
            return Ok(None);
        }
        let input = json!({ "mode": "profiles", "usernames": [handle] });
        let items = self.run_actor(&input).await?;
        items
            .iter()
            .filter_map(parse::profile)
            .find(|profile| profile.handle == handle)
            .with_context(|| format!("Apify returned no profile for @{handle}"))
            .map(Some)
    }
}
