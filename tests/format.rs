//! Rendering of notes and profiles.

mod common;

use anyhow::Result;
use common::{MNEMONIC, post};
use nostr_sdk::prelude::ToBech32;
use nostrweet::format::{KnownAccounts, PublishedMedia, format_note, format_profile};
use nostrweet::keys::Mnemonic;
use nostrweet::model::{AuthorProfile, ExpandedLink, MediaItem, PostReference, ReferencedPost};
use serde_json::Value;

fn link(short_url: &str, expanded_url: &str) -> ExpandedLink {
    ExpandedLink {
        short_url: short_url.to_owned(),
        expanded_url: expanded_url.to_owned(),
    }
}

fn media(url: &str) -> MediaItem {
    MediaItem {
        url: url.to_owned(),
        mime_type: None,
    }
}

fn published(url: &str) -> PublishedMedia {
    PublishedMedia {
        url: url.to_owned(),
        mime_type: Some("image/jpeg".to_owned()),
        sha256: Some("ab12".to_owned()),
    }
}

fn original(id: &str, handle: &str, text: &str) -> ReferencedPost {
    ReferencedPost {
        id: Some(id.to_owned()),
        author_handle: Some(handle.to_owned()),
        text: text.to_owned(),
        media: Vec::new(),
    }
}

fn tags(note: &nostrweet::format::Note) -> Vec<Vec<&str>> {
    note.tags
        .iter()
        .map(|tag| tag.as_slice().iter().map(String::as_str).collect())
        .collect()
}

#[test]
fn post_with_links_and_media() {
    let mut post = post(
        "10",
        "nasa",
        1000,
        "Q&amp;A 🚀 https://t.co/a then https://t.co/b",
    );
    post.links = vec![
        // The entity decoder must not touch `&lt=1` in the expanded link.
        link("https://t.co/a", "https://nasa.gov/?x=2&lt=1"),
        link("https://t.co/b", "https://x.com/NASA/status/10/photo/1"),
    ];
    post.media = vec![media("https://pbs.twimg.com/1.jpg")];
    // Identical files behind two source URLs end up at one Blossom URL.
    let media = published("https://cdn.example/1.jpg");
    let note = format_note(&post, &[media.clone(), media], &[], &KnownAccounts::new());
    assert_eq!(
        note.content,
        "Q&A 🚀 https://nasa.gov/?x=2&lt=1 then\n\n\
         https://cdn.example/1.jpg\n\n\
         https://x.com/nasa/status/10"
    );
    assert_eq!(note.created_at, 1000);
    assert_eq!(
        tags(&note),
        [
            vec!["r", "https://x.com/nasa/status/10"],
            vec![
                "imeta",
                "url https://cdn.example/1.jpg",
                "m image/jpeg",
                "x ab12"
            ],
            vec!["client", "nostrweet"],
        ]
    );
}

#[test]
fn media_only_post_has_no_stray_link() {
    // Some sources give the raw t.co media link without saying what it expands to.
    for text in ["", "https://t.co/raw"] {
        let mut post = post("10", "nasa", 1000, text);
        post.media = vec![media("https://pbs.twimg.com/1.jpg")];
        let note = format_note(
            &post,
            &[published("https://pbs.twimg.com/1.jpg")],
            &[],
            &KnownAccounts::new(),
        );
        assert_eq!(
            note.content,
            "https://pbs.twimg.com/1.jpg\n\nhttps://x.com/nasa/status/10"
        );
    }
    // Without media, an unexpanded link is all the reader has, so it stays.
    let post = post("10", "nasa", 1000, "See https://t.co/raw");
    let note = format_note(&post, &[], &[], &KnownAccounts::new());
    assert!(note.content.starts_with("See https://t.co/raw\n"));
}

#[test]
fn only_the_media_link_is_stripped() {
    let note = |text: &str, links| {
        let mut post = post("10", "nasa", 1000, text);
        post.media = vec![media("https://pbs.twimg.com/1.jpg")];
        post.links = links;
        let content = format_note(&post, &[], &[], &KnownAccounts::new()).content;
        content.replace("\n\nhttps://x.com/nasa/status/10", "")
    };
    let article = || link("https://t.co/a", "https://nasa.gov/a");
    // A media link that is not last, and a link of the author that is.
    assert_eq!(note("Look https://t.co/m\n#space", vec![]), "Look \n#space");
    assert_eq!(
        note("https://t.co/m Read https://t.co/a", vec![article()]),
        "Read https://nasa.gov/a"
    );
    // One link per post is for media, so other unexplained links stay.
    assert_eq!(
        note("Read https://t.co/x https://t.co/m", vec![]),
        "Read https://t.co/x"
    );
    let own = link("https://t.co/m", "https://x.com/nasa/status/10/photo/1");
    assert_eq!(
        note("Read https://t.co/x https://t.co/m", vec![own]),
        "Read https://t.co/x"
    );
}

