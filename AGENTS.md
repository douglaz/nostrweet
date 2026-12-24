# Working on nostrweet

Single Rust 2024 crate: a library and the `nostrweet` binary.

| Path | Holds |
|------|-------|
| `src/model.rs` | Canonical post and profile, timestamp and handle parsing |
| `src/source/` | `PostSource` trait and fallback (`mod.rs`), Apify actors (`apify.rs`, `parse.rs`), FxTwitter API (`fxtwitter.rs`), JSON files (`fixture.rs`) |
| `src/store.rs` | SQLite outbox, cursors, media cache |
| `src/format.rs` | Pure rendering of notes and profile metadata |
| `src/media.rs` | Media download and Blossom upload |
| `src/nostr.rs` | `NostrPublisher` trait and its `nostr-sdk` implementation |
| `src/sync.rs` | Ingest, publish and daemon loops |
| `src/config.rs`, `src/main.rs` | Configuration and CLI |
| `tests/` | Offline integration tests; mock services in `tests/common/` |

## Gate

- While working: `cargo test`
- Before every push: `./scripts/ci-local.sh` (format, clippy with `-D warnings`, tests)

## Rules

- Follow [CONVENTIONS.md](CONVENTIONS.md): inline format variables, `anyhow` with context, no
  `unwrap()` or `panic!()` in production code, no unsafe code.
- Tests never touch the network. Use the loopback mocks in `tests/common/`.
- A post leaves the queue only when a relay has accepted it. Record failures with
  `Store::mark_failed`; never drop a post.
- Never change the derivation in `src/keys.rs`: every mirrored account would get a new identity.
- Changing the schema in `src/store.rs` means a new `SCHEMA_VERSION` and a migration, tested
  against the old schema (`tests/fixtures/schema-v1.sql`).
- Never log secrets. `Config` has no `Debug` on purpose.
- Scrapers rename fields without notice. Add the new name to `src/source/parse.rs` and a
  payload to `tests/fixtures/`. Fixtures are made up; never commit real posts or profiles.
- Prefer the smallest change. No abstraction without a second user.
