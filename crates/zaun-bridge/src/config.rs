//! `zaun-bridge.toml`.

use anyhow::{Context as _, bail};
use bridge_core::{Link, Platform, RoomRef};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The message map (SQLite).
    #[serde(default = "default_store")]
    pub store: PathBuf,
    /// How long edits, deletes and replies keep finding a message's copies.
    #[serde(default = "default_retention")]
    pub retention_days: u32,
    /// Files larger than this aren't copied (each platform may take less).
    #[serde(default = "default_max_file_mb")]
    pub max_file_mb: u64,
    pub zaun: Option<ZaunSection>,
    pub discord: Option<DiscordSection>,
    pub telegram: Option<TelegramSection>,
    #[serde(default, rename = "link")]
    pub links: Vec<LinkSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZaunSection {
    pub data_dir: PathBuf,
    #[serde(default = "default_zaun_env")]
    pub passphrase_env: String,
    #[serde(default = "default_display_name")]
    pub display_name: String,
    #[serde(default)]
    pub relays: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordSection {
    #[serde(default = "default_discord_env")]
    pub token_env: String,
    #[serde(default)]
    pub bridge_bots: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramSection {
    #[serde(default = "default_telegram_env")]
    pub token_env: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkSection {
    pub name: String,
    pub rooms: Vec<String>,
}

fn default_store() -> PathBuf {
    "data/bridge.sqlite3".into()
}
const fn default_retention() -> u32 {
    30
}
const fn default_max_file_mb() -> u64 {
    25
}
fn default_zaun_env() -> String {
    "ZAUN_BRIDGE_PASSPHRASE".into()
}
fn default_display_name() -> String {
    "Bridge".into()
}
fn default_discord_env() -> String {
    "DISCORD_TOKEN".into()
}
fn default_telegram_env() -> String {
    "TELEGRAM_TOKEN".into()
}

impl Config {
    /// Reads the file. Relative paths in it are relative to the file's folder.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let mut cfg: Self =
            toml::from_str(&text).with_context(|| format!("{} is not valid", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        cfg.store = base.join(&cfg.store);
        if let Some(z) = &mut cfg.zaun {
            z.data_dir = base.join(&z.data_dir);
        }
        Ok(cfg)
    }

    pub const fn max_file_bytes(&self) -> u64 {
        self.max_file_mb.saturating_mul(1024 * 1024)
    }

    /// The links, checked: rooms read, and each platform used has its section.
    pub fn links(&self) -> anyhow::Result<Vec<Link>> {
        let mut names = HashSet::new();
        self.links
            .iter()
            .map(|l| {
                if !names.insert(l.name.as_str()) {
                    bail!("two links are named `{}`", l.name);
                }
                let rooms = l
                    .rooms
                    .iter()
                    .map(|r| {
                        let room: RoomRef =
                            r.parse().with_context(|| format!("link `{}`", l.name))?;
                        let configured = match room.platform {
                            Platform::Zaun => self.zaun.is_some(),
                            Platform::Discord => self.discord.is_some(),
                            Platform::Telegram => self.telegram.is_some(),
                        };
                        if !configured {
                            bail!(
                                "link `{}` has {room}, but the config has no [{}] section",
                                l.name,
                                room.platform.prefix()
                            );
                        }
                        Ok(room)
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(Link {
                    name: l.name.clone(),
                    rooms,
                })
            })
            .collect()
    }
}

/// A secret from the environment.
pub fn secret(var: &str, what: &str) -> anyhow::Result<String> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => Ok(v.trim().to_owned()),
        _ => bail!("set {var} to the {what}"),
    }
}

/// The rooms of `links` on `platform`, by their platform id.
pub fn rooms_on(links: &[Link], platform: Platform) -> HashSet<String> {
    links
        .iter()
        .flat_map(|l| &l.rooms)
        .filter(|r| r.platform == platform)
        .map(|r| r.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> anyhow::Result<Config> {
        Ok(toml::from_str(text)?)
    }

    #[test]
    fn reads_the_example() {
        let cfg = parse(include_str!("../../../zaun-bridge.example.toml")).unwrap();
        let links = cfg.links().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].rooms.len(), 3);
        assert_eq!(cfg.max_file_bytes(), 25 * 1024 * 1024);
    }

    #[test]
    fn a_room_needs_its_platform_section() {
        let cfg = parse(
            r#"
            [discord]
            [[link]]
            name = "a"
            rooms = ["discord:1", "telegram:-2"]
            "#,
        )
        .unwrap();
        let err = cfg.links().unwrap_err().to_string();
        assert!(err.contains("no [telegram] section"), "{err}");
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(parse("[discord]\ntoken = \"x\"").is_err());
    }
}
