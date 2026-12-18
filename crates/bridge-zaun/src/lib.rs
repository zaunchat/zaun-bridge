//! The bridge's Zaun side. The bridge is an ordinary member of each community it bridges,
//! through zaun-client: Zaun has no way to post under another name, so each copy starts with
//! its author's name and platform (`**ann** (Telegram): hello`).
//!
//! zaun-client's calls block until the host answers (1–5 s over the relays), so they run on
//! tokio's blocking pool; its events are read on a thread of their own, as zaun-web does.

use anyhow::{Context as _, anyhow};
use bridge_core::text::{
    Token, escape_markdown, neutralise, not_bridged, rewrite_tokens, split_files, token_fallback,
    truncate_chars,
};
use bridge_core::{Author, FileData, Inbound, Outgoing, Platform, Post, RoomRef, Sink};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};
use zaun_client::protocol::bits::Permissions;
use zaun_client::protocol::ids::{ChannelId, CommunityId, MemberId, MessageId, RoleId};
use zaun_client::protocol::model::ChannelKind;
use zaun_client::{Channel, Client, Community, EditMessage, Event, Message, MessageOptions};

/// Zaun's message text limit.
const TEXT_MAX: usize = 4000;

/// How the Zaun side runs.
#[derive(Debug, Clone)]
pub struct ZaunConfig {
    /// Where zaun-client keeps its store and community keys.
    pub data_dir: PathBuf,
    /// The store's passphrase.
    pub passphrase: String,
    /// The bridge member's name in each community.
    pub display_name: String,
    /// SimpleX relays to use instead of the defaults (`smp://…`, `xftp://…`).
    pub relays: Vec<String>,
    /// Files larger than this aren't copied.
    pub max_file_bytes: u64,
}

/// A room the bridge member can see, for `zaun-bridge rooms`.
#[derive(Debug, Clone)]
pub struct RoomInfo {
    /// Its reference (`zaun:<community>/<channel>`).
    pub room: RoomRef,
    /// "Community › #channel".
    pub name: String,
    /// Whether it's end-to-end encrypted (no files there).
    pub encrypted: bool,
}

/// The Zaun side.
pub struct Zaun {
    client: Client,
    display_name: String,
    files_dir: PathBuf,
    max_file_bytes: u64,
}

fn room_id(community: &Community, channel: &Channel) -> String {
    format!("{}/{}", community.id().to_b64(), channel.id().to_b64())
}

fn parse_room(room: &str) -> anyhow::Result<(CommunityId, ChannelId)> {
    let (c, ch) = room
        .split_once('/')
        .context("a Zaun room is <community>/<channel>")?;
    Ok((
        CommunityId::from_b64(c).map_err(|e| anyhow!("community id: {e:?}"))?,
        ChannelId::from_b64(ch).map_err(|e| anyhow!("channel id: {e:?}"))?,
    ))
}

fn parse_message(id: &str) -> anyhow::Result<MessageId> {
    MessageId::from_b64(id).map_err(|e| anyhow!("message id: {e:?}"))
}

/// Runs a blocking zaun-client call off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(f).await?
}

impl Zaun {
    /// Opens the store and reconnects every community the bridge has joined.
    ///
    /// # Errors
    /// The passphrase is wrong, or the store can't be opened.
    pub async fn start(cfg: ZaunConfig) -> anyhow::Result<Arc<Self>> {
        let files_dir = cfg.data_dir.join("bridge-files");
        std::fs::create_dir_all(&files_dir)
            .with_context(|| format!("could not create {}", files_dir.display()))?;
        let (dir, name, key, relays) = (
            cfg.data_dir.clone(),
            cfg.display_name.clone(),
            cfg.passphrase,
            cfg.relays,
        );
        let client = blocking(move || {
            // The bridge reads every linked channel, so the host pushes them all in full.
            let mut b = Client::builder(&dir).name(name).key(key).all_channels(true);
            for r in relays {
                b = b.relay(r);
            }
            b.start().context("Zaun: could not start the client")
        })
        .await?;
        info!(communities = client.communities().len(), "Zaun ready");
        Ok(Arc::new(Self {
            client,
            display_name: cfg.display_name,
            files_dir,
            max_file_bytes: cfg.max_file_bytes,
        }))
    }

