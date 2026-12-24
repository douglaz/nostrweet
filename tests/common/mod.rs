//! Offline stand-ins for the services nostrweet talks to.
#![allow(dead_code, reason = "each test binary uses a different part")]

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use nostr_sdk::prelude::{EventBuilder, EventId, FinalizeEvent, Keys, Kind, PublicKey, Timestamp};
use nostrweet::format::Note;
use nostrweet::model::{CanonicalPost, post_url};
use nostrweet::nostr::NostrPublisher;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
                            abandon abandon abandon about";

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Names are lowercase.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

pub struct Response {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// Minimal HTTP/1.1 server on a loopback port.
pub struct HttpMock {
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl HttpMock {
    /// `respond` gets each request and the number of requests served before it.
    pub async fn start(
        respond: impl Fn(&Request, usize) -> Response + Send + Sync + 'static,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{address}", address = listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Ok(request) = read_request(&mut stream).await else {
                    continue;
                };
                let served = {
                    let mut log = lock(&log);
                    log.push(request.clone());
                    log.len() - 1
                };
                let Response {
                    status,
                    headers,
                    body,
                } = respond(&request, served);
                let mut head = format!(
                    "HTTP/1.1 {status} Mock\r\nconnection: close\r\ncontent-length: {length}\r\n",
                    length = body.len()
                );
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(&[head.as_bytes(), &body].concat()).await;
            }
        });
        Ok(Self { url, requests })
    }

    pub fn requests(&self) -> Vec<Request> {
        lock(&self.requests).clone()
    }
}

async fn read_request(stream: &mut TcpStream) -> Result<Request> {
    let mut data = Vec::new();
    let head_end = loop {
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        if stream.read_buf(&mut data).await? == 0 {
            bail!("Connection closed early");
        }
    };
    let head = String::from_utf8(data[..head_end].to_vec())?;
    let mut lines = head.lines();
    let mut request_line = lines.next().context("Empty request")?.split(' ');
    let method = request_line.next().context("No method")?.to_owned();
    let path = request_line.next().context("No path")?.to_owned();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
        .collect();
    let length: usize = match headers.get("content-length") {
        Some(length) => length.parse()?,
        None => 0,
    };
    let mut body = data.split_off(head_end + 4);
    while body.len() < length {
        if stream.read_buf(&mut body).await? == 0 {
            bail!("Connection closed early");
        }
    }
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Everything a [`MockPublisher`] accepted.
#[derive(Debug, Clone, Default)]
pub struct Accepted {
    pub notes: Vec<(PublicKey, Note, EventId)>,
    pub profiles: Vec<(PublicKey, String)>,
    pub relay_lists: Vec<(PublicKey, Vec<String>)>,
}

/// Text of the notes a [`MockPublisher`] always rejects.
pub const UNWANTED: &str = "unwanted";

/// In-memory relay that can be switched off.
#[derive(Clone, Default)]
pub struct MockPublisher {
    offline: Arc<AtomicBool>,
    refused: Arc<Mutex<Option<Kind>>>,
    /// How long an attempt takes to fail while offline.
    pub timeout: Duration,
    accepted: Arc<Mutex<Accepted>>,
}

impl MockPublisher {
    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
    }

    /// Refuse profiles (`Kind::Metadata`) or relay lists (`Kind::RelayList`), but nothing else.
    pub fn set_refused(&self, kind: Option<Kind>) {
        *lock(&self.refused) = kind;
    }

    fn check_kind(&self, kind: Kind) -> Result<()> {
        ensure!(*lock(&self.refused) != Some(kind), "blocked: {kind}");
        Ok(())
    }

    pub fn accepted(&self) -> Accepted {
        lock(&self.accepted).clone()
    }

    async fn check_online(&self) -> Result<()> {
        if self.offline.load(Ordering::SeqCst) {
            tokio::time::sleep(self.timeout).await;
            bail!("relay outage");
        }
        Ok(())
    }
}

#[async_trait]
impl NostrPublisher for MockPublisher {
    async fn publish_note(&self, keys: &Keys, note: &Note) -> Result<EventId> {
        self.check_online().await?;
        if note.content.starts_with(UNWANTED) {
            bail!("rejected");
        }
        let event = EventBuilder::new(Kind::TextNote, &note.content)
            .tags(note.tags.clone())
            .custom_created_at(Timestamp::from(u64::try_from(note.created_at)?))
            .finalize(keys)?;
        lock(&self.accepted)
            .notes
            .push((keys.public_key(), note.clone(), event.id));
        Ok(event.id)
    }

    async fn find_note_by_source_url(
        &self,
        author: &PublicKey,
        url: &str,
    ) -> Result<Option<EventId>> {
        self.check_online().await?;
        Ok(self
            .accepted()
            .notes
            .into_iter()
            .find(|(key, note, _)| {
                key == author && note.tags.iter().any(|tag| tag.as_slice() == ["r", url])
            })
            .map(|(_, _, id)| id))
    }

    async fn publish_profile(&self, keys: &Keys, metadata: &str) -> Result<()> {
        self.check_online().await?;
        self.check_kind(Kind::Metadata)?;
        lock(&self.accepted)
            .profiles
            .push((keys.public_key(), metadata.to_owned()));
        Ok(())
    }

    async fn publish_relay_list(&self, keys: &Keys, relays: &[String]) -> Result<()> {
        self.check_online().await?;
        self.check_kind(Kind::RelayList)?;
        lock(&self.accepted)
            .relay_lists
            .push((keys.public_key(), relays.to_vec()));
        Ok(())
    }
}

pub fn post(id: &str, handle: &str, created_at: i64, text: &str) -> CanonicalPost {
    CanonicalPost {
        id: id.to_owned(),
        source: "test".to_owned(),
        author_handle: handle.to_owned(),
        author_name: None,
        author_id: None,
        created_at,
        text: text.to_owned(),
        url: post_url(Some(handle), id),
        links: Vec::new(),
        media: Vec::new(),
        mentions: Vec::new(),
        reference: None,
        raw_json: serde_json::Value::Null,
    }
}
