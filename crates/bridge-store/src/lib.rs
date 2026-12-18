//! The bridge's message map, in SQLite.
//!
//! A *bridge* is one message as it exists in every room of a link: the original (its
//! *origin* row) and the copies the bridge posted. Edits, deletes and replies find their way
//! from one room to the others through it. A copy may be several messages in one room (a
//! platform that sends text and files apart): `part` 0 is the one that carries the text.

use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

pub use rusqlite::Error;

/// A store result.
pub type Result<T> = rusqlite::Result<T>;

/// One message of a bridge, in one room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The room, as `platform:id`.
    pub room: String,
    /// The platform's id of the message.
    pub msg_id: String,
    /// Which part of the copy it is (0 holds the text).
    pub part: u32,
    /// Whether it is the original.
    pub origin: bool,
}

/// What the store knows about a message it was asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// Its bridge.
    pub bridge: i64,
    /// Whether it is the original (else the bridge posted it).
    pub origin: bool,
}

/// What a bridge remembers of its original, for replies and edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    /// The link's name.
    pub link: String,
    /// Who wrote the original.
    pub author: String,
    /// The start of its text, for a quoted reply.
    pub excerpt: String,
}

/// The message map. Every call is short, so one connection behind a mutex is enough.
pub struct Store {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS bridges (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    link       TEXT    NOT NULL,
    author     TEXT    NOT NULL,
    excerpt    TEXT    NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bridges_created ON bridges (created_ms);
CREATE TABLE IF NOT EXISTS messages (
    room   TEXT    NOT NULL,
    msg_id TEXT    NOT NULL,
    bridge INTEGER NOT NULL REFERENCES bridges (id) ON DELETE CASCADE,
    part   INTEGER NOT NULL,
    origin INTEGER NOT NULL,
    PRIMARY KEY (room, msg_id)
);
CREATE INDEX IF NOT EXISTS messages_bridge ON messages (bridge);
";

impl Store {
    /// Opens (or creates) the store at `path`.
    ///
    /// # Errors
    /// SQLite could not open or set up the file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::init(conn)
    }

    /// A store that lives only in memory (tests, dry runs).
    ///
    /// # Errors
    /// SQLite could not set it up.
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves SQLite consistent (each call is one
        // statement or one transaction), so a poisoned lock is still usable.
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Starts a bridge for an original message and records it. Answers the bridge's id.
    ///
    /// # Errors
    /// SQLite failed, or the message is already known.
    pub fn begin(
        &self,
        link: &str,
        room: &str,
        msg_id: &str,
        author: &str,
        excerpt: &str,
        now_ms: u64,
    ) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO bridges (link, author, excerpt, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![link, author, excerpt, now_ms as i64],
        )?;
        let bridge = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO messages (room, msg_id, bridge, part, origin) VALUES (?1, ?2, ?3, 0, 1)",
            params![room, msg_id, bridge],
        )?;
        tx.commit()?;
        Ok(bridge)
    }