    /// Joins a community with an invite (`zaun://join/…`). Answers its name.
    ///
    /// # Errors
    /// The invite was refused or expired.
    pub async fn join(&self, invite: &str) -> anyhow::Result<String> {
        let (client, invite, name) = (
            self.client.clone(),
            invite.to_owned(),
            self.display_name.clone(),
        );
        blocking(move || Ok(client.join(&invite, &name)?.name())).await
    }

    /// The text channels of every community the bridge is in.
    #[must_use]
    pub fn rooms(&self) -> Vec<RoomInfo> {
        let mut rooms = Vec::new();
        for community in self.client.communities() {
            for channel in community.channels() {
                if !matches!(
                    channel.kind(),
                    ChannelKind::Text | ChannelKind::Announcement
                ) {
                    continue;
                }
                rooms.push(RoomInfo {
                    room: RoomRef::new(Platform::Zaun, room_id(&community, &channel)),
                    name: format!("{} › #{}", community.name(), channel.name()),
                    encrypted: channel.is_encrypted(),
                });
            }
        }
        rooms
    }

    /// A room's name and whether the bridge may post there, for `zaun-bridge check`.
    ///
    /// # Errors
    /// The room's ids don't read, or the bridge isn't in that community.
    pub fn describe(&self, room: &str) -> anyhow::Result<String> {
        let (c, ch) = parse_room(room)?;
        if !self.client.communities().iter().any(|k| k.id() == c) {
            anyhow::bail!("the bridge isn't in that community (run `zaun-bridge join`)");
        }
        let community = self.client.community(c);
        let channel = community.channel(ch);
        if channel.data().is_none() {
            anyhow::bail!("no such channel in {}", community.name());
        }
        let can_post = community
            .me()
            .is_some_and(|me| me.can(Permissions::SEND_MESSAGES, Some(&channel)));
        Ok(format!(
            "{} › #{}{}{}",
            community.name(),
            channel.name(),
            if channel.is_encrypted() {
                ", encrypted (no files)"
            } else {
                ""
            },
            if can_post { "" } else { ", CANNOT POST" },
        ))
    }

    /// Reads zaun-client's events on a thread of their own and sends what happens in `rooms`
    /// to `tx`, until `tx` closes or the client stops.
    pub fn spawn_events(
        self: &Arc<Self>,
        rooms: HashSet<String>,
        tx: mpsc::Sender<Inbound>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("zaun-events".into())
            .spawn(move || {
                for event in me.client.events() {
                    let inbound = me.inbound(event, &rooms);
                    for ev in inbound {
                        if tx.blocking_send(ev).is_err() {
                            return;
                        }
                    }
                }
            })
    }

    /// Stops the client (it saves its store).
    pub async fn close(&self) {
        let client = self.client.clone();
        let _ = tokio::task::spawn_blocking(move || client.close()).await;
    }

