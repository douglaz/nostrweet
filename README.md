# nostrweet

Mirrors X (Twitter) accounts to Nostr. Every mirrored account gets its own Nostr identity, with
its posts, media and profile published to the relays you choose.

- **No lost posts.** Posts go into a SQLite outbox before anything is published. A failed
  publish is retried with backoff until a relay accepts it.
- **No duplicates.** Posts are stored once by id, and relays are checked before publishing.
- **Pluggable sources.** Three Apify actors, the free FxTwitter API or a local JSON file, with an
  optional fallback from one to another.
- **Free profiles and single posts.** Both come from FxTwitter, with no token.
- **Media re-hosting.** Images and videos can be uploaded to Blossom servers.
- **One secret for all keys.** Account keys are derived from a single BIP39 mnemonic.

## Quick start

```bash
cargo install --path .        # needs Rust 1.89 or newer; or: nix build

nostrweet init-config         # writes nostrweet.toml; set your accounts and relays
export APIFY_TOKEN="..."
export NOSTRWEET_MNEMONIC="twelve or more BIP39 words"

nostrweet sync --dry-run      # fetch and print the notes, publish nothing
nostrweet sync                # mirror once
nostrweet daemon              # keep mirroring

nostrweet fetch https://x.com/nasa/status/123 --dry-run   # one post, no Apify token needed
```

`sync --dry-run` still runs the Apify actor, which Apify bills.

Back up the mnemonic. The same mnemonic and handle always give the same Nostr key, and nothing
else can recover it.

## Commands

| Command | What it does |
|---------|--------------|
| `sync` | Fetch new posts and publish the queue once (`--ingest-only`, `--publish-only`, `--dry-run`) |
| `daemon` | Poll every account on its own schedule until SIGINT or SIGTERM |
| `import <file>` | Queue posts and profiles from a JSON file (`--preset` for Apify exports, `--publish` to send them) |
| `fetch <url or id>` | Queue one post and its author's profile from FxTwitter (`--thread` for all of its thread, `--publish` to send the queue, `--dry-run`) |
| `status` | Show the cursor, queue counts and last error of each account |
| `keys [handles...]` | Print the derived Nostr public keys (`hex` and `npub`) for configured or given accounts |
| `retry-failed` | Make failed posts due immediately |
| `init-config` | Write a commented example configuration |

All commands read `nostrweet.toml`, or the file given with `--config`.

## Configuration

[`nostrweet.example.toml`](nostrweet.example.toml) shows the common settings. Secrets are
recommended via environment variables (which override optional TOML fields) and are never accepted
as CLI flags:

| Variable | Purpose |
|----------|---------|
| `NOSTRWEET_MNEMONIC` | BIP39 mnemonic for the account keys; needed to publish |
| `APIFY_TOKEN` | Apify API token; needed to fetch from Apify |
| `RUST_LOG` | Log level, `info` by default |

### Sources

`[source]` selects where timelines come from. With `type = "apify"`:

| `preset` | Apify actor | Profiles | Only fetches new posts |
|----------|-------------|----------|------------------------|
| `danek` (default) | `danek/twitter-timeline-ppr` | no | no, always the newest posts |
| `apidojo-lite` | `apidojo/twitter-scraper-lite` | no | by day |
| `automation-lab` | `automation-lab/twitter-scraper` | yes | by day |

`automation-lab` may return 0 posts without X cookies, which nostrweet does not send; try it with
`sync --dry-run` first.

`type = "fxtwitter"` reads timelines from `api.fxtwitter.com`. It is free, but its timelines are
often unavailable, and reposts are skipped because it does not say when they were made. Use it as
the first choice of a fallback, which needs `APIFY_TOKEN` as well:

```toml
[source]
type = "fallback"
primary = { type = "fxtwitter" }
fallback = { type = "apify", preset = "danek" }
```

To add a source, implement `PostSource` (`src/source/mod.rs`) and add it to `SourceConfig`
(`src/config.rs`).

### Profiles

When the source has no profile, it is fetched from FxTwitter with the author id found in the posts.
Set `enabled = false` under `[fxtwitter]` to prevent these requests. Until there is profile data,
an account gets a minimal profile that says it is a mirror.

### Media

With `media.blossom_servers` set, media is uploaded to the first server that accepts it. If none
does, the note links to the original URL, or waits for a retry when `require_blossom = true`.

## How it works

```text
source ──> ingest ──> SQLite outbox ──> publish ──> relays
                                           └─ media ──> Blossom
```

Each poll starts one hour before the newest known post, to catch posts that were indexed late.
If a page does not reach that far back, larger ones are fetched, up to 1,000 posts. A longer gap
is logged as a warning and not filled.

Notes keep the original post date and link back to the post on X in an `r` tag, which is also
how existing copies are found on relays.

Removing an account from the configuration stops polling it. Posts already queued are still
published.

## Docker

```bash
nix build .#docker && docker load < result
docker run --rm -v "$PWD/data:/data" -e APIFY_TOKEN -e NOSTRWEET_MNEMONIC nostrweet:latest daemon
```

The container works in `/data`, so put `nostrweet.toml` there; the database is created next to it.

## Development

`./scripts/ci-local.sh` runs the format check, clippy and all tests. The tests need no network
and no credentials. See [AGENTS.md](AGENTS.md) and [CONVENTIONS.md](CONVENTIONS.md).

## License

[MIT](LICENSE)
