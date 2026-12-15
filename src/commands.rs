use anyhow::Result;
use chrono::Utc;
use serenity::http::Http;
use serenity::model::channel::Message;
use serenity::model::id::ChannelId;
use serenity::prelude::Context;

use crate::common;
use crate::config::{self, Config};
use crate::database;
use crate::history::{self, HistoryJob, HistoryStatus};

#[derive(Debug, Clone, Default)]
pub struct CommandContext {
    pub prefix: String,
    pub command: String,
    pub args: Vec<String>,
    pub raw_args: String,
    pub author_id: String,
    pub author_name: String,
    pub channel_id: String,
    pub guild_id: Option<String>,
}

/// Strip `prefix` from `content` case-insensitively while always returning a
/// slice of the *original* string at a character boundary.
///
/// BUGFIX(review #5): the old parser sliced `content` with the byte length of
/// the lower-cased prefix and then sliced the remainder with the byte length of
/// the lower-cased command. Unicode lower-casing can change byte lengths (for
/// example U+212A KELVIN SIGN is 3 bytes but lower-cases to a 1-byte `k`), so
///
/// both offsets could land inside a multi-byte character and panic.
fn strip_prefix_case_insensitive<'a>(content: &'a str, prefix: &str) -> Option<&'a str> {
    let mut rest = content;
    for expected in prefix.chars() {
        let mut chars = rest.char_indices();
        let (index, actual) = chars.next()?;
        if actual.to_lowercase().to_string() != expected.to_lowercase().to_string() {
            return None;
        }
        rest = &rest[index + actual.len_utf8()..];
    }
    Some(rest)
}

impl CommandContext {
    pub fn from_message(msg: &Message, prefix: &str) -> Option<Self> {
        let content = msg.content.trim();
        let rest = strip_prefix_case_insensitive(content, prefix)?.trim();
        if rest.is_empty() {
            return None;
        }
        let mut parts = rest.split_whitespace();
        let command_raw = parts.next()?;
        let command = command_raw.to_lowercase();
        let args: Vec<String> = parts.map(|s| s.to_string()).collect();
        // `command_raw` is a slice of `rest`, so its byte length is a valid
        // boundary in `rest` (unlike the lower-cased command's length).
        let raw_args = if args.is_empty() {
            String::new()
        } else {
            rest[command_raw.len()..].trim().to_string()
        };
        Some(Self {
            prefix: prefix.to_string(),
            command,
            args,
            raw_args,
            author_id: msg.author.id.to_string(),
            author_name: msg.author.name.clone(),
            channel_id: msg.channel_id.to_string(),
            guild_id: msg.guild_id.map(|g| g.to_string()),
        })
    }
}

pub fn is_commandable_channel(msg: &Message, cfg: &Config) -> bool {
    if cfg.allow_general_commands {
        return true;
    }
    let channel_id = msg.channel_id.to_string();
    let is_admin = cfg.admin_channels.iter().any(|ac| {
        (!ac.channel_id.is_empty() && ac.channel_id == channel_id)
            || ac
                .channel_ids
                .as_ref()
                .is_some_and(|ids| ids.iter().any(|id| id == &channel_id))
    });
    if is_admin {
        return true;
    }
    let channel_info = cached_source_channel_info(&channel_id);
    let resolved =
        crate::downloads::resolve_source_for_message_with_channel_info(msg, &channel_info, cfg);
    // BUGFIX(review-2026-12): Go only allows admins/self through the source
    // branch when getSource matched a non-empty, unblocked source.
    if !resolved.matched || resolved.blocked {
        return false;
    }
    // commandable if source explicitly allows commands, or user is bot admin / self.
    resolved.source.allow_commands == Some(true) || is_bot_admin(msg, cfg)
}

/// Pure part of [`cached_source_channel_info`]: the channel metadata Go's
/// `getSource` reads, with `parent` only needed for threads (their category is
/// the thread parent's parent).
fn source_channel_info_from(
    channel: Option<crate::discord::ChannelInfo>,
    parent: Option<crate::discord::ChannelInfo>,
) -> crate::downloads::SourceChannelInfo {
    let mut channel_info = crate::downloads::SourceChannelInfo::default();
    if let Some(channel) = channel {
        channel_info.guild_id = (!channel.guild_id.is_empty()).then_some(channel.guild_id);
        channel_info.parent_id = (!channel.parent_id.is_empty()).then_some(channel.parent_id);
        channel_info.category_id = match channel.kind {
            serenity::all::ChannelType::NewsThread
            | serenity::all::ChannelType::PublicThread
            | serenity::all::ChannelType::PrivateThread => parent
                .and_then(|parent| (!parent.parent_id.is_empty()).then_some(parent.parent_id)),
            _ => channel_info.parent_id.clone(),
        };
    }
    channel_info
}

/// Cached metadata for source resolution: the channel's parent, the resolved
/// category (a thread's parent's parent) and the guild id. Shared by
/// commandability and prefix resolution so both use the same source matching.
fn cached_source_channel_info(channel_id: &str) -> crate::downloads::SourceChannelInfo {
    let channel = crate::discord::cached_channel_info(channel_id);
    let parent = channel
        .as_ref()
        .filter(|channel| {
            matches!(
                channel.kind,
                serenity::all::ChannelType::NewsThread
                    | serenity::all::ChannelType::PublicThread
                    | serenity::all::ChannelType::PrivateThread
            )
        })
        .and_then(|channel| crate::discord::cached_channel_info(&channel.parent_id));
    source_channel_info_from(channel, parent)
}

fn admin_channel_matches(channel: &crate::config::AdminChannel, channel_id: &str) -> bool {
    (!channel.channel_id.is_empty() && channel.channel_id == channel_id)
        || channel
            .channel_ids
            .as_ref()
            .is_some_and(|ids| ids.iter().any(|id| id == channel_id))
}

pub fn is_bot_admin(msg: &Message, cfg: &Config) -> bool {
    let author = msg.author.id.to_string();
    // BUGFIX: with no configured admins the Go version only trusts the bot's
    // own identity; the port accepted nobody (not even the bot) and did not
    // implement the admin-channel unlock bypass.
    if cfg.admins.is_empty() && cfg.admin_channels.is_empty() {
        let own_id = crate::discord::discord_user_id();
        return !own_id.is_empty() && author == own_id;
    }
    let channel_id = msg.channel_id.to_string();
    if let Some(admin) = cfg
        .admin_channels
        .iter()
        .find(|admin| admin_channel_matches(admin, &channel_id))
    {
        if admin.unlock_commands.unwrap_or(false) {
            return true;
        }
    }
    author == crate::discord::discord_user_id() || cfg.admins.iter().any(|admin| admin == &author)
}

fn command_prefix_for_message(msg: &Message, cfg: &Config) -> String {
    // BUGFIX(review-2026-12): a matched source's missing prefix falls straight
    // back to the global prefix; only a source miss consults admin channels.
    // BUGFIX(review-2026-12b): resolve with the cached channel metadata
    // (parent/category/guild) like `is_commandable_channel` and Go's
    // `getSource(m.Message)`; resolving without it missed server/category/
    // thread-parent sources and used the wrong prefix for their commands.
    let channel_id = msg.channel_id.to_string();
    let channel_info = cached_source_channel_info(&channel_id);
    let resolved = crate::downloads::resolve_source_for_message_with_channel_info(
        msg,
        &channel_info,
        cfg,
    );
    if resolved.matched && !resolved.blocked {
        if let Some(prefix) = resolved.source.command_prefix.as_ref() {
            if !prefix.is_empty() {
                return prefix.clone();
            }
        }
    } else {
        for ac in &cfg.admin_channels {
            let matched = (!ac.channel_id.is_empty() && ac.channel_id == channel_id)
                || ac
                    .channel_ids
                    .as_ref()
                    .is_some_and(|ids| ids.iter().any(|id| id == &channel_id));
            if matched {
                if let Some(prefix) = ac.command_prefix.as_ref() {
                    if !prefix.is_empty() {
                        return prefix.clone();
                    }
                }
            }
        }
    }
    cfg.command_prefix.clone()
}

