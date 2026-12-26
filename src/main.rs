#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use jiff::Timestamp;
use nostr_sdk::prelude::ToBech32;
use nostrweet::config::{self, Config};
use nostrweet::format::Note;
use nostrweet::keys::Mnemonic;
use nostrweet::media::MediaUploader;
use nostrweet::model::{AuthorProfile, CanonicalPost, normalize_handle, parse_post_id};
use nostrweet::nostr::NostrSdkPublisher;
use nostrweet::source::apify::ApifyPreset;
use nostrweet::source::fixture::FixtureSource;
use nostrweet::store::Store;
use nostrweet::sync::{self, Outbox, PublishReport};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing::info;
use tracing_subscriber::EnvFilter;

/// Mirror X (Twitter) posts, media and profiles to Nostr relays.
///
/// Secrets are read from APIFY_TOKEN and NOSTRWEET_MNEMONIC, never from flags.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct ConfigArg {
    /// Configuration file
    #[arg(long, default_value = "nostrweet.toml")]
    config: PathBuf,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch new posts and publish everything that is queued, once
    Sync {
        #[command(flatten)]
        config: ConfigArg,
        /// Fetch and print the notes, but store and publish nothing
        #[arg(long, conflicts_with_all = ["ingest_only", "publish_only"])]
        dry_run: bool,
        /// Only fetch posts into the queue
        #[arg(long, conflicts_with = "publish_only")]
        ingest_only: bool,
        /// Only publish queued posts
        #[arg(long)]
        publish_only: bool,
    },
    /// Keep mirroring until interrupted
    Daemon {
        #[command(flatten)]
        config: ConfigArg,
    },
    /// Queue posts and profiles from a local JSON file
    Import {
        file: PathBuf,
        #[command(flatten)]
        config: ConfigArg,
        /// The file is an Apify dataset export of this actor instead of canonical JSON
        #[arg(long)]
        preset: Option<ApifyPreset>,
        /// Publish the queue afterwards
        #[arg(long)]
        publish: bool,
    },
    /// Queue a single post and its author's profile, fetched for free from FxTwitter
    Fetch {
        /// URL or numeric id of the post
        post: String,
        #[command(flatten)]
        config: ConfigArg,
        /// Fetch the whole thread around the post
        #[arg(long)]
        thread: bool,
        /// Publish the queue afterwards
        #[arg(long)]
        publish: bool,
        /// Print the notes, but store and publish nothing
        #[arg(long, conflicts_with = "publish")]
        dry_run: bool,
    },
    /// Show cursors, queue counts and errors per account
    Status {
        #[command(flatten)]
        config: ConfigArg,
    },
    /// Make every failed post due for the next publish run
    RetryFailed {
        #[command(flatten)]
        config: ConfigArg,
    },
    /// Show the derived Nostr public keys (hex and npub) for configured or given accounts
    Keys {
        #[command(flatten)]
        config: ConfigArg,
        /// Handles to derive keys for (defaults to configured accounts)
        handles: Vec<String>,
    },
    /// Write a commented example configuration
    InitConfig {
        #[command(flatten)]
        config: ConfigArg,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    match Cli::parse().command {
        Command::Sync {
            config,
            dry_run,
            ingest_only,
            publish_only,
        } => {
            let config = Config::load(&config.config)?;
            if dry_run {
                run_dry(&config).await
            } else {
                run_sync(&config, !publish_only, !ingest_only).await
            }
        }
        Command::Daemon { config } => run_daemon(&Config::load(&config.config)?).await,
        Command::Import {
            file,
            config,
            preset,
            publish,
        } => run_import(&Config::load(&config.config)?, &file, preset, publish).await,
        Command::Fetch {
            post,
            config,
            thread,
            publish,
            dry_run,
        } => {
            run_fetch(
                &Config::load(&config.config)?,
                &post,
                thread,
                publish,
                dry_run,
            )
            .await
        }
        Command::Status { config } => show_status(&Config::load(&config.config)?),
        Command::RetryFailed { config } => {
            let config = Config::load(&config.config)?;
            let count = Store::open(&config.database)?.retry_failed()?;
            println!("{count} failed posts are due for retry");
            Ok(())
        }
        Command::Keys { config, handles } => show_keys(&config.config, &handles),
        Command::InitConfig { config } => init_config(&config.config),
    }
}

