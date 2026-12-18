//! The router: takes what platforms report and posts, edits or deletes the copies.

use crate::model::{Author, Inbound, Outgoing, Post, Reply, Sink};
use crate::room::{Platform, RoomRef};
use crate::text;
use bridge_store::Store;
use futures::future::join_all;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Rooms that share their messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Its name (in logs and the store).
    pub name: String,
    /// Its rooms; each message posted in one is copied to all the others.
    pub rooms: Vec<RoomRef>,
}

/// Why a set of links can't run.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LinkError {
    /// A link with fewer than two rooms.
    #[error("link `{0}` needs at least two rooms")]
    TooFew(String),
    /// A room in two links (or twice in one).
    #[error("room {0} is in link `{1}` and in link `{2}`; a room belongs to one link")]
    Twice(RoomRef, String, String),
    /// A room on a platform the bridge isn't connected to.
    #[error("room {0} is on {1}, which has no section in the config")]
    NoSink(RoomRef, Platform),
}

/// Fans each message out to the other rooms of its link, and keeps the copies in step.
pub struct Router {
    links: Vec<Link>,
    by_room: HashMap<RoomRef, usize>,
    sinks: HashMap<Platform, Arc<dyn Sink>>,
    store: Arc<Store>,
}

impl Router {
    /// A router over `links`, posting through `sinks`, remembering copies in `store`.
    ///
    /// # Errors
    /// A link with one room, a room in two links, or a room with no sink.
    pub fn new(
        links: Vec<Link>,
        sinks: HashMap<Platform, Arc<dyn Sink>>,
        store: Arc<Store>,
    ) -> Result<Self, LinkError> {
        let mut by_room = HashMap::new();
        for (i, link) in links.iter().enumerate() {
            if link.rooms.len() < 2 {
                return Err(LinkError::TooFew(link.name.clone()));
            }
            for room in &link.rooms {
                if !sinks.contains_key(&room.platform) {
                    return Err(LinkError::NoSink(room.clone(), room.platform));
                }
                if let Some(j) = by_room.insert(room.clone(), i) {
                    let first: &Link = &links[j];
                    return Err(LinkError::Twice(
                        room.clone(),
                        first.name.clone(),
                        link.name.clone(),
                    ));
                }
            }
        }
        Ok(Self {
            links,
            by_room,
            sinks,
            store,
        })
    }

    /// Handles reports until `rx` closes. Each link has its own queue, so one slow link
    /// doesn't hold up another, and a link's messages keep their order.
    pub async fn run(self: Arc<Self>, mut rx: mpsc::Receiver<Inbound>) {
        let workers: Vec<mpsc::Sender<Inbound>> = (0..self.links.len())
            .map(|_| {
                let (tx, mut queue) = mpsc::channel::<Inbound>(256);
                let me = Arc::clone(&self);
                tokio::spawn(async move {
                    while let Some(ev) = queue.recv().await {
                        me.handle(ev).await;
                    }
                });
                tx
            })
            .collect();
        while let Some(ev) = rx.recv().await {
            match self.by_room.get(ev.room()) {
                Some(&i) => {
                    if workers[i].send(ev).await.is_err() {
                        warn!(link = %self.links[i].name, "the link's worker stopped");
                    }
                }
                None => debug!(room = %ev.room(), "not in any link"),
            }
        }
    }

    /// Handles one report, to the end.
    pub async fn handle(&self, ev: Inbound) {
        match ev {
            Inbound::Created(post) => self.created(post).await,
            Inbound::Edited { room, msg_id, text } => self.edited(&room, &msg_id, &text).await,
            Inbound::Deleted { room, msg_id } => self.deleted(&room, &msg_id).await,
        }
    }