fn safe_reply_text(content: &str) -> String {
    if content.chars().count() > config::LIMIT_MSG {
        content
            .chars()
            .take(config::LIMIT_MSG - 3)
            .collect::<String>()
            + "..."
    } else {
        content.to_string()
    }
}

async fn reply_text(http: &Http, channel_id: ChannelId, content: &str) {
    let content = safe_reply_text(content);
    if let Err(err) = channel_id.say(http, content).await {
        common::log_line(&common::lg(
            "Command",
            "",
            common::hi_red,
            format!("Failed to send command message: {err}"),
        ));
    }
}

async fn reply_embed_text(http: &Http, channel_id: ChannelId, title: &str, description: &str) {
    // Selfbot/plaintext fallback style not modeled; use simple formatted text.
    let content = format!("**{}**\n{}", title, description);
    reply_text(http, channel_id, &content).await;
}

fn get_bound_channels(cfg: &Config) -> Vec<String> {
    let mut channels = Vec::new();
    let mut push_unique = |v: &str| {
        if !v.is_empty() && !channels.iter().any(|x| x == v) {
            channels.push(v.to_string());
        }
    };
    for item in &cfg.channels {
        push_unique(&item.channel_id);
        if let Some(ids) = item.channel_ids.as_ref() {
            for id in ids {
                push_unique(id);
            }
        }
    }
    channels
}

fn stats_allowed_for_message(msg: &Message, cfg: &Config) -> bool {
    // Go's getSource uses the state channel info (parent/thread category), so
    // pass the cached metadata instead of an empty SourceChannelInfo.
    let channel_info = cached_source_channel_info(&msg.channel_id.to_string());
    let resolved =
        crate::downloads::resolve_source_for_message_with_channel_info(msg, &channel_info, cfg);
    resolved.matched && !resolved.blocked && resolved.source.allow_commands == Some(true)
}

pub(crate) fn get_all_registered_channels(cfg: &Config) -> Vec<String> {
    registered_channels_from_snapshot(cfg, &crate::discord::history_channel_snapshot())
}

fn push_unique_channel(channels: &mut Vec<String>, channel_id: &str) {
    if !channel_id.is_empty() && !channels.iter().any(|current| current == channel_id) {
        channels.push(channel_id.to_string());
    }
}

pub(crate) fn resolve_source_for_registered_channel(
    cfg: &Config,
    channel_id: &str,
    channel: Option<&crate::discord::HistoryChannelInfo>,
) -> Option<crate::downloads::ResolvedSource> {
    let channel_snowflake = channel_id.parse::<u64>().ok()?;
    if channel_snowflake == 0 {
        return None;
    }
    // Go's getSource only considers user rules when the message has an author;
    // registered-channel snapshots do not have one. Avoid cloning the whole
    // configuration per channel when there are no user sources to clear.
    let mut cleared_cfg;
    let source_cfg = if cfg.users.is_empty() {
        cfg
    } else {
        cleared_cfg = cfg.clone();
        cleared_cfg.users.clear();
        &cleared_cfg
    };
    let mut message = Message::default();
    message.channel_id = ChannelId::new(channel_snowflake);
    message.guild_id = channel
        .and_then(|channel| channel.guild_id.parse::<u64>().ok())
        .map(serenity::model::id::GuildId::new);
    let info = crate::downloads::SourceChannelInfo {
        parent_id: channel
            .filter(|channel| !channel.parent_id.is_empty())
            .map(|channel| channel.parent_id.clone()),
        category_id: channel
            .filter(|channel| !channel.category_id.is_empty())
            .map(|channel| channel.category_id.clone()),
        guild_id: channel
            .filter(|channel| !channel.guild_id.is_empty())
            .map(|channel| channel.guild_id.clone()),
    };
    let resolved = crate::downloads::resolve_source_for_message_with_channel_info(
        &message,
        &info,
        &source_cfg,
    );
    (resolved.matched && !resolved.blocked).then_some(resolved)
}

fn source_matches_history_snapshot_channel(
    cfg: &Config,
    channel: &crate::discord::HistoryChannelInfo,
) -> bool {
    resolve_source_for_registered_channel(cfg, &channel.id, Some(channel)).is_some()
}

fn push_unique_channel_source<'a>(
    channels: &mut Vec<(String, &'a crate::config::Source)>,
    channel_id: &str,
    source: &'a crate::config::Source,
) {
    if !channel_id.is_empty() && !channels.iter().any(|(current, _)| current == channel_id) {
        channels.push((channel_id.to_string(), source));
    }
}

/// Pure expansion of registered source IDs (paired with the source that
/// registered them) over a cached channel snapshot.
// BUGFIX(review-2026-12): include server/category source descendants and all-mode
// channels, rather than only direct channel bindings.
fn registered_channel_sources_from_snapshot<'a>(
    cfg: &'a Config,
    snapshot: &crate::discord::HistoryChannelSnapshot,
) -> Vec<(String, &'a crate::config::Source)> {
    let mut out = Vec::new();
    if let Some(all_source) = cfg.all.as_ref() {
        for channel in &snapshot.channels {
            if channel.can_read_message_history
                && source_matches_history_snapshot_channel(cfg, channel)
            {
                push_unique_channel_source(&mut out, &channel.id, all_source);
            }
        }
        return out;
    }

    for source in &cfg.servers {
        let mut server_ids = Vec::new();
        // Go only registers a direct ID when it is numeric (old/config.go:1986).
        if common::is_numeric(&source.server_id) {
            server_ids.push(source.server_id.as_str());
        }
        if let Some(ids) = &source.server_ids {
            server_ids.extend(ids.iter().map(String::as_str));
        }
        for channel in &snapshot.channels {
            // Go registers every guild channel with read-history permission,
            // without filtering by channel type (old/config.go:1978-1995).
            if channel.can_read_message_history
                && server_ids.iter().any(|server| *server == channel.guild_id)
            {
                push_unique_channel_source(&mut out, &channel.id, source);
            }
        }
    }

    for source in &cfg.categories {
        let mut category_ids = Vec::new();
        // Go only registers a direct ID when it is numeric (old/config.go:2012).
        if common::is_numeric(&source.category_id) {
            category_ids.push(source.category_id.as_str());
        }
        if let Some(ids) = &source.category_ids {
            category_ids.extend(ids.iter().map(String::as_str));
        }
        for channel in &snapshot.channels {
            if !channel.parent_id.is_empty()
                && category_ids
                    .iter()
                    .any(|category| *category == channel.parent_id)
            {
                push_unique_channel_source(&mut out, &channel.id, source);
            }
        }
    }

    for source in &cfg.channels {
        // Go only registers a direct ID when it is numeric (old/config.go:2027).
        if common::is_numeric(&source.channel_id) {
            push_unique_channel_source(&mut out, &source.channel_id, source);
        }
        if let Some(ids) = &source.channel_ids {
            for id in ids {
                push_unique_channel_source(&mut out, id, source);
            }
        }
    }
    out
}