async fn run_dry(config: &Config) -> Result<()> {
    ensure_accounts(config)?;
    let source = config.build_source()?;
    let store = Store::snapshot(&config.database)?;
    let now = Timestamp::now().as_second();
    let failed = sync::ingest_all(config, &store, source.as_ref(), now).await?;
    print_notes(&sync::preview_pending(config, &store, now)?);
    ensure!(failed == 0, "{failed} accounts could not be fetched");
    Ok(())
}

fn print_notes(notes: &[Note]) {
    for note in notes {
        let created_at = format_time(Some(note.created_at));
        let content = &note.content;
        println!("--- {created_at}\n{content}\n");
    }
    println!("{count} notes would be published", count = notes.len());
}

async fn run_sync(config: &Config, ingest: bool, publish: bool) -> Result<()> {
    let store = Store::open(&config.database)?;
    let now = Timestamp::now().as_second();
    let source = if ingest {
        ensure_accounts(config)?;
        Some(config.build_source()?)
    } else {
        None
    };
    // Connect first: a bad mnemonic should not cost an Apify run.
    let outbox = if publish {
        Some(connect_outbox(config).await?)
    } else {
        None
    };
    let mut failed_accounts = 0;
    if let Some(source) = &source {
        failed_accounts = sync::ingest_all(config, &store, source.as_ref(), now).await?;
    }
    let mut report = PublishReport::default();
    if let Some(outbox) = &outbox {
        if let Some(source) = &source {
            // Polling can take minutes.
            let now = Timestamp::now().as_second();
            sync::refresh_profiles(config, &store, source.as_ref(), outbox, now).await;
        }
        report = publish_queue(outbox, &store).await?;
    }
    let failed_posts = report.failed;
    ensure!(
        failed_accounts == 0 && failed_posts == 0,
        "{failed_accounts} accounts could not be fetched and {failed_posts} posts could not be \
         published; they will be retried"
    );
    Ok(())
}

async fn run_daemon(config: &Config) -> Result<()> {
    ensure_accounts(config)?;
    let store = Store::open(&config.database)?;
    let source = config.build_source()?;
    let outbox = connect_outbox(config).await?;
    let (stop_sender, stop) = watch::channel(false);
    let mut interrupt = signal(SignalKind::interrupt()).context("Failed to listen for SIGINT")?;
    let mut terminate = signal(SignalKind::terminate()).context("Failed to listen for SIGTERM")?;
    tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        info!("Shutting down");
        stop_sender.send_replace(true);
    });
    let count = config.accounts.len();
    info!("Mirroring {count} accounts");
    sync::run_daemon(config, &store, source.as_ref(), &outbox, stop).await
}

async fn run_import(
    config: &Config,
    file: &Path,
    preset: Option<ApifyPreset>,
    publish: bool,
) -> Result<()> {
    let FixtureSource { posts, profiles } = FixtureSource::load(file, preset)?;
    queue_posts(config, &posts, &profiles, publish).await
}

async fn run_fetch(
    config: &Config,
    post: &str,
    thread: bool,
    publish: bool,
    dry_run: bool,
) -> Result<()> {
    let id = parse_post_id(post)?;
    let client = config.fxtwitter_client()?;
    let fetched = if thread {
        client.fetch_thread(&id).await?
    } else {
        vec![client.fetch_status(&id).await?]
    };
    let (posts, authors): (Vec<_>, Vec<_>) = fetched.into_iter().unzip();
    if dry_run {
        let store = Store::open_in_memory()?;
        let now = Timestamp::now().as_second();
        for post in &posts {
            store.upsert_post(post, now)?;
        }
        print_notes(&sync::preview_pending(config, &store, now)?);
        return Ok(());
    }
    let profiles: Vec<_> = authors.into_iter().flatten().collect();
    queue_posts(config, &posts, &profiles, publish).await
}

