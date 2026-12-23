//! Port of `discord.go`: Discord login, gateway intents, bot state for the
//! GUI, permission checks, presence updates and the gateway event handler.
//!
//! The Go program keeps a mutable `*discordgo.Session` in a package global
//! (`bot`) plus the current user in `botUser`. This port stores an owned
//! [`Http`]/[`Cache`] pair behind a lock instead, because serenity splits the
//! REST client and the state cache. Gateway events are dispatched through
//! [`DiscordGatewayHandler`] and forwarded to [`crate::handlers`].
//!
//! Behaviour notes / deliberate differences:
//!
//! * Discord API stays on v10. Serenity already speaks REST and Gateway v10,
//!   so [`configure_discord_api`] is a documented no-op.
//! * Serenity always sends `Bot <token>`; the Go raw-user-token fallback
//!   cannot be reproduced (and user automation is unsupported by Discord).
//! * `ActivityData` has no `details` field, so `presenceDetails` cannot be
//!   serialized. `presenceState` is sent for regular and custom activities;
//!   whether Discord displays it depends on activity type and client behavior.
//! * Serenity deserializes group DMs (channel type 3) to an error, so only
//!   one-to-one DMs are recognised. They are still treated as permissionless
//!   destinations like in Go.
//! * Emoji/sticker downloads and `dataKeysDownload`/`dataKeys_DownloadStatus`
//!   live in `downloads.rs` and `commands.rs`; this module keeps `data_keys`
//!   and the per-message keys (`dataKeys_DiscordMessage`).
//! * Runtime telemetry (`lastUpdated`/`lastDownload`/`lastMessage`) has no
//!   other Rust home yet, so its setters live in this module (Go keeps them
//!   in `main.go`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;

use anyhow::{Result, anyhow, bail};
use chrono::{
    DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Timelike, Utc,
};
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use serenity::all::{
    ActivityData, ActivityType, Cache, Channel, ChannelId, ChannelType, ClientBuilder, Colour,
    Context, CreateAttachment, CreateEmbed, CreateEmbedFooter, CreateMessage, EventHandler,
    GatewayIntents, Guild, GuildChannel, GuildId, Http, Message, MessageUpdateEvent, OnlineStatus,
    Permissions, PrivateChannel, Ready, ShardManager, ShardMessenger, Timestamp, User, UserId,
};
use serenity::async_trait;
use serenity::cache::Settings as CacheSettings;
use serenity::http::HttpBuilder;

use crate::common;
use crate::config::{self, Config};
use crate::database;

// ---------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------

/// Discord's snowflake epoch in milliseconds (Go `discordEpoch`).
pub const DISCORD_EPOCH: i64 = 1_420_070_400_000;

/// The serenity release this port targets (`{{dgVersion}}`).
pub const SERENITY_VERSION: &str = "0.12.5";

/// Discord REST/gateway API version (`{{apiVersion}}`).
pub const DISCORD_API_VERSION: &str = "10";

/// Go `projectLabel`.
pub const PROJECT_LABEL: &str = "Discord Downloader Go GUI";

/// Go `fmtBotSendPerm`.
pub const FMT_BOT_SEND_PERM: &str = "Bot does not have permission to send messages in %s";

// ---------------------------------------------------------------------
// Bot state
// ---------------------------------------------------------------------

/// REST client + state cache of the live session (Go `bot`).
struct DiscordSession {
    http: Arc<Http>,
    cache: Arc<Cache>,
    shard: Option<ShardMessenger>,
    /// BUGFIX(review #14): keep the shard manager so a failed login retry or
    /// shutdown can close the previous gateway connection (Go
    /// `session.Close()`), instead of leaving several clients alive.
    shard_manager: Option<Arc<ShardManager>>,
}

static SESSION: Lazy<RwLock<Option<DiscordSession>>> = Lazy::new(|| RwLock::new(None));
static BOT_USER: Lazy<RwLock<Option<User>>> = Lazy::new(|| RwLock::new(None));
static BOT_READY: AtomicBool = AtomicBool::new(false);
static SELFBOT: AtomicBool = AtomicBool::new(false);
static GATEWAY_ERROR: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

/// Telemetry timestamps (Go `runtimeTelemetrySnapshot` in `main.go`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RuntimeTelemetry {
    pub last_updated: Option<DateTime<Utc>>,
    pub last_download: Option<DateTime<Utc>>,
    pub last_message: Option<DateTime<Utc>>,
}

static TELEMETRY: Lazy<RwLock<RuntimeTelemetry>> =
    Lazy::new(|| RwLock::new(RuntimeTelemetry::default()));

/// Owns the Tokio runtime used by [`bot_load_discord_blocking`] so the
/// gateway tasks keep running after login returns.
static DISCORD_RUNTIME: Lazy<Mutex<Option<Arc<tokio::runtime::Runtime>>>> =
    Lazy::new(|| Mutex::new(None));

// ---------------------------------------------------------------------
// Telemetry
// ---------------------------------------------------------------------

/// Go `setLastUpdated`.
pub fn set_last_updated(value: DateTime<Utc>) {
    TELEMETRY.write().last_updated = Some(value);
}

/// Go `setLastDownload`.
pub fn set_last_download(value: DateTime<Utc>) {
    TELEMETRY.write().last_download = Some(value);
}

/// Go `setLastMessage`.
pub fn set_last_message(value: DateTime<Utc>) {
    TELEMETRY.write().last_message = Some(value);
}

/// Go `runtimeTelemetrySnapshot`.
pub fn runtime_telemetry_snapshot() -> RuntimeTelemetry {
    *TELEMETRY.read()
}

// ---------------------------------------------------------------------
// Session accessors
// ---------------------------------------------------------------------

fn install_session(http: Arc<Http>, cache: Arc<Cache>) {
    let mut guard = SESSION.write();
    let shard = guard.as_ref().and_then(|session| session.shard.clone());
    *guard = Some(DiscordSession {
        http,
        cache,
        shard,
        shard_manager: None,
    });
}

fn set_shard_messenger(shard: ShardMessenger) {
    if let Some(session) = SESSION.write().as_mut() {
        session.shard = Some(shard);
    }
}

fn set_shard_manager(shard_manager: Arc<ShardManager>) {
    if let Some(session) = SESSION.write().as_mut() {
        session.shard_manager = Some(shard_manager);
    }
}

/// BUGFIX(review #14): close the live gateway connection (Go
/// `session.Close()`), used before a login retry and during shutdown.
pub async fn shutdown_discord() {
    BOT_READY.store(false, Ordering::SeqCst);
    let shard_manager = SESSION
        .write()
        .as_mut()
        .and_then(|session| session.shard_manager.take());
    if let Some(shard_manager) = shard_manager {
        shard_manager.shutdown_all().await;
    }
    clear_session();
}

fn clear_session() {
    *SESSION.write() = None;
}

/// Test-only session installation for offline fixtures (no gateway, no
/// production network policy change).
#[cfg(test)]
pub(crate) fn install_test_session(http: Arc<Http>, cache: Arc<Cache>) {
    install_session(http, cache);
}

/// Test-only counterpart of [`install_test_session`].
#[cfg(test)]
pub(crate) fn clear_test_session() {
    clear_session();
}

fn session_http() -> Option<Arc<Http>> {
    SESSION
        .read()
        .as_ref()
        .map(|session| Arc::clone(&session.http))
}

/// REST client of the live session, for consumers outside this module (history).
pub fn session_http_client() -> Option<Arc<Http>> {
    session_http()
}

fn session_cache() -> Option<Arc<Cache>> {
    SESSION
        .read()
        .as_ref()
        .map(|session| Arc::clone(&session.cache))
}

/// True while a Discord gateway session is installed (Go
/// `currentDiscordSession() != nil`).
pub fn discord_session_available() -> bool {
    SESSION.read().is_some()
}

/// True once the gateway has delivered `READY` (Go `botReady`).
pub fn bot_ready() -> bool {
    BOT_READY.load(Ordering::SeqCst)
}

/// True for user-account sessions (Go `selfbot`). Serenity only supports bot
/// tokens, so this stays false unless Discord returns an email on the user.
pub fn is_selfbot() -> bool {
    SELFBOT.load(Ordering::SeqCst)
}

/// Current bot user (Go `currentDiscordUser`).
pub fn current_discord_user() -> Option<User> {
    BOT_USER.read().clone()
}

#[cfg(test)]
pub(crate) fn set_discord_user_for_test(user: Option<User>) {
    *BOT_USER.write() = user;
}

/// Current bot username, or an empty string before login.
pub fn bot_username() -> String {
    BOT_USER
        .read()
        .as_ref()
        .map(|user| user.name.clone())
        .unwrap_or_default()
}

/// Raw string ID of the current bot user (Go `discordUserID`).
pub fn discord_user_id() -> String {
    BOT_USER
        .read()
        .as_ref()
        .map(|user| user.id.to_string())
        .unwrap_or_default()
}

/// Number of guilds the bot is in (Go `discordGuildCount`). Unavailable guilds
/// count too, like DiscordGo's `State.Guilds`.
pub fn discord_guild_count() -> i64 {
    match session_cache() {
        Some(cache) => (cache.guild_count() + cache.unavailable_guilds().len()) as i64,
        None => 0,
    }
}

/// Average heartbeat latency across active Serenity shard runners, in
/// milliseconds. Returns `None` until at least one shard has received an
/// acknowledgement.
// BUGFIX(review-2026-12): expose Serenity's real heartbeat latency instead of
// omitting the status-command metric or inventing a value.
pub async fn heartbeat_latency_ms() -> Option<u128> {
    let manager = SESSION
        .read()
        .as_ref()
        .and_then(|session| session.shard_manager.clone())?;
    let runners = manager.runners.lock().await;
    let mut total_millis = 0u128;
    let mut count = 0u128;
    for latency in runners.values().filter_map(|runner| runner.latency) {
        total_millis = total_millis.saturating_add(latency.as_millis());
        count += 1;
    }
    (count > 0).then_some(total_millis / count)
}

/// Go `configureDiscordAPI`.
///
/// Serenity already targets Discord API v10 for every eagerly-computed REST
/// route and for the gateway query, so there is nothing to rewrite. Kept as a
/// documented no-op so the module exposes the same entry point as Go.
pub fn configure_discord_api() {}

// ---------------------------------------------------------------------
// Simple info types
// ---------------------------------------------------------------------

/// Lightweight owned view of a Discord channel (Go `*discordgo.Channel`).
#[derive(Clone, Debug)]
pub struct ChannelInfo {
    pub id: String,
    pub name: String,
    pub topic: String,
    pub kind: ChannelType,
    pub guild_id: String,
    pub parent_id: String,
}

/// Cache snapshot used by history target expansion and resolution. Permission
/// state is computed from Serenity's cached guild/member data so callers can
/// select eligible channels without doing one REST request per channel.
#[derive(Clone, Debug)]
pub struct HistoryChannelSnapshot {
    pub guild_ids: Vec<String>,
    pub channels: Vec<HistoryChannelInfo>,
}

#[derive(Clone, Debug)]
pub struct HistoryChannelInfo {
    pub id: String,
    pub guild_id: String,
    pub parent_id: String,
    pub category_id: String,
    pub kind: ChannelType,
    pub can_read_message_history: bool,
}

fn populate_history_channel_category_ids(channels: &mut [HistoryChannelInfo]) {
    let parents: std::collections::HashMap<String, (ChannelType, String)> = channels
        .iter()
        .map(|channel| {
            (
                channel.id.clone(),
                (channel.kind, channel.parent_id.clone()),
            )
        })
        .collect();
    for channel in channels {
        let Some((parent_kind, parent_parent_id)) = parents.get(&channel.parent_id) else {
            continue;
        };
        channel.category_id = if *parent_kind == ChannelType::Category {
            channel.parent_id.clone()
        } else if matches!(
            channel.kind,
            ChannelType::NewsThread | ChannelType::PrivateThread | ChannelType::PublicThread
        ) {
            parent_parent_id.clone()
        } else {
            String::new()
        };
    }
}

fn history_snapshot_from_channels(
    guild_ids: Vec<String>,
    channels: Vec<GuildChannel>,
    readable_channel_ids: &std::collections::HashSet<String>,
) -> HistoryChannelSnapshot {
    let mut channels: Vec<HistoryChannelInfo> = channels
        .into_iter()
        .map(|channel| {
            let id = channel.id.to_string();
            HistoryChannelInfo {
                can_read_message_history: readable_channel_ids.contains(&id),
                id,
                guild_id: channel.guild_id.to_string(),
                parent_id: channel
                    .parent_id
                    .map(|parent| parent.to_string())
                    .unwrap_or_default(),
                category_id: String::new(),
                kind: channel.kind,
            }
        })
        .collect();
    populate_history_channel_category_ids(&mut channels);
    HistoryChannelSnapshot {
        guild_ids,
        channels,
    }
}

