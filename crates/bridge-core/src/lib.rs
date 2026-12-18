//! What every part of the bridge shares: rooms, messages as the bridge carries them, the
//! [`Sink`] each platform implements, text helpers, and the [`Router`] that fans messages out.

mod model;
mod room;
mod router;
pub mod text;

pub use model::{Author, FileData, Inbound, Outgoing, Post, Reply, Sink};
pub use room::{Platform, RoomError, RoomRef};
pub use router::{Link, LinkError, Router};

/// Milliseconds since the Unix epoch, from the system clock.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