/// Queue posts and profiles, then publish the whole queue if asked to.
async fn queue_posts(
    config: &Config,
    posts: &[CanonicalPost],
    profiles: &[AuthorProfile],
    publish: bool,
) -> Result<()> {
    let store = Store::open(&config.database)?;
    let now = Timestamp::now().as_second();
    let mut inserted = 0;
    for post in posts {
        inserted += usize::from(store.upsert_post(post, now)?);
    }
    for profile in profiles {
        store.save_pending_profile(profile)?;
    }
    let total = posts.len();
    println!("Queued {inserted} new posts out of {total}");
    if !publish {
        return Ok(());
    }
    let outbox = connect_outbox(config).await?;
    let failed = publish_queue(&outbox, &store).await?.failed;
    ensure!(
        failed == 0,
        "{failed} posts could not be published; they will be retried"
    );
    Ok(())
}

async fn connect_outbox(config: &Config) -> Result<Outbox> {
    let media = &config.media;
    let max_bytes = u64::from(media.max_size_mb) * 1024 * 1024;
    let uploader = MediaUploader::new(&media.blossom_servers, media.require_blossom, max_bytes)?;
    config.mnemonic()?;
    let publisher = NostrSdkPublisher::connect(&config.relays).await?;
    Outbox::new(config, Box::new(publisher), uploader)
}

async fn publish_queue(outbox: &Outbox, store: &Store) -> Result<PublishReport> {
    let now = Timestamp::now().as_second();
    let (_stop_sender, stop) = watch::channel(false);
    let report = outbox.publish_pending(store, now, &stop).await?;
    let PublishReport { published, failed } = &report;
    println!("Published {published} posts, {failed} failed");
    Ok(report)
}

fn ensure_accounts(config: &Config) -> Result<()> {
    ensure!(!config.accounts.is_empty(), "No accounts configured");
    Ok(())
}

fn show_status(config: &Config) -> Result<()> {
    if !config.database.exists() {
        bail!(
            "No database at {path} yet; run `nostrweet sync` first",
            path = config.database.display()
        );
    }
    for account in Store::open(&config.database)?.status_summary()? {
        let handle = &account.handle;
        let last_post = account.last_post_id.as_deref().unwrap_or("none");
        println!("@{handle}");
        println!(
            "  last post  {last_post} ({time})",
            time = format_time(account.last_post_ts)
        );
        println!(
            "  last poll  {time} ({failures} failures in a row)",
            time = format_time(account.last_poll_at),
            failures = account.consecutive_failures
        );
        println!(
            "  posts      {pending} pending, {published} published, {failed} failed",
            pending = account.pending,
            published = account.published,
            failed = account.failed
        );
        if let Some(error) = &account.last_error {
            println!("  last error {error}");
        }
    }
    Ok(())
}

fn format_time(timestamp: Option<i64>) -> String {
    timestamp
        .and_then(|timestamp| Timestamp::from_second(timestamp).ok())
        .map_or_else(|| "never".to_owned(), |time| time.to_string())
}

fn show_keys(config_path: &Path, raw_handles: &[String]) -> Result<()> {
    let (handles, mnemonic) = if raw_handles.is_empty() {
        let config = Config::load(config_path)?;
        ensure_accounts(&config)?;
        let mnemonic = config.mnemonic()?;
        (config.accounts, mnemonic)
    } else {
        let mut seen = BTreeSet::new();
        let mut handles = Vec::with_capacity(raw_handles.len());
        for raw in raw_handles {
            let handle = normalize_handle(raw)?;
            if seen.insert(handle.clone()) {
                handles.push(handle);
            }
        }
        let mnemonic = match std::env::var("NOSTRWEET_MNEMONIC")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            Some(phrase) => Mnemonic::parse(&phrase)?,
            None if config_path.exists() => Config::load(config_path)?.mnemonic()?,
            None => bail!("Set NOSTRWEET_MNEMONIC to derive the account keys"),
        };
        (handles, mnemonic)
    };

    for handle in handles {
        let pubkey = mnemonic.derive_keys(&handle)?.public_key();
        let hex = pubkey.to_hex();
        let npub = pubkey
            .to_bech32()
            .context("Failed to encode public key as npub")?;
        println!("@{handle}\t{hex}\t{npub}");
    }
    Ok(())
}

fn init_config(path: &Path) -> Result<()> {
    // `create_new` refuses to overwrite an existing configuration.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(config::EXAMPLE.as_bytes()))
        .with_context(|| format!("Failed to create {path}", path = path.display()))?;
    println!("Wrote {path}", path = path.display());
    Ok(())
}