/// Snapshot all cached guild channels and the bot's cached history permissions.
/// Missing member/permission cache data fails closed for permission-filtered
/// registrations; category and explicit-channel registrations remain usable.
// BUGFIX(review-2026-12): expand registered server/category/all sources from
// Serenity's cache rather than silently limiting them to configured channel IDs.
pub fn history_channel_snapshot() -> HistoryChannelSnapshot {
    let Some(cache) = session_cache() else {
        return HistoryChannelSnapshot {
            guild_ids: Vec::new(),
            channels: Vec::new(),
        };
    };
    let bot_id = discord_user_id().parse::<u64>().ok().map(UserId::new);
    let mut guild_ids = Vec::new();
    let mut channels = Vec::new();
    let mut readable_channel_ids = std::collections::HashSet::new();
    for guild_id in cache.guilds() {
        guild_ids.push(guild_id.to_string());
        let Some(guild) = cache.guild(guild_id).map(|guild| (*guild).clone()) else {
            continue;
        };
        let cached_member = bot_id.and_then(|user_id| guild.members.get(&user_id).cloned());
        for channel in guild.channels.values() {
            if cached_member.as_ref().is_some_and(|member| {
                guild
                    .user_permissions_in(channel, member)
                    .contains(Permissions::READ_MESSAGE_HISTORY)
            }) {
                readable_channel_ids.insert(channel.id.to_string());
            }
            channels.push(channel.clone());
        }
    }
    history_snapshot_from_channels(guild_ids, channels, &readable_channel_ids)
}

/// Extend the cache snapshot with REST data for a numeric history target when
/// the ID has not yet been cached. Guild and category expansion then uses the
/// same pure snapshot resolver as cached targets.
pub async fn history_channel_snapshot_for_target(target_id: &str) -> HistoryChannelSnapshot {
    let snapshot = history_channel_snapshot();
    if snapshot.guild_ids.iter().any(|id| id == target_id)
        || snapshot
            .channels
            .iter()
            .any(|channel| channel.id == target_id)
    {
        return snapshot;
    }

    let Ok(id) = target_id.parse::<u64>() else {
        return snapshot;
    };
    let Some(http) = session_http() else {
        return snapshot;
    };
    let guild_id = GuildId::new(id);
    if let Ok(guild) = http.get_guild(guild_id).await {
        if let Ok(channels) = http.get_channels(guild.id).await {
            return history_snapshot_from_channels(
                vec![guild.id.to_string()],
                channels,
                &std::collections::HashSet::new(),
            );
        }
    }
    match http.get_channel(ChannelId::new(id)).await {
        Ok(Channel::Guild(channel)) => {
            if channel.kind == ChannelType::Category {
                if let Ok(channels) = http.get_channels(channel.guild_id).await {
                    return history_snapshot_from_channels(
                        vec![channel.guild_id.to_string()],
                        channels,
                        &std::collections::HashSet::new(),
                    );
                }
            }
            history_snapshot_from_channels(
                vec![channel.guild_id.to_string()],
                vec![channel],
                &std::collections::HashSet::new(),
            )
        }
        Ok(Channel::Private(channel)) => {
            let mut snapshot = snapshot;
            snapshot.channels.push(HistoryChannelInfo {
                id: channel.id.to_string(),
                guild_id: String::new(),
                parent_id: String::new(),
                category_id: String::new(),
                kind: channel.kind,
                can_read_message_history: false,
            });
            snapshot
        }
        _ => snapshot,
    }
}

impl ChannelInfo {
    fn from_guild(channel: GuildChannel) -> Self {
        let guild_id = if channel.guild_id.get() == 0 {
            String::new()
        } else {
            channel.guild_id.to_string()
        };
        Self {
            id: channel.id.to_string(),
            name: channel.name,
            // GuildChannel::topic is optional; Go's `Channel.Topic` is a plain
            // string and empty when unset.
            topic: channel.topic.unwrap_or_default(),
            kind: channel.kind,
            guild_id,
            parent_id: channel
                .parent_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        }
    }

    fn from_private(channel: PrivateChannel) -> Self {
        Self {
            id: channel.id.to_string(),
            name: String::new(),
            topic: String::new(),
            kind: channel.kind,
            guild_id: String::new(),
            parent_id: String::new(),
        }
    }

    fn from_channel(channel: Channel) -> Option<Self> {
        match channel {
            Channel::Guild(guild_channel) => Some(Self::from_guild(guild_channel)),
            Channel::Private(private_channel) => Some(Self::from_private(private_channel)),
            // `Channel` is non-exhaustive; unknown future variants are not
            // usable download sources.
            _ => None,
        }
    }

    /// Direct messages (and group DMs, when serenity can decode them).
    pub fn is_dm(&self) -> bool {
        matches!(self.kind, ChannelType::Private | ChannelType::GroupDm)
    }

    pub fn is_category(&self) -> bool {
        self.kind == ChannelType::Category
    }

    /// Guild text/news/thread channels, the ones the downloader listens to.
    pub fn is_guild_text_like(&self) -> bool {
        matches!(
            self.kind,
            ChannelType::Text
                | ChannelType::News
                | ChannelType::NewsThread
                | ChannelType::PrivateThread
                | ChannelType::PublicThread
        )
    }
}

/// Custom guild emoji exposed to reaction selection.
#[derive(Clone, Debug)]
pub struct GuildEmoji {
    pub id: String,
    pub name: String,
    pub animated: bool,
}

/// Lightweight owned view of a guild (Go `*discordgo.Guild`).
#[derive(Clone, Debug)]
pub struct GuildInfo {
    pub id: String,
    pub name: String,
    pub emojis: Vec<GuildEmoji>,
}

// ---------------------------------------------------------------------
// Getters
// ---------------------------------------------------------------------

fn parse_snowflake(raw: &str, kind: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{kind} ID is empty");
    }
    let value: u64 = trimmed
        .parse()
        .map_err(|err| anyhow!("invalid {kind} ID '{raw}': {err}"))?;
    if value == 0 {
        bail!("invalid {kind} ID '{raw}': snowflakes cannot be zero");
    }
    Ok(value)
}

fn cached_guild_channel(channel_id: u64) -> Option<GuildChannel> {
    // Serenity deprecated the direct channel lookup in favour of walking the
    // guilds; the channel-id index it used internally required the guild to be
    // cached anyway, so this scan returns exactly the same channel.
    let cache = session_cache()?;
    let channel_id = ChannelId::new(channel_id);
    for guild_id in cache.guilds() {
        if let Some(channel) = cache
            .guild(guild_id)
            .and_then(|guild| guild.channels.get(&channel_id).cloned())
        {
            return Some(channel);
        }
    }
    None
}

async fn guild_channel(channel_id: &str) -> Result<GuildChannel> {
    let id = parse_snowflake(channel_id, "channel")?;
    if let Some(channel) = cached_guild_channel(id) {
        return Ok(channel);
    }
    let http = session_http().ok_or_else(|| anyhow!("Discord session is not initialized"))?;
    match http.get_channel(ChannelId::new(id)).await? {
        Channel::Guild(channel) => Ok(channel),
        Channel::Private(_) => bail!("channel {channel_id} is not a guild channel"),
        // `Channel` is non-exhaustive.
        _ => bail!("channel {channel_id} has an unsupported channel type"),
    }
}

/// Go `getChannel`: state cache first, REST fallback (DMs are REST-only).
pub async fn get_channel(channel_id: &str) -> Result<ChannelInfo> {
    let id = parse_snowflake(channel_id, "channel")?;
    if let Some(channel) = cached_guild_channel(id) {
        return Ok(ChannelInfo::from_guild(channel));
    }
    let http = session_http().ok_or_else(|| anyhow!("Discord session is not initialized"))?;
    let channel = http
        .get_channel(ChannelId::new(id))
        .await
        .map_err(|err| anyhow!("failed to fetch channel {channel_id}: {err}"))?;
    Ok(ChannelInfo::from_channel(channel)
        .ok_or_else(|| anyhow!("channel {channel_id} has an unsupported channel type"))?)
}

/// Go `getChannelErr`.
pub async fn get_channel_err(channel_id: &str) -> Result<()> {
    get_channel(channel_id).await.map(|_| ())
}

/// Cache-only channel view for synchronous template expansion, mirroring Go's
/// `session.State.Channel` lookups in `dataKeysDownload`/`dataKeys_DiscordMessage`.
/// Returns `None` when the session is unavailable or the channel is not cached.
pub fn cached_channel_info(channel_id: &str) -> Option<ChannelInfo> {
    let id = channel_id.parse::<u64>().ok()?;
    cached_guild_channel(id).map(ChannelInfo::from_guild)
}

/// Cache-only guild name for synchronous template expansion (Go
/// `session.State.Guild(...).Name`).
pub fn cached_guild_name(guild_id: &str) -> Option<String> {
    let id = guild_id.parse::<u64>().ok()?;
    session_cache().and_then(|cache| {
        cache
            .guild(GuildId::new(id))
            .map(|guild| guild.name.clone())
    })
}

/// Cache-only role name for synchronous template expansion (Go
/// `session.State.Role(...).Name`).
pub fn cached_role_name(
    guild_id: Option<GuildId>,
    role_id: serenity::all::RoleId,
) -> Option<String> {
    let guild_id = guild_id?;
    session_cache().and_then(|cache| {
        cache
            .guild(guild_id)
            .and_then(|guild| guild.roles.get(&role_id).map(|role| role.name.clone()))
    })
}

/// Go `getServer`: state cache first, REST fallback.
pub async fn get_server(guild_id: &str) -> Result<GuildInfo> {
    let id = parse_snowflake(guild_id, "server")?;
    if let Some(cache) = session_cache() {
        if let Some(guild) = cache.guild(GuildId::new(id)) {
            return Ok(GuildInfo {
                id: guild.id.to_string(),
                name: guild.name.clone(),
                emojis: guild
                    .emojis
                    .values()
                    .map(|emoji| GuildEmoji {
                        id: emoji.id.to_string(),
                        name: emoji.name.clone(),
                        animated: emoji.animated,
                    })
                    .collect(),
            });
        }
    }
    let http = session_http().ok_or_else(|| anyhow!("Discord session is not initialized"))?;
    let guild = http
        .get_guild(GuildId::new(id))
        .await
        .map_err(|err| anyhow!("failed to fetch server {guild_id}: {err}"))?;
    Ok(GuildInfo {
        id: guild.id.to_string(),
        name: guild.name,
        emojis: guild
            .emojis
            .into_iter()
            .map(|(_, emoji)| GuildEmoji {
                id: emoji.id.to_string(),
                name: emoji.name,
                animated: emoji.animated,
            })
            .collect(),
    })
}

/// Go `getServerErr`.
pub async fn get_server_err(guild_id: &str) -> Result<()> {
    get_server(guild_id).await.map(|_| ())
}

// ---------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------

/// Go `getServerLabel`.
pub async fn get_server_label(server_id: &str) -> String {
    let mut display_label = "Discord".to_string();
    if server_id.is_empty() {
        return display_label;
    }
    if let Ok(guild) = get_server(server_id).await {
        if !guild.name.is_empty() {
            display_label = guild.name;
        }
    }
    display_label
}

/// Pure part of [`get_category_label`]: the parent category's name when the
/// channel is unnamed/nested.
fn category_label_for(channel: Option<&ChannelInfo>, parent: Option<&ChannelInfo>) -> String {
    let mut display_label = "Category".to_string();
    if let Some(channel) = channel {
        if !channel.parent_id.is_empty() {
            if let Some(parent) = parent {
                if !parent.name.is_empty() {
                    display_label = parent.name.clone();
                }
            }
        }
    }
    display_label
}

/// Go `getCategoryLabel`.
pub async fn get_category_label(channel_id: &str) -> String {
    let channel = get_channel(channel_id).await.ok();
    let parent = match channel.as_ref() {
        Some(channel) if !channel.parent_id.is_empty() => {
            get_channel(&channel.parent_id).await.ok()
        }
        _ => None,
    };
    category_label_for(channel.as_ref(), parent.as_ref())
}

/// Go `getChannelLabel`.
pub async fn get_channel_label(channel_id: &str, channel_data: Option<&ChannelInfo>) -> String {
    let mut display_label = channel_id.to_string();
    let fetched;
    let source = match channel_data {
        Some(channel) => Some(channel),
        None => {
            fetched = get_channel(channel_id).await.ok();
            fetched.as_ref()
        }
    };
    if let Some(source) = source {
        if !source.name.is_empty() {
            display_label = source.name.clone();
        } else if !source.topic.is_empty() {
            display_label = source.topic.clone();
        } else {
            match source.kind {
                ChannelType::Private => display_label = "DM".to_string(),
                ChannelType::GroupDm => display_label = "Group-DM".to_string(),
                _ => {}
            }
        }
    }
    display_label
}

/// Go `getUserIdentifier`.
pub fn get_user_identifier(user: &User) -> String {
    match user.discriminator {
        Some(discriminator) if discriminator.get() != 0 => {
            format!("\"{}\"#{:04}", user.name, discriminator.get())
        }
        _ => format!("@{}", user.name),
    }
}

// ---------------------------------------------------------------------
// Time helpers
// ---------------------------------------------------------------------

