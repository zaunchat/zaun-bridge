//! Platforms and the rooms on them.

use std::fmt;
use std::str::FromStr;

/// A chat platform the bridge speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Platform {
    /// A Zaun community's channel.
    Zaun,
    /// A Discord guild's text channel.
    Discord,
    /// A Telegram group, supergroup or channel.
    Telegram,
}

impl Platform {
    /// Its name as people read it ("Telegram").
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Zaun => "Zaun",
            Self::Discord => "Discord",
            Self::Telegram => "Telegram",
        }
    }

    /// Its prefix in a room reference ("telegram").
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Zaun => "zaun",
            Self::Discord => "discord",
            Self::Telegram => "telegram",
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A room: one channel or chat on one platform, written `platform:id`.
///
/// - `zaun:<community id>/<channel id>` (the ids as `zaun-bridge rooms` prints them)
/// - `discord:<channel id>`
/// - `telegram:<chat id>` (negative for groups)
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RoomRef {
    /// Its platform.
    pub platform: Platform,
    /// Its id on that platform.
    pub id: String,
}

/// Why a room reference doesn't read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RoomError {
    /// No `platform:` prefix.
    #[error("`{0}` has no platform: write zaun:…, discord:… or telegram:…")]
    NoPlatform(String),
    /// A prefix the bridge doesn't know.
    #[error("`{0}` is not a platform the bridge knows (zaun, discord, telegram)")]
    UnknownPlatform(String),
    /// The id isn't the platform's kind of id.
    #[error("`{0}` is not a {1} room id")]
    BadId(String, &'static str),
}

fn is_b64url(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl FromStr for RoomRef {
    type Err = RoomError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (prefix, id) = s
            .split_once(':')
            .ok_or_else(|| RoomError::NoPlatform(s.to_owned()))?;
        let id = id.trim();
        let platform = match prefix.trim().to_ascii_lowercase().as_str() {
            "zaun" => Platform::Zaun,
            "discord" => Platform::Discord,
            "telegram" => Platform::Telegram,
            other => return Err(RoomError::UnknownPlatform(other.to_owned())),
        };
        let ok = match platform {
            Platform::Zaun => id
                .split_once('/')
                .is_some_and(|(c, ch)| is_b64url(c) && is_b64url(ch)),
            Platform::Discord => id.parse::<u64>().is_ok_and(|n| n > 0),
            Platform::Telegram => id.parse::<i64>().is_ok_and(|n| n != 0),
        };
        if !ok {
            return Err(RoomError::BadId(id.to_owned(), platform.label()));
        }
        Ok(Self {
            platform,
            id: id.to_owned(),
        })
    }
}

impl fmt::Display for RoomRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.platform.prefix(), self.id)
    }
}

impl RoomRef {
    /// A room on `platform` with the platform's own id.
    pub fn new(platform: Platform, id: impl Into<String>) -> Self {
        Self {
            platform,
            id: id.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_prints() {
        for s in [
            "zaun:AbC-_9/xYz",
            "discord:123456789012345678",
            "telegram:-1001234567890",
        ] {
            assert_eq!(s.parse::<RoomRef>().unwrap().to_string(), s);
        }
        assert_eq!(
            "Discord: 42".parse::<RoomRef>().unwrap(),
            RoomRef::new(Platform::Discord, "42")
        );
    }

    #[test]
    fn refuses_what_isnt_a_room() {
        assert!(matches!(
            "42".parse::<RoomRef>(),
            Err(RoomError::NoPlatform(_))
        ));
        assert!(matches!(
            "irc:#x".parse::<RoomRef>(),
            Err(RoomError::UnknownPlatform(_))
        ));
        for bad in [
            "zaun:abc",
            "zaun:a/b c",
            "discord:-1",
            "discord:x",
            "telegram:0",
        ] {
            assert!(
                matches!(bad.parse::<RoomRef>(), Err(RoomError::BadId(..))),
                "{bad}"
            );
        }
    }
}
