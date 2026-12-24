//! Media download and re-hosting on Blossom servers (BUD-01/BUD-02).

use crate::format::PublishedMedia;
use crate::model::MediaItem;
use crate::store::{CachedMedia, Store};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use jiff::{Timestamp, fmt::rfc2822};
use nostr_sdk::prelude::{Event, EventBuilder, FinalizeEvent, Keys, Kind, Tag};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tracing::{debug, warn};
use url::Url;

const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const AUTH_LIFETIME_SECS: i64 = 300;
const UPLOAD_ATTEMPTS: u32 = 3;
/// A server that asks for a longer pause is skipped instead.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
const OCTET_STREAM: &str = "application/octet-stream";

pub struct MediaUploader {
    http: Client,
    servers: Vec<String>,
    require_blossom: bool,
    max_bytes: u64,
    retry_delay: Duration,
}

/// The parts of a BUD-02 blob descriptor that are used.
#[derive(Deserialize)]
struct BlobDescriptor {
    url: String,
    #[serde(default)]
    sha256: Option<String>,
}

enum UploadError {
    /// Worth another attempt on the same server, after the server's own delay if it gave one.
    Retry(anyhow::Error, Option<Duration>),
    Fatal(anyhow::Error),
}

impl MediaUploader {
    pub fn new(servers: &[String], require_blossom: bool, max_bytes: u64) -> Result<Self> {
        let http = Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .context("Failed to build the media HTTP client")?;
        Ok(Self {
            http,
            servers: servers.to_vec(),
            require_blossom,
            max_bytes,
            retry_delay: Duration::from_secs(1),
        })
    }

    /// Pause before the second attempt on a server; it doubles after that.
    pub fn with_retry_delay(mut self, retry_delay: Duration) -> Self {
        self.retry_delay = retry_delay;
        self
    }

    /// Re-host one media item, or keep its original URL when there is no Blossom server or
    /// none worked and Blossom is not required.
    pub async fn publish(
        &self,
        store: &Store,
        keys: &Keys,
        item: &MediaItem,
        now: i64,
    ) -> Result<PublishedMedia> {
        if self.servers.is_empty() {
            return Ok(item.into());
        }
        match self.rehost(store, keys, item, now).await {
            Ok(media) => Ok(PublishedMedia {
                url: media.blossom_url,
                mime_type: media.mime_type,
                sha256: Some(media.sha256),
            }),
            Err(error) if self.require_blossom => Err(error),
            Err(error) => {
                warn!("Falling back to the original media URL: {error:#}");
                Ok(item.into())
            }
        }
    }

    async fn rehost(
        &self,
        store: &Store,
        keys: &Keys,
        item: &MediaItem,
        now: i64,
    ) -> Result<CachedMedia> {
        let source_url = &item.url;
        if let Some(cached) = store.media_by_url(source_url)? {
            return Ok(cached);
        }
        let (bytes, mime_type) = self.download(item).await?;
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let media = match store.media_by_sha256(&sha256)? {
            Some(cached) => cached,
            None => {
                let size_bytes = i64::try_from(bytes.len()).context("Media is too large")?;
                let blossom_url = self
                    .upload(keys, &bytes, &sha256, mime_type.as_deref())
                    .await
                    .with_context(|| format!("Failed to upload {source_url}"))?;
                CachedMedia {
                    sha256,
                    mime_type,
                    size_bytes,
                    blossom_url,
                }
            }
        };
        store.cache_media(source_url, &media, now)?;
        Ok(media)
    }

    async fn download(&self, item: &MediaItem) -> Result<(Vec<u8>, Option<String>)> {
        let url = &item.url;
        let max_bytes = self.max_bytes;
        let mut response = self
            .http
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(|| format!("Failed to download {url}"))?;
        let content_type = header(response.headers(), CONTENT_TYPE.as_str())
            .and_then(|value| value.split(';').next())
            .map(|value| value.trim().to_ascii_lowercase());
        ensure!(
            !content_type
                .as_deref()
                .is_some_and(|value| value.starts_with("text/")),
            "{url} returned a text page instead of media"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("Failed to download {url}"))?
        {
            bytes.extend_from_slice(&chunk);
            ensure!(
                bytes.len() as u64 <= max_bytes,
                "{url} is larger than {max_bytes} bytes"
            );
        }
        ensure!(!bytes.is_empty(), "{url} is empty");
        let mime_type = content_type
            .filter(|value| value != OCTET_STREAM)
            .or_else(|| item.mime_type.clone())
            .or_else(|| mime_from_url(url));
        Ok((bytes, mime_type))
    }