    async fn created(&self, post: Post) {
        let Some(&li) = self.by_room.get(&post.room) else {
            return;
        };
        let link = &self.links[li];
        let origin = post.room.to_string();
        match self.store.find(&origin, &post.msg_id) {
            // One of our copies, or a message seen before (a platform delivering it again).
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => {
                warn!(%e, "store: could not look the message up");
                return;
            }
        }
        let excerpt = text::excerpt(&post.text, &post.files);
        let bridge = match self.store.begin(
            &link.name,
            &origin,
            &post.msg_id,
            &post.author.name,
            &excerpt,
            crate::now_ms(),
        ) {
            Ok(b) => b,
            Err(e) => {
                warn!(%e, "store: could not record the message");
                return;
            }
        };

        // What it answers, if the bridge knows that message.
        let answered = post.reply_to.as_ref().and_then(|r| {
            let found = self.store.find(&origin, r).ok().flatten()?;
            let info = self.store.info(found.bridge).ok().flatten()?;
            let rows = self.store.rows(found.bridge).ok()?;
            Some((info, rows))
        });

        let sends = link
            .rooms
            .iter()
            .filter(|r| **r != post.room)
            .map(|target| {
                let reply = answered.as_ref().map(|(info, rows)| {
                    let target_s = target.to_string();
                    Reply {
                        msg_id: rows
                            .iter()
                            .find(|row| row.room == target_s && row.part == 0)
                            .map(|row| row.msg_id.clone()),
                        author: info.author.clone(),
                        excerpt: info.excerpt.clone(),
                    }
                });
                let out = Outgoing {
                    origin: post.room.platform,
                    author: post.author.clone(),
                    text: post.text.clone(),
                    files: post.files.clone(),
                    reply,
                };
                async move {
                    let sink = &self.sinks[&target.platform];
                    match sink.send(&target.id, &out).await {
                        Ok(ids) => {
                            let target_s = target.to_string();
                            for (part, id) in ids.iter().enumerate() {
                                if let Err(e) =
                                    self.store.add_copy(bridge, &target_s, id, part as u32)
                                {
                                    warn!(%e, "store: could not record a copy");
                                }
                            }
                        }
                        Err(e) => warn!(to = %target, error = format!("{e:#}"), "could not post"),
                    }
                }
            });
        join_all(sends).await;
        info!(link = %link.name, from = %post.room, "bridged");
    }

    async fn edited(&self, room: &RoomRef, msg_id: &str, new_text: &str) {
        let Some((bridge, info, rows)) = self.original(room, msg_id) else {
            return;
        };
        let excerpt = text::excerpt(new_text, &[]);
        if !excerpt.is_empty()
            && let Err(e) = self.store.set_excerpt(bridge, &excerpt)
        {
            warn!(%e, "store: could not update the excerpt");
        }
        let out = Outgoing {
            origin: room.platform,
            author: Author {
                name: info.author,
                avatar_url: None,
            },
            text: new_text.to_owned(),
            files: Vec::new(),
            reply: None,
        };
        let edits = rows
            .iter()
            .filter(|r| !r.origin && r.part == 0)
            .filter_map(|r| Some((r.room.parse::<RoomRef>().ok()?, r.msg_id.as_str())))
            .map(|(target, id)| {
                let out = &out;
                async move {
                    let sink = self.sinks.get(&target.platform)?;
                    if let Err(e) = sink.edit(&target.id, id, out).await {
                        warn!(to = %target, error = format!("{e:#}"), "could not edit");
                    }
                    Some(())
                }
            });
        join_all(edits).await;
    }

    async fn deleted(&self, room: &RoomRef, msg_id: &str) {
        let Some((bridge, _, rows)) = self.original(room, msg_id) else {
            return;
        };
        let deletes = rows
            .iter()
            .filter(|r| !r.origin)
            .filter_map(|r| Some((r.room.parse::<RoomRef>().ok()?, r.msg_id.as_str())))
            .map(|(target, id)| async move {
                let sink = self.sinks.get(&target.platform)?;
                if let Err(e) = sink.delete(&target.id, id).await {
                    warn!(to = %target, error = format!("{e:#}"), "could not delete");
                }
                Some(())
            });
        join_all(deletes).await;
        if let Err(e) = self.store.forget(bridge) {
            warn!(%e, "store: could not forget the message");
        }
    }

