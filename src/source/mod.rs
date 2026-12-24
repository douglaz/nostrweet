//! Pluggable post sources.

pub mod apify;
pub mod fixture;
pub mod fxtwitter;
mod parse;

use crate::model::{AuthorProfile, CanonicalPost, TimelineQuery};
use anyhow::{Context, Result};
use async_trait::async_trait;
use tracing::warn;

/// One page of a timeline.
#[derive(Debug, Default)]
pub struct Timeline {
    pub posts: Vec<CanonicalPost>,
    /// The source hit the query limit, so older matching posts may be missing.
    pub truncated: bool,
}

#[async_trait]
pub trait PostSource: Send + Sync {
    /// Stable name stored with every post.
    fn name(&self) -> &str;

    async fn fetch_timeline(&self, query: &TimelineQuery) -> Result<Timeline>;

    /// `None` when the source cannot provide profiles. `author_id` is the numeric X user id, if
    /// known.
    async fn fetch_profile(
        &self,
        _handle: &str,
        _author_id: Option<&str>,
    ) -> Result<Option<AuthorProfile>> {
        Ok(None)
    }
}

/// Asks a second source when the first one fails.
pub struct FallbackSource {
    name: String,
    primary: Box<dyn PostSource>,
    fallback: Box<dyn PostSource>,
}

impl FallbackSource {
    pub fn new(primary: Box<dyn PostSource>, fallback: Box<dyn PostSource>) -> Self {
        Self {
            name: format!(
                "{primary} or {fallback}",
                primary = primary.name(),
                fallback = fallback.name()
            ),
            primary,
            fallback,
        }
    }

    fn warn(&self, error: &anyhow::Error) {
        warn!(
            "{primary} failed, falling back to {fallback}: {error:#}",
            primary = self.primary.name(),
            fallback = self.fallback.name()
        );
    }
}

#[async_trait]
impl PostSource for FallbackSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn fetch_timeline(&self, query: &TimelineQuery) -> Result<Timeline> {
        match self.primary.fetch_timeline(query).await {
            Ok(timeline) => Ok(timeline),
            Err(error) => {
                self.warn(&error);
                self.fallback
                    .fetch_timeline(query)
                    .await
                    .with_context(|| format!("The fallback failed as well, after: {error:#}"))
            }
        }
    }

    async fn fetch_profile(
        &self,
        handle: &str,
        author_id: Option<&str>,
    ) -> Result<Option<AuthorProfile>> {
        let primary = self.primary.fetch_profile(handle, author_id).await;
        match &primary {
            Ok(Some(_)) => return primary,
            Ok(None) => {}
            Err(error) => self.warn(error),
        }
        match self.fallback.fetch_profile(handle, author_id).await? {
            Some(profile) => Ok(Some(profile)),
            // Not knowing of any profile must not hide that the primary source failed.
            None => primary,
        }
    }
}