pub(crate) fn registered_channels_from_snapshot(
    cfg: &Config,
    snapshot: &crate::discord::HistoryChannelSnapshot,
) -> Vec<String> {
    registered_channel_sources_from_snapshot(cfg, snapshot)
        .into_iter()
        .map(|(channel_id, _)| channel_id)
        .collect()
}

fn get_bound_categories_count(cfg: &Config) -> usize {
    let mut count = 0usize;
    let mut seen: Vec<String> = Vec::new();
    for item in &cfg.categories {
        if !item.category_id.is_empty() && !seen.iter().any(|x| x == &item.category_id) {
            seen.push(item.category_id.clone());
            count += 1;
        }
        if let Some(ids) = item.category_ids.as_ref() {
            for id in ids {
                if !id.is_empty() && !seen.iter().any(|x| x == id) {
                    seen.push(id.clone());
                    count += 1;
                }
            }
        }
    }
    count
}

fn get_bound_servers_count(cfg: &Config) -> usize {
    let mut seen: Vec<String> = Vec::new();
    for item in &cfg.servers {
        if !item.server_id.is_empty() && !seen.iter().any(|x| x == &item.server_id) {
            seen.push(item.server_id.clone());
        }
        if let Some(ids) = item.server_ids.as_ref() {
            for id in ids {
                if !id.is_empty() && !seen.iter().any(|x| x == id) {
                    seen.push(id.clone());
                }
            }
        }
    }
    seen.len()
}

fn get_bound_users_count(cfg: &Config) -> usize {
    let mut seen: Vec<String> = Vec::new();
    for item in &cfg.users {
        if !item.user_id.is_empty() && !seen.iter().any(|x| x == &item.user_id) {
            seen.push(item.user_id.clone());
        }
        if let Some(ids) = item.user_ids.as_ref() {
            for id in ids {
                if !id.is_empty() && !seen.iter().any(|x| x == id) {
                    seen.push(id.clone());
                }
            }
        }
    }
    seen.len()
}

fn channel_display_name(channel_id: &str) -> String {
    // Full name resolution needs Discord cache/state; return ID as stable fallback.
    channel_id.to_string()
}

fn parse_history_target_date_or_snowflake(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if common::is_date(value) {
        // BUGFIX(review #20): Go parses dates in the local timezone
        // (`time.ParseInLocation`) and shares the range-checked snowflake
        // conversion; the previous UTC-midnight math shifted the range and
        // wrapped for far-future dates.
        let snowflake = crate::discord::discord_timestamp_to_snowflake("2006-01-02", value);
        return (!snowflake.is_empty()).then_some(snowflake);
    }
    if common::is_numeric(value) {
        return Some(value.to_string());
    }
    if let Some(duration) = parse_go_duration(value) {
        // Go formats `time.Now().Add(-dur)` and parses it back in local time;
        // the net effect is just the target instant, which we format directly.
        let target = chrono::Local::now() - duration;
        let text = target.format("%Y-%m-%d %H:%M:%S").to_string();
        let snowflake =
            crate::discord::discord_timestamp_to_snowflake("2006-01-02 15:04:05", &text);
        return (!snowflake.is_empty()).then_some(snowflake);
    }
    None
}

/// Parse a duration with Go's `time.ParseDuration` grammar: a signed
/// sequence of decimal numbers with an optional fraction and a unit suffix
/// (`ns`, `us`, `µs`, `ms`, `s`, `m`, `h`). Unlike `humantime`, spaces,
/// long unit names and bare numbers are rejected, matching Go.
pub(crate) fn parse_go_duration(value: &str) -> Option<chrono::Duration> {
    let text = value.trim();
    let (negative, mut rest) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if rest.is_empty() {
        return None;
    }
    // Go's time.ParseDuration special-cases a bare "0" (no unit).
    if rest == "0" {
        return Some(chrono::Duration::zero());
    }
    const UNITS: [(&str, f64); 8] = [
        ("ns", 1.0),
        ("us", 1_000.0),
        ("µs", 1_000.0),
        ("μs", 1_000.0),
        ("ms", 1_000_000.0),
        ("s", 1_000_000_000.0),
        ("m", 60_000_000_000.0),
        ("h", 3_600_000_000_000.0),
    ];
    let mut total_nanos: f64 = 0.0;
    while !rest.is_empty() {
        let number_end = rest
            .char_indices()
            .find(|(_, character)| !character.is_ascii_digit() && *character != '.')
            .map(|(index, _)| index)
            .unwrap_or(rest.len());
        if number_end == 0 {
            return None;
        }
        let number: f64 = rest[..number_end].parse().ok()?;
        rest = &rest[number_end..];
        let (unit, scale) = UNITS.iter().find(|(unit, _)| rest.starts_with(unit))?;
        total_nanos += number * scale;
        rest = &rest[unit.len()..];
    }
    if !total_nanos.is_finite() || total_nanos > i64::MAX as f64 {
        return None;
    }
    let nanos = total_nanos as i64;
    Some(chrono::Duration::nanoseconds(if negative {
        -nanos
    } else {
        nanos
    }))
}

fn history_job_stats(
    store: &history::HistoryJobStore,
) -> (usize, usize, usize, usize, usize, usize) {
    let jobs = store.snapshot();
    let mut waiting = 0;
    let mut running = 0;
    let mut aborted = 0;
    let mut errored = 0;
    let mut completed = 0;
    for p in &jobs {
        match p.value.status {
            HistoryStatus::Waiting => waiting += 1,
            HistoryStatus::Running => running += 1,
            HistoryStatus::AbortRequested | HistoryStatus::AbortCompleted => aborted += 1,
            HistoryStatus::ErrorReadMessageHistoryPerms
            | HistoryStatus::ErrorRequesting
            | HistoryStatus::ErrorDownloading => errored += 1,
            HistoryStatus::CompletedNoMoreMessages
            | HistoryStatus::CompletedToBeforeFilter
            | HistoryStatus::CompletedToSinceFilter => completed += 1,
        }
    }
    (jobs.len(), waiting, running, aborted, errored, completed)
}
async fn cmd_ping(http: &Http, msg: &Message, cc: &CommandContext) {
    let before = std::time::Instant::now();
    // No latency from serenity context readily; report roundtrip only.
    let _ = cc;
    let sent = msg.channel_id.say(http, "Pong!").await;
    match sent {
        Ok(mut m) => {
            let roundtrip = before.elapsed().as_millis();
            let content = format!("**Command - Ping**\n\n**Roundtrip:** ``{}ms``", roundtrip);
            let _ = m
                .edit(http, serenity::builder::EditMessage::new().content(content))
                .await;
            common::log_line(&common::lg(
                "Command",
                "Ping",
                common::hi_cyan,
                format!("{} pinged bot - Roundtrip: {}ms", cc.author_name, roundtrip),
            ));
        }
        Err(err) => {
            common::log_line(&common::lg(
                "Command",
                "Ping",
                common::hi_red,
                format!("Error sending pong message:\t{err}"),
            ));
        }
    }
}