    /// The bridge of an original message (copies are left alone: a copy deleted or edited by
    /// a moderator on one platform stays a local matter).
    fn original(
        &self,
        room: &RoomRef,
        msg_id: &str,
    ) -> Option<(i64, bridge_store::Info, Vec<bridge_store::Row>)> {
        let found = self.store.find(&room.to_string(), msg_id).ok().flatten()?;
        if !found.origin {
            return None;
        }
        let info = self.store.info(found.bridge).ok().flatten()?;
        let rows = self.store.rows(found.bridge).ok()?;
        Some((found.bridge, info, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Send {
            room: String,
            text: String,
            reply: Option<Reply>,
        },
        Edit {
            room: String,
            id: String,
            text: String,
        },
        Delete {
            room: String,
            id: String,
        },
    }

    #[derive(Default)]
    struct FakeSink {
        calls: Mutex<Vec<Call>>,
        next: AtomicU32,
        fail: bool,
        parts: usize,
    }

    #[async_trait::async_trait]
    impl Sink for FakeSink {
        async fn send(&self, room: &str, msg: &Outgoing) -> anyhow::Result<Vec<String>> {
            if self.fail {
                anyhow::bail!("down");
            }
            self.calls.lock().unwrap().push(Call::Send {
                room: room.into(),
                text: msg.text.clone(),
                reply: msg.reply.clone(),
            });
            Ok((0..self.parts.max(1))
                .map(|_| format!("c{}", self.next.fetch_add(1, Ordering::Relaxed)))
                .collect())
        }
        async fn edit(&self, room: &str, id: &str, msg: &Outgoing) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(Call::Edit {
                room: room.into(),
                id: id.into(),
                text: msg.text.clone(),
            });
            Ok(())
        }
        async fn delete(&self, room: &str, id: &str) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(Call::Delete {
                room: room.into(),
                id: id.into(),
            });
            Ok(())
        }
    }

