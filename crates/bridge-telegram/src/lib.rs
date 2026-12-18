//! The bridge's Telegram side, over the Bot API: long polling in, `sendMessage` and uploads out.
//!
//! The bot must see the group's messages: turn its privacy mode off with BotFather (or make it
//! an admin). The Bot API reports no deletions, so a message deleted on Telegram stays bridged.

mod api;
pub mod format;

use anyhow::Context as _;
use api::{Api, ApiError, Message, Update, User};
use bridge_core::text::{not_bridged, split_files, truncate_chars};
use bridge_core::{Author, FileData, Inbound, Outgoing, Platform, Post, RoomRef, Sink};
use format::{entities_to_markdown, escape_html, markdown_to_html};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// The Bot API serves downloads up to 20 MB.
const DOWNLOAD_MAX: u64 = 20_000_000;
/// It takes photos up to 10 MB, other files up to 50 MB.
const PHOTO_MAX: u64 = 10_000_000;
const UPLOAD_MAX: u64 = 50_000_000;
/// Room for the name line and file lines within Telegram's 4096 characters.
const TEXT_MAX: usize = 3500;
const CAPTION_MAX: usize = 900;
const CALL: Duration = Duration::from_secs(60);

/// How the Telegram side runs.
#[derive(Debug, Clone)]
pub struct TelegramConfig {
    /// The bot's token from BotFather.
    pub token: String,
    /// Files larger than this aren't copied.
    pub max_file_bytes: u64,
}

/// The Telegram side.
pub struct Telegram {
    api: Api,
    me: User,
    max_file_bytes: u64,
}

#[derive(Deserialize)]
struct Sent {
    message_id: i64,
}

impl Telegram {
    /// Checks the token and answers the Telegram side.
    ///
    /// # Errors
    /// The token was refused, or Telegram couldn't be reached.
    pub async fn start(cfg: TelegramConfig) -> anyhow::Result<Arc<Self>> {
        let api = Api::new(&cfg.token)?;
        let me: User = api
            .call("getMe", &json!({}), CALL)
            .await
            .context("Telegram: getMe failed (is the token right?)")?;
        info!(
            bot = me.username.as_deref().unwrap_or(&me.first_name),
            "Telegram ready"
        );
        Ok(Arc::new(Self {
            api,
            me,
            max_file_bytes: cfg.max_file_bytes,
        }))
    }

    /// A chat's title (or its kind, for a private chat), for `zaun-bridge check`.
    ///
    /// # Errors
    /// The bot can't see the chat.
    pub async fn describe(&self, chat: &str) -> anyhow::Result<String> {
        let chat: api::Chat = self
            .api
            .call("getChat", &json!({ "chat_id": chat.parse::<i64>()? }), CALL)
            .await?;
        Ok(match (chat.title, chat.kind) {
            (Some(t), Some(k)) => format!("{t} ({k})"),
            (Some(t), None) => t,
            (None, k) => k.unwrap_or_default(),
        })
    }