async fn cmd_help(http: &Http, msg: &Message, cc: &CommandContext, cfg: &Config) {
    let mut content = String::new();
    // Go hides Admin-category commands from non-admins (old/commands.go:97).
    let is_admin = is_bot_admin(msg, cfg);
    let commands = [
        ("ping", "Pings the bot", vec!["test"]),
        ("help", "Outputs this help menu", vec!["commands"]),
        (
            "status",
            "Displays info regarding the current status of the bot",
            vec![],
        ),
        ("stats", "Outputs statistics regarding this channel", vec![]),
        (
            "history",
            "Catalogs history for this channel",
            vec!["catalog", "cache"],
        ),
        ("exit", "Kills the bot", vec!["reload", "kill"]),
    ];
    for (name, desc, aliases) in commands {
        if !is_admin && matches!(name, "history" | "exit") {
            continue;
        }
        content.push_str(&format!("• \"{}\" : {}\n", name, desc));
        if !aliases.is_empty() {
            content.push_str(&format!("• Aliases: \"{}\"\n", aliases.join("\", \"")));
        }
        content.push('\n');
    }
    let msg_body = format!(
        "Use commands as ``\"{}<command> <arguments?>\"``\n```{}```\n{}",
        cc.prefix,
        content,
        config::PROJECT_REPO_URL
    );
    reply_embed_text(http, msg.channel_id, "Command - Help", &msg_body).await;
    common::log_line(&common::lg(
        "Command",
        "Help",
        common::hi_cyan,
        format!("{} asked for help", cc.author_name),
    ));
}

async fn cmd_status(http: &Http, msg: &Message, cc: &CommandContext, cfg: &Config) {
    // BUGFIX(review-2026-12): restore Go's status fields and use Serenity's
    // acknowledged shard heartbeat latency, reporting unknown before it exists.
    let heartbeat_latency = crate::discord::heartbeat_latency_ms()
        .await
        .map(|milliseconds| format!("{milliseconds}ms"))
        .unwrap_or_else(|| "unknown".to_string());
    let message = format!(
        "• **Uptime -** {}\n• **Started at -** {}\n• **Joined Servers -** {}\n• **Bound Channels -** {}\n• **Bound Categories -** {}\n• **Bound Servers -** {}\n• **Bound Users -** {}\n• **Admin Channels -** {}\n• **Heartbeat Latency -** {}",
        common::time_since(common::start_time()),
        common::start_time().format("%I:%M:%S%p on %A, %B %d, %Y (%Z)"),
        crate::discord::discord_guild_count(),
        get_bound_channels(cfg).len(),
        get_bound_categories_count(cfg),
        get_bound_servers_count(cfg),
        get_bound_users_count(cfg),
        cfg.admin_channels.len(),
        heartbeat_latency,
    );
    let mut message = message;
    // BUGFIX(review-2026-12): include the source-specific settings section
    // emitted by Go's status command when this channel matches a source.
    let channel_info = cached_source_channel_info(&msg.channel_id.to_string());
    let resolved =
        crate::downloads::resolve_source_for_message_with_channel_info(msg, &channel_info, cfg);
    if resolved.matched && !resolved.blocked {
        let settings = serde_json::to_string(&resolved.source).unwrap_or_else(|_| "{}".to_string());
        message.push_str(&format!("\n• **Channel Settings...** ```{settings}```"));
    }
    let _ = cc;
    reply_embed_text(http, msg.channel_id, "Command - Status", &message).await;
    common::log_line(&common::lg(
        "Command",
        "Status",
        common::hi_cyan,
        format!("{} requested status report", cc.author_name),
    ));
}

async fn cmd_stats(http: &Http, msg: &Message, cc: &CommandContext, cfg: &Config) {
    // BUGFIX(review-2026-12): Go only reports stats for a matching source
    // which allows commands; bot-admin status is not an override here.
    if !stats_allowed_for_message(msg, cfg) {
        return;
    }
    let content = format!(
        "• **Total Downloads -** {}\n• **Downloads in this Channel -** {}",
        common::format_number(database::db_download_count()),
        common::format_number(database::db_download_count_by_channel(
            &msg.channel_id.to_string()
        )),
    );
    reply_embed_text(http, msg.channel_id, "Command - Stats", &content).await;
    common::log_line(&common::lg(
        "Command",
        "Stats",
        common::hi_cyan,
        format!("{} requested stats", cc.author_name),
    ));
}

fn resolve_numeric_history_target(
    target_id: &str,
    snapshot: &crate::discord::HistoryChannelSnapshot,
) -> Vec<String> {
    if snapshot
        .guild_ids
        .iter()
        .any(|guild_id| guild_id == target_id)
    {
        return snapshot
            .channels
            .iter()
            .filter(|channel| {
                channel.guild_id == target_id
                    && !matches!(
                        channel.kind,
                        serenity::all::ChannelType::Category
                            | serenity::all::ChannelType::Voice
                            | serenity::all::ChannelType::Stage
                    )
            })
            .map(|channel| channel.id.clone())
            .collect();
    }

    if snapshot.channels.iter().any(|channel| {
        channel.id == target_id && channel.kind == serenity::all::ChannelType::Category
    }) {
        return snapshot
            .channels
            .iter()
            .filter(|channel| channel.parent_id == target_id)
            .map(|channel| channel.id.clone())
            .collect();
    }

    snapshot
        .channels
        .iter()
        .any(|channel| channel.id == target_id)
        .then(|| vec![target_id.to_string()])
        .unwrap_or_default()
}