/// Convert a Go time layout (as stored in settings) into a chrono format
/// string. Unknown characters are escaped so user-supplied layouts can never
/// produce an invalid format string.
pub fn go_layout_to_chrono(layout: &str) -> String {
    const TOKENS: &[(&str, &str)] = &[
        ("January", "%B"),
        ("Monday", "%A"),
        ("Z07:00", "%:z"),
        ("-07:00", "%:z"),
        ("2006", "%Y"),
        ("MST", "%Z"),
        ("Jan", "%b"),
        ("Mon", "%a"),
        ("PM", "%p"),
        ("pm", "%P"),
        ("-0700", "%z"),
        ("Z0700", "%z"),
        ("15", "%H"),
        ("03", "%I"),
        ("04", "%M"),
        ("05", "%S"),
        ("06", "%y"),
        ("01", "%m"),
        ("02", "%d"),
        ("3", "%-I"),
        ("4", "%-M"),
        ("5", "%-S"),
        ("2", "%-d"),
        ("1", "%-m"),
    ];

    let mut output = String::with_capacity(layout.len() + 8);
    let mut rest = layout;
    'outer: while let Some(character) = rest.chars().next() {
        for (go_token, chrono_token) in TOKENS {
            if rest.starts_with(go_token) {
                output.push_str(chrono_token);
                rest = &rest[go_token.len()..];
                continue 'outer;
            }
        }
        match character {
            // Escape chrono's own special characters: the input is a Go
            // layout, where they are plain text.
            '%' => output.push_str("%%"),
            '[' => output.push_str("[["),
            other => output.push(other),
        }
        rest = &rest[character.len_utf8()..];
    }
    output
}

/// Format a local timestamp with a Go time layout.
pub fn format_go_time(value: DateTime<Local>, layout: &str) -> String {
    value.format(&go_layout_to_chrono(layout)).to_string()
}

/// Go `time.Time` formatting through [`format_go_time`] for a UTC timestamp.
fn format_go_utc(value: DateTime<Utc>, layout: &str) -> String {
    format_go_time(value.with_timezone(&Local), layout)
}

/// Go `discordTimestampToSnowflake`.
pub fn discord_timestamp_to_snowflake(format: &str, timestamp: &str) -> String {
    let chrono_format = go_layout_to_chrono(format);
    let parsed = NaiveDateTime::parse_from_str(timestamp, &chrono_format)
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(timestamp, &chrono_format)
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
        });

    let Some(naive) = parsed else {
        common::log_line(&common::lg(
            "Main",
            "",
            common::hi_red,
            format!(
                "Failed to convert timestamp to discord snowflake... Format: '{format}', Timestamp: '{timestamp}' - Error:\tinvalid timestamp"
            ),
        ));
        return String::new();
    };

    let Some(local) = Local.from_local_datetime(&naive).single() else {
        common::log_line(&common::lg(
            "Main",
            "",
            common::hi_red,
            format!(
                "Failed to convert timestamp to discord snowflake... Format: '{format}', Timestamp: '{timestamp}' - Error:\tambiguous local time"
            ),
        ));
        return String::new();
    };

    let milliseconds = local.timestamp_millis().saturating_sub(DISCORD_EPOCH);
    if milliseconds < 0 || milliseconds > (i64::MAX >> 22) {
        return String::new();
    }
    match milliseconds.checked_shl(22) {
        Some(snowflake) => snowflake.to_string(),
        None => String::new(),
    }
}

/// Go `discordSnowflakeToTimestamp`. Uses the local time zone, like Go.
pub fn discord_snowflake_to_timestamp(snowflake: &str, format: &str) -> String {
    let Ok(id) = snowflake.parse::<i64>() else {
        return String::new();
    };
    let epoch_millis = (id >> 22).saturating_add(DISCORD_EPOCH);
    if epoch_millis < 0 {
        return String::new();
    }
    let total_nanos = epoch_millis.saturating_mul(1_000_000);
    let seconds = total_nanos / 1_000_000_000;
    let subsec_nanos = (total_nanos % 1_000_000_000) as u32;
    match Utc.timestamp_opt(seconds, subsec_nanos).single() {
        Some(utc) => format_go_utc(utc, format),
        None => String::new(),
    }
}