    /// Polls for updates from the linked chats until `tx` closes.
    pub fn spawn_updates(
        self: &Arc<Self>,
        rooms: HashSet<i64>,
        tx: mpsc::Sender<Inbound>,
    ) -> JoinHandle<()> {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let mut offset = 0i64;
            while !tx.is_closed() {
                let body = json!({
                    "offset": offset,
                    "timeout": 50,
                    "allowed_updates": ["message", "edited_message", "channel_post", "edited_channel_post"],
                });
                match me
                    .api
                    .call::<Vec<Update>>("getUpdates", &body, Duration::from_secs(70))
                    .await
                {
                    Ok(updates) => {
                        for u in updates {
                            offset = offset.max(u.update_id + 1);
                            me.update(u, &rooms, &tx).await;
                        }
                    }
                    Err(e) => {
                        if e.downcast_ref::<ApiError>().is_some_and(|a| a.code == 409) {
                            error!(
                                "Telegram: another program is reading this bot's updates (or a webhook is set); stop it"
                            );
                        } else {
                            warn!(error = format!("{e:#}"), "Telegram: polling failed");
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        })
    }

    async fn update(&self, u: Update, rooms: &HashSet<i64>, tx: &mpsc::Sender<Inbound>) {
        let (msg, edited) = match (
            u.message.or(u.channel_post),
            u.edited_message.or(u.edited_channel_post),
        ) {
            (Some(m), _) => (m, false),
            (None, Some(m)) => (m, true),
            (None, None) => return,
        };
        if !rooms.contains(&msg.chat.id) {
            debug!(chat = msg.chat.id, "Telegram: not a linked chat");
            return;
        }
        if msg.from.as_ref().is_some_and(|f| f.id == self.me.id) {
            return;
        }
        let room = RoomRef::new(Platform::Telegram, msg.chat.id.to_string());
        let msg_id = msg.message_id.to_string();
        let text = message_markdown(&msg);
        let ev = if edited {
            Inbound::Edited { room, msg_id, text }
        } else {
            let files = self.files(&msg).await;
            if text.is_empty() && files.is_empty() {
                return; // a service message (someone joined, a title changed, …)
            }
            Inbound::Created(Post {
                room,
                msg_id,
                author: Author {
                    name: author_name(&msg),
                    avatar_url: None,
                },
                text,
                files,
                reply_to: msg
                    .reply_to_message
                    .as_ref()
                    .map(|r| r.message_id.to_string()),
            })
        };
        let _ = tx.send(ev).await;
    }

    async fn files(&self, msg: &Message) -> Vec<FileData> {
        let mut metas: Vec<(String, String, String, u64)> = Vec::new();
        if let Some(p) = msg.photo.last() {
            metas.push((
                p.file_id.clone(),
                "photo.jpg".into(),
                "image/jpeg".into(),
                p.file_size.unwrap_or(0),
            ));
        }
        let kinds = [
            (&msg.document, "file", "application/octet-stream"),
            (&msg.video, "video.mp4", "video/mp4"),
            (&msg.animation, "animation.mp4", "video/mp4"),
            (&msg.audio, "audio.mp3", "audio/mpeg"),
            (&msg.voice, "voice.ogg", "audio/ogg"),
            (&msg.video_note, "video-note.mp4", "video/mp4"),
        ];
        for (meta, name, mime) in kinds {
            if let Some(m) = meta {
                metas.push((
                    m.file_id.clone(),
                    m.file_name.clone().unwrap_or_else(|| name.into()),
                    m.mime_type.clone().unwrap_or_else(|| mime.into()),
                    m.file_size.unwrap_or(0),
                ));
            }
        }
        let max = self.max_file_bytes.min(DOWNLOAD_MAX);
        let mut files = Vec::with_capacity(metas.len());
        for (id, name, mime, size) in metas {
            let bytes = if size <= max {
                match self.api.download(&id, max).await {
                    Ok(b) => Some(Arc::<[u8]>::from(b)),
                    Err(e) => {
                        warn!(error = format!("{e:#}"), file = %name, "Telegram: download failed");
                        None
                    }
                }
            } else {
                None
            };
            let size = bytes.as_ref().map_or(size, |b| b.len() as u64);
            files.push(FileData {
                name,
                mime,
                size,
                bytes,
            });
        }
        files
    }

    async fn send_text(
        &self,
        chat: i64,
        html: &str,
        plain: &str,
        reply: Option<i64>,
    ) -> anyhow::Result<String> {
        let mut body = json!({ "chat_id": chat, "text": html, "parse_mode": "HTML" });
        if let Some(id) = reply {
            body["reply_parameters"] =
                json!({ "message_id": id, "allow_sending_without_reply": true });
        }
        match self.api.call::<Sent>("sendMessage", &body, CALL).await {
            Ok(sent) => Ok(sent.message_id.to_string()),
            Err(e) if is_parse_error(&e) => {
                warn!("Telegram refused the formatting; sending plain text");
                body["text"] = json!(plain);
                body.as_object_mut().map(|o| o.remove("parse_mode"));
                let sent: Sent = self.api.call("sendMessage", &body, CALL).await?;
                Ok(sent.message_id.to_string())
            }
            Err(e) => Err(e),
        }
    }

    async fn send_file(
        &self,
        chat: i64,
        file: &FileData,
        caption: Option<&str>,
        reply: Option<i64>,
    ) -> anyhow::Result<String> {
        let bytes = file.bytes.clone().context("not fetched")?;
        let photo = matches!(
            file.mime.as_str(),
            "image/jpeg" | "image/png" | "image/webp"
        ) && file.size <= PHOTO_MAX;
        let (method, field) = if photo {
            ("sendPhoto", "photo")
        } else {
            ("sendDocument", "document")
        };
        let sent: Sent = self
            .api
            .call_form(method, || {
                let part = reqwest::multipart::Part::bytes(bytes.to_vec())
                    .file_name(file.name.clone())
                    .mime_str(&file.mime)
                    .or_else(|_| {
                        reqwest::multipart::Part::bytes(bytes.to_vec())
                            .file_name(file.name.clone())
                            .mime_str("application/octet-stream")
                    })?;
                let mut form = reqwest::multipart::Form::new()
                    .text("chat_id", chat.to_string())
                    .part(field, part);
                if let Some(c) = caption {
                    form = form
                        .text("caption", c.to_owned())
                        .text("parse_mode", "HTML");
                }
                if let Some(id) = reply {
                    form = form.text(
                        "reply_parameters",
                        json!({ "message_id": id, "allow_sending_without_reply": true })
                            .to_string(),
                    );
                }
                Ok(form)
            })
            .await?;
        Ok(sent.message_id.to_string())
    }
}

/// The name line: "<b>ann</b> <i>(Zaun)</i>".
fn header(msg: &Outgoing) -> String {
    format!(
        "<b>{}</b> <i>({})</i>",
        escape_html(&msg.author.name),
        msg.origin.label()
    )
}

fn is_parse_error(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ApiError>()
        .is_some_and(|a| a.code == 400 && a.description.contains("parse entities"))
}

fn author_name(msg: &Message) -> String {
    if let Some(chat) = &msg.sender_chat {
        // An anonymous admin or a channel: the chat's title, and the signature when shown.
        let title = chat.title.clone().unwrap_or_else(|| "Anonymous".into());
        return match &msg.author_signature {
            Some(sig) => format!("{sig} ({title})"),
            None => title,
        };
    }
    msg.from
        .as_ref()
        .map_or_else(|| "Unknown".into(), User::display_name)
}

/// A message's text (or caption) as Markdown, with a sticker as its emoji.
fn message_markdown(msg: &Message) -> String {
    let mut text = match (&msg.text, &msg.caption) {
        (Some(t), _) => entities_to_markdown(t, &msg.entities),
        (None, Some(c)) => entities_to_markdown(c, &msg.caption_entities),
        (None, None) => String::new(),
    };
    if let Some(sticker) = &msg.sticker {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(
            &format!("[sticker {}]", sticker.emoji.as_deref().unwrap_or("")).replace(" ]", "]"),
        );
    }
    text
}

#[async_trait::async_trait]
impl Sink for Telegram {
    async fn send(&self, room: &str, msg: &Outgoing) -> anyhow::Result<Vec<String>> {
        let chat: i64 = room.parse().context("not a Telegram chat id")?;
        let max = self.max_file_bytes;
        let (files, lines) = split_files(&msg.files, |f| f.size <= UPLOAD_MAX.min(max));
        let reply_id = msg
            .reply
            .as_ref()
            .and_then(|r| r.msg_id.as_deref())
            .and_then(|id| id.parse::<i64>().ok());
        let quote = match &msg.reply {
            Some(r) if reply_id.is_none() && !r.excerpt.is_empty() => format!(
                "<blockquote>↪ <b>{}</b>: {}</blockquote>",
                escape_html(&r.author),
                escape_html(&r.excerpt)
            ),
            _ => String::new(),
        };
        let head = header(msg);
        let text = truncate_chars(&msg.text, TEXT_MAX);
        let mut body = markdown_to_html(&text);
        let mut plain = format!("{} ({}): {text}", msg.author.name, msg.origin.label());
        for line in &lines {
            body.push('\n');
            body.push_str(&escape_html(line));
            plain.push('\n');
            plain.push_str(line);
        }

        let mut ids = Vec::new();
        let with_text = !body.trim().is_empty() || files.is_empty();
        if with_text {
            let html = format!("{quote}{head}: {body}");
            ids.push(self.send_text(chat, &html, &plain, reply_id).await?);
        }
        for (i, file) in files.iter().enumerate() {
            let caption = (!with_text && i == 0)
                .then(|| truncate_chars(&format!("{quote}{head}"), CAPTION_MAX));
            let reply = if ids.is_empty() { reply_id } else { None };
            match self.send_file(chat, file, caption.as_deref(), reply).await {
                Ok(id) => ids.push(id),
                Err(e) => {
                    warn!(error = format!("{e:#}"), file = %file.name, "Telegram: upload failed");
                    let line = escape_html(&not_bridged(file));
                    ids.push(
                        self.send_text(chat, &format!("{head}: {line}"), &not_bridged(file), reply)
                            .await?,
                    );
                }
            }
        }
        Ok(ids)
    }

    async fn edit(&self, room: &str, msg_id: &str, msg: &Outgoing) -> anyhow::Result<()> {
        let chat: i64 = room.parse()?;
        let id: i64 = msg_id.parse()?;
        let html = format!(
            "{}: {}",
            header(msg),
            markdown_to_html(&truncate_chars(&msg.text, TEXT_MAX))
        );
        let body = json!({ "chat_id": chat, "message_id": id, "text": html, "parse_mode": "HTML" });
        let refused = |e: &anyhow::Error, what: &str| {
            e.downcast_ref::<ApiError>()
                .is_some_and(|a| a.description.contains(what))
        };
        match self
            .api
            .call::<serde_json::Value>("editMessageText", &body, CALL)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if refused(&e, "message is not modified") => Ok(()),
            Err(e) if refused(&e, "no text in the message") => {
                // The copy's text part is a file with a caption.
                let caption = format!(
                    "{}: {}",
                    header(msg),
                    markdown_to_html(&truncate_chars(&msg.text, CAPTION_MAX))
                );
                let body = json!({ "chat_id": chat, "message_id": id, "caption": caption, "parse_mode": "HTML" });
                self.api
                    .call::<serde_json::Value>("editMessageCaption", &body, CALL)
                    .await?;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    async fn delete(&self, room: &str, msg_id: &str) -> anyhow::Result<()> {
        let body = json!({ "chat_id": room.parse::<i64>()?, "message_id": msg_id.parse::<i64>()? });
        self.api.call::<bool>("deleteMessage", &body, CALL).await?;
        Ok(())
    }
}