    impl FakeSink {
        fn take(&self) -> Vec<Call> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }
    }

    struct World {
        router: Router,
        zaun: Arc<FakeSink>,
        discord: Arc<FakeSink>,
        telegram: Arc<FakeSink>,
    }

    fn world(telegram: FakeSink) -> World {
        let zaun = Arc::new(FakeSink::default());
        let discord = Arc::new(FakeSink::default());
        let telegram = Arc::new(telegram);
        let mut sinks: HashMap<Platform, Arc<dyn Sink>> = HashMap::new();
        sinks.insert(Platform::Zaun, zaun.clone());
        sinks.insert(Platform::Discord, discord.clone());
        sinks.insert(Platform::Telegram, telegram.clone());
        let link = Link {
            name: "general".into(),
            rooms: vec![room("zaun:C/ch"), room("discord:1"), room("telegram:-2")],
        };
        let store = Arc::new(Store::in_memory().unwrap());
        World {
            router: Router::new(vec![link], sinks, store).unwrap(),
            zaun,
            discord,
            telegram,
        }
    }

    fn room(s: &str) -> RoomRef {
        s.parse().unwrap()
    }

    fn post(room_s: &str, id: &str, text: &str, reply_to: Option<&str>) -> Inbound {
        Inbound::Created(Post {
            room: room(room_s),
            msg_id: id.into(),
            author: Author {
                name: "ann".into(),
                avatar_url: None,
            },
            text: text.into(),
            files: vec![],
            reply_to: reply_to.map(Into::into),
        })
    }

    #[tokio::test]
    async fn fans_out_to_the_other_rooms_once() {
        let w = world(FakeSink::default());
        w.router
            .handle(post("discord:1", "m1", "hello", None))
            .await;
        assert!(w.discord.take().is_empty());
        assert_eq!(
            w.zaun.take(),
            [Call::Send {
                room: "C/ch".into(),
                text: "hello".into(),
                reply: None
            }]
        );
        assert_eq!(w.telegram.take().len(), 1);
        // The same message again, and our own copy coming back: nothing more is posted.
        w.router
            .handle(post("discord:1", "m1", "hello", None))
            .await;
        w.router
            .handle(post("zaun:C/ch", "c0", "hello", None))
            .await;
        assert!(w.zaun.take().is_empty() && w.discord.take().is_empty());
    }

    #[tokio::test]
    async fn replies_name_the_copy_in_each_room() {
        let w = world(FakeSink::default());
        w.router
            .handle(post("telegram:-2", "7", "first line\nmore", None))
            .await;
        let zaun_copy = match &w.zaun.take()[0] {
            Call::Send { .. } => "c0".to_owned(),
            other => panic!("{other:?}"),
        };
        w.discord.take();
        w.router
            .handle(post("telegram:-2", "8", "an answer", Some("7")))
            .await;
        let Call::Send { reply, .. } = &w.zaun.take()[0] else {
            panic!()
        };
        assert_eq!(
            reply.as_ref().unwrap(),
            &Reply {
                msg_id: Some(zaun_copy),
                author: "ann".into(),
                excerpt: "first line".into()
            }
        );
        // An answer to a message the bridge never saw goes as a plain message.
        w.router
            .handle(post("telegram:-2", "9", "x", Some("1")))
            .await;
        let Call::Send { reply, .. } = &w.discord.take()[1] else {
            panic!()
        };
        assert_eq!(reply, &None);
    }

    #[tokio::test]
    async fn edits_and_deletes_follow_the_original_only() {
        let w = world(FakeSink {
            parts: 2,
            ..FakeSink::default()
        });
        w.router.handle(post("zaun:C/ch", "z1", "hi", None)).await;
        let tg = w.telegram.take();
        assert_eq!(tg.len(), 1);
        w.discord.take();

        // Editing a copy does nothing; editing the original edits each copy's text part.
        w.router
            .handle(Inbound::Edited {
                room: room("discord:1"),
                msg_id: "c0".into(),
                text: "no".into(),
            })
            .await;
        assert!(w.telegram.take().is_empty() && w.zaun.take().is_empty());
        w.router
            .handle(Inbound::Edited {
                room: room("zaun:C/ch"),
                msg_id: "z1".into(),
                text: "hi there".into(),
            })
            .await;
        assert_eq!(
            w.telegram.take(),
            [Call::Edit {
                room: "-2".into(),
                id: "c0".into(),
                text: "hi there".into()
            }]
        );
        assert_eq!(w.discord.take().len(), 1);

        // Deleting the original deletes every part of every copy, then forgets it.
        w.router
            .handle(Inbound::Deleted {
                room: room("zaun:C/ch"),
                msg_id: "z1".into(),
            })
            .await;
        let mut tg = w.telegram.take();
        tg.sort_by_key(|c| format!("{c:?}"));
        assert_eq!(
            tg,
            [
                Call::Delete {
                    room: "-2".into(),
                    id: "c0".into()
                },
                Call::Delete {
                    room: "-2".into(),
                    id: "c1".into()
                }
            ]
        );
        assert_eq!(w.discord.take().len(), 1);
        w.router
            .handle(Inbound::Deleted {
                room: room("zaun:C/ch"),
                msg_id: "z1".into(),
            })
            .await;
        assert!(w.telegram.take().is_empty());
    }

    #[tokio::test]
    async fn one_room_failing_doesnt_stop_the_others() {
        let w = world(FakeSink {
            fail: true,
            ..FakeSink::default()
        });
        w.router.handle(post("discord:1", "m", "x", None)).await;
        assert_eq!(w.zaun.take().len(), 1);
    }

    #[tokio::test]
    async fn rooms_not_linked_are_ignored() {
        let w = world(FakeSink::default());
        w.router.handle(post("discord:99", "m", "x", None)).await;
        assert!(w.zaun.take().is_empty() && w.telegram.take().is_empty());
    }

    #[test]
    fn refuses_bad_links() {
        let store = Arc::new(Store::in_memory().unwrap());
        let mut sinks: HashMap<Platform, Arc<dyn Sink>> = HashMap::new();
        sinks.insert(Platform::Discord, Arc::new(FakeSink::default()));
        let link = |name: &str, rooms: &[&str]| Link {
            name: name.into(),
            rooms: rooms.iter().map(|r| room(r)).collect(),
        };
        let err = |links| {
            Router::new(links, sinks.clone(), store.clone())
                .err()
                .unwrap()
        };
        assert!(matches!(
            err(vec![link("a", &["discord:1"])]),
            LinkError::TooFew(_)
        ));
        assert!(matches!(
            err(vec![
                link("a", &["discord:1", "discord:2"]),
                link("b", &["discord:2", "discord:3"])
            ]),
            LinkError::Twice(..)
        ));
        assert!(matches!(
            err(vec![link("a", &["discord:1", "telegram:5"])]),
            LinkError::NoSink(..)
        ));
    }
}
