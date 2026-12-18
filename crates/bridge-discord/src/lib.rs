//! The bridge's Discord side. Messages come in over the gateway (the bot needs the Message
//! Content intent); copies go out through one webhook per channel, named after their author
//! (the bot needs Manage Webhooks in each linked channel).

use anyhow::{Context as _, anyhow, bail};
use bridge_core::text::{Token, rewrite_tokens, split_files, token_fallback, truncate_chars};
use bridge_core::{Author, FileData, Inbound, Outgoing, Platform, Post, RoomRef, Sink};
use serenity::all::{
    ChannelId, Context, CreateAllowedMentions, CreateAttachment, CreateWebhook, EditWebhookMessage,
    EventHandler, ExecuteWebhook, GatewayIntents, GuildId, Http, Message, MessageId,
    MessageUpdateEvent, Ready, Webhook,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tracing::{error, info, warn};

/// The name of the webhook the bridge makes in each channel.
const HOOK_NAME: &str = "Zaun bridge";
/// A message's text limit.
const TEXT_MAX: usize = 2000;
/// What a webhook message may carry in files on a server without boosts.
const UPLOAD_MAX: u64 = 10 * 1024 * 1024;

/// How the Discord side runs.
#[derive(Debug, Clone)]
pub struct DiscordConfig {
    /// The bot's token.
    pub token: String,
    /// Files larger than this aren't copied.
    pub max_file_bytes: u64,
    /// Whether other bots' (and other webhooks') messages are bridged too.
    pub bridge_bots: bool,
}

/// The Discord side.
pub struct Discord {
    http: Arc<Http>,
    hooks: Mutex<HashMap<u64, Webhook>>,
    own_hooks: Arc<RwLock<HashSet<u64>>>,
    me: u64,
    max_file_bytes: u64,
}

struct Handler {
    rooms: HashSet<u64>,
    tx: mpsc::Sender<Inbound>,
    own_hooks: Arc<RwLock<HashSet<u64>>>,
    me: u64,
    bridge_bots: bool,
    max_file_bytes: u64,
    download: reqwest::Client,
}

impl Discord {
    /// Logs in, connects to the gateway, and makes (or finds) the webhook in each linked
    /// channel. Messages from `rooms` go to `tx`.
    ///
    /// # Errors
    /// The token was refused.
    pub async fn start(
        cfg: DiscordConfig,
        rooms: HashSet<u64>,
        tx: mpsc::Sender<Inbound>,
    ) -> anyhow::Result<Arc<Self>> {
        let http = Arc::new(Http::new(&cfg.token));
        let me = http
            .get_current_user()
            .await
            .context("Discord: the token was refused")?;
        info!(bot = %me.name, "Discord ready");
        let own_hooks = Arc::new(RwLock::new(HashSet::new()));
        let discord = Arc::new(Self {
            http,
            hooks: Mutex::new(HashMap::new()),
            own_hooks: Arc::clone(&own_hooks),
            me: me.id.get(),
            max_file_bytes: cfg.max_file_bytes,
        });
        // Know our webhooks before the first message comes in, so their posts aren't
        // bridged back.
        for &room in &rooms {
            if let Err(e) = discord.hook(room).await {
                warn!(
                    channel = room,
                    error = format!("{e:#}"),
                    "Discord: no webhook (does the bot have Manage Webhooks there?)"
                );
            }
        }
        let handler = Handler {
            rooms,
            tx,
            own_hooks,
            me: me.id.get(),
            bridge_bots: cfg.bridge_bots,
            max_file_bytes: cfg.max_file_bytes,
            download: reqwest::Client::builder()
                .user_agent("zaun-bridge")
                .timeout(Duration::from_secs(300))
                .build()?,
        };
        let intents = GatewayIntents::GUILDS
            | GatewayIntents::GUILD_MESSAGES
            | GatewayIntents::MESSAGE_CONTENT;
        let mut client = serenity::Client::builder(&cfg.token, intents)
            .event_handler(handler)
            .await
            .context("Discord: could not set up the gateway")?;
        tokio::spawn(async move {
            if let Err(e) = client.start().await {
                error!(%e, "Discord: the gateway stopped");
            }
        });
        Ok(discord)
    }

    /// A channel's name, and whether the bridge's webhook is there, for `zaun-bridge check`.
    ///
    /// # Errors
    /// The bot can't see the channel.
    pub async fn describe(&self, room: &str) -> anyhow::Result<String> {
        let id: u64 = room.parse()?;
        let channel = ChannelId::new(id).to_channel(&self.http).await?;
        let name = channel.guild().map_or_else(
            || "a channel outside a server".into(),
            |c| format!("#{}", c.name),
        );
        Ok(match self.hook(id).await {
            Ok(_) => format!("{name}, webhook ready"),
            Err(e) => format!("{name}, NO WEBHOOK: {e:#}"),
        })
    }

    /// The bridge's webhook in a channel, made the first time.
    async fn hook(&self, channel: u64) -> anyhow::Result<Webhook> {
        let mut hooks = self.hooks.lock().await;
        if let Some(h) = hooks.get(&channel) {
            return Ok(h.clone());
        }
        let id = ChannelId::new(channel);
        let existing = id.webhooks(&self.http).await?.into_iter().find(|w| {
            w.name.as_deref() == Some(HOOK_NAME)
                && w.token.is_some()
                && w.user.as_ref().is_some_and(|u| u.id.get() == self.me)
        });
        let hook = match existing {
            Some(h) => h,
            None => {
                id.create_webhook(&self.http, CreateWebhook::new(HOOK_NAME))
                    .await?
            }
        };
        self.own_hooks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(hook.id.get());
        hooks.insert(channel, hook.clone());
        Ok(hook)
    }
}

/// A name Discord takes for a webhook post: no `@`, `#`, `:`, or "discord"/"clyde" in it,
/// at most 80 characters.
#[must_use]
pub fn webhook_name(name: &str, origin: Platform) -> String {
    let mut n = name
        .trim()
        .replace('@', "＠")
        .replace('#', "＃")
        .replace(':', "∶")
        .replace("```", "ˋˋˋ");
    for (word, stand_in) in [("discord", "dіscord"), ("clyde", "clуde")] {
        // Case-insensitively, with a Cyrillic letter in place of one Latin one.
        while let Some(i) = n.to_lowercase().find(word) {
            if !n.is_char_boundary(i) || !n.is_char_boundary(i + word.len()) {
                break;
            }
            n.replace_range(i..i + word.len(), stand_in);
        }
    }
    if n.is_empty() {
        n = "Someone".into();
    }
    truncate_chars(&format!("{n} ({})", origin.label()), 80)
}

/// A Discord message's text as the bridge's Markdown: mentions by name.
#[must_use]
pub fn content_to_markdown(
    content: &str,
    users: &HashMap<String, String>,
    roles: &HashMap<String, String>,
    channels: &HashMap<String, String>,
) -> String {
    rewrite_tokens(content, |t| {
        let named = match t {
            Token::User(id) => users.get(id).map(|n| format!("@{n}")),
            Token::Role(id) => roles.get(id).map(|n| format!("@{n}")),
            Token::Channel(id) => channels.get(id).map(|n| format!("#{n}")),
            Token::Emoji { .. } => None,
        };
        Some(named.unwrap_or_else(|| token_fallback(t)))
    })
}

impl Handler {
    fn is_ours(&self, author: u64, webhook: Option<u64>) -> bool {
        let hooks = self
            .own_hooks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        author == self.me || hooks.contains(&author) || webhook.is_some_and(|w| hooks.contains(&w))
    }

    /// Names for the mentions in a message, from what it carries and the cache.
    fn names(
        ctx: &Context,
        guild: Option<GuildId>,
        mentions: &[serenity::all::User],
    ) -> [HashMap<String, String>; 3] {
        let users = mentions
            .iter()
            .map(|u| {
                (
                    u.id.to_string(),
                    u.global_name.clone().unwrap_or_else(|| u.name.clone()),
                )
            })
            .collect();
        let mut roles = HashMap::new();
        let mut channels = HashMap::new();
        if let Some(guild) = guild.and_then(|g| ctx.cache.guild(g)) {
            roles = guild
                .roles
                .iter()
                .map(|(id, r)| (id.to_string(), r.name.clone()))
                .collect();
            channels = guild
                .channels
                .iter()
                .map(|(id, c)| (id.to_string(), c.name.clone()))
                .collect();
        }
        [users, roles, channels]
    }

    async fn files(&self, msg: &Message) -> Vec<FileData> {
        let mut files = Vec::with_capacity(msg.attachments.len());
        for a in &msg.attachments {
            let size = u64::from(a.size);
            let bytes = if size <= self.max_file_bytes {
                match self.fetch(&a.url, self.max_file_bytes).await {
                    Ok(b) => Some(Arc::<[u8]>::from(b)),
                    Err(e) => {
                        warn!(error = format!("{e:#}"), file = %a.filename, "Discord: download failed");
                        None
                    }
                }
            } else {
                None
            };
            files.push(FileData {
                name: a.filename.clone(),
                mime: a
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".into()),
                size,
                bytes,
            });
        }
        files
    }

    async fn fetch(&self, url: &str, max: u64) -> anyhow::Result<Vec<u8>> {
        let mut res = self.download.get(url).send().await?.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > max {
                bail!("larger than {max} bytes");
            }
        }
        Ok(bytes)
    }
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        info!(guilds = ready.guilds.len(), "Discord gateway connected");
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if !self.rooms.contains(&msg.channel_id.get())
            || self.is_ours(msg.author.id.get(), msg.webhook_id.map(|w| w.get()))
            || (msg.author.bot && !self.bridge_bots)
        {
            return;
        }
        let [users, roles, channels] = Self::names(&ctx, msg.guild_id, &msg.mentions);
        let mut text = content_to_markdown(&msg.content, &users, &roles, &channels);
        for sticker in &msg.sticker_items {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("[sticker: {}]", sticker.name));
        }
        let files = self.files(&msg).await;
        if text.is_empty() && files.is_empty() {
            return; // a join notice, a pin notice, an embed-only post, …
        }
        let name = msg
            .member
            .as_ref()
            .and_then(|m| m.nick.clone())
            .or_else(|| msg.author.global_name.clone())
            .unwrap_or_else(|| msg.author.name.clone());
        let post = Post {
            room: RoomRef::new(Platform::Discord, msg.channel_id.get().to_string()),
            msg_id: msg.id.get().to_string(),
            author: Author {
                name,
                avatar_url: Some(msg.author.face()),
            },
            text,
            files,
            reply_to: msg
                .message_reference
                .as_ref()
                .and_then(|r| r.message_id)
                .map(|id| id.get().to_string()),
        };
        let _ = self.tx.send(Inbound::Created(post)).await;
    }

    async fn message_update(
        &self,
        ctx: Context,
        _old: Option<Message>,
        _new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        if !self.rooms.contains(&event.channel_id.get()) {
            return;
        }
        if event
            .author
            .as_ref()
            .is_some_and(|a| self.is_ours(a.id.get(), None))
        {
            return;
        }
        // Discord also sends updates when only embeds load; only text changes matter.
        let Some(content) = event.content else { return };
        let mentions = event.mentions.unwrap_or_default();
        let [users, roles, channels] = Self::names(&ctx, event.guild_id, &mentions);
        let _ = self
            .tx
            .send(Inbound::Edited {
                room: RoomRef::new(Platform::Discord, event.channel_id.get().to_string()),
                msg_id: event.id.get().to_string(),
                text: content_to_markdown(&content, &users, &roles, &channels),
            })
            .await;
    }

    async fn message_delete(
        &self,
        _ctx: Context,
        channel_id: ChannelId,
        deleted: MessageId,
        _guild: Option<GuildId>,
    ) {
        if self.rooms.contains(&channel_id.get()) {
            let _ = self
                .tx
                .send(Inbound::Deleted {
                    room: RoomRef::new(Platform::Discord, channel_id.get().to_string()),
                    msg_id: deleted.get().to_string(),
                })
                .await;
        }
    }

    async fn message_delete_bulk(
        &self,
        ctx: Context,
        channel_id: ChannelId,
        deleted: Vec<MessageId>,
        guild: Option<GuildId>,
    ) {
        for id in deleted {
            self.message_delete(ctx.clone(), channel_id, id, guild)
                .await;
        }
    }
}

