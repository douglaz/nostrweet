//! Pure rendering of canonical posts and profiles into Nostr notes and metadata.

use crate::model::{
    AuthorProfile, CanonicalPost, ExpandedLink, MediaItem, PostReference, ReferencedPost, post_url,
};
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

pub fn format_note(
    post: &CanonicalPost,
    media: &[PublishedMedia],
    quoted_media: &[PublishedMedia],
    known: &KnownAccounts,
) -> Note {
    let mut body_ids = vec![post.id.as_str()];
    if let Some(PostReference::Repost(original)) = &post.reference {
        body_ids.extend(original.id.as_deref());
    }
    let body = expand_text(&post.text, &body_ids, &post.media, &post.links);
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
            let ids = original.id.as_deref();
            let quoted = expand_text(&original.text, ids.as_slice(), &original.media, &post.links);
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
    let media_urls = new_media_urls(media, &text, &mut unique_media);
    let quoted_urls = new_media_urls(quoted_media, &text, &mut unique_media);
    // Each post is followed by its own media.
    let quote = match &post.reference {
        Some(PostReference::Quote(_)) => sections.pop(),
        _ => None,
    };
    sections.push(media_urls);
    if let Some(quote) = quote {
        sections.push(format!("{quote}\n{quoted_urls}").trim_end().to_owned());
    }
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

/// One line per media item whose URL is not in the note yet.
fn new_media_urls<'a>(
    media: &'a [PublishedMedia],
    text: &str,
    unique_media: &mut Vec<&'a PublishedMedia>,
) -> String {
    let mut urls = Vec::new();
    for item in media {
        if unique_media.iter().any(|known| known.url == item.url) {
            continue;
        }
        unique_media.push(item);
        if !has_word(text, &item.url) {
            urls.push(item.url.as_str());
        }
    }
    urls.join("\n")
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
/// hold sequences such as `&lt=1` that must not be decoded. `ids` and `media` are those of the
/// post the text belongs to.
fn expand_text(text: &str, ids: &[&str], media: &[MediaItem], links: &[ExpandedLink]) -> String {
    let mut text = decode_html_entities(text).into_owned();
    let mut links: Vec<_> = links.iter().collect();
    links.sort_by_key(|link| std::cmp::Reverse(link.short_url.len()));
    // X adds one link to the text for all media of a post. The media itself is in the note.
    let mut has_media_link = !media.is_empty();
    for link in links {
        if !text.contains(&link.short_url) {
            continue;
        }
        let is_media_link = !media.is_empty() && is_media_page(&link.expanded_url, ids);
        let replacement = if is_media_link {
            has_media_link = false;
            ""
        } else {
            &link.expanded_url
        };
        text = text.replace(&link.short_url, replacement);
    }
    // Some sources do not say what the media link expands to. It comes after the author's own
    // links, so it is the last one that is still short.
    if has_media_link && let Some(link) = last_short_link(&text) {
        text = text.replace(link, "");
    }
    text.trim().to_owned()
}

fn last_short_link(text: &str) -> Option<&str> {
    text.split_whitespace().rev().find(|word| {
        word.strip_prefix("https://t.co/").is_some_and(|token| {
            !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '…')
        })
    })
}

/// Whether a link points to the media page of one of the posts.
fn is_media_page(expanded_url: &str, ids: &[&str]) -> bool {
    let Some((_, path)) = expanded_url.split_once("/status/") else {
        return false;
    };
    let mut segments = path.split('/');
    let is_own = segments.next().is_some_and(|id| ids.contains(&id));
    is_own && matches!(segments.next(), Some("photo" | "video"))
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
