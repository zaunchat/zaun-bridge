//! Messages as the bridge carries them.

use crate::room::{Platform, RoomRef};
use std::sync::Arc;

/// Who wrote a message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Author {
    /// The name the platform shows for them.
    pub name: String,
    /// A public picture of them, when the platform gives one without a secret in its URL.
    pub avatar_url: Option<String>,
}

/// A file on a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileData {
    /// Its file name.
    pub name: String,
    /// Its media type.
    pub mime: String,
    /// Its size in bytes.
    pub size: u64,
    /// Its bytes, or `None` when it wasn't fetched (too large, or the download failed): the
    /// copies then name it instead.
    pub bytes: Option<Arc<[u8]>>,
}

/// A new message in a linked room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    /// Where it was posted.
    pub room: RoomRef,
    /// Its id there.
    pub msg_id: String,
    /// Who wrote it.
    pub author: Author,
    /// Its text, in the bridge's Markdown (Zaun's: `**b**`, `*i*`, `__u__`, `~~s~~`,
    /// `||spoiler||`, `` `code` ``, fences, `> quote`, `[text](url)`), mentions as `@name`.
    pub text: String,
    /// Its files.
    pub files: Vec<FileData>,
    /// The id (in the same room) of the message it answers.
    pub reply_to: Option<String>,
}

/// What a platform reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    /// A new message.
    Created(Post),
    /// A message's text changed.
    Edited {
        /// Its room.
        room: RoomRef,
        /// Its id there.
        msg_id: String,
        /// Its new text (as [`Post::text`]).
        text: String,
    },
    /// A message was deleted.
    Deleted {
        /// Its room.
        room: RoomRef,
        /// Its id there.
        msg_id: String,
    },
}

impl Inbound {
    /// The room it happened in.
    #[must_use]
    pub const fn room(&self) -> &RoomRef {
        match self {
            Self::Created(p) => &p.room,
            Self::Edited { room, .. } | Self::Deleted { room, .. } => room,
        }
    }
}

/// The message a copy answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The id of that message's copy in the destination room, when it has one there.
    pub msg_id: Option<String>,
    /// Who wrote it (for a quote, when the platform can't answer natively).
    pub author: String,
    /// The start of its text.
    pub excerpt: String,
}

/// A message for a [`Sink`] to post (or, with no files, to put in place of an earlier one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// The platform it came from.
    pub origin: Platform,
    /// Who wrote it there.
    pub author: Author,
    /// Its text, in the bridge's Markdown.
    pub text: String,
    /// Its files.
    pub files: Vec<FileData>,
    /// What it answers.
    pub reply: Option<Reply>,
}

/// One platform's side of the bridge: posts, edits and deletes copies.
///
/// Every call names the room by its platform id ([`RoomRef::id`]).
#[async_trait::async_trait]
pub trait Sink: Send + Sync {
    /// Posts a copy. Answers the ids of the messages it made, the one holding the text first.
    async fn send(&self, room: &str, msg: &Outgoing) -> anyhow::Result<Vec<String>>;

    /// Puts `msg`'s text in place of a copy's (`msg.files` is empty).
    async fn edit(&self, room: &str, msg_id: &str, msg: &Outgoing) -> anyhow::Result<()>;

    /// Deletes a copy.
    async fn delete(&self, room: &str, msg_id: &str) -> anyhow::Result<()>;
}
