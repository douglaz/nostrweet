//! TOML configuration with secrets from the environment.

use crate::keys::Mnemonic;
use crate::model::normalize_handle;
use crate::source::apify::{self, ApifyPreset, ApifySource};
use crate::source::fixture::FixtureSource;
use crate::source::fxtwitter::{self, FxTwitterClient};
use crate::source::{FallbackSource, PostSource};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use url::Url;

pub const EXAMPLE: &str = include_str!("../nostrweet.example.toml");

/// Deliberately not `Debug`: it can hold secrets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub accounts: Vec<String>,
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default = "default_database")]
    pub database: PathBuf,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u32,
    #[serde(default = "default_overlap")]
    pub overlap_secs: u32,
    #[serde(default = "default_max_posts")]
    pub max_posts_per_poll: usize,
    #[serde(default)]
    pub source: SourceConfig,
    #[serde(default)]
    pub fxtwitter: FxTwitterConfig,
    #[serde(default)]
    pub media: MediaConfig,
    /// Overridden by `NOSTRWEET_MNEMONIC`.
    mnemonic: Option<String>,
    /// Overridden by `APIFY_TOKEN`.
    apify_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceConfig {
    Apify {
        preset: ApifyPreset,
        #[serde(default = "default_apify_url")]
        base_url: String,
    },
    Fixture {
        path: PathBuf,
        preset: Option<ApifyPreset>,
    },
    #[serde(rename = "fxtwitter")]
    FxTwitter {},
    /// Uses the second source when the first one fails.
    Fallback {
        primary: Box<SourceConfig>,
        fallback: Box<SourceConfig>,
    },
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self::Apify {
            preset: ApifyPreset::DanekTimeline,
            base_url: default_apify_url(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FxTwitterConfig {
    /// Fetch the profiles that the source cannot provide. The `fxtwitter` source and
    /// `nostrweet fetch` work regardless.
    pub enabled: bool,
    pub base_url: String,
}

impl Default for FxTwitterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: fxtwitter::DEFAULT_BASE_URL.to_owned(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    pub blossom_servers: Vec<String>,
    pub require_blossom: bool,
    pub max_size_mb: u32,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            blossom_servers: Vec::new(),
            require_blossom: false,
            max_size_mb: 50,
        }
    }
}

fn default_database() -> PathBuf {
    PathBuf::from("nostrweet.db")
}

fn default_poll_interval() -> u32 {
    900
}

fn default_overlap() -> u32 {
    3600
}

fn default_max_posts() -> usize {
    50
}

fn default_apify_url() -> String {
    apify::DEFAULT_BASE_URL.to_owned()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let toml = std::fs::read_to_string(path).with_context(|| {
            format!(
                "Failed to read {path} (create one with `nostrweet init-config`)",
                path = path.display()
            )
        })?;
        Self::parse(&toml, |name| std::env::var(name).ok())
            .with_context(|| format!("Invalid configuration in {path}", path = path.display()))
    }

    /// Parse and validate. `env` looks up environment variables.
    pub fn parse(toml: &str, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let mut config: Self = toml::from_str(toml).map_err(|error| {
            // The full error quotes the offending line, which could be a secret.
            let line = error
                .span()
                .and_then(|span| toml.get(..span.start))
                .map_or(1, |before| before.matches('\n').count() + 1);
            anyhow!("line {line}: {message}", message = error.message())
        })?;
        // Mounted secret files often end with a newline.
        let env = |name| {
            env(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        config.mnemonic = env("NOSTRWEET_MNEMONIC").or(config.mnemonic);
        config.apify_token = env("APIFY_TOKEN").or(config.apify_token);
        config.validate()?;
        Ok(config)
    }

    fn validate(&mut self) -> Result<()> {
        for account in &mut self.accounts {
            *account = normalize_handle(account)?;
        }
        let mut seen = std::collections::BTreeSet::new();
        self.accounts.retain(|account| seen.insert(account.clone()));
        for relay in &self.relays {
            ensure_url(relay, &["wss", "ws"])?;
        }
        for server in &self.media.blossom_servers {
            ensure_url(server, &["https", "http"])?;
        }
        ensure_url(&self.fxtwitter.base_url, &["https", "http"])?;
        ensure!(
            !self.media.require_blossom || !self.media.blossom_servers.is_empty(),
            "media.require_blossom needs at least one entry in media.blossom_servers"
        );
        ensure!(
            self.media.max_size_mb > 0,
            "media.max_size_mb must not be 0"
        );
        ensure!(
            self.max_posts_per_poll > 0,
            "max_posts_per_poll must not be 0"
        );
        ensure!(
            self.poll_interval_secs > 0,
            "poll_interval_secs must not be 0"
        );
        Ok(())
    }

    pub fn build_source(&self) -> Result<Box<dyn PostSource>> {
        self.build(&self.source)
    }

    fn build(&self, source: &SourceConfig) -> Result<Box<dyn PostSource>> {
        Ok(match source {
            SourceConfig::Apify { preset, base_url } => {
                let token = self
                    .apify_token
                    .as_deref()
                    .context("Set APIFY_TOKEN to fetch posts from Apify")?;
                Box::new(ApifySource::new(*preset, base_url, token)?)
            }
            SourceConfig::Fixture { path, preset } => Box::new(FixtureSource::load(path, *preset)?),
            SourceConfig::FxTwitter {} => Box::new(self.fxtwitter_client()?),
            SourceConfig::Fallback { primary, fallback } => Box::new(FallbackSource::new(
                self.build(primary)?,
                self.build(fallback)?,
            )),
        })
    }

    pub fn fxtwitter_client(&self) -> Result<FxTwitterClient> {
        FxTwitterClient::new(&self.fxtwitter.base_url)
    }

    pub fn mnemonic(&self) -> Result<Mnemonic> {
        let phrase = self
            .mnemonic
            .as_deref()
            .context("Set NOSTRWEET_MNEMONIC to derive the account keys")?;
        Mnemonic::parse(phrase)
    }
}

fn ensure_url(value: &str, schemes: &[&str]) -> Result<()> {
    let url = Url::parse(value).with_context(|| format!("Invalid URL {value:?}"))?;
    ensure!(
        schemes.contains(&url.scheme()),
        "URL {value:?} must start with {expected}://",
        expected = schemes.join(":// or ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_is_valid() -> Result<()> {
        let config = Config::parse(EXAMPLE, |_| None)?;
        assert_eq!(config.accounts, ["nasa"]);
        for source in [&config.source, &SourceConfig::default()] {
            let is_danek = matches!(
                source,
                SourceConfig::Apify {
                    preset: ApifyPreset::DanekTimeline,
                    ..
                }
            );
            assert!(is_danek, "{source:?}");
        }
        assert!(
            config.mnemonic().is_err(),
            "the example must hold no secret"
        );
        Ok(())
    }

    #[test]
    fn environment_overrides_file_secrets() -> Result<()> {
        let toml = "accounts = ['@NASA', 'nasa']\nmnemonic = 'file'\napify_token = 'file'";
        let config = Config::parse(toml, |name| {
            (name == "APIFY_TOKEN").then(|| " env\n".to_owned())
        })?;
        assert_eq!(config.accounts, ["nasa"]);
        assert_eq!(config.apify_token.as_deref(), Some("env"));
        assert_eq!(config.mnemonic.as_deref(), Some("file"));
        Ok(())
    }

    #[test]
    fn rejects_mistakes_without_quoting_secrets() {
        for (toml, expected) in [
            ("acounts = []", "unknown field"),
            ("relays = ['https://relay.example']", "must start with"),
            ("[media]\nrequire_blossom = true", "blossom_servers"),
            (
                "[source]\ntype = 'fxtwitter'\nenabled = true",
                "unknown field",
            ),
            ("[fxtwitter]\nbase_url = 'x.example'", "Invalid URL"),
            ("accounts = []\nmnemonic = 'secret phrase", "line 2"),
        ] {
            let error = Config::parse(toml, |_| None).err();
            let error = format!("{error:?}");
            assert!(error.contains(expected), "{toml}: {error}");
            assert!(!error.contains("secret phrase"), "{error}");
        }
    }
}