    fn inbound(&self, event: Event, rooms: &HashSet<String>) -> Vec<Inbound> {
        let here = |community: &Community, channel: &Channel| {
            let id = room_id(community, channel);
            rooms
                .contains(&id)
                .then(|| RoomRef::new(Platform::Zaun, id))
        };
        match event {
            Event::Ready(c) => {
                info!(community = %c.name(), "Zaun: connected");
                vec![]
            }
            Event::Disconnect(c) => {
                warn!(community = %c.name(), "Zaun: disconnected; the client reconnects by itself");
                vec![]
            }
            Event::MessageCreate(m) if !m.is_mine() => {
                let Some(room) = here(m.community(), m.channel()) else {
                    return vec![];
                };
                let text = message_text(&m);
                let files = self.files(&m);
                if text.is_empty() && files.is_empty() {
                    return vec![];
                }
                vec![Inbound::Created(Post {
                    room,
                    msg_id: m.id().to_b64(),
                    author: Author {
                        name: m.author().display_name(),
                        avatar_url: None,
                    },
                    text,
                    files,
                    reply_to: m.reply_to().map(|r| r.to_b64()),
                })]
            }
            Event::MessageUpdate {
                message,
                author,
                content,
                ..
            } => {
                if author.is_some_and(|a| a.is_me()) {
                    return vec![];
                }
                let Some(room) = here(message.community(), message.channel()) else {
                    return vec![];
                };
                vec![Inbound::Edited {
                    room,
                    msg_id: message.id().to_b64(),
                    text: names(message.community(), &content),
                }]
            }
            Event::MessageDelete { message, .. } => here(message.community(), message.channel())
                .map(|room| Inbound::Deleted {
                    room,
                    msg_id: message.id().to_b64(),
                })
                .into_iter()
                .collect(),
            Event::MessageDeleteBulk { channel, messages } => {
                let Some(room) = here(channel.community(), &channel) else {
                    return vec![];
                };
                messages
                    .iter()
                    .map(|m| Inbound::Deleted {
                        room: room.clone(),
                        msg_id: m.id().to_b64(),
                    })
                    .collect()
            }
            _ => vec![],
        }
    }

    /// Downloads a message's files (size- and SHA3-256-checked by zaun-client).
    fn files(&self, m: &Message) -> Vec<FileData> {
        m.attachments()
            .iter()
            .map(|a| {
                let bytes = (a.size() <= self.max_file_bytes)
                    .then(|| match a.download(&self.files_dir) {
                        Ok(path) => {
                            let read = std::fs::read(&path);
                            let _ = std::fs::remove_file(&path);
                            read.map(Arc::<[u8]>::from).ok()
                        }
                        Err(e) => {
                            warn!(%e, file = a.name(), "Zaun: download failed");
                            None
                        }
                    })
                    .flatten();
                FileData {
                    name: if a.name().is_empty() {
                        "file".into()
                    } else {
                        a.name().into()
                    },
                    mime: a.content_type().into(),
                    size: a.size(),
                    bytes,
                }
            })
            .collect()
    }

    fn channel(&self, room: &str) -> anyhow::Result<Channel> {
        let (c, ch) = parse_room(room)?;
        Ok(self.client.community(c).channel(ch))
    }
}

/// Mentions, channels and roles by name; custom emoji as `:name:`.
fn names(community: &Community, text: &str) -> String {
    rewrite_tokens(text, |t| {
        let named = match t {
            Token::User(id) => MemberId::from_b64(id)
                .ok()
                .map(|m| format!("@{}", community.member(m).display_name())),
            Token::Role(id) => RoleId::from_b64(id)
                .ok()
                .map(|r| format!("@{}", community.role(r).name())),
            Token::Channel(id) => ChannelId::from_b64(id)
                .ok()
                .map(|c| format!("#{}", community.channel(c).name())),
            Token::Emoji { .. } => None,
        };
        Some(named.unwrap_or_else(|| token_fallback(t)))
    })
}

/// A message's text, or (for a bot's post with none) its embeds' titles and descriptions.
fn message_text(m: &Message) -> String {
    let mut text = names(m.community(), m.content());
    for embed in m.embeds() {
        for part in [&embed.title, &embed.description].into_iter().flatten() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&names(m.community(), part));
        }
    }
    text
}

