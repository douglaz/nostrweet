//! Pure rendering of canonical posts and profiles into Nostr notes and metadata.

use crate::model::{AuthorProfile, CanonicalPost, PostReference, ReferencedPost, post_url};
use html_escape::decode_html_entities;
use nostr_sdk::prelude::{PublicKey, Tag, ToBech32};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Public keys of the mirrored accounts, by handle.
pub type KnownAccounts = BTreeMap<String, PublicKey>;

/// Media as it appears in the note: re-hosted, or the original URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedMedia {
    pub url: String,
    pub mime_type: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub content: String,
    pub tags: Vec<Tag>,
    pub created_at: i64,
}

pub fn format_note(post: &CanonicalPost, media: &[PublishedMedia], known: &KnownAccounts) -> Note {
    let body = expand_text(&post.text, post);
    let mut sections = match &post.reference {
        None => vec![body],
        Some(PostReference::Reply(original)) => {
            vec![reference_line("↩️ Reply to", original), body]
        }
        Some(PostReference::Repost(original)) => {
            vec![reference_line("🔁 Repost of", original), body]
        }
        Some(PostReference::Quote(original)) => {
            let line = reference_line("💬 Quote of", original);
            let quoted = expand_text(&original.text, post);
            // The body usually ends with a link to the quoted post, which the line repeats.
            let body = match &original.id {
                Some(id) => strip_status_link(&body, id),
                None => body,
            };
            vec![body, format!("{line}\n{quoted}").trim_end().to_owned()]
        }
    };
    let text = sections.join("\n");
    // Identical files re-hosted from different source URLs share one URL.
    let mut unique_media: Vec<&PublishedMedia> = Vec::new();
    for item in media {
        if !unique_media.iter().any(|known| known.url == item.url) {
            unique_media.push(item);
        }
    }
    let media_urls: Vec<&str> = unique_media
        .iter()
        .map(|item| item.url.as_str())
        .filter(|url| !has_word(&text, url))
        .collect();
    sections.push(media_urls.join("\n"));
    if !has_word(&text, &post.url) {
        sections.push(post.url.clone());
    }
    sections.retain(|section| !section.is_empty());

    let mut mentioned: BTreeSet<PublicKey> = post
        .mentions
        .iter()
        .filter_map(|handle| known.get(handle))
        .copied()
        .collect();
    let content = resolve_mentions(&sections.join("\n\n"), known, &mut mentioned);

    let mut tags = vec![Tag::custom("r", [post.url.as_str()])];
    tags.extend(mentioned.into_iter().map(Tag::public_key));
    tags.extend(unique_media.into_iter().map(imeta_tag));
    tags.push(Tag::custom("client", ["nostrweet"]));
    Note {
        content,
        tags,
        created_at: post.created_at,
    }
}

/// Kind 0 metadata JSON, always carrying the mirror disclaimer.
pub fn format_profile(profile: &AuthorProfile) -> String {
    let handle = &profile.handle;
    let decode = |value: &Option<String>| {
        value
            .as_deref()
            .map(|value| decode_html_entities(value.trim()).into_owned())
            .filter(|value| !value.is_empty())
    };
    let disclaimer = format!("Mirrored from https://x.com/{handle} via nostrweet");
    let about = match decode(&profile.bio) {
        Some(bio) => format!("{bio}\n\n{disclaimer}"),
        None => disclaimer,
    };
    let mut metadata = json!({
        "name": handle,
        "display_name": decode(&profile.display_name).unwrap_or_else(|| handle.clone()),
        "about": about,
    });
    for (key, value) in [
        ("picture", &profile.avatar_url),
        ("banner", &profile.banner_url),
        ("website", &profile.website),
    ] {
        if let Some(value) = value {
            metadata[key] = json!(value);
        }
    }
    metadata.to_string()
}

/// NIP-92 inline metadata.
fn imeta_tag(media: &PublishedMedia) -> Tag {
    let mut fields = vec![format!("url {url}", url = media.url)];
    if let Some(mime_type) = &media.mime_type {
        fields.push(format!("m {mime_type}"));
    }
    if let Some(sha256) = &media.sha256 {
        fields.push(format!("x {sha256}"));
    }
    Tag::custom("imeta", fields)
}

