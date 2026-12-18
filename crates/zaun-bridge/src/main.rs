//! zaun-bridge: copies messages between linked rooms on Zaun, Discord and Telegram.

mod config;

use anyhow::Context as _;
use bridge_core::{Platform, Router, Sink};
use bridge_discord::{Discord, DiscordConfig};
use bridge_store::Store;
use bridge_telegram::{Telegram, TelegramConfig};
use bridge_zaun::{Zaun, ZaunConfig};
use clap::{Parser, Subcommand};
use config::{Config, rooms_on, secret};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// The config file.
    #[arg(
        short,
        long,
        env = "ZAUN_BRIDGE_CONFIG",
        default_value = "zaun-bridge.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Bridge messages (the default).
    Run,
    /// Join a Zaun community with an invite (`zaun://join/…`), once per community.
    Join {
        /// The invite.
        invite: String,
    },
    /// List the Zaun rooms the bridge can link, as `zaun:…` references.
    Rooms,
    /// Check each linked room: can the bridge see it and post there?
    Check,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,serenity=warn,tracing::span=warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    match cli.command.unwrap_or(Command::Run) {
        Command::Run => run(cfg).await,
        Command::Join { invite } => {
            let zaun = start_zaun(&cfg).await?;
            let name = zaun.join(&invite).await?;
            println!("Joined {name}. Its rooms:");
            print_rooms(&zaun, |r| r.name.starts_with(&format!("{name} ›")));
            zaun.close().await;
            Ok(())
        }
        Command::Rooms => {
            let zaun = start_zaun(&cfg).await?;
            // Give the client a moment to load each community's channels.
            tokio::time::sleep(Duration::from_secs(5)).await;
            print_rooms(&zaun, |_| true);
            zaun.close().await;
            Ok(())
        }
        Command::Check => check(cfg).await,
    }
}

fn print_rooms(zaun: &Zaun, keep: impl Fn(&bridge_zaun::RoomInfo) -> bool) {
    for r in zaun.rooms().into_iter().filter(|r| keep(r)) {
        let note = if r.encrypted {
            "  (encrypted: no files)"
        } else {
            ""
        };
        println!("{}  {}{note}", r.room, r.name);
    }
}

async fn start_zaun(cfg: &Config) -> anyhow::Result<Arc<Zaun>> {
    let z = cfg
        .zaun
        .as_ref()
        .context("the config has no [zaun] section")?;
    Zaun::start(ZaunConfig {
        data_dir: z.data_dir.clone(),
        passphrase: secret(&z.passphrase_env, "Zaun store's passphrase")?,
        display_name: z.display_name.clone(),
        relays: z.relays.clone(),
        max_file_bytes: cfg.max_file_bytes(),
    })
    .await
}

struct Sides {
    zaun: Option<Arc<Zaun>>,
    discord: Option<Arc<Discord>>,
    telegram: Option<Arc<Telegram>>,
}

/// Starts each platform the links use, sending what happens in their rooms to `tx`.
async fn start_sides(
    cfg: &Config,
    links: &[bridge_core::Link],
    tx: &mpsc::Sender<Inbound>,
) -> anyhow::Result<Sides> {
    let used = |p| links.iter().flat_map(|l| &l.rooms).any(|r| r.platform == p);
    let zaun = if used(Platform::Zaun) {
        let zaun = start_zaun(cfg).await?;
        zaun.spawn_events(rooms_on(links, Platform::Zaun), tx.clone())?;
        Some(zaun)
    } else {
        None
    };
    let discord = match (&cfg.discord, used(Platform::Discord)) {
        (Some(d), true) => {
            let rooms = rooms_on(links, Platform::Discord)
                .iter()
                .filter_map(|r| r.parse().ok())
                .collect();
            Some(
                Discord::start(
                    DiscordConfig {
                        token: secret(&d.token_env, "Discord bot token")?,
                        max_file_bytes: cfg.max_file_bytes(),
                        bridge_bots: d.bridge_bots,
                    },
                    rooms,
                    tx.clone(),
                )
                .await?,
            )
        }
        _ => None,
    };
    let telegram = match (&cfg.telegram, used(Platform::Telegram)) {
        (Some(t), true) => {
            let tg = Telegram::start(TelegramConfig {
                token: secret(&t.token_env, "Telegram bot token")?,
                max_file_bytes: cfg.max_file_bytes(),
            })
            .await?;
            let rooms = rooms_on(links, Platform::Telegram)
                .iter()
                .filter_map(|r| r.parse().ok())
                .collect();
            tg.spawn_updates(rooms, tx.clone());
            Some(tg)
        }
        _ => None,
    };
    Ok(Sides {
        zaun,
        discord,
        telegram,
    })
}