#[test]
fn quoted_media_stays_with_the_quote() {
    let mut quote = post("10", "nasa", 1000, "Ours https://t.co/own");
    quote.media = vec![media("https://pbs.twimg.com/own.jpg")];
    let mut quoted = original("9", "esa", "Theirs https://t.co/their");
    quoted.media = vec![media("https://pbs.twimg.com/their.jpg")];
    quote.links = vec![link(
        "https://t.co/their",
        "https://x.com/esa/status/9/photo/1",
    )];
    quote.reference = Some(PostReference::Quote(quoted));
    let own = published("https://cdn.example/own.jpg");
    let their = published("https://cdn.example/their.jpg");
    // The same file in both posts is shown once.
    let note = format_note(
        &quote,
        std::slice::from_ref(&own),
        &[own.clone(), their],
        &KnownAccounts::new(),
    );
    assert_eq!(
        note.content,
        "Ours\n\nhttps://cdn.example/own.jpg\n\n\
         💬 Quote of @esa https://x.com/esa/status/9\nTheirs\nhttps://cdn.example/their.jpg\n\n\
         https://x.com/nasa/status/10"
    );
    let imeta = tags(&note).into_iter().filter(|tag| tag[0] == "imeta");
    assert_eq!(imeta.count(), 2);
}

#[test]
fn replies_quotes_and_reposts() {
    let known = KnownAccounts::new();

    let mut reply = post("10", "nasa", 1000, "Agreed!");
    reply.reference = Some(PostReference::Reply(original("9", "esa", "")));
    assert_eq!(
        format_note(&reply, &[], &[], &known).content,
        "↩️ Reply to @esa https://x.com/esa/status/9\n\nAgreed!\n\nhttps://x.com/nasa/status/10"
    );

    let mut quote = post("10", "nasa", 1000, "Look https://t.co/q");
    quote.links = vec![link(
        "https://t.co/q",
        "https://twitter.com/ESA/status/9?s=20",
    )];
    quote.reference = Some(PostReference::Quote(original(
        "9",
        "esa",
        "Ariane &amp; co",
    )));
    assert_eq!(
        format_note(&quote, &[], &[], &known).content,
        "Look\n\n💬 Quote of @esa https://x.com/esa/status/9\nAriane & co\n\n\
         https://x.com/nasa/status/10"
    );

    let mut repost = post("10", "nasa", 1000, "Lift-off! https://t.co/v");
    repost.links = vec![link("https://t.co/v", "https://x.com/esa/status/9/video/1")];
    repost.media = vec![media("https://video.twimg.com/v.mp4")];
    repost.reference = Some(PostReference::Repost(original("9", "esa", "")));
    assert_eq!(
        format_note(
            &repost,
            &[published("https://cdn.example/v.mp4")],
            &[],
            &known
        )
        .content,
        "🔁 Repost of @esa https://x.com/esa/status/9\n\nLift-off!\n\n\
         https://cdn.example/v.mp4\n\nhttps://x.com/nasa/status/10"
    );
}

#[test]
fn resolves_only_real_mentions_of_known_accounts() -> Result<()> {
    let esa = Mnemonic::parse(MNEMONIC)?.derive_keys("esa")?.public_key();
    let known = KnownAccounts::from([("esa".to_owned(), esa)]);
    let npub = esa.to_bech32()?;
    let text = "Hi @ESA, (@esa) not @esa_fan, me@esa.int or https://medium.com/@esa olá@esa";
    let note = format_note(&post("10", "nasa", 1000, text), &[], &[], &known);
    assert_eq!(
        note.content,
        format!(
            "Hi nostr:{npub}, (nostr:{npub}) not @esa_fan, me@esa.int or \
             https://medium.com/@esa olá@esa\n\nhttps://x.com/nasa/status/10"
        )
    );
    let hex = esa.to_hex();
    let p_tags = tags(&note).into_iter().filter(|tag| tag[0] == "p");
    assert_eq!(p_tags.collect::<Vec<_>>(), [["p", hex.as_str()]]);
    Ok(())
}

#[test]
fn profile_carries_the_mirror_disclaimer() -> Result<()> {
    let profile = AuthorProfile {
        handle: "nasa".to_owned(),
        display_name: Some("NASA".to_owned()),
        bio: Some("Air &amp; space".to_owned()),
        avatar_url: Some("https://pbs.twimg.com/p.jpg".to_owned()),
        ..Default::default()
    };
    let metadata: Value = serde_json::from_str(&format_profile(&profile))?;
    assert_eq!(metadata["name"], "nasa");
    assert_eq!(metadata["display_name"], "NASA");
    assert_eq!(metadata["picture"], "https://pbs.twimg.com/p.jpg");
    assert_eq!(
        metadata["about"],
        "Air & space\n\nMirrored from https://x.com/nasa via nostrweet"
    );
    assert!(metadata.get("banner").is_none());
    Ok(())
}