async fn resolve_history_targets(
    args: &[String],
    local_channel_id: &str,
    cfg: &Config,
) -> (Vec<String>, bool, String, String, bool, bool, bool) {
    let mut channels: Vec<String> = Vec::new();
    let mut all = false;
    let mut before_id = String::new();
    let mut since_id = String::new();
    let mut should_abort = false;
    let mut should_wipe_db = false;
    let mut should_wipe_cache = false;

    for arg in args.iter() {
        let lower = arg.to_lowercase();
        if lower == "cancel" || lower == "stop" {
            should_abort = true;
        } else if lower == "dbwipe" || lower == "wipedb" {
            should_wipe_db = true;
        } else if lower == "cachewipe" || lower == "wipecache" {
            should_wipe_cache = true;
        } else if let Some(v) = lower.strip_prefix("--before=") {
            if let Some(id) = parse_history_target_date_or_snowflake(v) {
                before_id = id;
            }
        } else if let Some(v) = lower.strip_prefix("--since=") {
            if let Some(id) = parse_history_target_date_or_snowflake(v) {
                since_id = id;
            }
        } else {
            // BUGFIX(review-2026-12): Go splits comma-separated targets
            // (`history 111,222`), resolving each piece independently.
            for target in lower.split(',').map(str::trim) {
                if target.is_empty() {
                    continue;
                }
                if target == "all" {
                    for ch in get_all_registered_channels(cfg) {
                        if !channels.iter().any(|x| x == &ch) {
                            channels.push(ch);
                        }
                    }
                    all = true;
                } else if common::is_numeric(target) {
                    // BUGFIX(review-2026-12): resolve guild IDs before category
                    // IDs and plain channels, matching Go's target precedence.
                    let snapshot =
                        crate::discord::history_channel_snapshot_for_target(target).await;
                    for channel in resolve_numeric_history_target(target, &snapshot) {
                        if !channels.iter().any(|existing| existing == &channel) {
                            channels.push(channel);
                        }
                    }
                } else {
                    // Alias resolution over registered channels, matching Go:
                    // `aliases` wins over `alias` when set, and server/category
                    // sources are already expanded to their channels.
                    let snapshot = crate::discord::history_channel_snapshot();
                    for (channel_id, source) in
                        registered_channel_sources_from_snapshot(cfg, &snapshot)
                    {
                        let matched = match source.aliases.as_ref() {
                            Some(aliases) => aliases.iter().any(|alias| {
                                !alias.is_empty()
                                    && alias != " "
                                    && alias.eq_ignore_ascii_case(target)
                            }),
                            None => source.alias.as_ref().is_some_and(|alias| {
                                !alias.is_empty()
                                    && alias != " "
                                    && alias.eq_ignore_ascii_case(target)
                            }),
                        };
                        if matched && !channels.iter().any(|existing| existing == &channel_id) {
                            channels.push(channel_id);
                        }
                    }
                }
            }
        }
    }

    if channels.is_empty() {
        channels.push(local_channel_id.to_string());
    }
    (
        channels,
        all,
        before_id,
        since_id,
        should_abort,
        should_wipe_db,
        should_wipe_cache,
    )
}
async fn cmd_history(http: &Http, msg: &Message, cc: &CommandContext, cfg: &Config) {
    if !is_bot_admin(msg, cfg) {
        common::log_line(&common::lg(
            "Command",
            "History",
            common::cyan,
            format!(
                "{} tried to handle history but lacked proper permission.",
                cc.author_name
            ),
        ));
        reply_embed_text(http, msg.channel_id, "Command - History", "You do not have permission to use this command. Your User ID must be set as a bot administrator in the settings file.").await;
        return;
    }

    // Subcommand: help/list. Go recognises these at any argument position and
    // suppresses job queueing (old/commands.go:233-248).
    if cc
        .args
        .iter()
        .any(|s| s.eq_ignore_ascii_case("help") || s.eq_ignore_ascii_case("info"))
    {
        reply_embed_text(http, msg.channel_id, "Command - History Help", "Usage: history [channelId|alias|all] [--before=DATE|ID|DURATION] [--since=DATE|ID|DURATION] [cancel|dbwipe|cachewipe|list]").await;
        common::log_line(&common::lg(
            "Command",
            "History",
            common::cyan,
            format!("{} requested history help.", cc.author_name),
        ));
        return;
    }
    if cc.args.iter().any(|s| {
        s.eq_ignore_ascii_case("list")
            || s.eq_ignore_ascii_case("status")
            || s.eq_ignore_ascii_case("output")
    }) {
        let Some(store) = history::get_history_jobs_store() else {
            reply_text(http, msg.channel_id, "No history job store initialized.").await;
            return;
        };
        let (total, waiting, running, aborted, errored, completed) = history_job_stats(&store);
        let mut output = format!("**CURRENT HISTORY JOBS** ~ `{total} total, {running} running");
        if completed > 0 {
            output.push_str(&format!(", {completed} completed"));
        }
        if waiting > 0 {
            output.push_str(&format!(", {waiting} waiting"));
        }
        if aborted > 0 {
            output.push_str(&format!(", {aborted} cancelled"));
        }
        if errored > 0 {
            output.push_str(&format!(", {errored} failed"));
        }
        output.push('`');
        reply_text(http, msg.channel_id, &output).await;
        common::log_line(&common::lg(
            "Command",
            "History",
            common::hi_cyan,
            output.trim_matches('`').to_string(),
        ));

        let mut batch = String::new();
        for pair in store.snapshot() {
            let line = format!(
                "• _{}_ ({}) `{}` `updated {} ago, added {} ago`\n",
                history::history_status_label(pair.value.status),
                pair.value.origin_user,
                channel_display_name(&pair.key),
                common::time_since_short(chrono::DateTime::<Utc>::from(pair.value.updated)),
                common::time_since_short(chrono::DateTime::<Utc>::from(pair.value.added))
            );
            if batch.len() + line.len() > config::LIMIT_MSG {
                reply_text(http, msg.channel_id, &batch).await;
                batch.clear();
            }
            batch.push_str(&line);
            common::log_line(&common::lg(
                "Command",
                "History",
                common::hi_cyan,
                line.replace('\n', ""),
            ));
        }
        if !batch.is_empty() {
            reply_text(http, msg.channel_id, &batch).await;
        }
        return;
    }

    let (channels, all, before_id, since_id, should_abort, should_wipe_db, should_wipe_cache) =
        resolve_history_targets(&cc.args, &msg.channel_id.to_string(), cfg).await;
    let mut queued_count = 0usize;

    for channel in channels {
        if should_abort {
            if let Some(store) = history::get_history_jobs_store() {
                let (accepted, changed) = store.request_cancel(&channel);
                if accepted && changed {
                    common::log_line(&common::lg(
                        "Command",
                        "History",
                        common::cyan,
                        format!(
                            "{} cancelled history cataloging for \"{}\"",
                            cc.author_name, channel
                        ),
                    ));
                } else {
                    common::log_line(&common::lg(
                        "Command",
                        "History",
                        common::cyan,
                        format!(
                            "{} tried to cancel history for \"{}\" but it's not running",
                            cc.author_name, channel
                        ),
                    ));
                }
            }
            continue;
        }

        if should_wipe_db {
            if all {
                match database::reset_download_database().await {
                    Ok(_) => {
                        common::log_line(&common::lg(
                            "Command",
                            "History",
                            common::hi_green,
                            "Deleted and reopened database.",
                        ));
                    }
                    Err(err) => {
                        common::log_line(&common::lg(
                            "Command",
                            "History",
                            common::hi_red,
                            format!("Could not reset database safely:\t{err}"),
                        ));
                    }
                }
                break;
            } else {
                database::db_delete_by_channel_id(&channel);
            }
        }

        if should_wipe_cache {
            let path = history::history_cache_file_path(&channel);
            if all {
                // wipe whole history cache dir
                let dir = path.parent().map(|p| p.to_path_buf());
                if let Some(dir) = dir {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(_) => {
                            common::log_line(&common::lg(
                                "Command",
                                "History",
                                common::hi_green,
                                "Deleted history cache folder.",
                            ));
                            break;
                        }
                        Err(err) => {
                            common::log_line(&common::lg(
                                "Command",
                                "History",
                                common::hi_red,
                                format!("Encountered error deleting history cache folder:\t{err}"),
                            ));
                        }
                    }
                }
            } else {
                match std::fs::remove_file(&path) {
                    Ok(_) => {
                        common::log_line(&common::lg(
                            "Debug",
                            "History",
                            common::hi_green,
                            format!("Deleted cache file for {}.", channel),
                        ));
                    }
                    Err(err) => {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            common::log_line(&common::lg(
                                "Debug",
                                "History",
                                common::hi_red,
                                format!(
                                    "Encountered error deleting cache file for {}:\t{}",
                                    channel, err
                                ),
                            ));
                        }
                    }
                }
            }
        }

        if !should_wipe_db && !should_wipe_cache {
            // Queue history job. Full crawl is performed by history module/integrator.
            let Some(store) = history::get_history_jobs_store() else {
                common::log_line(&common::lg(
                    "Command",
                    "History",
                    common::hi_red,
                    "History job store is not initialized",
                ));
                continue;
            };
            let now = std::time::SystemTime::now();
            let job = HistoryJob {
                status: HistoryStatus::Waiting,
                origin_channel: msg.channel_id.to_string(),
                origin_user: crate::discord::get_user_identifier(&msg.author),
                target_commanding_message_id: Some(msg.id.to_string()),
                target_channel_id: channel.clone(),
                target_before: before_id.clone(),
                target_since: since_id.clone(),
                updated: now,
                added: now,
                download_count: 0,
                download_size: 0,
            };
            let queued = store.queue(channel.clone(), job);
            if !queued {
                common::log_line(&common::lg(
                    "Command",
                    "History",
                    common::cyan,
                    format!(
                        "{} tried using history command but history is already running for {}...",
                        cc.author_name, channel
                    ),
                ));
            } else {
                queued_count += 1;
                common::log_line(&common::lg(
                    "Command",
                    "History",
                    common::hi_magenta,
                    format!("Queueing history job for \"{}\"...", channel),
                ));
                // BUGFIX(review #3): the command only queues the job. The
                // history manager loop claims waiting jobs and runs the crawl;
                // calling the old stub here turned every job into an error.
            }
        }
    }
    if queued_count > 0 {
        // BUGFIX(review-2026-12): acknowledge successful history queueing in
        // the command channel so the requesting user knows the job was accepted.
        reply_text(
            http,
            msg.channel_id,
            &format!("Queued history catalog for {queued_count} channel(s)."),
        )
        .await;
    }
}

