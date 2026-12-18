# AGENTS.md

Instructions for coding agents (and humans) working on zaun-bridge. README.md describes what
it does and how it is set up; this file holds the rules for changing it.

## Shape

- `bridge-core` knows no platform. Platform code lives only in its own crate
  (`bridge-zaun`, `bridge-discord`, `bridge-telegram`), which reports `Inbound` events and
  implements `Sink`. Each new platform is a new crate plus a `Platform` variant.
- Text inside the bridge is Zaun's Markdown, with mentions already turned into `@name`. An
  adapter converts into it on the way in and out of it on the way out
  (`bridge-telegram/src/format.rs` both ways; Discord's Markdown is Zaun's, so only its
  tokens change).
- The router (`bridge-core/src/router.rs`) is the only code that writes to the store. Adapters
  return the ids of what they posted (the text-holding message first) and never touch the map.
- Loop prevention has two layers: each adapter drops the bridge's own posts (Zaun
  `is_mine`, Discord's own webhooks and bot user, Telegram's bot id), and the router ignores
  any message the store already knows. Keep both.
- zaun-client calls block, so they run in `spawn_blocking`, and its events are read on their
  own thread (`zaun-events`). Never call zaun-client from an async task directly.

## Rules

- **Secrets come from the environment**, never from the config file, and never go in logs.
  The Telegram token is in request URLs, so log reqwest errors through `without_url()`.
- **Nothing pings across the bridge.** Copies are sent through `text::neutralise` (Zaun) or
  with no allowed mentions (Discord).
- **zaun-client and its patch move together.** The workspace `[patch.crates-io]`
  (`openmls_traits`, `openmls_sqlite_storage`) repeats zaun-client's own at the zaun-community
  commit it pins. `rusqlite` must stay on zaun-client's version, because `libsqlite3-sys`
  links only one sqlite3 per build.
- **Licence:** AGPL-3.0-only (zaun-client is). New dependencies need the maintainer's OK.
- This repo may name the platforms it bridges, Discord included, in code, docs and commits.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The router's tests use a fake `Sink` over an in-memory store. Each converter (Telegram
entities ⇄ Markdown, Discord tokens, webhook names, Zaun copy text) has table tests beside it.
Live testing needs a Zaun host (zaun-web's `scripts/README.md` runs one locally), a test
Discord server and a test Telegram group, all in one link.

## Commits and releases

Use Conventional Commits (`feat:`, `fix:`, …), and name files explicitly in `git add`. To
release, bump `[workspace.package] version`, commit, and tag `vX.Y.Z`. `release.yml` does the
rest.