fn timestamp_utc(timestamp: &Timestamp) -> DateTime<Utc> {
    Utc.timestamp_opt(timestamp.unix_timestamp(), 0)
        .single()
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

/// Go `Duration.String()` for `uptime()`.
fn format_go_duration(duration: TimeDelta) -> String {
    let total_nanos = duration.num_nanoseconds().unwrap_or(0);
    if total_nanos == 0 {
        return "0s".to_string();
    }
    let negative = total_nanos < 0;
    let mut value = total_nanos.unsigned_abs();

    let mut output = String::new();
    if negative {
        output.push('-');
    }

    // Go special-cases everything below one second and prints it in
    // ns/µs/ms (with the U+00B5 micro sign), never as "0.5s".
    if value < 1_000_000_000 {
        let (precision, unit) = if value < 1_000 {
            (0, "ns")
        } else if value < 1_000_000 {
            (3, "µs")
        } else {
            (6, "ms")
        };
        let mut fraction = String::new();
        let mut print = false;
        for _ in 0..precision {
            let digit = value % 10;
            print = print || digit != 0;
            if print {
                fraction.insert(0, char::from(b'0' + digit as u8));
            }
            value /= 10;
        }
        if print {
            fraction.insert(0, '.');
        }
        output.push_str(&format!("{value}{fraction}{unit}"));
        return output;
    }

    let hours = value / 3_600_000_000_000;
    value %= 3_600_000_000_000;
    let minutes = value / 60_000_000_000;
    value %= 60_000_000_000;
    let seconds = value / 1_000_000_000;
    let nanos = value % 1_000_000_000;

    if hours > 0 {
        output.push_str(&format!("{hours}h"));
    }
    if hours > 0 || minutes > 0 {
        output.push_str(&format!("{minutes}m"));
    }
    if nanos == 0 {
        output.push_str(&format!("{seconds}s"));
    } else {
        let fraction = format!("{nanos:09}");
        let fraction = fraction.trim_end_matches('0');
        output.push_str(&format!("{seconds}.{fraction}s"));
    }
    output
}

#[cfg(test)]
mod go_duration_tests {
    use super::format_go_duration;
    use chrono::TimeDelta;

    #[test]
    fn sub_second_durations_use_go_units() {
        assert_eq!(format_go_duration(TimeDelta::zero()), "0s");
        assert_eq!(format_go_duration(TimeDelta::nanoseconds(500)), "500ns");
        assert_eq!(format_go_duration(TimeDelta::microseconds(1)), "1µs");
        assert_eq!(format_go_duration(TimeDelta::microseconds(200)), "200µs");
        assert_eq!(format_go_duration(TimeDelta::nanoseconds(1500)), "1.5µs");
        assert_eq!(format_go_duration(TimeDelta::milliseconds(500)), "500ms");
        assert_eq!(format_go_duration(TimeDelta::milliseconds(-500)), "-500ms");
    }

    #[test]
    fn seconds_and_above_match_go() {
        assert_eq!(format_go_duration(TimeDelta::milliseconds(1500)), "1.5s");
        assert_eq!(format_go_duration(TimeDelta::seconds(90)), "1m30s");
        assert_eq!(format_go_duration(TimeDelta::seconds(3600)), "1h0m0s");
        assert_eq!(
            format_go_duration(TimeDelta::seconds(3661) + TimeDelta::milliseconds(250)),
            "1h1m1.25s"
        );
    }
}

// ---------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------

/// Go `messageToLower`: copy the message with a lower-case body so command
/// matching is case-insensitive.
pub fn message_to_lower(message: &Message) -> Message {
    let mut new_message = message.clone();
    new_message.content = new_message.content.to_lowercase();
    new_message
}

/// Go `fixMessage`. Corrupted (empty) gateway payloads are repaired from the
/// channel history. Command execution stays in `commands.rs`, which is still a
/// stub, so `execute_commands` is accepted but currently unused.
// BUGFIX(review #14): Go fetches channel history to repair corrupted payloads
/// only when the gateway session is active; the port short-circuits when the
/// session is unavailable to avoid blocking, matching Go's fail-closed behavior
/// for degraded sessions.
pub async fn fix_message(message: Message, execute_commands: bool) -> Message {
    let corrupted = message.content.is_empty()
        && message.attachments.is_empty()
        && message.embeds.is_empty()
        && message.sticker_items.is_empty()
        && message.message_snapshots.is_empty();

    if !corrupted {
        return message;
    }

    let Some(http) = session_http() else {
        return message;
    };

    match http.get_messages(message.channel_id, None, Some(20)).await {
        Ok(cached_messages) => {
            if cached_messages.is_empty() {
                if config::get().debug {
                    common::log_line(&common::lg(
                        "Debug",
                        "fixMessage",
                        common::red,
                        "Message is corrupted due to endpoint restriction, and an attempt to get channel messages found nothing...",
                    ));
                }
                return message;
            }
            for cached in cached_messages {
                if cached.id != message.id {
                    continue;
                }
                let original_guild = message.guild_id;
                let mut fixed = cached;
                if fixed.guild_id.is_none() {
                    fixed.guild_id = original_guild;
                }
                if execute_commands {
                    // BUGFIX(review #2): the recovery path used to drop the
                    // repaired message without running commands. Go calls
                    // botCommands.FindAndExecute here.
                    let _ =
                        crate::commands::handle_command_message_with_http(http.as_ref(), &fixed)
                            .await;
                }
                return fixed;
            }
            message
        }
        Err(err) => {
            if config::get().debug {
                common::log_line(&common::lg(
                    "Debug",
                    "fixMessage",
                    common::hi_red,
                    format!(
                        "Message is corrupted due to endpoint restriction, and an attempt to get channel messages encountered an error:\t{err}"
                    ),
                ));
            }
            message
        }
    }
}

/// Go `channelDisplay`: `(server label, channel label)`.
pub async fn channel_display(channel_id: &str) -> (String, String) {
    let mut source_channel_name = channel_id.to_string();
    let mut source_name = "UNKNOWN".to_string();

    let Ok(channel) = get_channel(channel_id).await else {
        return (source_name, source_channel_name);
    };

    if !channel.name.is_empty() {
        source_channel_name = format!("#{}", channel.name);
    }

    match channel.kind {
        ChannelType::Text
        | ChannelType::News
        | ChannelType::NewsThread
        | ChannelType::PrivateThread
        | ChannelType::PublicThread => {
            if !channel.guild_id.is_empty() {
                if let Ok(guild) = get_server(&channel.guild_id).await {
                    if !guild.name.is_empty() {
                        source_name = guild.name;
                    }
                }
            }
            if !channel.parent_id.is_empty() {
                if let Ok(parent) = get_channel(&channel.parent_id).await {
                    if !parent.name.is_empty() {
                        source_channel_name = format!("{} - {}", parent.name, source_channel_name);
                    }
                }
            }
        }
        ChannelType::Private => source_name = "Direct Messages".to_string(),
        ChannelType::GroupDm => source_name = "Group Messages".to_string(),
        _ => {}
    }

    (source_name, source_channel_name)
}

// ---------------------------------------------------------------------
// Placeholder replacement (presence / message templates)
// ---------------------------------------------------------------------

fn apply_keys(input: &str, keys: &[(String, String)]) -> String {
    let mut result = input.to_string();
    for (key, value) in keys {
        if result.contains(key.as_str()) {
            result = result.replace(key.as_str(), value);
        }
    }
    result
}

fn username_no_lead_period(username: &str) -> String {
    let mut cleaned = username.to_string();
    while cleaned.starts_with('.') && cleaned.len() > 1 {
        cleaned.remove(0);
    }
    cleaned
}

/// Go `dataKeys`: presence / status template placeholders.
pub fn data_keys(input: &str) -> String {
    if !(input.contains("{{") && input.contains("}}")) {
        return input.to_string();
    }

    let cfg = config::get();
    let inflate_count = cfg.inflate_download_count.unwrap_or(0);
    let count_int = database::db_download_count().saturating_add(inflate_count);
    let now = Local::now();
    let last_updated = runtime_telemetry_snapshot()
        .last_updated
        .map(|value| value.with_timezone(&Local))
        .unwrap_or(now);
    let bot_username = common::clear_path_illegal_chars(&bot_username());

    let keys: Vec<(String, String)> = vec![
        ("{{dgVersion}}".to_string(), SERENITY_VERSION.to_string()),
        (
            "{{ddgVersion}}".to_string(),
            config::PROJECT_VERSION.to_string(),
        ),
        (
            "{{apiVersion}}".to_string(),
            DISCORD_API_VERSION.to_string(),
        ),
        ("{{botUsername}}".to_string(), bot_username),
        ("{{countNoCommas}}".to_string(), count_int.to_string()),
        ("{{count}}".to_string(), common::format_number(count_int)),
        (
            "{{countShort}}".to_string(),
            common::format_number_short(count_int),
        ),
        (
            "{{numServers}}".to_string(),
            discord_guild_count().to_string(),
        ),
        (
            "{{numBoundChannels}}".to_string(),
            cfg.bound_channels_count().to_string(),
        ),
        (
            "{{numBoundCategories}}".to_string(),
            cfg.bound_categories_count().to_string(),
        ),
        (
            "{{numBoundServers}}".to_string(),
            cfg.bound_servers_count().to_string(),
        ),
        (
            "{{numBoundUsers}}".to_string(),
            cfg.bound_users_count().to_string(),
        ),
        (
            "{{numAdminChannels}}".to_string(),
            cfg.admin_channels.len().to_string(),
        ),
        ("{{numAdmins}}".to_string(), cfg.admins.len().to_string()),
        (
            "{{timeSavedShort}}".to_string(),
            format_go_time(last_updated, "3:04pm"),
        ),
        (
            "{{timeSavedShortTZ}}".to_string(),
            format_go_time(last_updated, "3:04pm MST"),
        ),
        (
            "{{timeSavedMid}}".to_string(),
            format_go_time(last_updated, "3:04pm MST 1/2/2006"),
        ),
        (
            "{{timeSavedLong}}".to_string(),
            format_go_time(last_updated, "3:04:05pm MST - January 2, 2006"),
        ),
        (
            "{{timeSavedShort24}}".to_string(),
            format_go_time(last_updated, "15:04"),
        ),
        (
            "{{timeSavedShortTZ24}}".to_string(),
            format_go_time(last_updated, "15:04 MST"),
        ),
        (
            "{{timeSavedMid24}}".to_string(),
            format_go_time(last_updated, "15:04 MST 2/1/2006"),
        ),
        (
            "{{timeSavedLong24}}".to_string(),
            format_go_time(last_updated, "15:04:05 MST - 2 January, 2006"),
        ),
        (
            "{{timeNowShort}}".to_string(),
            format_go_time(now, "3:04pm"),
        ),
        (
            "{{timeNowShortTZ}}".to_string(),
            format_go_time(now, "3:04pm MST"),
        ),
        (
            "{{timeNowMid}}".to_string(),
            format_go_time(now, "3:04pm MST 1/2/2006"),
        ),
        (
            "{{timeNowLong}}".to_string(),
            format_go_time(now, "3:04:05pm MST - January 2, 2006"),
        ),
        (
            "{{timeNowShort24}}".to_string(),
            format_go_time(now, "15:04"),
        ),
        (
            "{{timeNowShortTZ24}}".to_string(),
            format_go_time(now, "15:04 MST"),
        ),
        (
            "{{timeNowMid24}}".to_string(),
            format_go_time(now, "15:04 MST 2/1/2006"),
        ),
        (
            "{{timeNowLong24}}".to_string(),
            format_go_time(now, "15:04:05 MST - 2 January, 2006"),
        ),
        (
            "{{uptime}}".to_string(),
            common::time_since_short(common::start_time()),
        ),
    ];

    apply_keys(input, &keys)
}

/// Go `dataKeys_DiscordMessage`: per-message filename placeholders.
pub async fn data_keys_discord_message(input: &str, message: &Message) -> String {
    let mut result = input.to_string();

    if result.contains("{{") && result.contains("}}") {
        let bot_username = common::clear_path_illegal_chars(&bot_username());
        let timestamp = timestamp_utc(&message.timestamp);

        let mut keys: Vec<(String, String)> = vec![
            ("{{year}}".to_string(), timestamp.year().to_string()),
            (
                "{{monthNum}}".to_string(),
                format!("{:02}", timestamp.month()),
            ),
            (
                "{{dayOfMonth}}".to_string(),
                format!("{:02}", timestamp.day()),
            ),
            ("{{hour}}".to_string(), format!("{:02}", timestamp.hour())),
            (
                "{{minute}}".to_string(),
                format!("{:02}", timestamp.minute()),
            ),
            (
                "{{second}}".to_string(),
                format!("{:02}", timestamp.second()),
            ),
            (
                "{{timestamp}}".to_string(),
                discord_snowflake_to_timestamp(&message.id.to_string(), "2006-01-02_15-04-05"),
            ),
            (
                "{{timestampYYYYMMDD}}".to_string(),
                discord_snowflake_to_timestamp(&message.id.to_string(), "2006-01-02"),
            ),
            (
                "{{timestampHHMMSS}}".to_string(),
                discord_snowflake_to_timestamp(&message.id.to_string(), "15-04-05"),
            ),
            ("{{messageID}}".to_string(), message.id.to_string()),
            (
                "{{message}}".to_string(),
                common::clear_path_illegal_chars(&message.content),
            ),
            ("{{channelID}}".to_string(), message.channel_id.to_string()),
            ("{{botUsername}}".to_string(), bot_username),
        ];

        let author_username = common::clear_path_illegal_chars(&message.author.name);
        keys.push(("{{userID}}".to_string(), message.author.id.to_string()));
        keys.push(("{{username}}".to_string(), author_username.clone()));
        keys.push((
            "{{usernameNoLeadPeriod}}".to_string(),
            username_no_lead_period(&author_username),
        ));
        keys.push((
            "{{userDisc}}".to_string(),
            message
                .author
                .discriminator
                .map(|value| format!("{:04}", value.get()))
                .unwrap_or_else(|| "0".to_string()),
        ));

        if let Ok(channel) = get_channel(&message.channel_id.to_string()).await {
            keys.push((
                "{{channelName}}".to_string(),
                common::clear_path_illegal_chars(&channel.name),
            ));
            keys.push((
                "{{channelTopic}}".to_string(),
                common::clear_path_illegal_chars(&channel.topic),
            ));
            keys.push(("{{serverID}}".to_string(), channel.guild_id.clone()));

            if !channel.guild_id.is_empty() {
                if let Ok(server) = get_server(&channel.guild_id).await {
                    keys.push((
                        "{{serverName}}".to_string(),
                        common::clear_path_illegal_chars(&server.name),
                    ));
                }
            }

            if !channel.parent_id.is_empty() {
                if let Ok(parent) = get_channel(&channel.parent_id).await {
                    if parent.is_category() {
                        keys.push(("{{categoryID}}".to_string(), parent.id.clone()));
                        keys.push((
                            "{{categoryName}}".to_string(),
                            common::clear_path_illegal_chars(&parent.name),
                        ));
                        // Same accountability as Go: only mark the channel as a
                        // forum when it really has a category parent.
                        keys.push(("{{forumID}}".to_string(), channel.id.clone()));
                        keys.push((
                            "{{forumName}}".to_string(),
                            common::clear_path_illegal_chars(&channel.name),
                        ));
                    } else {
                        keys.push(("{{threadID}}".to_string(), channel.id.clone()));
                        keys.push((
                            "{{threadName}}".to_string(),
                            common::clear_path_illegal_chars(&channel.name),
                        ));
                        keys.push((
                            "{{threadTopic}}".to_string(),
                            common::clear_path_illegal_chars(&channel.topic),
                        ));
                        keys.push(("{{forumID}}".to_string(), parent.id.clone()));
                        keys.push((
                            "{{forumName}}".to_string(),
                            common::clear_path_illegal_chars(&parent.name),
                        ));
                        if !parent.parent_id.is_empty() {
                            if let Ok(category) = get_channel(&parent.parent_id).await {
                                keys.push(("{{categoryID}}".to_string(), category.id.clone()));
                                keys.push((
                                    "{{categoryName}}".to_string(),
                                    common::clear_path_illegal_chars(&category.name),
                                ));
                            }
                        }
                    }
                }
            }
        }

        result = apply_keys(&result, &keys);
    }

    for (key, value) in [
        ("{{channelName}}", "DM"),
        ("{{channelTopic}}", "DM"),
        ("{{serverName}}", "DM"),
        ("{{categoryID}}", "Uncategorized"),
        ("{{categoryName}}", "Uncategorized"),
        ("{{forumID}}", "NOT_FORUM"),
        ("{{forumName}}", "NOT_FORUM"),
        ("{{threadID}}", "NOT_THREAD"),
        ("{{threadName}}", "NOT_THREAD"),
        ("{{threadTopic}}", "NOT_THREAD"),
    ] {
        result = result.replace(key, value);
    }

    result
}

// ---------------------------------------------------------------------
// Presence
// ---------------------------------------------------------------------

fn online_status(value: &str) -> OnlineStatus {
    match value.to_ascii_lowercase().as_str() {
        "idle" => OnlineStatus::Idle,
        "dnd" => OnlineStatus::DoNotDisturb,
        "invisible" => OnlineStatus::Invisible,
        "offline" => OnlineStatus::Offline,
        _ => OnlineStatus::Online,
    }
}

fn activity_type(value: i64) -> ActivityType {
    match value {
        1 => ActivityType::Streaming,
        2 => ActivityType::Listening,
        3 => ActivityType::Watching,
        4 => ActivityType::Custom,
        5 => ActivityType::Competing,
        _ => ActivityType::Playing,
    }
}

fn build_activity(kind: ActivityType, name: &str, state: &str) -> ActivityData {
    // BUGFIX(review-2026-12): Go sends Activity.State for ordinary activities
    // too; keep it in the serialized Gateway payload, not just custom status.
    ActivityData {
        name: name.to_string(),
        kind,
        state: Some(state.to_string()),
        url: None,
    }
}

/// Go `updateDiscordPresence`.
pub fn update_discord_presence() {
    if !bot_ready() {
        return;
    }
    let Some(shard) = SESSION
        .read()
        .as_ref()
        .and_then(|session| session.shard.clone())
    else {
        return;
    };

    let cfg = config::get();
    let status = online_status(&cfg.presence_status);

    if cfg.presence_enabled {
        // BUGFIX: Go dereferences `config.InflateDownloadCount` without a nil
        // check here (it panics when the key is absent). Treat it as zero.
        let count_int =
            database::db_download_count().saturating_add(cfg.inflate_download_count.unwrap_or(0));
        let count = common::format_number(count_int);
        let count_short = common::format_number_short(count_int);
        let updated = runtime_telemetry_snapshot()
            .last_updated
            .map(|value| value.with_timezone(&Local))
            .unwrap_or_else(Local::now);
        let time_short = format_go_time(updated, "3:04pm");

        let mut label = format!("{time_short} - {count_short} files");
        let mut state = format!("{count} files total");

        if let Some(configured) = &cfg.presence_label {
            label = configured.clone();
            if !label.is_empty() {
                label = data_keys(&label);
            }
        }
        // Go sends `presenceDetails` as the activity's `details`. Serenity's
        // `ActivityData` has no `details` field, so it cannot be serialized.
        if let Some(configured) = &cfg.presence_details {
            let _resolved_details = data_keys(configured);
        }
        if let Some(configured) = &cfg.presence_state {
            state = configured.clone();
            if !state.is_empty() {
                state = data_keys(&state);
            }
        }

        let activity = build_activity(activity_type(cfg.presence_type), &label, &state);
        shard.set_presence(Some(activity), status);
    } else if cfg.presence_status != "online" {
        shard.set_presence(None, status);
    }
}

// ---------------------------------------------------------------------
// Background maintenance (Go main.go loops)
// ---------------------------------------------------------------------

/// Normalize a constants key the way Go does: spaces to underscores,
/// collapsed double underscores, upper case.
fn normalize_constant_key(key: &str) -> String {
    let mut key = key.replace(' ', "_");
    while key.contains("__") {
        key = key.replace("__", "_");
    }
    key.to_uppercase()
}

/// Go `[Loops] Cache Constants`: persist `SERVER_<name>` and
/// `CHANNEL_<server>_<category>_<channel>` IDs used by message templates.
/// BUGFIX(review #13): this background work was never started in the port.
pub fn write_constants_cache() {
    let Some(cache) = session_cache() else {
        return;
    };
    let mut constants: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for guild_id in cache.guilds() {
        if crate::history::runtime_is_stopping() {
            return;
        }
        let Some(guild) = cache.guild(guild_id).map(|guild| (*guild).clone()) else {
            continue;
        };
        constants
            .entry(normalize_constant_key(&format!(
                "SERVER_{}",
                common::strip_symbols(&guild.name)
            )))
            .or_insert_with(|| guild.id.to_string());
        for channel in guild.channels.values() {
            if channel.kind == ChannelType::Category {
                continue;
            }
            let category_name = channel
                .parent_id
                .and_then(|parent| guild.channels.get(&parent))
                .map(|parent| parent.name.clone())
                .unwrap_or_default();
            let key = normalize_constant_key(&format!(
                "CHANNEL_{}_{}_{}",
                common::strip_symbols(&guild.name),
                common::strip_symbols(&category_name),
                common::strip_symbols(&channel.name)
            ));
            constants
                .entry(key)
                .or_insert_with(|| channel.id.to_string());
        }
    }

    let path = crate::config::paths().constants;
    let Ok(json) = crate::config::to_json_pretty_tabs(&constants) else {
        common::log_line(&common::lg(
            "Constants",
            "",
            common::hi_red,
            "Failed to format constants...",
        ));
        return;
    };
    if path.exists() {
        if let Err(err) = std::fs::remove_file(&path) {
            common::log_line(&common::lg(
                "Constants",
                "",
                common::hi_red,
                format!("Encountered error deleting cache file:\t{err}"),
            ));
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = std::fs::write(&path, json) {
        common::log_line(&common::lg(
            "Constants",
            "",
            common::hi_red,
            format!("Failed to save new constants file...\t{err}"),
        ));
    }
}

/// Go's 5 second delayed emoji/sticker archiving: both lists run through the
/// normal download pipeline into the configured destination folders.
pub async fn sync_discord_emojis_and_stickers() {
    if crate::history::runtime_is_stopping() {
        return;
    }
    sync_discord_emojis().await;
    if !crate::history::runtime_is_stopping() {
        sync_discord_stickers().await;
    }
}

async fn sync_discord_emojis() {
    let cfg = config::get();
    let Some(servers) = cfg.emojis_servers.clone() else {
        return;
    };
    let destination = cfg
        .emojis_destination
        .clone()
        .unwrap_or_else(|| "emojis".to_string());
    if let Err(err) = std::fs::create_dir_all(&destination) {
        common::log_line(&common::lg(
            "Discord",
            "Emojis",
            common::hi_red,
            format!("Error while creating destination folder \"{destination}\": {err}"),
        ));
        return;
    }
    common::log_line(&common::lg(
        "Discord",
        "Emojis",
        common::magenta,
        "Starting emoji downloads...",
    ));
    for server in servers {
        if crate::history::runtime_is_stopping() {
            return;
        }
        let server_info = match get_server(&server).await {
            Ok(info) => info,
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Emojis",
                    common::hi_red,
                    format!("Error fetching emojis from {server}... {err}"),
                ));
                continue;
            }
        };
        let guild_name = if server_info.name.is_empty() {
            "UNKNOWN".to_string()
        } else {
            server_info.name.clone()
        };
        let subfolder = match common::safe_path_under_base(
            std::path::Path::new(&destination),
            &[&common::clear_path_illegal_chars(&guild_name)],
        ) {
            Ok(path) => path,
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Emojis",
                    common::hi_red,
                    format!("Invalid emoji subfolder: {err}"),
                ));
                continue;
            }
        };
        if let Err(err) = std::fs::create_dir_all(&subfolder) {
            common::log_line(&common::lg(
                "Discord",
                "Emojis",
                common::hi_red,
                format!(
                    "Error while creating subfolder \"{}\": {err}",
                    subfolder.display()
                ),
            ));
            continue;
        }

        let (mut downloaded, mut skipped, mut failed) = (0u64, 0u64, 0u64);
        for emoji in server_info.emojis {
            if crate::history::runtime_is_stopping() {
                return;
            }
            let filename = cfg
                .emojis_filename_format
                .replace("{{ID}}", &emoji.id)
                .replace("{{name}}", &emoji.name);
            let request = crate::downloads::DownloadRequest {
                input_url: format!("https://cdn.discordapp.com/emojis/{}", emoji.id),
                suggested_filename: filename,
                destination: subfolder.clone(),
                message: None,
                file_time: Utc::now(),
                start_time: Utc::now(),
                history: false,
                emoji: true,
                manual: false,
                attachment_id: String::new(),
                source: config::Source::default(),
                http: session_http(),
            };
            match crate::downloads::download_one(request).await.status {
                crate::downloads::DownloadStatus::Success => downloaded += 1,
                crate::downloads::DownloadStatus::SkippedDuplicate => skipped += 1,
                status => {
                    failed += 1;
                    common::log_line(&common::lg(
                        "Discord",
                        "Emojis",
                        common::hi_red,
                        format!("Failed to download emoji \"{}\": {status:?}", emoji.id),
                    ));
                }
            }
        }
        common::log_line(&common::lg(
            "Discord",
            "Emojis",
            common::hi_magenta,
            format!(
                "{downloaded} emojis downloaded, {skipped} skipped, {failed} failed - Destination: {}",
                subfolder.display()
            ),
        ));
    }
}

