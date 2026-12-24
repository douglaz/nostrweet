//! Pluggable post sources.

pub mod apify;
pub mod fixture;
mod parse;

use crate::model::{AuthorProfile, CanonicalPost, TimelineQuery};
use anyhow::Result;
use async_trait::async_trait;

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

    /// `None` when the source cannot provide profiles.
    async fn fetch_profile(&self, _handle: &str) -> Result<Option<AuthorProfile>> {
        Ok(None)
    }
}
