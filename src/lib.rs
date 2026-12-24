//! Mirror X (Twitter) posts, media and profiles to Nostr relays.
//!
//! Posts are ingested from a pluggable [`source::PostSource`] into a durable SQLite
//! outbox ([`store::Store`]) and published from there, so a failed publish is retried
//! instead of lost.

#![forbid(unsafe_code)]

pub mod config;
pub mod format;
pub mod keys;
pub mod media;
pub mod model;
pub mod nostr;
pub mod source;
pub mod store;
pub mod sync;