async fn sync_discord_stickers() {
    let cfg = config::get();
    let Some(servers) = cfg.stickers_servers.clone() else {
        return;
    };
    let destination = cfg
        .stickers_destination
        .clone()
        .unwrap_or_else(|| "stickers".to_string());
    if let Err(err) = std::fs::create_dir_all(&destination) {
        common::log_line(&common::lg(
            "Discord",
            "Stickers",
            common::hi_red,
            format!("Error while creating destination folder \"{destination}\": {err}"),
        ));
        return;
    }
    common::log_line(&common::lg(
        "Discord",
        "Stickers",
        common::magenta,
        "Starting sticker downloads...",
    ));
    for server in servers {
        if crate::history::runtime_is_stopping() {
            return;
        }
        let guild_id = match server.parse::<u64>() {
            Ok(id) => GuildId::new(id),
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Stickers",
                    common::hi_red,
                    format!("Invalid server id {server}: {err}"),
                ));
                continue;
            }
        };
        let guild_name = match get_server(&server).await {
            Ok(info) if !info.name.is_empty() => info.name,
            Ok(_) => "UNKNOWN".to_string(),
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Stickers",
                    common::hi_red,
                    format!("Error fetching server {server}... {err}"),
                ));
                continue;
            }
        };
        let Some(http) = session_http() else {
            common::log_line(&common::lg(
                "Discord",
                "Stickers",
                common::hi_red,
                "Discord session is unavailable",
            ));
            return;
        };
        let stickers = match http.get_guild_stickers(guild_id).await {
            Ok(stickers) => stickers,
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Stickers",
                    common::hi_red,
                    format!("Error listing stickers from {server}... {err}"),
                ));
                continue;
            }
        };
        let subfolder = match common::safe_path_under_base(
            std::path::Path::new(&destination),
            &[&common::clear_path_illegal_chars(&guild_name)],
        ) {
            Ok(path) => path,
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Stickers",
                    common::hi_red,
                    format!("Invalid sticker subfolder: {err}"),
                ));
                continue;
            }
        };
        if let Err(err) = std::fs::create_dir_all(&subfolder) {
            common::log_line(&common::lg(
                "Discord",
                "Stickers",
                common::hi_red,
                format!(
                    "Error while creating subfolder \"{}\": {err}",
                    subfolder.display()
                ),
            ));
            continue;
        }

        let (mut downloaded, mut skipped, mut failed) = (0u64, 0u64, 0u64);
        for sticker in stickers {
            if crate::history::runtime_is_stopping() {
                return;
            }
            let Some(url) = sticker.image_url() else {
                continue;
            };
            let filename = cfg
                .stickers_filename_format
                .replace("{{ID}}", &sticker.id.to_string())
                .replace("{{name}}", &sticker.name);
            let request = crate::downloads::DownloadRequest {
                input_url: url,
                suggested_filename: filename,
                destination: subfolder.clone(),
                message: None,
                file_time: Utc::now(),
                start_time: Utc::now(),
                history: false,
                emoji: true,
                manual: false,
                attachment_id: String::new(),
                source: config::Source::default(),
                http: Some(Arc::clone(&http)),
            };
            match crate::downloads::download_one(request).await.status {
                crate::downloads::DownloadStatus::Success => downloaded += 1,
                crate::downloads::DownloadStatus::SkippedDuplicate => skipped += 1,
                status => {
                    failed += 1;
                    common::log_line(&common::lg(
                        "Discord",
                        "Stickers",
                        common::hi_red,
                        format!("Failed to download sticker \"{}\": {status:?}", sticker.id),
                    ));
                }
            }
        }
        common::log_line(&common::lg(
            "Discord",
            "Stickers",
            common::hi_magenta,
            format!(
                "{downloaded} stickers downloaded, {skipped} skipped, {failed} failed - Destination: {}",
                subfolder.display()
            ),
        ));
    }
}

// ---------------------------------------------------------------------
// Embeds
// ---------------------------------------------------------------------

fn random_colour() -> u32 {
    let value = rand::random::<u32>() & 0x00FF_FFFF;
    if value == 0 { 1 } else { value }
}

fn member_colour(guild: &Guild, member: &serenity::all::Member) -> Option<u32> {
    let mut best: Option<(u16, u32)> = None;
    for role_id in &member.roles {
        if let Some(role) = guild.roles.get(role_id) {
            if role.colour.0 != 0 {
                match best {
                    Some((position, _)) if position >= role.position => {}
                    _ => best = Some((role.position, role.colour.0)),
                }
            }
        }
    }
    best.map(|(_, colour)| colour)
}

async fn bot_member_colour(channel_id: &str) -> Option<u32> {
    let user_id: u64 = discord_user_id().parse().ok()?;
    let channel = get_channel(channel_id).await.ok()?;
    let guild_id: u64 = channel.guild_id.parse().ok()?;
    let guild_id = GuildId::new(guild_id);
    let user_id = UserId::new(user_id);

    let guild: Guild =
        session_cache().and_then(|cache| cache.guild(guild_id).map(|guild| (*guild).clone()))?;

    let cached_member = guild.members.get(&user_id).cloned();
    let member = match cached_member {
        Some(member) => member,
        None => session_http()?.get_member(guild_id, user_id).await.ok()?,
    };

    member_colour(&guild, &member)
}

/// Go `getEmbedColor`.
pub async fn get_embed_color(channel_id: &str) -> u32 {
    let cfg = config::get();
    let user_id = discord_user_id();
    let colour = cfg.embed_color.clone().filter(|value| !value.is_empty());

    if let Some(colour) = colour {
        let lower = colour.to_ascii_lowercase();
        if lower == "role" || lower == "user" {
            if !user_id.is_empty() {
                if let Some(value) = bot_member_colour(channel_id).await {
                    return value;
                }
            }
            return random_colour();
        }
        if lower == "random" || lower == "rand" {
            return random_colour();
        }

        let without_hash = colour.replace('#', "");
        if let Ok(parsed) = u32::from_str_radix(&without_hash, 16) {
            return parsed;
        }
        if let Ok(parsed) = without_hash.parse::<i64>() {
            return parsed as u32;
        }
    }

    if !user_id.is_empty() {
        if let Ok(channel) = get_channel(channel_id).await {
            if !channel.is_dm() {
                if let Some(value) = bot_member_colour(channel_id).await {
                    return value;
                }
            }
        }
    }

    random_colour()
}

/// Go `buildEmbed`.
pub async fn build_embed(channel_id: &str, title: &str, description: &str) -> CreateEmbed {
    CreateEmbed::new()
        .title(title)
        .description(description)
        .colour(Colour::new(get_embed_color(channel_id).await))
        .footer(
            CreateEmbedFooter::new(format!(
                "{} v{}",
                config::PROJECT_NAME,
                config::PROJECT_VERSION
            ))
            .icon_url(config::PROJECT_ICON),
        )
}

async fn send_message_json(channel_id: &str, payload: &impl serde::Serialize) -> Result<Message> {
    let http = session_http().ok_or_else(|| anyhow!("Discord session is not initialized"))?;
    let id = parse_snowflake(channel_id, "channel")?;
    let message = http
        .send_message(ChannelId::new(id), Vec::<CreateAttachment>::new(), payload)
        .await?;
    Ok(message)
}

/// Go `replyEmbed`.
pub async fn reply_embed(
    message: &Message,
    title: &str,
    description: &str,
) -> Result<Option<Message>> {
    let channel_id = message.channel_id.to_string();
    if has_perms(&channel_id, Permissions::SEND_MESSAGES).await {
        let mut mention = String::new();
        if config::get().command_tagging && message.author.id.get() != 0 {
            mention = format!("<@{}>", message.author.id);
        }
        if is_selfbot() {
            let mut content = mention;
            if !content.is_empty() {
                content.push(' ');
            }
            content.push_str(&format!("**{title}**\n\n{description}"));
            let sent =
                send_message_json(&channel_id, &CreateMessage::new().content(content)).await?;
            return Ok(Some(sent));
        }
        let embed = build_embed(&channel_id, title, description).await;
        let payload = CreateMessage::new().content(mention).embed(embed);
        let sent = send_message_json(&channel_id, &payload).await?;
        return Ok(Some(sent));
    }

    common::log_line(&common::lg(
        "Discord",
        "replyEmbed",
        common::hi_red,
        format!("Bot does not have permission to send messages in {channel_id}"),
    ));
    Ok(None)
}

/// Send a downloaded file to a channel (Go `sendFileToChannel(s)`).
pub async fn send_file_to_channel(
    channel_id: &str,
    path: &std::path::Path,
    caption: &str,
) -> Result<()> {
    let Some(http) = session_http() else {
        return Ok(());
    };
    let id: u64 = channel_id
        .parse()
        .map_err(|_| anyhow!("invalid Discord channel ID {channel_id}"))?;
    let attachment = CreateAttachment::path(path)
        .await
        .map_err(|error| anyhow!("read download for forwarding: {error}"))?;
    let payload = CreateMessage::new().content(caption);
    http.send_message(ChannelId::new(id), vec![attachment], &payload)
        .await
        .map_err(|error| anyhow!("send forwarded file: {error}"))?;
    Ok(())
}