use bridge_core::Inbound;

async fn run(cfg: Config) -> anyhow::Result<()> {
    let links = cfg.links()?;
    if links.is_empty() {
        anyhow::bail!("the config has no [[link]]: nothing to bridge");
    }
    if let Some(dir) = cfg.store.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let store = Arc::new(
        Store::open(&cfg.store).with_context(|| format!("store {}", cfg.store.display()))?,
    );
    let (tx, rx) = mpsc::channel::<Inbound>(1024);
    let sides = start_sides(&cfg, &links, &tx).await?;
    drop(tx);

    let mut sinks: HashMap<Platform, Arc<dyn Sink>> = HashMap::new();
    if let Some(z) = &sides.zaun {
        sinks.insert(Platform::Zaun, z.clone());
    }
    if let Some(d) = &sides.discord {
        sinks.insert(Platform::Discord, d.clone());
    }
    if let Some(t) = &sides.telegram {
        sinks.insert(Platform::Telegram, t.clone());
    }
    let router = Arc::new(Router::new(links, sinks, Arc::clone(&store))?);

    // Forget old messages once an hour.
    let retention = u64::from(cfg.retention_days) * 24 * 60 * 60 * 1000;
    let pruning = Arc::clone(&store);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            let before = bridge_core::now_ms().saturating_sub(retention);
            match pruning.prune(before) {
                Ok(0) => {}
                Ok(n) => info!(n, "forgot old messages"),
                Err(e) => warn!(%e, "store: prune failed"),
            }
        }
    });

    info!("bridging; stop with Ctrl-C");
    tokio::select! {
        () = router.run(rx) => warn!("every platform stopped"),
        r = shutdown() => r?,
    }
    info!("stopping");
    if let Some(z) = &sides.zaun {
        z.close().await;
    }
    Ok(())
}

async fn shutdown() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r?,
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn check(cfg: Config) -> anyhow::Result<()> {
    let links = cfg.links()?;
    // Nothing is bridged: the reports go nowhere.
    let (tx, _rx) = mpsc::channel::<Inbound>(1);
    let sides = start_sides(&cfg, &links, &tx).await?;
    if sides.zaun.is_some() {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    let mut ok = true;
    for link in &links {
        println!("[{}]", link.name);
        for room in &link.rooms {
            let seen = match room.platform {
                Platform::Zaun => sides.zaun.as_ref().map(|z| z.describe(&room.id)),
                Platform::Discord => match &sides.discord {
                    Some(d) => Some(d.describe(&room.id).await),
                    None => None,
                },
                Platform::Telegram => match &sides.telegram {
                    Some(t) => Some(t.describe(&room.id).await),
                    None => None,
                },
            };
            match seen {
                Some(Ok(what)) => {
                    ok &= !what.contains("CANNOT") && !what.contains("NO WEBHOOK");
                    println!("  ok   {room}  {what}");
                }
                Some(Err(e)) => {
                    ok = false;
                    println!("  FAIL {room}  {e:#}");
                }
                None => {
                    ok = false;
                    println!("  FAIL {room}  not connected");
                }
            }
        }
    }
    if let Some(z) = &sides.zaun {
        z.close().await;
    }
    if ok {
        println!("Every room is ready.");
        Ok(())
    } else {
        anyhow::bail!("some rooms aren't ready")
    }
}