    /// Records a copy the bridge posted.
    ///
    /// # Errors
    /// SQLite failed.
    pub fn add_copy(&self, bridge: i64, room: &str, msg_id: &str, part: u32) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO messages (room, msg_id, bridge, part, origin)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![room, msg_id, bridge, part],
        )?;
        Ok(())
    }

    /// Which bridge a message belongs to, if any.
    ///
    /// # Errors
    /// SQLite failed.
    pub fn find(&self, room: &str, msg_id: &str) -> Result<Option<Found>> {
        self.conn()
            .query_row(
                "SELECT bridge, origin FROM messages WHERE room = ?1 AND msg_id = ?2",
                params![room, msg_id],
                |r| {
                    Ok(Found {
                        bridge: r.get(0)?,
                        origin: r.get::<_, i64>(1)? != 0,
                    })
                },
            )
            .optional()
    }

    /// What a bridge remembers of its original.
    ///
    /// # Errors
    /// SQLite failed.
    pub fn info(&self, bridge: i64) -> Result<Option<Info>> {
        self.conn()
            .query_row(
                "SELECT link, author, excerpt FROM bridges WHERE id = ?1",
                params![bridge],
                |r| {
                    Ok(Info {
                        link: r.get(0)?,
                        author: r.get(1)?,
                        excerpt: r.get(2)?,
                    })
                },
            )
            .optional()
    }

    /// Replaces a bridge's excerpt (its original was edited).
    ///
    /// # Errors
    /// SQLite failed.
    pub fn set_excerpt(&self, bridge: i64, excerpt: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE bridges SET excerpt = ?2 WHERE id = ?1",
            params![bridge, excerpt],
        )?;
        Ok(())
    }

    /// Every message of a bridge, by room and part.
    ///
    /// # Errors
    /// SQLite failed.
    pub fn rows(&self, bridge: i64) -> Result<Vec<Row>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT room, msg_id, part, origin FROM messages WHERE bridge = ?1
             ORDER BY room, part",
        )?;
        stmt.query_map(params![bridge], |r| {
            Ok(Row {
                room: r.get(0)?,
                msg_id: r.get(1)?,
                part: r.get(2)?,
                origin: r.get::<_, i64>(3)? != 0,
            })
        })?
        .collect()
    }

    /// Forgets a bridge and all its messages.
    ///
    /// # Errors
    /// SQLite failed.
    pub fn forget(&self, bridge: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM bridges WHERE id = ?1", params![bridge])?;
        Ok(())
    }

    /// Forgets bridges started before `before_ms`. Answers how many went.
    ///
    /// # Errors
    /// SQLite failed.
    pub fn prune(&self, before_ms: u64) -> Result<usize> {
        self.conn().execute(
            "DELETE FROM bridges WHERE created_ms < ?1",
            params![before_ms.min(i64::MAX as u64) as i64],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_find_and_copies() {
        let s = Store::in_memory().unwrap();
        let b = s
            .begin("general", "discord:1", "100", "alice", "hi", 10)
            .unwrap();
        s.add_copy(b, "telegram:-5", "7", 0).unwrap();
        s.add_copy(b, "telegram:-5", "8", 1).unwrap();
        assert_eq!(
            s.find("discord:1", "100").unwrap(),
            Some(Found {
                bridge: b,
                origin: true
            })
        );
        assert_eq!(
            s.find("telegram:-5", "8").unwrap(),
            Some(Found {
                bridge: b,
                origin: false
            })
        );
        assert_eq!(s.find("telegram:-5", "9").unwrap(), None);
        let rows = s.rows(b).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].msg_id, "7");
        assert_eq!(rows[2].part, 1);
        assert_eq!(s.info(b).unwrap().unwrap().author, "alice");
    }

    #[test]
    fn the_same_original_is_refused_twice() {
        let s = Store::in_memory().unwrap();
        s.begin("l", "discord:1", "100", "a", "", 0).unwrap();
        assert!(s.begin("l", "discord:1", "100", "a", "", 0).is_err());
        // The failed insert left no orphan bridge behind.
        assert_eq!(s.prune(u64::MAX).unwrap(), 1);
    }

    #[test]
    fn forget_and_prune_take_the_rows() {
        let s = Store::in_memory().unwrap();
        let old = s.begin("l", "discord:1", "1", "a", "", 5).unwrap();
        s.add_copy(old, "telegram:2", "1", 0).unwrap();
        let new = s.begin("l", "discord:1", "2", "a", "", 50).unwrap();
        assert_eq!(s.prune(10).unwrap(), 1);
        assert_eq!(s.find("telegram:2", "1").unwrap(), None);
        s.set_excerpt(new, "edited").unwrap();
        assert_eq!(s.info(new).unwrap().unwrap().excerpt, "edited");
        s.forget(new).unwrap();
        assert!(s.rows(new).unwrap().is_empty());
        assert_eq!(s.info(new).unwrap(), None);
    }
}
