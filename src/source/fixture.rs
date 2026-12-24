//! Posts from a local JSON file, for offline runs and `nostrweet import`.

use super::{PostSource, Timeline, apify::ApifyPreset, parse};
use crate::model::{AuthorProfile, CanonicalPost, TimelineQuery, normalize_handle};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

/// Canonical file: `{"posts": [...], "profiles": [...]}`, or just the array of posts.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FixtureSource {
    pub posts: Vec<CanonicalPost>,
    pub profiles: Vec<AuthorProfile>,
}

impl FixtureSource {
    /// Load canonical JSON, or an Apify dataset export when a preset is given.
    pub fn load(path: &Path, preset: Option<ApifyPreset>) -> Result<Self> {
        let json = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read {path}", path = path.display()))?;
        Self::from_json(&json, preset)
            .with_context(|| format!("Failed to parse {path}", path = path.display()))
    }

    fn from_json(json: &str, preset: Option<ApifyPreset>) -> Result<Self> {
        if let Some(preset) = preset {
            let items: Vec<Value> =
                serde_json::from_str(json).context("Expected an array of dataset items")?;
            let (profiles, posts): (Vec<Value>, Vec<Value>) = items
                .into_iter()
                .partition(|item| parse::profile(item).is_some());
            return Ok(Self {
                posts: preset.parse_posts(&posts, None)?,
                profiles: profiles.iter().filter_map(parse::profile).collect(),
            });
        }
        let mut fixture = if json.trim_start().starts_with('[') {
            Self {
                posts: serde_json::from_str(json).context("Expected an array of posts")?,
                profiles: Vec::new(),
            }
        } else {
            serde_json::from_str(json).context("Expected an object with posts and profiles")?
        };
        for post in &mut fixture.posts {
            post.author_handle = normalize_handle(&post.author_handle)
                .with_context(|| format!("Post {id} has a bad author", id = post.id))?;
        }
        for profile in &mut fixture.profiles {
            profile.handle = normalize_handle(&profile.handle).context("Bad profile handle")?;
        }
        Ok(fixture)
    }
}

#[async_trait]
impl PostSource for FixtureSource {
    fn name(&self) -> &str {
        "fixture"
    }

    async fn fetch_timeline(&self, query: &TimelineQuery) -> Result<Timeline> {
        let mut posts: Vec<CanonicalPost> = self
            .posts
            .iter()
            .filter(|post| {
                post.author_handle == query.handle
                    && query
                        .since_timestamp
                        .is_none_or(|since| post.created_at >= since)
            })
            .cloned()
            .collect();
        posts.sort_by_key(|post| std::cmp::Reverse(post.created_at));
        let truncated = posts.len() > query.limit;
        posts.truncate(query.limit);
        Ok(Timeline { posts, truncated })
    }

    async fn fetch_profile(
        &self,
        handle: &str,
        _author_id: Option<&str>,
    ) -> Result<Option<AuthorProfile>> {
        Ok(self
            .profiles
            .iter()
            .find(|profile| profile.handle == handle)
            .cloned())
    }
}