/// The copy's text: the reply quote (when Zaun can't answer the copy itself), the name line,
/// the text, and lines for files that didn't go.
fn copy_text(msg: &Outgoing, quote: bool, lines: &[String]) -> String {
    let mut out = String::new();
    if quote
        && let Some(r) = &msg.reply
        && !r.excerpt.is_empty()
    {
        out.push_str(&format!(
            "> ↪ **{}**: {}\n",
            escape_markdown(&r.author),
            neutralise(&r.excerpt.replace('\n', " "))
        ));
    }
    out.push_str(&format!(
        "**{}** ({}): {}",
        escape_markdown(&msg.author.name),
        msg.origin.label(),
        neutralise(&msg.text)
    ));
    for line in lines {
        out.push('\n');
        out.push_str(&neutralise(line));
    }
    truncate_chars(&out, TEXT_MAX)
}

#[async_trait::async_trait]
impl Sink for Zaun {
    async fn send(&self, room: &str, msg: &Outgoing) -> anyhow::Result<Vec<String>> {
        let channel = self.channel(room)?;
        let encrypted = channel.is_encrypted();
        let max = self.max_file_bytes;
        // An encrypted channel takes no files.
        let (files, lines) = split_files(&msg.files, |f| !encrypted && f.size <= max);
        let reply = msg
            .reply
            .as_ref()
            .and_then(|r| r.msg_id.as_deref())
            .and_then(|id| parse_message(id).ok());
        let with_files: Vec<(String, Vec<u8>)> = files
            .iter()
            .filter_map(|f| Some((f.name.clone(), f.bytes.as_ref()?.to_vec())))
            .collect();
        let text = copy_text(msg, reply.is_none(), &lines);
        let without_files = {
            let mut lines = lines.clone();
            lines.extend(files.iter().map(|f| not_bridged(f)));
            copy_text(msg, reply.is_none(), &lines)
        };
        let sent = blocking(move || {
            let build = |text: &str, files: &[(String, Vec<u8>)]| {
                let mut o = MessageOptions::new().content(text);
                if let Some(id) = reply {
                    o = o.reply_to(id);
                }
                for (name, bytes) in files {
                    o = o.file_bytes(name.clone(), bytes.clone());
                }
                o
            };
            match channel.send(build(&text, &with_files)) {
                Ok(m) => Ok(m),
                Err(e) if !with_files.is_empty() => {
                    warn!(%e, "Zaun refused the files; sending the text alone");
                    Ok(channel.send(build(&without_files, &[]))?)
                }
                Err(e) => Err(e.into()),
            }
        })
        .await?;
        Ok(vec![sent.id().to_b64()])
    }

    async fn edit(&self, room: &str, msg_id: &str, msg: &Outgoing) -> anyhow::Result<()> {
        let message = self.channel(room)?.message(parse_message(msg_id)?);
        let text = copy_text(msg, false, &[]);
        blocking(move || Ok(message.edit(EditMessage::new().content(text))?)).await
    }

    async fn delete(&self, room: &str, msg_id: &str) -> anyhow::Result<()> {
        let message = self.channel(room)?.message(parse_message(msg_id)?);
        blocking(move || Ok(message.delete()?)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_core::Reply;

    fn out(text: &str, reply: Option<Reply>) -> Outgoing {
        Outgoing {
            origin: Platform::Telegram,
            author: Author {
                name: "a_b".into(),
                avatar_url: None,
            },
            text: text.into(),
            files: vec![],
            reply,
        }
    }

    #[test]
    fn copies_carry_the_name_and_platform() {
        assert_eq!(
            copy_text(&out("hi @everyone", None), true, &[]),
            "**a\\_b** (Telegram): hi \\@everyone"
        );
        let reply = Reply {
            msg_id: None,
            author: "bo".into(),
            excerpt: "earlier".into(),
        };
        assert_eq!(
            copy_text(
                &out("yes", Some(reply.clone())),
                true,
                &["📎 x (1 B): not bridged".into()]
            ),
            "> ↪ **bo**: earlier\n**a\\_b** (Telegram): yes\n📎 x (1 B): not bridged"
        );
        // Answered natively: no quote.
        assert_eq!(
            copy_text(&out("yes", Some(reply)), false, &[]),
            "**a\\_b** (Telegram): yes"
        );
    }
}