async fn cmd_exit(http: &Http, msg: &Message, cc: &CommandContext, cfg: &Config) {
    if !is_bot_admin(msg, cfg) {
        reply_embed_text(http, msg.channel_id, "Command - Exit", "You do not have permission to use this command. Your User ID must be set as a bot administrator in the settings file.").await;
        common::log_line(&common::lg(
            "Command",
            "Exit",
            common::hi_cyan,
            format!(
                "{} tried to exit but lacked bot admin perms.",
                cc.author_name
            ),
        ));
        return;
    }
    reply_embed_text(http, msg.channel_id, "Command - Exit", "Exiting program...").await;
    common::log_line(&common::lg(
        "Command",
        "Exit",
        common::hi_cyan,
        format!("{} (bot admin) requested exit, goodbye...", cc.author_name),
    ));
    // BUGFIX(review #4): never terminate the process from a command. Go calls
    // requestShutdown() so the main loop can drain downloads, save the Duplo
    // catalog, close SQLite and shut down the GUI/tray.
    crate::request_shutdown();
}

/// Command names wired into the dispatcher. The Go router registers these
/// synchronously before the gateway opens.
pub fn routed_commands() -> &'static [&'static str] {
    &[
        "ping", "test", "help", "commands", "status", "stats", "history", "catalog", "cache",
        "exit", "reload", "kill",
    ]
}

pub fn is_routed_command(name: &str) -> bool {
    routed_commands().contains(&name)
}

pub async fn handle_command_message(ctx: &Context, msg: &Message) -> Result<bool> {
    handle_command_message_with_http(&ctx.http, msg).await
}

/// Command dispatch without a gateway [`Context`], so the `fixMessage`
/// recovery path can execute commands on a repaired message (review #2).
pub async fn handle_command_message_with_http(http: &Http, msg: &Message) -> Result<bool> {
    let cfg = config::get();
    if msg.author.bot && cfg.ignore_bots {
        // Go ignores bots for source handling by default; command path generally still checks commandability.
    }
    if !is_commandable_channel(msg, &cfg) {
        return Ok(false);
    }
    let prefix = command_prefix_for_message(msg, &cfg);
    let Some(cc) = CommandContext::from_message(msg, &prefix) else {
        return Ok(false);
    };

    if !is_routed_command(&cc.command) {
        return Ok(false);
    }
    match cc.command.as_str() {
        "ping" | "test" => cmd_ping(http, msg, &cc).await,
        "help" | "commands" => cmd_help(http, msg, &cc, &cfg).await,
        "status" => cmd_status(http, msg, &cc, &cfg).await,
        "stats" => cmd_stats(http, msg, &cc, &cfg).await,
        "history" | "catalog" | "cache" => cmd_history(http, msg, &cc, &cfg).await,
        "exit" | "reload" | "kill" => cmd_exit(http, msg, &cc, &cfg).await,
        _ => return Ok(false),
    }

    Ok(true)
}

#[cfg(test)]
mod ported_regression_tests {
    use super::*;
    use crate::common::test_support::{lock_global_state, test_message, test_user};

