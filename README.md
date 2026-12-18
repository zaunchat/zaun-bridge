# zaun-bridge

zaun-bridge copies messages between [Zaun](https://github.com/zaunchat/zaun-community)
communities, Discord servers and Telegram groups. You group rooms into **links**, and each
message posted in one room of a link is copied to the others. Replies, edits, deletions and
files are copied too.

```
            ┌──────────── link "general" ─────────────┐
  Zaun #general  ⇄  Discord #general  ⇄  Telegram "Our group"
```

On each platform, a copy shows who wrote the message and where:

| Platform | Copy | Replies |
|---|---|---|
| Zaun | `**ann** (Discord): hello`, from the bridge's member | answers the copy natively when the bridge knows it; otherwise a quoted line `↪ bo: …` |
| Discord | a webhook post under the author's name and picture, `ann (Telegram)` | a small quoted line `↪ bo: …` |
| Telegram | **ann** *(Zaun)*: hello, from the bot | answers the copy natively when the bridge knows it; otherwise a quote |

It's one program, written in Rust. On Zaun it is an ordinary member, through
[zaun-client](https://github.com/zaunchat/zaun-client). It holds Discord's gateway open and
reads Telegram's updates by long polling. No change to a Zaun host is needed.

## What gets bridged

- **Text.** Formatting carries over: bold, italic, underline, strikethrough, spoilers, code,
  code blocks, quotes and links. Mentions become `@name` and channel links `#name`, and
  `@everyone`/`@here` never ping anyone on the other side.
- **Replies**, **edits** and **deletions** of the original message. If a moderator edits or
  deletes a copy, the change stays on that platform.
- **Files**, up to `max_file_mb` and each platform's own limit. Discord takes 10 MB per webhook
  message. Telegram bots download up to 20 MB and upload up to 50 MB. A file that can't go
  shows as a line instead, `📎 photo.png (12.4 MB): not bridged`.
- Stickers are copied as `[sticker 😀]`, and custom emoji as `:name:`.

Not bridged yet: reactions, threads and forum topics, direct messages, polls, and
embeds/cards (a Zaun bot post with no text sends its embeds' titles and descriptions).

Limitations:

- **Telegram can't report deletions.** The Bot API never says a message was deleted, so a
  message deleted on Telegram stays bridged. Deletions in the other direction do work.
- **Zaun has no per-message author.** Copies posted into Zaun come from the bridge's member,
  with the original author's name at the start.
- **Encrypted Zaun channels** accept no files, so files sent into one become the "not bridged"
  line. Copies into such a channel are sealed like any member's posts.

## Setting it up

### 1. Discord

1. Create an application at <https://discord.com/developers/applications>, then add a bot.
2. Under **Bot**, turn on **Message Content Intent** and copy the token into `DISCORD_TOKEN`.
3. Invite the bot with the scope `bot` and these permissions: View Channels, Read Message
   History, Send Messages and **Manage Webhooks**. The bridge creates one webhook called
   "Zaun bridge" in each linked channel, and posts copies through it.
4. Turn on Developer Mode, then right-click each channel and choose Copy Channel ID. In the
   config, the channel is written `discord:<id>`.

### 2. Telegram

1. Ask [@BotFather](https://t.me/BotFather) for a bot (`/newbot`) and put its token in
   `TELEGRAM_TOKEN`.
2. Use `/setprivacy` → **Disable**, so the bot sees every message in a group. Making it an
   admin works too. If you change privacy after the bot joined a group, remove the bot and
   add it again.
3. Add the bot to the group.
4. Find the chat's id. For example, run the bridge with `RUST_LOG=bridge_telegram=debug` and
   post in the group; it logs `not a linked chat` together with the id. Group ids are
   negative, `telegram:-1001234567890`.

Only one program can read a bot's updates. If the bot has a webhook set, or another
program polls it, the bridge logs a conflict.

### 3. Zaun

The bridge needs its own Zaun identity: a store folder and a passphrase.

```sh
export ZAUN_BRIDGE_PASSPHRASE='a long passphrase'
zaun-bridge join 'zaun://join/…'      # once for each community; prints its rooms
zaun-bridge rooms                     # every room the bridge can link, as zaun:<community>/<channel>
```

Give the bridge's member permission to post in each linked channel. Keep `data/zaun` and
the passphrase safe and backed up: together they are the bridge's identity in every community
it has joined.

### 4. The config

Copy [`zaun-bridge.example.toml`](zaun-bridge.example.toml) to `zaun-bridge.toml` and fill in
the links. Secrets never go in the file: each is read from the environment variable the file
names (`ZAUN_BRIDGE_PASSPHRASE`, `DISCORD_TOKEN`, `TELEGRAM_TOKEN` by default). A platform
that no link uses doesn't need its section or its token.

```toml
[[link]]
name = "general"
rooms = ["zaun:Ab3…/Xy9…", "discord:123456789012345678", "telegram:-1001234567890"]
```

A link can join any two or more rooms, and can include several rooms on the same platform. A
room belongs to only one link.

```sh
zaun-bridge check     # can the bridge see each room and post there?
zaun-bridge           # bridge (same as `zaun-bridge run`); stop with Ctrl-C or SIGTERM
```

Logs go to stderr. Set the level with `RUST_LOG`, for example `RUST_LOG=debug` or
`RUST_LOG=info,bridge_discord=debug`.

## Running it

**Release binaries.** [Releases](https://github.com/zaunchat/zaun-bridge/releases) have Linux
x86_64 and aarch64 archives, each with a `.sha256`.

**Container:**

```sh
mkdir data && cp zaun-bridge.example.toml data/zaun-bridge.toml   # then edit it
docker run --rm -it -v "$PWD/data:/data" --env-file .env ghcr.io/zaunchat/zaun-bridge join 'zaun://join/…'
docker run -d --name zaun-bridge --restart unless-stopped -v "$PWD/data:/data" --env-file .env ghcr.io/zaunchat/zaun-bridge
```

`/data` holds the config, the message map and zaun-client's store, and paths in the config
are relative to it. `.env` holds the three secrets.

**systemd:**

```ini
[Unit]
Description=zaun-bridge
After=network-online.target
Wants=network-online.target

[Service]
WorkingDirectory=/var/lib/zaun-bridge
EnvironmentFile=/etc/zaun-bridge.env
ExecStart=/usr/local/bin/zaun-bridge -c /var/lib/zaun-bridge/zaun-bridge.toml
Restart=on-failure
DynamicUser=yes
StateDirectory=zaun-bridge

[Install]
WantedBy=multi-user.target
```

## How it works

```
 zaun-client events ─┐                              ┌─▶ Zaun sink     (channel.send, as the member)
 Discord gateway ────┼─▶ Inbound ─▶ Router ─▶ store ┼─▶ Discord sink  (the channel's webhook)
 Telegram getUpdates ┘     (one queue per link)     └─▶ Telegram sink (sendMessage, uploads)
```

| Crate | Job |
|---|---|
| `bridge-core` | rooms (`zaun:…`, `discord:…`, `telegram:…`), messages, the `Sink` trait, text helpers (mention tokens, escaping, excerpts), the `Router` |
| `bridge-store` | the message map in SQLite. For each original it records the copy in every room (a copy can be several messages, such as a text and its files), so edits, deletes and replies reach them. Entries are forgotten after `retention_days` |
| `bridge-zaun` | zaun-client as a member: events read on a thread, blocking calls on tokio's blocking pool |
| `bridge-discord` | serenity: the gateway for incoming messages, one webhook per channel for copies |
| `bridge-telegram` | the Bot API over reqwest, converting Telegram's entities to and from Markdown |
| `zaun-bridge` | the binary: config, `run`, `join`, `rooms`, `check` |

The bridge doesn't copy its own posts back, which prevents loops. Zaun marks the bridge's own
messages, Discord identifies its webhooks, and Telegram never sends a bot's own messages. As a
backstop, the router ignores any message it already knows as a copy. It also handles each
link's messages in order, so an edit never overtakes its message.

## Building

```sh
cargo build --release -p zaun-bridge     # Rust 1.99.1 (rust-toolchain.toml), a C compiler, cmake
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Releases come from a tag that matches the version in `Cargo.toml` (`git tag v0.1.0 && git
push --tags`). The [release workflow](.github/workflows/release.yml) then builds both Linux
targets, pushes `ghcr.io/zaunchat/zaun-bridge:<version>` (and `latest`) for amd64 and arm64,
and publishes the GitHub release.

## Licence

AGPL-3.0-only, like zaun-client, which it links. See [LICENSE](LICENSE).