/// The copy's text: an optional quoted line for a reply, the text, and lines for files that
/// didn't go.
fn copy_text(msg: &Outgoing, lines: &[String]) -> String {
    let mut out = String::new();
    if let Some(r) = &msg.reply
        && !r.excerpt.is_empty()
    {
        out.push_str(&format!(
            "-# ↪ **{}**: {}\n",
            r.author,
            r.excerpt.replace('\n', " ")
        ));
    }
    out.push_str(&msg.text);
    for line in lines {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    truncate_chars(&out, TEXT_MAX)
}

#[async_trait::async_trait]
impl Sink for Discord {
    async fn send(&self, room: &str, msg: &Outgoing) -> anyhow::Result<Vec<String>> {
        let hook = self.hook(room.parse()?).await?;
        let cap = UPLOAD_MAX.min(self.max_file_bytes);
        let mut total = 0u64;
        let (files, lines) = split_files(&msg.files, |f| {
            let fits = total + f.size <= cap;
            if fits {
                total += f.size;
            }
            fits
        });
        let username = webhook_name(&msg.author.name, msg.origin);
        let build = |with_files: bool| {
            let mut lines = lines.clone();
            if !with_files {
                lines.extend(files.iter().map(|f| bridge_core::text::not_bridged(f)));
            }
            let mut text = copy_text(msg, &lines);
            if text.is_empty() && (!with_files || files.is_empty()) {
                text = "\u{200B}".into();
            }
            let mut b = ExecuteWebhook::new()
                .content(text)
                .username(username.clone())
                .allowed_mentions(CreateAllowedMentions::new());
            if let Some(url) = &msg.author.avatar_url {
                b = b.avatar_url(url.clone());
            }
            if with_files {
                for f in &files {
                    if let Some(bytes) = &f.bytes {
                        b = b.add_file(CreateAttachment::bytes(bytes.to_vec(), f.name.clone()));
                    }
                }
            }
            b
        };
        let sent = match hook.execute(&self.http, true, build(true)).await {
            Ok(m) => m,
            Err(e) if !files.is_empty() => {
                warn!(%e, "Discord refused the files; sending the text alone");
                hook.execute(&self.http, true, build(false)).await?
            }
            Err(e) => return Err(e.into()),
        };
        let sent = sent.ok_or_else(|| anyhow!("Discord answered no message"))?;
        Ok(vec![sent.id.get().to_string()])
    }

    async fn edit(&self, room: &str, msg_id: &str, msg: &Outgoing) -> anyhow::Result<()> {
        let hook = self.hook(room.parse()?).await?;
        let text = copy_text(msg, &[]);
        hook.edit_message(
            &self.http,
            MessageId::new(msg_id.parse()?),
            EditWebhookMessage::new()
                .content(if text.is_empty() {
                    "\u{200B}".into()
                } else {
                    text
                })
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await?;
        Ok(())
    }

    async fn delete(&self, room: &str, msg_id: &str) -> anyhow::Result<()> {
        let hook = self.hook(room.parse()?).await?;
        hook.delete_message(&self.http, None, MessageId::new(msg_id.parse()?))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_names_are_ones_discord_takes() {
        assert_eq!(webhook_name("ann", Platform::Zaun), "ann (Zaun)");
        assert_eq!(
            webhook_name(" a@b#c:d ", Platform::Telegram),
            "a＠b＃c∶d (Telegram)"
        );
        assert_eq!(
            webhook_name("My Discord fan", Platform::Zaun),
            "My dіscord fan (Zaun)"
        );
        assert_eq!(webhook_name("", Platform::Zaun), "Someone (Zaun)");
        assert_eq!(
            webhook_name(&"x".repeat(100), Platform::Zaun)
                .chars()
                .count(),
            80
        );
    }

    #[test]
    fn mentions_become_names() {
        let users = HashMap::from([("1".to_owned(), "ann".to_owned())]);
        let roles = HashMap::from([("2".to_owned(), "mods".to_owned())]);
        let channels = HashMap::from([("3".to_owned(), "general".to_owned())]);
        assert_eq!(
            content_to_markdown(
                "<@1> <@!9> <@&2> <#3> <:wave:4> <t:1:R>",
                &users,
                &roles,
                &channels
            ),
            "@ann @unknown @mods #general :wave: <t:1:R>"
        );
    }

    #[test]
    fn replies_are_quoted_above_the_text() {
        let msg = Outgoing {
            origin: Platform::Zaun,
            author: Author::default(),
            text: "yes".into(),
            files: vec![],
            reply: Some(bridge_core::Reply {
                msg_id: None,
                author: "bo".into(),
                excerpt: "are you\nthere".into(),
            }),
        };
        assert_eq!(
            copy_text(&msg, &["📎 a (1 B): not bridged".into()]),
            "-# ↪ **bo**: are you there\nyes\n📎 a (1 B): not bridged"
        );
    }
}