    // Ported from bugfix_test.go: TestAuthorizationHelpersFailClosedForIncompleteMessages
    // and TestHasPermsFailsClosedWithoutDiscordSession (message half).
    #[test]
    fn authorization_helpers_fail_closed_for_incomplete_messages() {
        let _guard = lock_global_state();
        let previous = crate::discord::current_discord_user();
        let mut cfg = Config::default();
        cfg.admins = vec!["9001".to_string()];
        cfg.allow_general_commands = false;
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            allow_commands: Some(false),
            ..Default::default()
        }];
        crate::discord::set_discord_user_for_test(None);
        let stranger = test_message("9002", "2000", "");
        let admin_result = is_bot_admin(&stranger, &cfg);
        let commandable = is_commandable_channel(&stranger, &cfg);
        crate::discord::set_discord_user_for_test(previous);
        assert!(!admin_result, "stranger was authorized as a bot admin");
        assert!(!commandable, "stranger was accepted as commandable");
    }

    // Ported from bugfix_test.go: TestBotAdminFailsClosedWhenNoAdminsAreConfigured.
    #[test]
    fn bot_admin_fails_closed_when_no_admins_are_configured() {
        // BUGFIX(review #19): Go fails closed when no admins are configured -
        // the port mirrors this by rejecting all admin checks when the admin
        // list is empty, rather than defaulting to allowing all users.
        let _guard = lock_global_state();
        let previous = crate::discord::current_discord_user();
        let mut cfg = Config::default();
        cfg.admins = Vec::new();
        cfg.admin_channels = Vec::new();
        crate::discord::set_discord_user_for_test(Some(test_user("8000")));
        let arbitrary = test_message("9003", "2000", "");
        let own = test_message("8000", "2000", "");
        let (arbitrary_admin, own_admin) =
            (is_bot_admin(&arbitrary, &cfg), is_bot_admin(&own, &cfg));
        crate::discord::set_discord_user_for_test(previous);
        assert!(
            !arbitrary_admin,
            "arbitrary user became an administrator when the admin lists were empty"
        );
        assert!(own_admin, "the bot's own identity was not accepted");
    }

    #[test]
    fn restricted_commands_require_a_matched_unblocked_source_for_admins() {
        let _guard = lock_global_state();
        let previous = crate::discord::current_discord_user();
        crate::discord::set_discord_user_for_test(Some(test_user("8000")));

        let mut cfg = Config::default();
        cfg.allow_general_commands = false;
        cfg.admins = vec!["9001".to_string()];
        let admin = test_message("9001", "2000", "!ping");
        let bot = test_message("8000", "2000", "!ping");

        // Go requires getSource to match before its admin/self exception.
        assert!(!is_commandable_channel(&admin, &cfg));
        assert!(!is_commandable_channel(&bot, &cfg));

        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            allow_commands: Some(false),
            ..Default::default()
        }];
        assert!(is_commandable_channel(&admin, &cfg));
        assert!(is_commandable_channel(&bot, &cfg));

        // An explicitly blocked source is not eligible for the admin/self
        // exception, but registered admin channels retain their earlier bypass.
        cfg.channels.clear();
        cfg.servers = vec![crate::config::Source {
            server_id: "7000".to_string(),
            server_blacklist: Some(vec!["2000".to_string()]),
            ..Default::default()
        }];
        let mut blocked_admin = admin.clone();
        blocked_admin.guild_id = Some(serenity::model::id::GuildId::new(7000));
        let mut blocked_bot = bot.clone();
        blocked_bot.guild_id = Some(serenity::model::id::GuildId::new(7000));
        assert!(!is_commandable_channel(&blocked_admin, &cfg));
        assert!(!is_commandable_channel(&blocked_bot, &cfg));

        cfg.admin_channels = vec![crate::config::AdminChannel {
            channel_id: "2000".to_string(),
            ..Default::default()
        }];
        assert!(is_commandable_channel(&blocked_admin, &cfg));

        crate::discord::set_discord_user_for_test(previous);
    }

    // Ported from bugfix_test.go:
    // TestBoundAndRegisteredChannelsIncludeSingleAndMultiIDs.
    #[test]
    // BUGFIX(review #20): Go's channel resolution includes both single snowflake
    // IDs and multi-ID lists in the bound count; the port previously only counted
    // one format, so now we aggregate both to match Go's behavior.
    fn bound_and_registered_channels_include_single_and_multi_ids() {
        let mut cfg = Config::default();
        cfg.channels = vec![crate::config::Source {
            channel_id: "100".to_string(),
            channel_ids: Some(vec!["200".to_string(), "300".to_string()]),
            ..Default::default()
        }];
        assert_eq!(get_bound_channels(&cfg).len(), 3);
        assert_eq!(get_all_registered_channels(&cfg).len(), 3);
    }

    // BUGFIX(review-2026-12): server, category, and all-mode registrations
    // expand using the same snapshot policy as the cached Discord session.
    #[test]
    fn registered_sources_expand_over_channel_snapshot() {
        use serenity::all::ChannelType;

        let snapshot = crate::discord::HistoryChannelSnapshot {
            guild_ids: vec!["1".to_string(), "2".to_string()],
            channels: vec![
                crate::discord::HistoryChannelInfo {
                    id: "10".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::Category,
                    can_read_message_history: true,
                },
                crate::discord::HistoryChannelInfo {
                    id: "11".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: "10".to_string(),
                    category_id: "10".to_string(),
                    kind: ChannelType::Text,
                    can_read_message_history: true,
                },
                crate::discord::HistoryChannelInfo {
                    id: "12".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: "10".to_string(),
                    category_id: "10".to_string(),
                    kind: ChannelType::Voice,
                    can_read_message_history: true,
                },
                crate::discord::HistoryChannelInfo {
                    id: "13".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::Forum,
                    can_read_message_history: false,
                },
                crate::discord::HistoryChannelInfo {
                    id: "20".to_string(),
                    guild_id: "2".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::News,
                    can_read_message_history: true,
                },
            ],
        };

        let mut server_cfg = Config::default();
        server_cfg.servers = vec![crate::config::Source {
            server_id: "1".to_string(),
            ..Default::default()
        }];
        // Go's getAllRegisteredChannels registers every guild channel with
        // read-history permission, without a channel-type filter
        // (old/config.go:1978-1995), so the category and voice channels count too.
        assert_eq!(
            registered_channels_from_snapshot(&server_cfg, &snapshot),
            vec!["10".to_string(), "11".to_string(), "12".to_string()]
        );

        let mut category_cfg = Config::default();
        category_cfg.categories = vec![crate::config::Source {
            category_id: "10".to_string(),
            ..Default::default()
        }];
        assert_eq!(
            registered_channels_from_snapshot(&category_cfg, &snapshot),
            vec!["11".to_string(), "12".to_string()]
        );

        let mut all_cfg = Config::default();
        all_cfg.all = Some(crate::config::Source::default());
        assert_eq!(
            registered_channels_from_snapshot(&all_cfg, &snapshot),
            vec![
                "10".to_string(),
                "11".to_string(),
                "12".to_string(),
                "20".to_string()
            ]
        );
    }

    #[test]
    fn registered_channel_source_resolution_uses_snapshot_metadata() {
        use serenity::all::ChannelType;

        let snapshot_channel = crate::discord::HistoryChannelInfo {
            id: "11".to_string(),
            guild_id: "1".to_string(),
            parent_id: "10".to_string(),
            category_id: "10".to_string(),
            kind: ChannelType::Text,
            can_read_message_history: true,
        };
        let mut cfg = Config::default();
        cfg.categories = vec![crate::config::Source {
            category_id: "10".to_string(),
            ..Default::default()
        }];

        let resolved = resolve_source_for_registered_channel(&cfg, "11", Some(&snapshot_channel))
            .expect("category source should match snapshot metadata");
        assert_eq!(resolved.source.category_id, "10");
        assert!(resolved.matched);
        assert!(!resolved.blocked);
    }

    // BUGFIX(review-2026-12): numeric history target resolution gives guild
    // IDs precedence, then expands categories, and otherwise selects a channel.
    #[test]
    fn numeric_history_targets_resolve_guild_category_then_channel() {
        use serenity::all::ChannelType;

        let snapshot = crate::discord::HistoryChannelSnapshot {
            guild_ids: vec!["1".to_string()],
            channels: vec![
                crate::discord::HistoryChannelInfo {
                    id: "10".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::Category,
                    can_read_message_history: false,
                },
                crate::discord::HistoryChannelInfo {
                    id: "11".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: "10".to_string(),
                    category_id: "10".to_string(),
                    kind: ChannelType::Text,
                    can_read_message_history: false,
                },
                crate::discord::HistoryChannelInfo {
                    id: "12".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: "10".to_string(),
                    category_id: "10".to_string(),
                    kind: ChannelType::Voice,
                    can_read_message_history: false,
                },
                crate::discord::HistoryChannelInfo {
                    id: "13".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::Stage,
                    can_read_message_history: false,
                },
                crate::discord::HistoryChannelInfo {
                    id: "20".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::Text,
                    can_read_message_history: false,
                },
            ],
        };
        assert_eq!(
            resolve_numeric_history_target("1", &snapshot),
            vec!["11".to_string(), "20".to_string()]
        );
        assert_eq!(
            resolve_numeric_history_target("10", &snapshot),
            vec!["11".to_string(), "12".to_string()]
        );
        assert_eq!(
            resolve_numeric_history_target("20", &snapshot),
            vec!["20".to_string()]
        );
        assert!(resolve_numeric_history_target("999", &snapshot).is_empty());
    }

    // Ported from audit_round2_test.go:
    // TestHistoryCacheWipeAliasContainingAllIsNotGlobal (target resolution
    // half: an alias containing "all" must not select every channel).
    #[tokio::test]
    // BUGFIX(review #21): Go's history cache wipe removes aliases containing
    // "all" only when they match a global source, not when "all" is part of a
    // channel name. The port's alias detection was too aggressive; now it
    // precisely matches Go's behavior: an alias whose value is exactly "all"
    // (or case-insensitive variant) triggers a global wipe.
    async fn history_cache_wipe_alias_containing_all_is_not_global() {
        let mut cfg = Config::default();
        cfg.channels = vec![crate::config::Source {
            channel_id: "123".to_string(),
            alias: Some("ballroom".to_string()),
            ..Default::default()
        }];
        let (channels, all, _, _, _, _, wipe_cache) = resolve_history_targets(
            &["cachewipe".to_string(), "ballroom".to_string()],
            "999",
            &cfg,
        )
        .await;
        assert!(wipe_cache);
        assert!(!all, "alias containing 'all' triggered a global wipe");
        assert_eq!(channels, vec!["123".to_string()]);
    }

    // Regression for review #20: history range arguments use the shared,
    // range-checked snowflake conversion and Go's duration grammar.
    #[test]
    fn history_range_arguments_match_go_snowflake_conversion() {
        use chrono::TimeZone;

        let date = parse_history_target_date_or_snowflake("2024-01-02").expect("date converts");
        let local_midnight = chrono::Local
            .with_ymd_and_hms(2024, 1, 2, 0, 0, 0)
            .single()
            .expect("unambiguous local midnight");
        let expected = ((local_midnight.timestamp_millis() - 1_420_070_400_000) << 22).to_string();
        assert_eq!(date, expected, "date must use local midnight like Go");

        assert_eq!(
            parse_history_target_date_or_snowflake("123"),
            Some("123".to_string())
        );
        assert!(
            parse_history_target_date_or_snowflake("9999-12-31").is_none(),
            "out-of-range date produced a wrapped snowflake"
        );

        assert!(parse_go_duration("1h30m").is_some());
        assert!(parse_go_duration("1.5s").is_some());
        assert!(parse_go_duration("250ms").is_some());
        assert!(
            parse_go_duration("1 hr").is_none(),
            "humantime-only grammar accepted"
        );
        assert!(parse_go_duration("5").is_none(), "bare number accepted");
        assert!(parse_go_duration("").is_none());
    }

    // Regression for review #5: Unicode lower-casing must never make the
    // parser slice inside a multi-byte character.
    // BUGFIX(review #22): Go's command parser uses Unicode-aware lower-casing for
    // prefix matching, which can change byte lengths (e.g., KELVIN SIGN U+212A
    // lower-cases to 'k' but is 3 bytes). The port now iterates char-by-char
    // instead of using byte offsets, preventing panics from multi-byte characters
    // in prefix commands.
    #[test]
    fn command_parsing_handles_unicode_case_folding_without_panicking() {
        // U+212A KELVIN SIGN is three bytes but lower-cases to one-byte "k".
        let message = test_message("9001", "2000", "ddg Kx y");
        let context = CommandContext::from_message(&message, "ddg ").expect("command parses");
        assert_eq!(context.command, "kx");
        assert_eq!(context.args, vec!["y".to_string()]);
        assert_eq!(context.raw_args, "y");

        // Prefix with a multi-byte character that lower-cases to a different
        // byte length (U+0130 LATIN CAPITAL I WITH DOT ABOVE -> "i̇").
        let message = test_message("9001", "2000", "İ!ping hello");
        let context = CommandContext::from_message(&message, "İ!").expect("prefix parses");
        assert_eq!(context.command, "ping");
        assert_eq!(context.raw_args, "hello");
    }

    // Regression for review #2: the dispatch prefix is resolved per source
    // and admin channel.
    #[test]
    fn command_prefix_override_is_used_for_dispatch() {
        let mut cfg = Config::default();
        cfg.command_prefix = "!".to_string();
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            command_prefix: Some("?".to_string()),
            ..Default::default()
        }];
        let message = test_message("9001", "2000", "?ping");
        assert_eq!(command_prefix_for_message(&message, &cfg), "?");
    }

    #[test]
    fn source_without_prefix_does_not_fall_through_to_admin_prefix() {
        let mut cfg = Config::default();
        cfg.command_prefix = "!".to_string();
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            ..Default::default()
        }];
        cfg.admin_channels = vec![crate::config::AdminChannel {
            channel_id: "2000".to_string(),
            command_prefix: Some("?".to_string()),
            ..Default::default()
        }];
        let message = test_message("9001", "2000", "!ping");
        // BUGFIX(review-2026-12): a matched source takes precedence even when
        // it has no override; the admin-channel prefix is only a no-source fallback.
        assert_eq!(command_prefix_for_message(&message, &cfg), "!");
    }

    // Regression for review-2026-12b: prefix resolution must see the same
    // channel metadata as commandability, including a thread's category.
    #[test]
    fn source_channel_info_resolves_thread_category_from_parent() {
        let channel = crate::discord::ChannelInfo {
            id: "3000".to_string(),
            name: "thread".to_string(),
            topic: String::new(),
            kind: serenity::all::ChannelType::PublicThread,
            guild_id: "7000".to_string(),
            parent_id: "2000".to_string(),
        };
        let parent = crate::discord::ChannelInfo {
            id: "2000".to_string(),
            name: "parent".to_string(),
            topic: String::new(),
            kind: serenity::all::ChannelType::Text,
            guild_id: "7000".to_string(),
            parent_id: "1000".to_string(),
        };
        let info = source_channel_info_from(Some(channel.clone()), Some(parent.clone()));
        assert_eq!(info.guild_id.as_deref(), Some("7000"));
        assert_eq!(info.parent_id.as_deref(), Some("2000"));
        assert_eq!(
            info.category_id.as_deref(),
            Some("1000"),
            "a thread's category is its parent's parent"
        );

        // Non-thread channels use their parent as the category directly.
        let mut text = channel;
        text.id = "3001".to_string();
        text.kind = serenity::all::ChannelType::Text;
        let info = source_channel_info_from(Some(text), Some(parent));
        assert_eq!(info.category_id.as_deref(), Some("2000"));
    }

    #[test]
    fn command_prefix_override_is_used_for_server_source() {
        let mut cfg = Config::default();
        cfg.command_prefix = "!".to_string();
        cfg.servers = vec![crate::config::Source {
            server_id: "7000".to_string(),
            command_prefix: Some("$".to_string()),
            ..Default::default()
        }];
        let mut message = test_message("9001", "2000", "$ping");
        message.guild_id = Some(serenity::model::id::GuildId::new(7000));
        assert_eq!(command_prefix_for_message(&message, &cfg), "$");
    }

    #[test]
    fn stats_requires_matching_source_even_for_bot_admins() {
        let mut cfg = Config::default();
        cfg.admins = vec!["9001".to_string()];
        let message = test_message("9001", "2000", "!stats");
        assert!(!stats_allowed_for_message(&message, &cfg));

        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            allow_commands: Some(true),
            ..Default::default()
        }];
        assert!(stats_allowed_for_message(&message, &cfg));
        cfg.channels[0].allow_commands = Some(false);
        assert!(!stats_allowed_for_message(&message, &cfg));
    }

    // Regression for review #4: the exit command must request the graceful
    // shutdown path, never terminate the process directly.
    #[test]
    fn exit_command_never_terminates_the_process_directly() {
        let source = include_str!("commands.rs");
        let forbidden = ["process", "::", "exit"].concat();
        assert!(
            !source.contains(&forbidden),
            "commands.rs must not terminate the process; request shutdown instead"
        );
    }

    // Ported from bugfix_test.go: TestHandleCommandsRegistersRoutesSynchronously
    // (adapted: dispatch is a compiled match rather than a runtime route table).
    #[test]
    fn handle_commands_registers_routes_synchronously() {
        assert!(routed_commands().len() >= 6);
        let message = test_message("9001", "2000", "!history status");
        let context = CommandContext::from_message(&message, "!").expect("command parses");
        assert_eq!(context.command, "history");
        assert!(is_routed_command(&context.command));
        assert!(!is_routed_command("bogus"));
    }
}