/// Send the download summary embed to a channel when file forwarding is off.
pub async fn send_download_embed(
    channel_id: &str,
    title: &str,
    description: &str,
    caption: &str,
) -> Result<()> {
    if session_http().is_none() {
        return Ok(());
    }
    let id: u64 = channel_id
        .parse()
        .map_err(|_| anyhow!("invalid Discord channel ID {channel_id}"))?;
    let embed = build_embed(channel_id, title, description).await;
    let payload = CreateMessage::new().content(caption).embed(embed);
    send_message_json(&id.to_string(), &payload).await?;
    Ok(())
}

// ---------------------------------------------------------------------
// Status / error messages
// ---------------------------------------------------------------------

/// Go `sendStatusType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStatusType {
    Startup,
    Reconnect,
    Exit,
    Settings,
}

/// Go `sendStatusLabel`.
pub fn send_status_label(status: SendStatusType) -> &'static str {
    match status {
        SendStatusType::Startup => "has launched",
        SendStatusType::Reconnect => "has reconnected",
        SendStatusType::Exit => "is exiting",
        SendStatusType::Settings => "updated settings",
    }
}

fn versions(_multiline: bool) -> String {
    // The Go build also prints the Go runtime version here; Rust has no stable
    // equivalent at runtime, so only the platform and library versions remain.
    format!(
        "{}/{} / serenity v{} (API v{})",
        std::env::consts::OS,
        std::env::consts::ARCH,
        SERENITY_VERSION,
        DISCORD_API_VERSION
    )
}

fn all_registered_channel_count(cfg: &Config) -> usize {
    if cfg.all.is_some() {
        let Some(cache) = session_cache() else {
            return 0;
        };
        let blacklist = cfg.all_blacklist_servers.as_deref().unwrap_or(&[]);
        let mut count = 0usize;
        for guild_id in cache.guilds() {
            if blacklist.iter().any(|id| id == &guild_id.to_string()) {
                continue;
            }
            if let Some(guild) = cache.guild(guild_id) {
                count += guild
                    .channels
                    .values()
                    .filter(|channel| {
                        matches!(
                            channel.kind,
                            ChannelType::Text
                                | ChannelType::News
                                | ChannelType::NewsThread
                                | ChannelType::PrivateThread
                                | ChannelType::PublicThread
                        )
                    })
                    .count();
            }
        }
        count
    } else {
        cfg.bound_channels_count()
    }
}

fn status_message_body(status: SendStatusType, cfg: &Config) -> String {
    let mut message = String::new();
    match status {
        SendStatusType::Startup | SendStatusType::Reconnect => {
            let server_count = discord_guild_count();
            message.push_str(&format!(
                "{PROJECT_LABEL} {} and connected to {server_count} server{}...\n",
                send_status_label(status),
                common::plural_s(server_count.max(0) as usize),
            ));
            message.push_str(&format!(
                "\n• Uptime is {}",
                format_go_duration(common::uptime())
            ));
            message.push_str(&format!(
                "\n• {} total downloads",
                common::format_number(database::db_download_count())
            ));
            message.push_str(&format!(
                "\n• Bound to {} channel{}, {} categories, {} server{}, {} user{}",
                cfg.bound_channels_count(),
                common::plural_s(cfg.bound_channels_count()),
                cfg.bound_categories_count(),
                cfg.bound_servers_count(),
                common::plural_s(cfg.bound_servers_count()),
                cfg.bound_users_count(),
                common::plural_s(cfg.bound_users_count()),
            ));
            if cfg.all.is_some() {
                message.push_str("\n• **ALL MODE ENABLED -** Bot will use all available channels");
            }
            let channel_count = all_registered_channel_count(cfg);
            message.push_str(&format!(
                "\n• ***Listening to {} channel{}...***\n",
                common::format_number(channel_count as i64),
                common::plural_s(channel_count),
            ));
            message.push_str(&format!("\n_{}_", versions(true)));
        }
        SendStatusType::Exit => {
            message.push_str(&format!(
                "{PROJECT_LABEL} {}...\n",
                send_status_label(status)
            ));
            message.push_str(&format!(
                "\n• Uptime was {}",
                format_go_duration(common::uptime())
            ));
            message.push_str(&format!(
                "\n• {} total downloads",
                common::format_number(database::db_download_count())
            ));
            message.push_str(&format!(
                "\n• Bound to {} channel{}, {} categories, {} server{}, {} user{}",
                cfg.bound_channels_count(),
                common::plural_s(cfg.bound_channels_count()),
                cfg.bound_categories_count(),
                cfg.bound_servers_count(),
                common::plural_s(cfg.bound_servers_count()),
                cfg.bound_users_count(),
                common::plural_s(cfg.bound_users_count()),
            ));
        }
        SendStatusType::Settings => {
            message.push_str(&format!(
                "{PROJECT_LABEL} {}...\n",
                send_status_label(status)
            ));
            message.push_str(&format!(
                "\n• Bound to {} channel{}, {} categories, {} server{}, {} user{}",
                cfg.bound_channels_count(),
                common::plural_s(cfg.bound_channels_count()),
                cfg.bound_categories_count(),
                cfg.bound_servers_count(),
                common::plural_s(cfg.bound_servers_count()),
                cfg.bound_users_count(),
                common::plural_s(cfg.bound_users_count()),
            ));
        }
    }
    message
}

/// Go `sendStatusMessage`.
pub async fn send_status_message(status: SendStatusType) {
    if session_http().is_none() {
        return;
    }
    let cfg = config::get();
    for admin_channel in &cfg.admin_channels {
        if admin_channel.log_status != Some(true) {
            continue;
        }

        let (label, emoji) = match status {
            SendStatusType::Startup => ("startup", "🟩"),
            SendStatusType::Reconnect => ("reconnect", "🟧"),
            SendStatusType::Exit => ("exit", "🟥"),
            SendStatusType::Settings => ("settings", "🟨"),
        };
        let message = status_message_body(status, &cfg);

        if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Bot Status",
                common::yellow,
                format!(
                    "Sending log for {} to admin channel: {}",
                    label.to_uppercase(),
                    get_channel_label(&admin_channel.channel_id, None).await
                ),
            ));
        }

        let channel_id = admin_channel.channel_id.clone();
        if has_perms(&channel_id, Permissions::EMBED_LINKS).await && !is_selfbot() {
            let embed = build_embed(&channel_id, &format!("{emoji} Log — Status"), &message).await;
            let _ = send_message_json(&channel_id, &CreateMessage::new().embed(embed)).await;
        } else if has_perms(&channel_id, Permissions::SEND_MESSAGES).await {
            let _ = send_message_json(&channel_id, &CreateMessage::new().content(message)).await;
        } else if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Bot Status",
                common::hi_red,
                format!(
                    "Perms checks failed for sending {} status log to {channel_id}",
                    label.to_uppercase()
                ),
            ));
        }
    }
}

/// Go `sendErrorMessage`.
pub async fn send_error_message(err: &str) {
    if session_http().is_none() {
        return;
    }
    let cfg = config::get();
    for admin_channel in &cfg.admin_channels {
        if admin_channel.log_errors != Some(true) {
            continue;
        }
        let channel_id = admin_channel.channel_id.clone();
        if has_perms(&channel_id, Permissions::EMBED_LINKS).await && !is_selfbot() {
            if cfg.debug {
                common::log_line(&common::lg(
                    "Debug",
                    "sendErrorMessage",
                    common::hi_cyan,
                    format!("Sending embed log for error to {channel_id}"),
                ));
            }
            let embed = build_embed(&channel_id, "Log — Error", err).await;
            let _ = send_message_json(&channel_id, &CreateMessage::new().embed(embed)).await;
        } else if has_perms(&channel_id, Permissions::SEND_MESSAGES).await {
            if cfg.debug {
                common::log_line(&common::lg(
                    "Debug",
                    "sendErrorMessage",
                    common::hi_cyan,
                    format!("Sending embed log for error to {channel_id}"),
                ));
            }
            let _ = send_message_json(&channel_id, &CreateMessage::new().content(err)).await;
        } else if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "sendErrorMessage",
                common::hi_red,
                format!("Perms checks failed for sending error log to {channel_id}"),
            ));
        }
    }
}

// ---------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------

async fn channel_permissions(channel_id: &str) -> Result<Permissions> {
    let channel = get_channel(channel_id).await?;
    if channel.is_dm() {
        return Ok(Permissions::all());
    }

    let guild_channel = guild_channel(channel_id).await?;
    let guild_id = guild_channel.guild_id;
    let user_id = UserId::new(parse_snowflake(&discord_user_id(), "user")?);
    let cached_guild =
        session_cache().and_then(|cache| cache.guild(guild_id).map(|g| (*g).clone()));

    let cached_member = cached_guild
        .as_ref()
        .and_then(|guild| guild.members.get(&user_id))
        .cloned();
    let member = match cached_member {
        Some(member) => member,
        None => {
            let http =
                session_http().ok_or_else(|| anyhow!("Discord session is not initialized"))?;
            http.get_member(guild_id, user_id)
                .await
                .map_err(|err| anyhow!("failed to fetch bot member for permissions: {err}"))?
        }
    };

    match cached_guild {
        Some(guild) => Ok(guild.user_permissions_in(&guild_channel, &member)),
        None => {
            // BUGFIX(review-2026-12): DiscordGo fetches the guild over REST
            // when it is absent from state; a cache-only failure here made
            // every permission check fail closed during cache misses/startup.
            let http =
                session_http().ok_or_else(|| anyhow!("Discord session is not initialized"))?;
            let guild = http
                .get_guild(guild_id)
                .await
                .map_err(|err| anyhow!("failed to fetch guild for permissions: {err}"))?;
            Ok(guild.user_permissions_in(&guild_channel, &member))
        }
    }
}

/// Go `hasPerms`.
pub async fn has_perms(channel_id: &str, permission: Permissions) -> bool {
    if channel_id.is_empty() {
        return false;
    }
    if session_http().is_none() {
        return false;
    }
    if is_selfbot() {
        return true;
    }
    match channel_permissions(channel_id).await {
        Ok(permissions) => permissions.contains(permission),
        Err(err) => {
            common::log_line(&common::lg(
                "Debug",
                "hasPerms",
                common::hi_red,
                format!(
                    "Failed to check permissions ({}) for {channel_id}:\t{err}",
                    permission.bits()
                ),
            ));
            false
        }
    }
}

// ---------------------------------------------------------------------
// Gateway handler
// ---------------------------------------------------------------------

/// Serenity event handler forwarding gateway events to [`crate::handlers`].
pub struct DiscordGatewayHandler;

#[async_trait]
impl EventHandler for DiscordGatewayHandler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        let selfbot = ready
            .user
            .email
            .as_deref()
            .map(|email| !email.is_empty())
            .unwrap_or(false);
        SELFBOT.store(selfbot, Ordering::SeqCst);

        // Store the shard messenger first: presence updates are only sent
        // after `bot_ready` flips, and they need the messenger.
        set_shard_messenger(ctx.shard.clone());

        let user: User = ready.user.into();
        *BOT_USER.write() = Some(user);
        BOT_READY.store(true, Ordering::SeqCst);
    }

    async fn message(&self, ctx: Context, new_message: Message) {
        let _ = crate::handlers::on_message_create(&ctx, &new_message).await;
    }

    async fn message_update(
        &self,
        ctx: Context,
        _old_if_available: Option<Message>,
        _new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        let _ = crate::handlers::on_message_update(&ctx, &event).await;
    }
}

// ---------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------

fn gateway_intents() -> GatewayIntents {
    // Same intents as `configureDiscordSessionForGateway` in Go.
    GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::GUILD_MESSAGE_REACTIONS
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::DIRECT_MESSAGE_REACTIONS
        | GatewayIntents::MESSAGE_CONTENT
}

fn cache_settings() -> CacheSettings {
    // `CacheSettings` is `#[non_exhaustive]`, so start from `default()`.
    let mut settings = CacheSettings::default();
    // Go `session.State.MaxMessageCount = 100000`.
    settings.max_messages = 100_000;
    settings
}

fn shared_runtime() -> Result<Arc<tokio::runtime::Runtime>> {
    let mut guard = DISCORD_RUNTIME.lock();
    if let Some(runtime) = guard.as_ref() {
        return Ok(Arc::clone(runtime));
    }
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );
    *guard = Some(Arc::clone(&runtime));
    Ok(runtime)
}

/// Runtime that owns the gateway connection when [`bot_load_discord_blocking`]
/// is used. Awaiting [`bot_load_discord`] on an existing multi-threaded runtime
/// works too; that runtime must then stay alive for the gateway tasks.
pub fn discord_runtime() -> Result<Arc<tokio::runtime::Runtime>> {
    shared_runtime()
}

/// Port of `botLoadDiscord`, synchronous flavour.
///
/// Fails when called from inside a Tokio runtime; await [`bot_load_discord`]
/// there instead.
pub fn bot_load_discord_blocking() -> Result<()> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(anyhow!(
            "bot_load_discord_blocking() cannot be called from inside a Tokio runtime; await bot_load_discord() instead"
        ));
    }
    shared_runtime()?.block_on(bot_load_discord())
}

