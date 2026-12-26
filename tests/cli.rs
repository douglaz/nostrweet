//! `nostrweet fetch`, run as a program against local mock services.

mod common;

use anyhow::{Context, Result};
use common::{HttpMock, MNEMONIC, Response};
use nostr_sdk::prelude::{Client, Filter, Kind, MockRelay, ToBech32};
use nostrweet::keys::Mnemonic;
use nostrweet::store::Store;
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

/// Run the program in `dir`, with no secret except the given mnemonic.
async fn nostrweet(dir: &Path, mnemonic: Option<&str>, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nostrweet"));
    command
        .args(args)
        .current_dir(dir)
        .env_remove("APIFY_TOKEN")
        .env_remove("NOSTRWEET_MNEMONIC")
        .envs(mnemonic.map(|mnemonic| ("NOSTRWEET_MNEMONIC", mnemonic)));
    let output = tokio::task::spawn_blocking(move || command.output()).await?;
    output.context("Failed to run nostrweet")
}

#[tokio::test]
async fn fetch_previews_queues_and_publishes_without_an_apify_token() -> Result<()> {
    let server = HttpMock::start(|request, _| {
        let answers: Value =
            serde_json::from_str(include_str!("fixtures/fxtwitter.json")).unwrap_or_default();
        match answers.get(&request.path) {
            Some(answer) => Response::new(200, answer.to_string()),
            None => Response::new(404, r#"{"code": 404, "message": "Not found"}"#),
        }
    })
    .await?;
    let relay = MockRelay::run().await?;
    let relay_url = relay.url().await.to_string();
    let dir = tempfile::tempdir()?;
    let config = format!(
        "relays = ['{relay_url}']\n[fxtwitter]\nbase_url = '{server}'",
        server = server.url
    );
    std::fs::write(dir.path().join("nostrweet.toml"), config)?;
    let database = dir.path().join("nostrweet.db");
    let url = "https://x.com/OrbitLab_Demo/status/5010?s=20";

    let args = ["fetch", url, "--thread", "--dry-run"];
    let preview = nostrweet(dir.path(), None, &args).await?;
    assert!(preview.status.success(), "{preview:?}");
    let printed = String::from_utf8(preview.stdout)?;
    assert!(printed.contains("First of two") && printed.contains("Second of two"));
    assert!(printed.contains("2 notes would be published"), "{printed}");
    assert!(!database.exists());

    let queued = nostrweet(dir.path(), None, &["fetch", "5001"]).await?;
    assert!(queued.status.success(), "{queued:?}");
    let store = Store::open(&database)?;
    let author_id = store.account("orbitlab_demo")?.author_id;
    assert_eq!(author_id.as_deref(), Some("900000001"));
    assert_eq!(store.status_summary()?[0].pending, 1);
    let queued_profile = store.account("orbitlab_demo")?.pending_profile_json;
    assert!(queued_profile.is_some_and(|json| json.contains("Simulated flights &amp; logs")));

    // The queue holds everything a later run needs, for an account that is not configured.
    let key = Mnemonic::parse(MNEMONIC)?.derive_keys("orbitlab_demo")?;
    let client = Client::builder().build();
    client.add_relay(relay_url.as_str()).await?;
    client.connect().and_wait(Duration::from_secs(5)).await;
    let filter = Filter::new().author(key.public_key());
    let args = ["sync", "--publish-only"];
    let published = nostrweet(dir.path(), Some(MNEMONIC), &args).await?;
    assert!(published.status.success(), "{published:?}");
    assert_eq!(store.status_summary()?[0].published, 1);
    let account = store.account("orbitlab_demo")?;
    assert_eq!(account.pending_profile_json, None);
    let events = client.fetch_events(filter.clone()).await?;
    let count = |kind| events.iter().filter(|event| event.kind == kind).count();
    assert_eq!((count(Kind::TextNote), count(Kind::Metadata)), (1, 1));

    let args = ["fetch", url, "--thread", "--publish"];
    let published = nostrweet(dir.path(), Some(MNEMONIC), &args).await?;
    assert!(published.status.success(), "{published:?}");
    let status = &store.status_summary()?[0];
    assert_eq!((status.pending, status.published), (0, 3));

    let events = client.fetch_events(filter).await?;
    let count = |kind| events.iter().filter(|event| event.kind == kind).count();
    assert_eq!(count(Kind::TextNote), 3);
    assert_eq!((count(Kind::Metadata), count(Kind::RelayList)), (1, 1));
    let profile = events.iter().find(|event| event.kind == Kind::Metadata);
    assert!(profile.is_some_and(|event| event.content.contains("Simulated flights & logs")));

    for (post, expected) in [("404", "FxTwitter refused"), ("nonsense", "Not a post id")] {
        let failed = nostrweet(dir.path(), None, &["fetch", post]).await?;
        assert!(!failed.status.success());
        let error = String::from_utf8(failed.stderr)?;
        assert!(error.contains(expected), "{error}");
    }
    Ok(())
}

#[tokio::test]
async fn keys_prints_derived_public_keys_from_config_or_args() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mnemonic = Mnemonic::parse(MNEMONIC)?;
    let nasa = mnemonic.derive_keys("nasa")?;
    let esa = mnemonic.derive_keys("esa")?;
    let expected_nasa = format!(
        "@nasa\t{hex}\t{npub}",
        hex = nasa.public_key().to_hex(),
        npub = nasa.public_key().to_bech32()?
    );
    let expected_esa = format!(
        "@esa\t{hex}\t{npub}",
        hex = esa.public_key().to_hex(),
        npub = esa.public_key().to_bech32()?
    );

    // Explicit handles work without any config file, normalize casing/@, and deduplicate.
    let output = nostrweet(
        dir.path(),
        Some(MNEMONIC),
        &["keys", "@NASA", "esa", "nasa"],
    )
    .await?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    assert_eq!(stdout, format!("{expected_nasa}\n{expected_esa}\n"));
    assert!(!stdout.contains(&nasa.secret_key().to_secret_hex()));
    assert!(!stdout.contains("abandon"));

    // Without handles, keys reads accounts from nostrweet.toml.
    std::fs::write(
        dir.path().join("nostrweet.toml"),
        "accounts = ['esa', 'nasa']\nrelays = ['wss://relay.example.com']\n",
    )?;
    let output = nostrweet(dir.path(), Some(MNEMONIC), &["keys"]).await?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    assert_eq!(stdout, format!("{expected_esa}\n{expected_nasa}\n"));

    // Missing mnemonic fails cleanly without touching any network.
    let failed = nostrweet(dir.path(), None, &["keys", "nasa"]).await?;
    assert!(!failed.status.success());
    let stderr = String::from_utf8(failed.stderr)?;
    assert!(stderr.contains("NOSTRWEET_MNEMONIC"), "{stderr}");
    Ok(())
}