    /// Try every server in order and return the URL from the first that accepts the blob.
    async fn upload(
        &self,
        keys: &Keys,
        bytes: &[u8],
        sha256: &str,
        mime_type: Option<&str>,
    ) -> Result<String> {
        let mut errors = Vec::new();
        for server in &self.servers {
            match self.upload_to(server, keys, bytes, sha256, mime_type).await {
                Ok(url) => return Ok(url),
                Err(error) => {
                    warn!("Blossom server {server} failed: {error:#}");
                    errors.push(format!("{server}: {error:#}"));
                }
            }
        }
        let errors = errors.join("; ");
        bail!("No Blossom server accepted the upload ({errors})")
    }

    async fn upload_to(
        &self,
        server: &str,
        keys: &Keys,
        bytes: &[u8],
        sha256: &str,
        mime_type: Option<&str>,
    ) -> Result<String> {
        let mut delay = self.retry_delay;
        let mut attempt = 1;
        loop {
            match self
                .try_upload(server, keys, bytes, sha256, mime_type)
                .await
            {
                Ok(url) => return Ok(url),
                Err(UploadError::Fatal(error)) => return Err(error),
                Err(UploadError::Retry(error, retry_after)) => {
                    let wait = retry_after.unwrap_or(delay);
                    if attempt >= UPLOAD_ATTEMPTS || wait > MAX_RETRY_DELAY {
                        return Err(error);
                    }
                    debug!("Retrying {server} in {wait:?}: {error:#}");
                    tokio::time::sleep(wait).await;
                    delay *= 2;
                    attempt += 1;
                }
            }
        }
    }

    async fn try_upload(
        &self,
        server: &str,
        keys: &Keys,
        bytes: &[u8],
        sha256: &str,
        mime_type: Option<&str>,
    ) -> Result<String, UploadError> {
        let server = server.trim_end_matches('/');
        // Signed per attempt, so a late retry never carries an expired authorization.
        let auth =
            upload_auth(keys, sha256, Timestamp::now().as_second()).map_err(UploadError::Fatal)?;
        let response = self
            .http
            .put(format!("{server}/upload"))
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, mime_type.unwrap_or(OCTET_STREAM))
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(|error| UploadError::Retry(error.into(), None))?;
        let status = response.status();
        if !status.is_success() {
            let reason = header(response.headers(), "x-reason").unwrap_or("no reason given");
            let error = anyhow::anyhow!("HTTP {status}: {reason}");
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                return Err(UploadError::Retry(error, retry_after(response.headers())));
            }
            return Err(UploadError::Fatal(error));
        }
        let blob: BlobDescriptor = response
            .json()
            .await
            .context("Invalid blob descriptor")
            .map_err(UploadError::Fatal)?;
        check_blob(blob, sha256).map_err(UploadError::Fatal)
    }
}

/// The server must have stored the exact bytes, because the note advertises their hash.
fn check_blob(blob: BlobDescriptor, sha256: &str) -> Result<String> {
    if let Some(stored) = &blob.sha256 {
        ensure!(
            stored.eq_ignore_ascii_case(sha256),
            "The server stored different bytes: {stored}"
        );
    }
    let url = blob.url;
    let parsed = Url::parse(&url).with_context(|| format!("Invalid blob URL {url:?}"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "Blob URL {url} is not HTTP"
    );
    Ok(url)
}

/// `Authorization` header value: a signed Kind 24242 event that allows one upload.
fn upload_auth(keys: &Keys, sha256: &str, now: i64) -> Result<String> {
    let expiration = (now + AUTH_LIFETIME_SECS).to_string();
    let event: Event = EventBuilder::new(Kind::BlossomAuth, "Upload media")
        .tags([
            Tag::custom("t", ["upload"]),
            Tag::custom("x", [sha256]),
            Tag::custom("expiration", [expiration]),
        ])
        .finalize(keys)
        .context("Failed to sign the Blossom authorization")?;
    let json = serde_json::to_string(&event).context("Failed to serialize the authorization")?;
    let token = STANDARD.encode(json);
    Ok(format!("Nostr {token}"))
}

impl From<&MediaItem> for PublishedMedia {
    /// The original URL, for media that is not re-hosted.
    fn from(item: &MediaItem) -> Self {
        Self {
            url: item.url.clone(),
            mime_type: item.mime_type.clone().or_else(|| mime_from_url(&item.url)),
            sha256: None,
        }
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// `Retry-After` in either of its forms: seconds or an HTTP date.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = header(headers, RETRY_AFTER.as_str())?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = rfc2822::DateTimeParser::new().parse_timestamp(value).ok()?;
    let wait = date.duration_since(Timestamp::now());
    Some(wait.try_into().unwrap_or_default())
}

/// Guess from the extension, or from `?format=jpg` as used by pbs.twimg.com.
fn mime_from_url(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let extension = Path::new(url.path())
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_owned)
        .or_else(|| {
            url.query_pairs()
                .find(|(key, _)| key == "format")
                .map(|(_, value)| value.into_owned())
        })?;
    let mime_type = match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        _ => return None,
    };
    Some(mime_type.to_owned())
}