/// Port of `botLoadDiscord`.
///
/// Connects the gateway, waits for `READY`, fills the bot state used by the GUI
/// (`bot_ready`, user name, guild count), starts presence updates and validates
/// the configured sources. Gateway tasks keep running on the current runtime
/// after this returns.
pub async fn bot_load_discord() -> Result<()> {
    // BUGFIX(review-2026-12): mirror Go's bounded login retry loop (initial
    // attempt plus up to five retries) so transient network failures do not
    // abort startup immediately.
    let mut last_error = None;
    // Go's counter permits the initial attempt plus five retries.
    for attempt in 1..=6 {
        match bot_load_discord_once().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                common::log_line(&common::lg(
                    "Discord",
                    "",
                    common::hi_red,
                    format!("Discord login attempt {attempt}/6 failed: {error:#}"),
                ));
                last_error = Some(error);
                shutdown_discord().await;
                if attempt < 6 {
                    tokio::time::sleep(StdDuration::from_secs(3)).await;
                }
            }
        }
    }
    Err(anyhow!(
        "Discord login failed after six attempts: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

async fn bot_load_discord_once() -> Result<()> {
    // BUGFIX(review #14): close any previous gateway client before a retry
    // installs a new session (Go closes the session before retrying).
    shutdown_discord().await;
    BOT_READY.store(false, Ordering::SeqCst);
    SELFBOT.store(false, Ordering::SeqCst);
    *BOT_USER.write() = None;
    *GATEWAY_ERROR.lock() = None;

    let cfg = config::get();

    let raw_token = cfg.credentials.token.trim().to_string();
    if raw_token.is_empty() || raw_token == config::PLACEHOLDER_TOKEN {
        let email_set = !cfg.credentials.email.trim().is_empty()
            && cfg.credentials.email != config::PLACEHOLDER_EMAIL;
        let password_set = !cfg.credentials.password.trim().is_empty()
            && cfg.credentials.password != config::PLACEHOLDER_PASSWORD;
        if email_set || password_set {
            return Err(anyhow!(
                "email/password Discord login is no longer supported; configure a bot token"
            ));
        }
        return Err(anyhow!("No valid credentials for Discord..."));
    }

    // BUGFIX: Go used to try the raw token first and only then prefixed
    // "Bot ". Serenity always identifies with `Bot <token>`, so a real bot
    // token succeeds on the first attempt and a user token is rejected.
    common::log_line(&common::lg(
        "Discord",
        "",
        common::green,
        "Connecting to Discord via token...",
    ));

    // BUGFIX: Go applies discordTimeout to the REST client. Serenity's
    // HttpBuilder accepts reqwest 0.12, so provide that client explicitly
    // rather than leaving REST requests on Serenity's unbounded default.
    let rest_timeout = common::safe_configured_duration(
        cfg.discord_timeout,
        StdDuration::from_secs(1),
    );
    let mut rest_client_builder = reqwest12::Client::builder();
    if !rest_timeout.is_zero() {
        rest_client_builder = rest_client_builder.timeout(rest_timeout);
    }
    let http = HttpBuilder::new(&raw_token)
        .client(
            rest_client_builder
                .build()
                .map_err(|err| anyhow!("failed to configure Discord REST client: {err}"))?,
        )
        .build();
    let builder = ClientBuilder::new_with_http(http, gateway_intents())
        .event_handler(DiscordGatewayHandler)
        .cache_settings(cache_settings())
        .status(online_status(&cfg.presence_status));

    // Presence content is applied by `update_discord_presence` once READY
    // arrives; only the initial status is sent here.
    let client = builder.await.map_err(|err| {
        anyhow!("failed to initialise Discord client (check the bot token and intents): {err}")
    })?;

    install_session(Arc::clone(&client.http), Arc::clone(&client.cache));
    // BUGFIX(review #14): remember the shard manager so shutdown (and a
    // later retry) can stop this gateway connection.
    set_shard_manager(Arc::clone(&client.shard_manager));

    tokio::spawn(async move {
        let mut client = client;
        if let Err(err) = client.start().await {
            *GATEWAY_ERROR.lock() = Some(err.to_string());
            BOT_READY.store(false, Ordering::SeqCst);
            *BOT_USER.write() = None;
            clear_session();
        }
    });

    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(120);
    while !bot_ready() {
        if let Some(err) = GATEWAY_ERROR.lock().clone() {
            return Err(anyhow!("Discord gateway error:\t{err}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "Discord did not become ready within 120 seconds; check the token, the enabled intents and the network"
            ));
        }
        tokio::time::sleep(StdDuration::from_millis(200)).await;
    }

    let user = current_discord_user().ok_or_else(|| anyhow!("Discord returned no current user"))?;
    set_last_updated(Utc::now());
    update_discord_presence();

    common::log_line(&common::lg(
        "Discord",
        "",
        common::hi_green,
        format!("Logged into {}", get_user_identifier(&user)),
    ));

    if user.bot {
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::hi_magenta,
            "GENUINE DISCORD BOT APPLICATION",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~ This is the safest way to use this bot.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~ INTENTS: Enable Message Content Intent in the Discord Developer Portal.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~ PRESENCE: Details don't work. Only activity and status.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~ VISIBILITY: You can only see servers you have added the bot to, which requires you to be an admin or have an admin invite the bot.",
        ));
    } else {
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::hi_yellow,
            "!!! USER ACCOUNT / SELF-BOT !!!",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::hi_magenta,
            "~ WARNING: Discord does NOT ALLOW automated user accounts (aka Self-Bots).",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~~~ By using this bot application with a user account, you potentially risk account termination.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~~~ See the GitHub page for link to Discord's official statement.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~~~ IF YOU WISH TO AVOID THIS, USE A BOT APPLICATION IF POSSIBLE.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::hi_magenta,
            "~ DISCORD API BUGS MAY OCCUR - KNOWN ISSUES:",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::magenta,
            "~~~ Can't see active threads, only archived threads.",
        ));
        common::log_line(&common::lg(
            "Discord",
            "Info",
            common::hi_magenta,
            "~ VISIBILITY: You can download from any channels/servers this account has access to.",
        ));
    }

    validate_sources(&cfg).await;

    Ok(())
}

// ---------------------------------------------------------------------
// Source validation (SV)
// ---------------------------------------------------------------------

async fn validate_channel_source(target: &str, label: &str, invalid: &mut Vec<String>) -> bool {
    match get_channel_err(target).await {
        Ok(()) => true,
        Err(err) => {
            invalid.push(target.to_string());
            common::log_line(&common::lg(
                "Discord",
                "Validation",
                common::hi_red,
                format!("Bot cannot access {label} {target}...\t{err}"),
            ));
            false
        }
    }
}

async fn validate_server_source(target: &str, label: &str, invalid: &mut Vec<String>) -> bool {
    match get_server_err(target).await {
        Ok(()) => true,
        Err(err) => {
            invalid.push(target.to_string());
            common::log_line(&common::lg(
                "Discord",
                "Validation",
                common::hi_red,
                format!("Bot cannot access {label} {target}...\t{err}"),
            ));
            false
        }
    }
}

async fn check_channel_perm(
    permission: Permissions,
    permission_name: &str,
    target: &str,
    label: &str,
    missing: &mut Vec<(String, String)>,
) {
    match channel_permissions(target).await {
        Ok(permissions) => {
            if !permissions.contains(permission) {
                missing.push((target.to_string(), permission_name.to_string()));
                let channel_label = get_channel_label(target, None).await;
                common::log_line(&common::lg(
                    "Discord",
                    "Validation",
                    common::hi_red,
                    format!(
                        "{} {} / {} - Lacks <{}>...",
                        label.to_uppercase(),
                        target,
                        channel_label,
                        permission_name
                    ),
                ));
            }
        }
        Err(err) => {
            if config::get().debug {
                let channel_label = get_channel_label(target, None).await;
                common::log_line(&common::lg(
                    "Discord",
                    "Validation",
                    common::hi_red,
                    format!(
                        "Encountered error checking Discord permission <{permission_name}> in {label} {target} / {channel_label}...\t{err}"
                    ),
                ));
            }
        }
    }
}

async fn validate_sources(cfg: &Config) {
    let mut invalid_admin_channels: Vec<String> = Vec::new();
    let mut invalid_servers: Vec<String> = Vec::new();
    let mut invalid_categories: Vec<String> = Vec::new();
    let mut invalid_channels: Vec<String> = Vec::new();
    let mut missing_perms_admin_channels: Vec<(String, String)> = Vec::new();
    let mut missing_perms_categories: Vec<(String, String)> = Vec::new();
    let mut missing_perms_channels: Vec<(String, String)> = Vec::new();

    common::log_line(&common::lg(
        "Discord",
        "Validation",
        common::green,
        "Validating your configured Discord sources...",
    ));

    // Admin channels
    for admin_channel in &cfg.admin_channels {
        if let Some(channel_ids) = &admin_channel.channel_ids {
            for subchannel in channel_ids {
                if validate_channel_source(
                    subchannel,
                    "admin subchannel",
                    &mut invalid_admin_channels,
                )
                .await
                {
                    check_channel_perm(
                        Permissions::VIEW_CHANNEL,
                        "PermissionViewChannel",
                        subchannel,
                        "admin subchannel",
                        &mut missing_perms_admin_channels,
                    )
                    .await;
                    check_channel_perm(
                        Permissions::SEND_MESSAGES,
                        "PermissionSendMessages",
                        subchannel,
                        "admin subchannel",
                        &mut missing_perms_admin_channels,
                    )
                    .await;
                }
            }
        } else if validate_channel_source(
            &admin_channel.channel_id,
            "admin channel",
            &mut invalid_admin_channels,
        )
        .await
        {
            check_channel_perm(
                Permissions::VIEW_CHANNEL,
                "PermissionViewChannel",
                &admin_channel.channel_id,
                "admin channel",
                &mut missing_perms_admin_channels,
            )
            .await;
            check_channel_perm(
                Permissions::SEND_MESSAGES,
                "PermissionSendMessages",
                &admin_channel.channel_id,
                "admin channel",
                &mut missing_perms_admin_channels,
            )
            .await;
        }
    }

    // Servers
    for server in &cfg.servers {
        if let Some(server_ids) = &server.server_ids {
            for subserver in server_ids {
                validate_server_source(subserver, "subserver", &mut invalid_servers).await;
            }
        }
        if !server.server_id.is_empty() {
            validate_server_source(&server.server_id, "server", &mut invalid_servers).await;
        }
    }

    // Categories
    for category in &cfg.categories {
        if let Some(category_ids) = &category.category_ids {
            for subcategory in category_ids {
                if validate_channel_source(subcategory, "subcategory", &mut invalid_categories)
                    .await
                {
                    check_channel_perm(
                        Permissions::VIEW_CHANNEL,
                        "PermissionViewChannel",
                        subcategory,
                        "subcategory",
                        &mut missing_perms_categories,
                    )
                    .await;
                }
            }
        } else if validate_channel_source(
            &category.category_id,
            "category",
            &mut invalid_categories,
        )
        .await
        {
            check_channel_perm(
                Permissions::VIEW_CHANNEL,
                "PermissionViewChannel",
                &category.category_id,
                "category",
                &mut missing_perms_categories,
            )
            .await;
        }
    }

    // Channels
    for channel in &cfg.channels {
        if let Some(channel_ids) = &channel.channel_ids {
            for subchannel in channel_ids {
                if validate_channel_source(subchannel, "subchannel", &mut invalid_channels).await {
                    check_channel_perm(
                        Permissions::VIEW_CHANNEL,
                        "PermissionViewChannel",
                        subchannel,
                        "subchannel",
                        &mut missing_perms_channels,
                    )
                    .await;
                    check_channel_perm(
                        Permissions::READ_MESSAGE_HISTORY,
                        "PermissionReadMessageHistory",
                        subchannel,
                        "subchannel",
                        &mut missing_perms_channels,
                    )
                    .await;
                    if channel.react_when_downloaded == Some(true) {
                        check_channel_perm(
                            Permissions::ADD_REACTIONS,
                            "PermissionAddReactions",
                            subchannel,
                            "subchannel",
                            &mut missing_perms_channels,
                        )
                        .await;
                    }
                }
            }
        } else if validate_channel_source(&channel.channel_id, "channel", &mut invalid_channels)
            .await
        {
            check_channel_perm(
                Permissions::VIEW_CHANNEL,
                "PermissionViewChannel",
                &channel.channel_id,
                "channel",
                &mut missing_perms_channels,
            )
            .await;
            check_channel_perm(
                Permissions::READ_MESSAGE_HISTORY,
                "PermissionReadMessageHistory",
                &channel.channel_id,
                "channel",
                &mut missing_perms_channels,
            )
            .await;
            if channel.react_when_downloaded == Some(true) {
                check_channel_perm(
                    Permissions::ADD_REACTIONS,
                    "PermissionAddReactions",
                    &channel.channel_id,
                    "channel",
                    &mut missing_perms_channels,
                )
                .await;
            }
        }
    }

    // No validation for users: Discord offers no cheap lookup by user ID.

    let invalid_sources = invalid_admin_channels.len()
        + invalid_channels.len()
        + invalid_categories.len()
        + invalid_servers.len();
    if invalid_sources > 0 {
        common::log_line(&common::lg(
            "Discord",
            "Validation",
            common::hi_red,
            format!("Found {invalid_sources} invalid sources in configuration..."),
        ));
        let mut log_message = format!("Validation found {invalid_sources} invalid sources...\n");
        if !invalid_admin_channels.is_empty() {
            log_message.push_str(&format!(
                "\n**- Admin Channels: ({})** - {}",
                invalid_admin_channels.len(),
                invalid_admin_channels.join(", ")
            ));
        }
        if !invalid_servers.is_empty() {
            log_message.push_str(&format!(
                "\n**- Download Servers: ({})** - {}",
                invalid_servers.len(),
                invalid_servers.join(", ")
            ));
        }
        if !invalid_categories.is_empty() {
            log_message.push_str(&format!(
                "\n**- Download Categories: ({})** - {}",
                invalid_categories.len(),
                invalid_categories.join(", ")
            ));
        }
        if !invalid_channels.is_empty() {
            log_message.push_str(&format!(
                "\n**- Download Channels: ({})** - {}",
                invalid_channels.len(),
                invalid_channels.join(", ")
            ));
        }
        send_error_message(&log_message).await;
    } else {
        common::log_line(&common::lg(
            "Discord",
            "Validation",
            common::hi_green,
            "No ID issues detected! Bot can see all configured Discord sources, but that doesn't check Discord permissions...",
        ));
    }

    let missing_perms_sources = missing_perms_admin_channels.len()
        + missing_perms_categories.len()
        + missing_perms_channels.len();
    if missing_perms_sources > 0 {
        common::log_line(&common::lg(
            "Discord",
            "Validation",
            common::hi_red,
            format!(
                "Found {missing_perms_sources} sources with insufficient Discord permissions..."
            ),
        ));
        common::log_line(&common::lg(
            "Discord",
            "Validation",
            common::hi_red,
            "The bot will still function, these are just warnings...",
        ));
    } else {
        common::log_line(&common::lg(
            "Discord",
            "Validation",
            common::hi_green,
            "No permission issues detected! Bot seems to have all required Discord permissions.",
        ));
    }
}

