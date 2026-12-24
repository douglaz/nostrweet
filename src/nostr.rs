//! Thin Nostr publishing layer.

use crate::format::Note;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use nostr_sdk::prelude::{
    Client, Event, EventBuilder, EventId, Filter, FinalizeEvent, Keys, Kind, PublicKey, Tag,
    Timestamp,
};
use std::time::Duration;
use tracing::{debug, warn};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[async_trait]
pub trait NostrPublisher: Send + Sync {
    async fn publish_note(&self, keys: &Keys, note: &Note) -> Result<EventId>;

    /// Find a note by this author that already mirrors `url` (its `r` tag).
    async fn find_note_by_source_url(
        &self,
        author: &PublicKey,
        url: &str,
    ) -> Result<Option<EventId>>;

    /// Publish Kind 0 metadata, given as JSON.
    async fn publish_profile(&self, keys: &Keys, metadata: &str) -> Result<()>;

    /// Publish the NIP-65 relay list.
    async fn publish_relay_list(&self, keys: &Keys, relays: &[String]) -> Result<()>;
}

pub struct NostrSdkPublisher {
    client: Client,
}

impl NostrSdkPublisher {
    /// Connect to the relays. Unreachable ones keep reconnecting in the background.
    pub async fn connect(relays: &[String]) -> Result<Self> {
        ensure!(!relays.is_empty(), "No relays configured");
        // Without verification, a relay that ignores tag filters could pass off any note as the
        // one `find_note_by_source_url` looks for, and the post would never be published.
        let client = Client::builder().verify_subscriptions(true).build();
        for relay in relays {
            client
                .add_relay(relay.as_str())
                .await
                .with_context(|| format!("Failed to add relay {relay}"))?;
        }
        client.connect().and_wait(CONNECT_TIMEOUT).await;
        Ok(Self { client })
    }

    /// Succeeds when at least one relay accepted the event.
    async fn send(&self, event: &Event) -> Result<EventId> {
        let output = self
            .client
            .send_event(event)
            .await
            .context("Failed to send the event")?;
        let failures: Vec<String> = output
            .failed
            .iter()
            .map(|(relay, error)| format!("{relay}: {error}"))
            .collect();
        let failures = failures.join("; ");
        if output.success.is_empty() {
            bail!("No relay accepted the event ({failures})");
        }
        if !failures.is_empty() {
            warn!(
                "Some relays did not accept event {id} ({failures})",
                id = event.id
            );
        }
        debug!("Published event {id}", id = event.id);
        Ok(event.id)
    }
}

fn sign(keys: &Keys, builder: EventBuilder) -> Result<Event> {
    builder.finalize(keys).context("Failed to sign the event")
}

#[async_trait]
impl NostrPublisher for NostrSdkPublisher {
    async fn publish_note(&self, keys: &Keys, note: &Note) -> Result<EventId> {
        let created_at = u64::try_from(note.created_at).context("Post predates 1970")?;
        let builder = EventBuilder::new(Kind::TextNote, &note.content)
            .tags(note.tags.clone())
            .custom_created_at(Timestamp::from(created_at));
        self.send(&sign(keys, builder)?).await
    }

    async fn find_note_by_source_url(
        &self,
        author: &PublicKey,
        url: &str,
    ) -> Result<Option<EventId>> {
        let filter = Filter::new()
            .author(*author)
            .kind(Kind::TextNote)
            .reference(url)
            .limit(1);
        let events = self
            .client
            .fetch_events(filter)
            .timeout(FETCH_TIMEOUT)
            .await
            .with_context(|| format!("Failed to query relays for {url}"))?;
        Ok(events.first().map(|event| event.id))
    }

    async fn publish_profile(&self, keys: &Keys, metadata: &str) -> Result<()> {
        let builder = EventBuilder::new(Kind::Metadata, metadata);
        self.send(&sign(keys, builder)?).await?;
        Ok(())
    }

    async fn publish_relay_list(&self, keys: &Keys, relays: &[String]) -> Result<()> {
        let tags = relays
            .iter()
            .map(|relay| Tag::custom("r", [relay.as_str()]));
        let builder = EventBuilder::new(Kind::RelayList, "").tags(tags);
        self.send(&sign(keys, builder)?).await?;
        Ok(())
    }
}