/// Decode HTML entities, then replace short links. In that order, because expanded URLs can
/// hold sequences such as `&lt=1` that must not be decoded.
fn expand_text(text: &str, post: &CanonicalPost) -> String {
    let mut text = decode_html_entities(text).into_owned();
    let mut links: Vec<_> = post.links.iter().collect();
    links.sort_by_key(|link| std::cmp::Reverse(link.short_url.len()));
    for link in links {
        let replacement = if is_own_media_link(&link.expanded_url, post) {
            ""
        } else {
            &link.expanded_url
        };
        text = text.replace(&link.short_url, replacement);
    }
    let text = text.trim_end();
    // X appends the media link to the text, and some sources do not say what it expands to.
    // Any t.co link left at the end of a post with media is that one.
    let text = match text.rsplit_once(char::is_whitespace) {
        Some((head, last)) if is_unresolved_media_link(last, post) => head,
        None if is_unresolved_media_link(text, post) => "",
        _ => text,
    };
    text.trim().to_owned()
}

fn is_unresolved_media_link(word: &str, post: &CanonicalPost) -> bool {
    !post.media.is_empty() && word.starts_with("https://t.co/")
}

/// Whether a link points to the media page of this post (or of the post it reposts).
fn is_own_media_link(expanded_url: &str, post: &CanonicalPost) -> bool {
    let Some((_, path)) = expanded_url.split_once("/status/") else {
        return false;
    };
    let mut segments = path.split('/');
    let id = segments.next();
    let is_media_page = matches!(segments.next(), Some("photo" | "video"));
    let reposted_id = match &post.reference {
        Some(PostReference::Repost(original)) => original.id.as_deref(),
        _ => None,
    };
    let is_own = id == Some(post.id.as_str()) || (id.is_some() && id == reposted_id);
    is_media_page && is_own && !post.media.is_empty()
}

fn reference_line(label: &str, original: &ReferencedPost) -> String {
    let handle = original.author_handle.as_deref();
    let mut line = label.to_owned();
    if let Some(handle) = handle {
        line.push_str(" @");
        line.push_str(handle);
    }
    if let Some(id) = &original.id {
        line.push(' ');
        line.push_str(&post_url(handle, id));
    }
    line
}

/// Remove links to the given post from the text.
fn strip_status_link(text: &str, id: &str) -> String {
    let is_link = |word: &str| {
        ["https://x.com/", "https://twitter.com/"]
            .iter()
            .any(|host| word.starts_with(host))
            && word
                .split_once("/status/")
                .is_some_and(|(_, tail)| tail.split(['?', '/']).next() == Some(id))
    };
    let kept: String = text
        .split_inclusive(char::is_whitespace)
        .filter(|word| !is_link(word.trim_end()))
        .collect();
    kept.trim().to_owned()
}

fn has_word(text: &str, word: &str) -> bool {
    text.split_whitespace().any(|candidate| candidate == word)
}

/// Replace `@handle` with `nostr:npub...` for known accounts, collecting who was mentioned.
/// Words that contain a URL are left alone.
fn resolve_mentions(
    text: &str,
    known: &KnownAccounts,
    mentioned: &mut BTreeSet<PublicKey>,
) -> String {
    let is_handle_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut output = String::with_capacity(text.len());
    for word in text.split_inclusive(char::is_whitespace) {
        let mut rest = word;
        while !word.contains("://")
            && let Some(at) = rest.find('@')
        {
            let (before, after) = (&rest[..at], &rest[at + 1..]);
            let end = after.find(|c| !is_handle_char(c)).unwrap_or(after.len());
            let (handle, tail) = after.split_at(end);
            // `name@host` is an address, not a mention.
            let is_mention = !before.ends_with(|c: char| c.is_alphanumeric() || c == '_');
            let npub = known
                .get(&handle.to_ascii_lowercase())
                .filter(|_| is_mention)
                .and_then(|key| Some((key, key.to_bech32().ok()?)));
            output.push_str(before);
            match npub {
                Some((key, npub)) => {
                    mentioned.insert(*key);
                    output.push_str("nostr:");
                    output.push_str(&npub);
                }
                None => {
                    output.push('@');
                    output.push_str(handle);
                }
            }
            rest = tail;
        }
        output.push_str(rest);
    }
    output
}