#[cfg(test)]
mod ported_regression_tests {
    use super::*;
    use crate::common::test_support::{lock_global_state, test_user};

    // Ported from bugfix_test.go: TestUpdateDiscordPresenceIsSafeBeforeLogin.
    #[test]
    fn update_discord_presence_is_safe_before_login() {
        let _guard = lock_global_state();
        let previous_ready = BOT_READY.load(Ordering::SeqCst);
        BOT_READY.store(false, Ordering::SeqCst);
        update_discord_presence();
        BOT_READY.store(previous_ready, Ordering::SeqCst);
    }

    #[test]
    fn regular_activity_serializes_configured_presence_state() {
        let activity = build_activity(ActivityType::Playing, "playing", "configured state");
        let serialized =
            serde_json::to_value(activity).expect("ActivityData should serialize for Gateway");
        assert_eq!(serialized["state"], "configured state");
        assert_eq!(serialized["name"], "playing");
    }

    // Regression for review #14: gateway shutdown is idempotent and safe
    // without a live session (the retry and exit paths both call it).
    #[tokio::test]
    async fn shutdown_discord_is_idempotent() {
        let _guard = lock_global_state();
        let previous_session = SESSION.write().take();
        let previous_ready = BOT_READY.load(Ordering::SeqCst);
        shutdown_discord().await;
        assert!(!bot_ready(), "shutdown left the bot marked ready");
        shutdown_discord().await;
        *SESSION.write() = previous_session;
        BOT_READY.store(previous_ready, Ordering::SeqCst);
    }

    // Ported from bugfix_test.go: TestRuntimeTelemetrySupportsConcurrentSnapshots.
    #[test]
    fn runtime_telemetry_supports_concurrent_snapshots() {
        let _guard = lock_global_state();
        let previous = runtime_telemetry_snapshot();
        let mut workers = Vec::new();
        for worker in 0..16_i64 {
            workers.push(std::thread::spawn(move || {
                for iteration in 0..100_i64 {
                    let value = DateTime::from_timestamp(worker * 100 + iteration, 0)
                        .expect("valid timestamp");
                    set_last_updated(value);
                    set_last_download(value);
                    set_last_message(value);
                    let snapshot = runtime_telemetry_snapshot();
                    if snapshot.last_updated.is_none()
                        || snapshot.last_download.is_none()
                        || snapshot.last_message.is_none()
                    {
                        return Err("telemetry snapshot unexpectedly contained a zero value");
                    }
                }
                Ok(())
            }));
        }
        let mut failure = None;
        for worker in workers {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(message)) => failure = Some(message.to_string()),
                Err(_) => failure = Some("telemetry worker panicked".to_string()),
            }
        }
        if let Some(value) = previous.last_updated {
            set_last_updated(value);
        }
        if let Some(value) = previous.last_download {
            set_last_download(value);
        }
        if let Some(value) = previous.last_message {
            set_last_message(value);
        }
        if let Some(message) = failure {
            panic!("{message}");
        }
    }

    // Ported from bugfix_test.go: TestDiscordRuntimePointersUseSynchronizedSnapshots.
    #[test]
    fn discord_runtime_pointers_use_synchronized_snapshots() {
        let _guard = lock_global_state();
        clear_session();
        let previous_user = current_discord_user();
        let http = Arc::new(Http::new("Bot test-token"));
        let cache = Arc::new(Cache::new());
        install_session(Arc::clone(&http), Arc::clone(&cache));
        let user = test_user("123");
        *BOT_USER.write() = Some(user.clone());
        let session_ok = discord_session_available();
        let user_ok = current_discord_user().map(|found| found.id) == Some(user.id);
        clear_session();
        *BOT_USER.write() = previous_user;
        assert!(
            session_ok,
            "Discord runtime snapshot did not return the installed session"
        );
        assert!(
            user_ok,
            "Discord runtime snapshot did not return the installed user"
        );
    }

    // Ported from bugfix_test.go: TestDiscordGatewayConfigurationIsAppliedBeforeOpen.
    #[test]
    fn discord_gateway_configuration_is_applied_before_open() {
        let intents = gateway_intents();
        let settings = cache_settings();
        assert!(
            intents.contains(GatewayIntents::MESSAGE_CONTENT),
            "Message Content intent was not configured"
        );
        assert_eq!(settings.max_messages, 100_000);
        assert!(
            settings.cache_channels,
            "channel state tracking is disabled"
        );
    }

    // Ported from bugfix_test.go: TestDiscordHandlersRegisterBeforeGatewayOpen
    // (adapted: serenity has no command route table; the handler is the
    // EventHandler registered on the ClientBuilder and the intents select the
    // events it receives).
    #[test]
    fn discord_handlers_register_before_gateway_open() {
        let intents = gateway_intents();
        assert!(intents.contains(GatewayIntents::GUILD_MESSAGES));
        assert!(intents.contains(GatewayIntents::DIRECT_MESSAGES));
        assert!(intents.contains(GatewayIntents::GUILD_MESSAGE_REACTIONS));
        let _handler = DiscordGatewayHandler;
    }

    // Ported from bugfix_test.go: TestHasPermsFailsClosedWithoutDiscordSession.
    #[tokio::test]
    async fn has_perms_fails_closed_without_discord_session() {
        let _guard = lock_global_state();
        clear_session();
        assert!(!has_perms("123", Permissions::SEND_MESSAGES).await);
    }

    // Ported from bugfix_test.go: TestDataKeysWorksBeforeDiscordUserIsAvailable.
    #[test]
    fn data_keys_works_before_discord_user_is_available() {
        let _guard = lock_global_state();
        let previous = current_discord_user();
        *BOT_USER.write() = None;
        let value = data_keys("bot={{botUsername}}");
        *BOT_USER.write() = previous;
        assert_eq!(value, "bot=");
    }

    // Ported from audit_regression_test.go:
    // TestAuditEmbedColorBeforeDiscordLoginDoesNotPanic.
    #[tokio::test]
    async fn embed_color_before_discord_login_does_not_panic() {
        let _guard = lock_global_state();
        let previous = config::get();
        clear_session();
        for configured in [None, Some("role".to_string())] {
            let mut cfg = Config::default();
            cfg.embed_color = configured;
            config::set(cfg);
            let colour = get_embed_color("123").await;
            assert!(colour <= 0x00FF_FFFF, "invalid fallback embed color");
        }
        config::set((*previous).clone());
    }

    // Ported from audit_regression_test.go:
    // TestAuditSnowflakeRejectsOutOfRangeDates.
    #[test]
    fn snowflake_rejects_out_of_range_dates() {
        for date in ["2014-01-01", "2300-01-01"] {
            assert_eq!(
                discord_timestamp_to_snowflake("2006-01-02", date),
                "",
                "out-of-range date {date} produced an invalid snowflake"
            );
        }
    }

    // Ported from discord_api_test.go: TestDiscordAPIUsesV10Everywhere
    // (adapted: serenity hardcodes the v10 REST base URL internally).
    #[test]
    fn discord_api_uses_v10_everywhere() {
        configure_discord_api();
        assert_eq!(DISCORD_API_VERSION, "10");
    }

    // Ported from audit_round3_test.go:
    // TestCategoryLabelUsesNamedParentOfUnnamedChannel (pure label half).
    #[test]
    fn category_label_uses_named_parent_of_unnamed_channel() {
        let child = ChannelInfo {
            id: "2".to_string(),
            name: String::new(),
            topic: String::new(),
            kind: ChannelType::Text,
            guild_id: "1".to_string(),
            parent_id: "3".to_string(),
        };
        let parent = ChannelInfo {
            id: "3".to_string(),
            name: "Photos".to_string(),
            topic: String::new(),
            kind: ChannelType::Category,
            guild_id: "1".to_string(),
            parent_id: String::new(),
        };
        assert_eq!(category_label_for(Some(&child), Some(&parent)), "Photos");
    }

    // Ported from audit_round3_test.go:
    // TestMessageOutputWorksWhileDiscordSessionIsUnavailable (display half).
    #[tokio::test]
    async fn channel_display_offline_mirrors_go() {
        let _guard = lock_global_state();
        clear_session();
        let cached = ChannelInfo {
            id: "123".to_string(),
            name: "cached".to_string(),
            topic: String::new(),
            kind: ChannelType::Text,
            guild_id: "1".to_string(),
            parent_id: String::new(),
        };
        assert_eq!(get_channel_label("123", Some(&cached)).await, "cached");
        assert_eq!(
            channel_display("123").await,
            ("UNKNOWN".to_string(), "123".to_string())
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditIncompleteEventLogCanUseEmptySession.
    #[tokio::test]
    async fn incomplete_event_log_can_use_empty_session() {
        let _guard = lock_global_state();
        clear_session();
        let message = crate::common::test_support::test_message("300", "2000", "message");
        let fixed = fix_message(message.clone(), false).await;
        assert_eq!(fixed.id, message.id, "changed complete message");
        assert_eq!(fixed.content, message.content, "changed complete message");
    }

    // Ported from audit_regression_test.go:
    // TestAuditDiscordGettersBeforeLoginDoNotPanic.
    #[tokio::test]
    async fn discord_getters_before_login_do_not_panic() {
        let _guard = lock_global_state();
        clear_session();
        assert!(get_channel("123").await.is_err());
        assert!(get_server("456").await.is_err());
    }

    // Ported from audit_regression_test.go:
    // TestAuditReplyEmbedHandlesMissingMessageAuthor (adapted: serenity
    // messages always have an author, so the missing-session path is the
    // equivalent regression).
    #[tokio::test]
    async fn reply_embed_handles_missing_message_author() {
        let _guard = lock_global_state();
        clear_session();
        let message = crate::common::test_support::test_message("300", "2000", "");
        let result = reply_embed(&message, "title", "body").await;
        assert!(matches!(result, Ok(None)), "reply embed failed: {result:?}");
    }

    // Ported from audit_round4_test.go:
    // TestRegisteredChannelsDuringDiscordReconnect (session swap half).
    #[test]
    fn registered_channels_during_discord_reconnect() {
        let _guard = lock_global_state();
        clear_session();
        let http = Arc::new(Http::new("Bot test-token"));
        let cache = Arc::new(Cache::new());
        let barrier = Arc::new(std::sync::Barrier::new(3));

        let swapper = {
            let barrier = Arc::clone(&barrier);
            let http = Arc::clone(&http);
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..1000 {
                    clear_session();
                    install_session(Arc::clone(&http), Arc::clone(&cache));
                }
            })
        };
        let reader = {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..1000 {
                    let cfg = config::get();
                    let _ = cfg.bound_channels_count();
                    let _ = discord_session_available();
                }
            })
        };
        barrier.wait();
        swapper.join().expect("session worker");
        reader.join().expect("reader worker");
        clear_session();
    }
}
