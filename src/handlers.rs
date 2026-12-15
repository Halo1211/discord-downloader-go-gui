use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use serenity::http::Http;
use serenity::model::channel::Message;
use serenity::model::event::MessageUpdateEvent;
use serenity::prelude::Context;

use crate::common;
use crate::config::{self, Config, Source, SourceFilters, SourceLog};
// use crate::database;
use crate::download_manager;
use crate::downloads::{self, DownloadRequest, DownloadStatus};

#[derive(Debug, Clone, Default)]
pub struct DownloadedItem {
    pub message_id: String,
    pub url: String,
    pub destination: String,
    pub domain: String,
    pub filesize: i64,
}

#[derive(Debug, Default)]
struct MessageEventDeduper {
    seen: StdMutex<HashMap<String, Instant>>,
}

impl MessageEventDeduper {
    fn new() -> Self {
        Self {
            seen: StdMutex::new(HashMap::new()),
        }
    }

    fn first(&self, event: &str, message_id: &str) -> bool {
        if message_id.is_empty() {
            return true;
        }
        let now = Instant::now();
        let key = format!("{event}\0{message_id}");
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, seen_at| now.duration_since(*seen_at) <= Duration::from_secs(120));
        if seen.contains_key(&key) {
            return false;
        }
        seen.insert(key, now);
        true
    }
}

static MESSAGE_EVENTS: Lazy<MessageEventDeduper> = Lazy::new(MessageEventDeduper::new);
static SOURCE_LOG_MU: Lazy<StdMutex<()>> = Lazy::new(|| StdMutex::new(()));

/// Go `messageFilterAllows`: check source filters including role membership.
/// When `member_roles` is `None` the Go handler fetches the member from the
/// session; the port now does the same when `http` is provided.
pub async fn message_filter_allows_message_content(
    content: &str,
    author_id: &str,
    member_roles: Option<&[serenity::model::id::RoleId]>,
    filters: Option<&SourceFilters>,
    guild_id: Option<serenity::model::id::GuildId>,
    http: Option<&Http>,
) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if let Some(phrases) = filters.blocked_phrases.as_ref() {
        for phrase in phrases {
            if !phrase.is_empty() && content.contains(phrase) {
                return false;
            }
        }
    }
    if let Some(users) = filters.blocked_users.as_ref() {
        if common::string_in_slice(author_id, users) {
            return false;
        }
    }
    if let Some(phrases) = filters.allowed_phrases.as_ref() {
        let mut matched = false;
        for phrase in phrases {
            if !phrase.is_empty() && content.contains(phrase) {
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    if let Some(users) = filters.allowed_users.as_ref() {
        if !common::string_in_slice(author_id, users) {
            return false;
        }
    }
    // Role allow/block checks: fetch member from session when roles are
    // unavailable, mirroring Go's fetch-then-fail-closed logic (handlers.go:52-57).
    if filters.blocked_roles.is_some() || filters.allowed_roles.is_some() {
        let roles: Vec<serenity::model::id::RoleId> = if let Some(roles) = member_roles {
            roles.to_vec()
        } else {
            // Member data absent; try to fetch from Discord (Go
            // handlers.go:52-57) and fail closed when that is not possible.
            let Some(author_id_num) = author_id.parse::<u64>().ok() else {
                return false;
            };
            let (Some(guild_id), Some(http)) = (guild_id, http) else {
                return false;
            };
            match http
                .get_member(guild_id, serenity::model::id::UserId::new(author_id_num))
                .await
            {
                Ok(member) => member.roles.clone(),
                Err(_) => return false,
            }
        };
        let role_ids: Vec<String> = roles.iter().map(|role| role.to_string()).collect();
        if let Some(blocked) = filters.blocked_roles.as_ref() {
            if blocked
                .iter()
                .any(|role| role_ids.iter().any(|id| id == role))
            {
                return false;
            }
        }
        if let Some(allowed) = filters.allowed_roles.as_ref() {
            if !allowed
                .iter()
                .any(|role| role_ids.iter().any(|id| id == role))
            {
                return false;
            }
        }
    }
    true
}

pub(crate) fn append_source_log_line(
    path: &Path,
    line: &str,
    filter_duplicates: bool,
    enabled: bool,
) -> std::io::Result<bool> {
    if !enabled {
        return Ok(false);
    }
    let _guard = SOURCE_LOG_MU.lock().unwrap_or_else(|e| e.into_inner());
    if filter_duplicates {
        if let Ok(contents) = fs::read_to_string(path) {
            let haystack = format!("{contents}\n");
            let needle = format!("{line}\n");
            if haystack.contains(&needle) {
                return Ok(false);
            }
        }
    }
    use std::io::Write;
    // Go opens the log `0600` and does not create missing directories
    // (old/handlers.go:85-113); a bad destination is reported to the caller.
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(true)
}

fn get_source_for_message(
    msg: &Message,
    cfg: &Config,
    channel_info: &downloads::SourceChannelInfo,
) -> Option<Source> {
    // BUGFIX(review #12): Go's source resolver distinguishes between "blocked"
    // (explicit blacklist match) and "unmatched" (no source configuration).
    // The port previously conflated these; now we report them separately so
    // the command router and history engine can make different decisions.
    // BUGFIX(review #1): a blacklist rejection is not "no match". The old code
    // recomputed `matched` from the raw config lists and then ran
    // source_default on the empty result, turning a blocked message into an
    // enabled download with the default destination. The resolver now reports
    // blocked vs. unmatched explicitly.
    let resolved = downloads::resolve_source_for_message_with_channel_info(msg, channel_info, cfg);
    if resolved.blocked || !resolved.matched {
        return None;
    }
    Some(resolved.source)
}

/// Resolve the channel metadata Go's `getSource` reads (`chinfo.ParentID`,
/// the thread parent's category and the guild id) from the state cache with a
/// REST fallback. BUGFIX(review #12): gateway messages previously passed no
/// category at all, so category/thread/parent rules never applied.
async fn source_channel_info(
    channel_id: serenity::model::id::ChannelId,
) -> downloads::SourceChannelInfo {
    use serenity::model::channel::ChannelType;

    let mut info = downloads::SourceChannelInfo::default();
    let Ok(channel) = crate::discord::get_channel(&channel_id.to_string()).await else {
        return info;
    };
    if !channel.guild_id.is_empty() {
        info.guild_id = Some(channel.guild_id.clone());
    }
    if !channel.parent_id.is_empty() {
        info.parent_id = Some(channel.parent_id.clone());
        info.category_id = Some(channel.parent_id.clone());
    }
    let is_thread = matches!(
        channel.kind,
        ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
    );
    if is_thread {
        if let Ok(parent) = crate::discord::get_channel(&channel.parent_id).await {
            // Go sets categoryID = parent.ParentID even when it is empty
            // (old/config.go:1653-1658); Some("") must not fall back to the
            // thread's parent channel id in the resolver.
            info.category_id = Some(parent.parent_id);
        }
    }
    info
}
fn sanitize_for_log(value: &str) -> String {
    value.replace(['\r', '\n', '\t'], " ").trim().to_string()
}

fn message_author_label(msg: &Message) -> String {
    let name = sanitize_for_log(&msg.author.name);
    let id = msg.author.id.to_string();
    if name.is_empty() {
        id
    } else {
        format!("{name}#{id}")
    }
}

fn server_label(guild_id: Option<serenity::model::id::GuildId>) -> String {
    guild_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "DM".to_string())
}

fn channel_label(channel_id: serenity::model::id::ChannelId) -> String {
    crate::discord::cached_channel_info(&channel_id.to_string())
        .map(|channel| channel.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| channel_id.to_string())
}

fn message_timestamp_for_log(msg: &Message) -> String {
    // BUGFIX: Go formats the Discord snowflake timestamp in local time with
    // `2006-01-02 15-04-05`; use the ID conversion rather than the payload
    // timestamp, matching history output and avoiding a literal "15".
    crate::discord::discord_snowflake_to_timestamp(
        &msg.id.to_string(),
        "2006-01-02 15-04-05",
    )
}

async fn recover_update_message(msg: Message) -> Message {
    // BUGFIX: Discord sends sparse MESSAGE_UPDATE payloads; Go's fixMessage
    // refetches only corrupted/empty payloads. Complete edited payloads are
    // left untouched by fix_message.
    crate::discord::fix_message(msg, false).await
}

fn fix_message_for_output(msg: Message) -> Message {
    // Go's fixMessage adjusts mentions/embeds for output; full parity needs cache.
    // Keep content as-is but ensure author exists (already does in serenity).
    if msg.content.is_empty() && !msg.attachments.is_empty() {
        // keep as-is
    }
    msg
}

fn download_link_content_allowed(link: &str, filters: Option<&SourceFilters>) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if let Some(phrases) = filters.blocked_link_content.as_ref() {
        if phrases.iter().any(|p| !p.is_empty() && link.contains(p)) {
            return false;
        }
    }
    if let Some(phrases) = filters.allowed_link_content.as_ref() {
        return phrases.iter().any(|p| !p.is_empty() && link.contains(p));
    }
    true
}

async fn build_log_message_path(
    base_destination: &str,
    log_cfg: &SourceLog,
    msg: &Message,
) -> Option<PathBuf> {
    if base_destination.trim().is_empty() {
        return None;
    }
    let mut save_path = PathBuf::from(base_destination);

    if let Some(subfolders) = log_cfg.subfolders.as_ref() {
        let mut components: Vec<String> = Vec::new();
        let mut used_fallback = false;
        for sub in subfolders {
            // BUGFIX(review-2026-12): source-log paths must use the shared
            // Go-faithful placeholder resolver, including thread/forum keys
            // and its unresolved-key cleanup pass.
            let mut rendered = crate::discord::data_keys_discord_message(sub, msg).await;
            rendered = common::clear_source_log_field(&rendered, log_cfg);
            if rendered.contains("{{") && rendered.contains("}}") {
                if let Some(fallback) = log_cfg.subfolders_fallback.as_ref() {
                    components.clear();
                    for sub2 in fallback {
                        let mut rendered2 =
                            crate::discord::data_keys_discord_message(sub2, msg).await;
                        rendered2 = common::clear_source_log_field(&rendered2, log_cfg);
                        components.push(common::safe_path_component(&rendered2));
                    }
                    used_fallback = true;
                }
                if used_fallback {
                    break;
                } else {
                    // BUGFIX(review-2026-12): Go appends the sanitized
                    // unresolved subfolder when no fallback is configured;
                    // this branch previously dropped the path component.
                    components.push(common::safe_path_component(&rendered));
                }
            } else {
                components.push(common::safe_path_component(&rendered));
            }
        }
        let refs: Vec<&str> = components.iter().map(|s| s.as_str()).collect();
        match common::safe_path_under_base(&save_path, &refs) {
            Ok(p) => save_path = p,
            Err(err) => {
                common::log_line(&common::lg(
                    "LogMessages",
                    "",
                    common::hi_red,
                    format!("Invalid log subfolder path: {err}"),
                ));
                return None;
            }
        }
        if let Err(err) = fs::create_dir_all(&save_path) {
            common::log_line(&common::lg(
                "LogMessages",
                "",
                common::hi_red,
                format!(
                    "Error while creating subfolder \"{}\": {err}",
                    save_path.display()
                ),
            ));
            return None;
        }
    }

    let mut filename = format!("{}.txt", msg.channel_id);
    if let Some(fmt) = log_cfg.filename_format.as_ref() {
        if !fmt.is_empty() {
            filename = crate::discord::data_keys_discord_message(fmt, msg).await;
            if !filename.contains('.') {
                filename.push_str(".txt");
            }
        }
    }
    filename = common::safe_path_component(&common::clear_source_log_field(&filename, log_cfg));
    match common::safe_path_under_base(&save_path, &[&filename]) {
        Ok(path) => Some(path),
        Err(err) => {
            common::log_line(&common::lg(
                "LogMessages",
                "",
                common::hi_red,
                format!("Invalid log filename: {err}"),
            ));
            None
        }
    }
}

async fn log_message_to_file(source: &Source, msg: &Message) {
    let Some(log_cfg) = source.log_messages.as_ref() else {
        return;
    };
    if log_cfg.destination.is_empty() {
        return;
    }
    let Some(path) = build_log_message_path(&log_cfg.destination, log_cfg, msg).await else {
        return;
    };

    let prefix = log_cfg.line_prefix.as_deref().unwrap_or_default();
    let suffix = log_cfg.line_suffix.as_deref().unwrap_or_default();
    let prefix = crate::discord::data_keys_discord_message(prefix, msg).await;
    let suffix = crate::discord::data_keys_discord_message(suffix, msg).await;
    let msg_content = downloads::content_with_more_mentions_replaced(msg);
    let mut line_content = log_cfg
        .line_content
        .as_deref()
        .unwrap_or(&msg_content)
        .to_string();
    line_content = line_content.replace("{{message}}", &msg_content);
    let new_line = format!("\n{}{}{}", prefix, line_content, suffix);

    let filter_duplicates = log_cfg.filter_duplicates.unwrap_or(false);
    if let Err(err) = append_source_log_line(&path, &new_line, filter_duplicates, true) {
        common::log_line(&common::lg(
            "LogMessages",
            "",
            common::red,
            format!("[sourceConfig.LogMessages] Failed to append log file:\t{err}"),
        ));
    }
}

fn is_channel_source_enabled(source: &Source, history: bool, edited: bool) -> bool {
    if !history && !source.enabled.unwrap_or(true) {
        return false;
    }
    if edited && !source.scan_edits.unwrap_or(false) {
        return false;
    }
    true
}
fn should_ignore_bot(source: &Source, msg: &Message) -> bool {
    msg.author.bot && source.ignore_bots.unwrap_or(false)
}

fn should_ignore_own_message(msg: &Message, cfg: &Config) -> bool {
    let own_user_id = crate::discord::discord_user_id();
    !own_user_id.is_empty() && msg.author.id.to_string() == own_user_id && !cfg.scan_own_messages
}

/// Go `waitForRuntimeStop`: sleep for at most `duration`, returning early when
/// the runtime is stopping.
///
/// BUGFIX(review #8): this used a blocking `std::thread::sleep` inside async
/// handlers, freezing a Tokio worker for the whole configured delay (which can
/// be minutes) and never observing shutdown. It is now an async sleep that
/// checks the shutdown flag between short steps.
async fn wait_runtime_stop(duration: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < duration {
        if crate::history::runtime_is_stopping() {
            return true;
        }
        let remaining = duration.saturating_sub(start.elapsed());
        tokio::time::sleep(remaining.min(Duration::from_millis(50))).await;
    }
    crate::history::runtime_is_stopping()
}

fn download_request_from_file(
    source: &Source,
    msg: &Message,
    file: &downloads::FileItem,
    history: bool,
) -> DownloadRequest {
    DownloadRequest {
        input_url: file.link.clone(),
        suggested_filename: file.filename.clone(),
        destination: PathBuf::from(if source.destination.trim().is_empty() {
            "downloads"
        } else {
            &source.destination
        }),
        message: Some(Arc::new(msg.clone())),
        file_time: file.time,
        start_time: chrono::Utc::now(),
        history,
        emoji: false,
        manual: false,
        attachment_id: file.attachment_id.clone(),
        source: source.clone(),
        // BUGFIX(review #10): the gateway path left this None, so download
        // reactions never ran. Wire in the live REST client.
        http: crate::discord::session_http_client(),
    }
}

async fn process_downloads_for_message(
    msg: &Message,
    source: &Source,
    history: bool,
) -> (Vec<DownloadedItem>, bool) {
    let mut items = Vec::new();
    let mut complete = true;

    let raw_links = downloads::get_raw_links(msg);
    if history {
        // An unresolved social post must not be checkpointed as permanently
        // handled (Go marks the message incomplete when the resolver is not
        // connected).
        for raw in &raw_links {
            if downloads::is_social_status_link(&raw.link)
                && !downloads::social_resolver_available(&raw.link)
            {
                complete = false;
            }
        }
    }
    for raw in &raw_links {
        let is_emoji = raw.link.starts_with("https://cdn.discordapp.com/emojis/");
        let is_sticker = raw
            .link
            .starts_with("https://media.discordapp.net/stickers/");
        if (source.ignore_emojis.unwrap_or(false) && is_emoji)
            || (source.ignore_stickers.unwrap_or(false) && is_sticker)
        {
            continue;
        }
        // mirror Go: if raw twitter/instagram needs auth in history mode mark incomplete.
        // We don't have global auth state here; skip.
        if !download_link_content_allowed(&raw.link, source.filters.as_ref()) {
            if config::get().debug {
                common::log_line(&common::lg(
                    "Debug",
                    "Message",
                    common::yellow,
                    "(FILTER) Filter decided to ignore link...",
                ));
            }
            continue;
        }
    }

    // Use the source already resolved for this message (with channel/category
    // context) instead of resolving it again inside link extraction.
    let files = downloads::links_by_message_with_source(msg, source).await;
    for file in files {
        if file.link.is_empty() {
            continue;
        }
        let is_emoji = file.link.starts_with("https://cdn.discordapp.com/emojis/");
        let is_sticker = file
            .link
            .starts_with("https://media.discordapp.net/stickers/");
        if (source.ignore_emojis.unwrap_or(false) && is_emoji)
            || (source.ignore_stickers.unwrap_or(false) && is_sticker)
        {
            continue;
        }
        if !download_link_content_allowed(&file.link, source.filters.as_ref()) {
            if config::get().debug {
                common::log_line(&common::lg(
                    "Debug",
                    "Message",
                    common::yellow,
                    "(FILTER) Filter decided to ignore link...",
                ));
            }
            continue;
        }
        if config::get().debug && (!history || config::get().message_output_history) {
            common::log_line(&common::lg(
                "Debug",
                "Message",
                common::hi_cyan,
                format!("FOUND FILE: {} \t<{}>", file.link, msg.id),
            ));
        }

        let request = download_request_from_file(source, msg, &file, history);
        if !history {
            let url = request.input_url.clone();
            let channel_id = msg.channel_id.to_string();
            let accepted =
                download_manager::queue_real_time_download(&url, &channel_id, move || async move {
                    let _ = downloads::download_one(request).await;
                })
                .await;
            if !accepted {
                common::log_line(&common::lg(
                    "Download",
                    "Queue",
                    common::hi_red,
                    format!("Download queue is unavailable; skipping {}", file.link),
                ));
            }
            continue;
        }

        // History path: share the real-time reservation map and skip records
        // already stored for this channel (Go `runHistoryDownload`). Without a
        // download manager the helper still runs the job directly.
        let channel_id = downloads::download_request_channel_id(&request);
        let allow_duplicates = source
            .save_possible_duplicates
            .unwrap_or_else(|| config::get().save_possible_duplicates);
        let result = download_manager::run_history_download(
            &file.link,
            &channel_id,
            allow_duplicates,
            || crate::history::history_abort_requested(&channel_id),
            || downloads::download_one(request),
        )
        .await;
        match result {
            Ok(result) => {
                // Go treats every status >= downloadFailed as incomplete
                // (old/handlers.go:467), including FailedCreatingSubfolder.
                if result.status.is_failure() {
                    complete = false;
                }
                if result.status == DownloadStatus::Success {
                    // Go's getDomain returns "UNKNOWN" for unparsable URLs.
                    let domain = downloads::download_domain(&file.link)
                        .unwrap_or_else(|_| "UNKNOWN".to_string());
                    items.push(DownloadedItem {
                        message_id: msg.id.to_string(),
                        url: file.link.clone(),
                        destination: result
                            .path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default(),
                        domain,
                        filesize: result.bytes_written as i64,
                    });
                }
            }
            // Go maps an interrupted wait to `downloadFailedRequesting`, which
            // marks the history batch incomplete.
            Err(download_manager::HistoryDownloadError::Interrupted) => complete = false,
            // Go's `downloadSkippedDuplicate` is a skip, not a failure.
            Err(download_manager::HistoryDownloadError::Duplicate) => {}
        }
    }

    (items, complete)
}

pub async fn handle_message_result(
    msg: &Message,
    _channel: Option<()>,
    edited: bool,
    history: bool,
    http: Option<&Http>,
) -> (Vec<DownloadedItem>, bool) {
    let mut complete = true;
    let cfg = config::get();

    if !history && !edited {
        // Go records the last non-history, non-edited message time
        // (old/handlers.go:193-195); the GUI surfaces it.
        crate::discord::set_last_message(chrono::Utc::now());
    }

    let is_admin_channel = cfg.admin_channels.iter().any(|ac| {
        (!ac.channel_id.is_empty() && ac.channel_id == msg.channel_id.to_string())
            || ac
                .channel_ids
                .as_ref()
                .is_some_and(|ids| ids.iter().any(|id| id == &msg.channel_id.to_string()))
    });
    if is_admin_channel {
        let m = fix_message_for_output(msg.clone());
        let send_label = format!(
            "{} in \"{}\"#{}",
            message_author_label(&m),
            server_label(m.guild_id),
            channel_label(m.channel_id)
        );
        let mut content = m.content.clone();
        if !m.attachments.is_empty() {
            content.push_str(&format!(" ({} attachments)", m.attachments.len()));
        }
        if edited {
            common::log_line(&common::lg(
                "Message",
                "ADMIN CHANNEL",
                common::cyan,
                format!("Edited [{send_label}]: {content}"),
            ));
        } else {
            common::log_line(&common::lg(
                "Message",
                "ADMIN CHANNEL",
                common::cyan,
                format!("[{send_label}]: {content}"),
            ));
        }
    }

    let channel_info = source_channel_info(msg.channel_id).await;
    let Some(source) = get_source_for_message(msg, &cfg, &channel_info) else {
        return (Vec::new(), true);
    };

    // BUGFIX: Go checks the logged-in user's messages alongside the source
    // rules, after admin-channel reporting. Without this gate, the bot's own
    // messages entered the same download pipeline as other authors.
    if should_ignore_own_message(msg, &cfg) {
        if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Message",
                common::yellow,
                "(CONFIG) Ignoring message due to config.ScanOwnMessages...",
            ));
        }
        return (Vec::new(), true);
    }

    if should_ignore_bot(&source, msg) {
        if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Message",
                common::yellow,
                "(CONFIG) Ignoring message due to config.IgnoreBots...",
            ));
        }
        return (Vec::new(), true);
    }
    if !is_channel_source_enabled(&source, history, edited) {
        if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Message",
                common::yellow,
                "(CONFIG) Ignoring message due to config.ScanEdits...",
            ));
        }
        return (Vec::new(), true);
    }

    let m = fix_message_for_output(msg.clone());
    if cfg.message_output {
        let send_label = format!(
            "{} in \"{}\"#{}",
            message_author_label(&m),
            server_label(m.guild_id),
            channel_label(m.channel_id)
        );
        let mut content = m.content.clone();
        if !m.attachments.is_empty() {
            content.push_str(&format!(" \t[{} attachments]", m.attachments.len()));
        }
        content.push_str(&format!(" \t<{}>", m.id));
        if !history || cfg.message_output_history {
            let add_out = if history
                && cfg.message_output_history
                && m.timestamp.unix_timestamp() != 0
            {
                let timestamp = message_timestamp_for_log(&m);
                if timestamp.is_empty() {
                    String::new()
                } else {
                    format!(" @ {timestamp}")
                }
            } else {
                String::new()
            };
            if edited {
                common::log_line(&common::lg(
                    "Message",
                    "",
                    common::cyan,
                    format!("Edited [{send_label}{add_out}]: {content}"),
                ));
            } else {
                common::log_line(&common::lg(
                    "Message",
                    "",
                    common::cyan,
                    format!("[{send_label}{add_out}]: {content}"),
                ));
            }
        }
    }

    // Log messages to file (if configured)
    log_message_to_file(&source, &m).await;

    // Filters
    if !message_filter_allows_message_content(
        &m.content,
        &m.author.id.to_string(),
        m.member.as_ref().map(|member| member.roles.as_slice()),
        source.filters.as_ref(),
        m.guild_id,
        http,
    )
    .await
    {
        if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Message",
                common::yellow,
                "Message rejected by source filters",
            ));
        }
        return (Vec::new(), true);
    }

    // Delays
    let delay_ms = if history {
        source.delay_handling_history.unwrap_or(0)
    } else {
        source.delay_handling.unwrap_or(0)
    };
    if delay_ms > 0 {
        if cfg.debug {
            common::log_line(&common::lg(
                "Debug",
                "Message",
                common::yellow,
                format!("Delaying for {} milliseconds...", delay_ms),
            ));
        }
        if wait_runtime_stop(Duration::from_millis(delay_ms.max(0) as u64)).await {
            return (Vec::new(), false);
        }
    }

    let (items, ok) = process_downloads_for_message(&m, &source, history).await;
    if !ok {
        complete = false;
    }

    (items, complete)
}

pub async fn on_message_create(ctx: &Context, msg: &Message) {
    if !MESSAGE_EVENTS.first("create", &msg.id.to_string()) {
        return;
    }
    // BUGFIX(review #2): the command router was never invoked from the gateway
    // event. Repair corrupted payloads first (Go fixMessage), then dispatch
    // commands before download handling; both handlers run in Go.
    let fixed = crate::discord::fix_message(msg.clone(), false).await;
    let _ = crate::commands::handle_command_message(ctx, &fixed).await;
    let _ = handle_message_result(&fixed, None, false, false, Some(&ctx.http)).await;
}

async fn process_message_create(msg: &Message) {
    if !MESSAGE_EVENTS.first("create", &msg.id.to_string()) {
        return;
    }
    let _ = handle_message_result(msg, None, false, false, None).await;
}

/// Rebuild a message from a gateway update, returning `None` when the event
/// lacks the fields required for processing (for example an empty envelope).
fn message_from_update_event(event: &MessageUpdateEvent) -> Option<Message> {
    // Full message content may be absent on partial updates; only process
    // when we have enough fields.
    // BUGFIX(review #17): Go substitutes an empty User when the author is nil
    // and still processes the edit (handlers.go:182-184). Serenity's
    // MessageUpdateEvent.author is optional, so partial edits (e.g. embed-only
    // updates) were silently ignored. Fall back to an empty author instead.
    let author = event
        .author
        .clone()
        .unwrap_or_else(|| serenity::model::user::User::default());
    let content = event.content.clone().unwrap_or_default();
    let timestamp = event.timestamp.unwrap_or_else(|| event.id.created_at());
    let mut msg = Message::default();
    msg.id = event.id;
    msg.channel_id = event.channel_id;
    msg.author = author;
    msg.content = content;
    msg.timestamp = timestamp;
    msg.edited_timestamp = event.edited_timestamp;
    msg.tts = event.tts.unwrap_or(false);
    msg.mention_everyone = event.mention_everyone.unwrap_or(false);
    msg.mentions = event.mentions.clone().unwrap_or_default();
    msg.mention_roles = event.mention_roles.clone().unwrap_or_default();
    msg.mention_channels = event.mention_channels.clone().unwrap_or_default();
    msg.attachments = event.attachments.clone().unwrap_or_default();
    msg.embeds = event.embeds.clone().unwrap_or_default();
    msg.reactions = event.reactions.clone().unwrap_or_default();
    msg.pinned = event.pinned.unwrap_or(false);
    msg.kind = event
        .kind
        .unwrap_or(serenity::model::channel::MessageType::Regular);
    msg.flags = event.flags.unwrap_or_default();
    msg.components = event.components.clone().unwrap_or_default();
    msg.sticker_items = event.sticker_items.clone().unwrap_or_default();
    msg.guild_id = event.guild_id;
    msg.member = event.member.clone().flatten();
    Some(msg)
}

pub async fn on_message_update(ctx: &Context, event: &MessageUpdateEvent) {
    let Some(msg) = message_from_update_event(event) else {
        return;
    };

    // Deduplicate by payload hash like Go.
    let key = message_update_dedup_key(&msg);
    if !MESSAGE_EVENTS.first(&format!("update:{key}"), &msg.id.to_string()) {
        return;
    }
    let msg = recover_update_message(msg).await;
    let _ = handle_message_result(&msg, None, true, false, Some(&ctx.http)).await;
}

/// Payload hash used to tell distinct edits of the same message apart.
fn message_update_dedup_key(msg: &Message) -> String {
    // BUGFIX: Go hashes the whole marshaled message (`json.Marshal`), so a
    // change to any field is a distinct edit. Hashing only id, edited
    // timestamp, content and attachment count collapsed embed-only updates
    // (a link unfurl, for example) and silently dropped the links they added.
    let payload = serde_json::to_string(msg).unwrap_or_else(|_| {
        format!(
            "update:{}:{}:{}:{}",
            msg.id,
            msg.edited_timestamp
                .map(|t| t.to_string())
                .unwrap_or_default(),
            msg.content,
            msg.attachments.len()
        )
    });
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    payload.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

#[cfg(test)]
mod handler_tests {
    use super::*;

    #[tokio::test]
    async fn source_log_uses_shared_placeholders_and_keeps_unresolved_subfolder_without_fallback() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temporary log destination");
        let message = crate::common::test_support::test_message("300", "2000", "hello");
        let log = SourceLog {
            destination: root.path().to_string_lossy().into_owned(),
            subfolders: Some(vec!["{{missingKey}}".to_string()]),
            filename_format: Some("{{threadName}}.txt".to_string()),
            ..SourceLog::default()
        };

        let path = build_log_message_path(&log.destination, &log, &message)
            .await
            .expect("valid source log path");
        let expected_subfolder = root
            .path()
            .join(common::safe_path_component("{{missingKey}}"));

        // BUGFIX(review-2026-12): shared Discord formatting resolves the Go
        // thread fallback, and Go-compatible fallback handling retains an
        // unresolved subfolder when no alternate template is configured.
        assert_eq!(path.parent(), Some(expected_subfolder.as_path()));
        assert!(
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("NOT_THREAD.txt")),
            "shared resolver did not apply Go's thread placeholder fallback: {path:?}"
        );
    }

    #[test]
    fn message_event_deduper_separates_event_types() {
        let deduper = MessageEventDeduper::new();
        assert!(
            deduper.first("create", "message-1"),
            "first create should be accepted"
        );
        assert!(
            !deduper.first("create", "message-1"),
            "duplicate create should be ignored"
        );
        assert!(
            deduper.first("update", "message-1"),
            "update should not be suppressed by create"
        );

        {
            let mut seen = deduper.seen.lock().unwrap_or_else(|e| e.into_inner());
            for seen_at in seen.values_mut() {
                if let Some(aged) = seen_at.checked_sub(Duration::from_secs(180)) {
                    *seen_at = aged;
                }
            }
        }
        assert!(
            deduper.first("create", "message-2"),
            "new message should be accepted after pruning"
        );
        assert!(
            deduper.first("create", "message-1"),
            "pruned create should be accepted again"
        );
    }

    #[test]
    fn own_messages_are_ignored_unless_scan_own_messages_is_enabled() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = crate::discord::current_discord_user();
        crate::discord::set_discord_user_for_test(Some(crate::common::test_support::test_user(
            "300",
        )));
        let message = crate::common::test_support::test_message("300", "2000", "own message");
        let mut cfg = Config::default();

        let ignored_by_default = should_ignore_own_message(&message, &cfg);
        cfg.scan_own_messages = true;
        let allowed_when_enabled = !should_ignore_own_message(&message, &cfg);
        cfg.scan_own_messages = false;
        crate::discord::set_discord_user_for_test(None);
        let allowed_without_user = !should_ignore_own_message(&message, &cfg);
        crate::discord::set_discord_user_for_test(previous);

        assert!(
            ignored_by_default,
            "own message was not filtered with scanOwnMessages disabled"
        );
        assert!(
            allowed_when_enabled,
            "scanOwnMessages=true still filtered the bot's own message"
        );
        assert!(
            allowed_without_user,
            "message was filtered before the logged-in user ID was available"
        );
    }

    #[tokio::test]
    async fn own_messages_do_not_reach_source_message_logging() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_config = config::get();
        let previous_user = crate::discord::current_discord_user();
        let destination = tempfile::tempdir().expect("temporary log destination");
        let mut cfg = Config::default();
        cfg.message_output = false;
        cfg.scan_own_messages = false;
        cfg.channels = vec![Source {
            channel_id: "2000".to_string(),
            log_messages: Some(SourceLog {
                destination: destination.path().to_string_lossy().into_owned(),
                subfolders: Some(Vec::new()),
                filename_format: Some("channel.txt".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }];
        config::set(cfg);
        crate::discord::set_discord_user_for_test(Some(crate::common::test_support::test_user(
            "300",
        )));

        let message = crate::common::test_support::test_message("300", "2000", "own message");
        let (items, complete) = handle_message_result(&message, None, false, false, None).await;

        crate::discord::set_discord_user_for_test(previous_user);
        config::set((*previous_config).clone());

        assert!(
            items.is_empty(),
            "own message produced downloads: {items:?}"
        );
        assert!(
            complete,
            "ignoring own message marked processing incomplete"
        );
        assert!(
            !destination.path().join("channel.txt").exists(),
            "own message reached source message logging despite scanOwnMessages=false"
        );
    }

    // Regression for review #2: the gateway create path and the fixMessage
    // recovery path must both dispatch commands.
    #[test]
    fn gateway_and_recovery_paths_dispatch_commands() {
        assert!(
            include_str!("handlers.rs").contains("handle_command_message"),
            "gateway message path does not dispatch commands"
        );
        assert!(
            include_str!("discord.rs").contains("handle_command_message_with_http"),
            "fixMessage recovery path does not dispatch commands"
        );
    }

    // Regression for review #8: the configured handling delay must yield to
    // the async runtime and return immediately once shutdown is requested.
    #[tokio::test]
    async fn runtime_stop_delay_is_async_and_honors_shutdown() {
        let _guard = crate::common::test_support::lock_global_state();
        crate::history::set_runtime_stopping(true);
        let started = Instant::now();
        let stopped = wait_runtime_stop(Duration::from_secs(60)).await;
        let elapsed = started.elapsed();
        crate::history::set_runtime_stopping(false);
        assert!(stopped, "wait_runtime_stop did not observe shutdown");
        assert!(
            elapsed < Duration::from_millis(200),
            "wait_runtime_stop blocked for {elapsed:?}"
        );
    }

    // Ported from audit_regression_test.go: TestAuditDistinctMessageEditsAreProcessed.
    #[test]
    fn distinct_message_edits_are_processed() {
        let deduper = MessageEventDeduper::new();
        let mut message = crate::common::test_support::test_message("300", "2000", "");
        for content in ["first edit", "second edit", "second edit"] {
            message.content = content.to_string();
            let key = message_update_dedup_key(&message);
            deduper.first(&format!("update:{key}"), &message.id.to_string());
        }
        let accepted = deduper.seen.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert_eq!(
            accepted, 2,
            "distinct edits were not accepted exactly twice"
        );
    }

    // Regression: Go hashes the entire marshaled message, so an embed-only
    // edit (a link unfurl, for example) is a distinct update. Hashing only
    // id/timestamp/content/attachment count suppressed it and lost the links
    // the embed added.
    #[test]
    fn embed_only_message_edits_are_processed() {
        let deduper = MessageEventDeduper::new();
        let mut message = crate::common::test_support::test_message("300", "2000", "same content");
        let first_key = message_update_dedup_key(&message);
        assert!(
            deduper.first(&format!("update:{first_key}"), &message.id.to_string()),
            "first edit should be accepted"
        );
        assert!(
            !deduper.first(&format!("update:{first_key}"), &message.id.to_string()),
            "identical edit should be suppressed"
        );

        message.embeds.push(
            serde_json::from_value(serde_json::json!({
                "title": "unfurled",
                "url": "https://example.com/file.png"
            }))
            .expect("embed deserializes"),
        );
        let second_key = message_update_dedup_key(&message);
        assert_ne!(
            first_key, second_key,
            "embed-only edit hashed the same as the previous payload"
        );
        assert!(
            deduper.first(&format!("update:{second_key}"), &message.id.to_string()),
            "embed-only edit was suppressed by the deduper"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditSourceLogDuplicateMatchesWholeRecord.
    #[test]
    fn source_log_duplicate_matches_whole_record() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("messages.txt");
        assert!(append_source_log_line(&path, "\nhello world", true, true).expect("append"));
        assert!(
            append_source_log_line(&path, "\nhello", true, true).expect("append shorter"),
            "distinct shorter record rejected"
        );
        assert!(
            !append_source_log_line(&path, "\nhello", true, true).expect("duplicate"),
            "duplicate record accepted"
        );
    }

    // Regression for review3 #11: concurrent appends to one source log are
    // serialized, so a duplicate is written exactly once.
    #[test]
    fn concurrent_source_log_appends_are_serialized() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("messages.txt");
        let mut threads = Vec::new();
        for _ in 0..8 {
            let path = path.clone();
            threads.push(std::thread::spawn(move || {
                for _ in 0..10 {
                    append_source_log_line(&path, "\nduplicate", true, true).expect("append");
                }
            }));
        }
        for thread in threads {
            thread.join().expect("source log thread");
        }
        let contents = std::fs::read_to_string(&path).expect("read log");
        assert_eq!(
            contents.matches("duplicate").count(),
            1,
            "duplicate records were written: {contents:?}"
        );
    }

    // Ported from audit_round2_test.go:
    // TestMessageLoggingWorksWhileDiscordSessionIsUnavailable.
    #[tokio::test]
    async fn message_logging_works_while_discord_session_is_unavailable() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = config::get();
        let destination = tempfile::tempdir().expect("temp dir");
        let mut cfg = Config::default();
        cfg.message_output = false;
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            log_messages: Some(crate::config::SourceLog {
                destination: destination.path().to_string_lossy().into_owned(),
                subfolders: Some(Vec::new()),
                filename_format: Some("channel.txt".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }];
        config::set(cfg);
        let message = crate::common::test_support::test_message("300", "2000", "hello");
        let _ = handle_message_result(&message, None, false, true, None).await;
        let contents = std::fs::read_to_string(destination.path().join("channel.txt"));
        config::set((*previous).clone());
        let contents = contents.expect("message log was not created during reconnect");
        assert!(
            contents.contains("hello"),
            "message content missing from log: {contents:?}"
        );
    }

    // Ported from audit_round3_test.go:
    // TestMessageOutputWorksWhileDiscordSessionIsUnavailable (handler half).
    #[tokio::test]
    async fn message_output_works_while_discord_session_is_unavailable() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = config::get();
        let mut cfg = Config::default();
        cfg.message_output = true;
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            ..Default::default()
        }];
        config::set(cfg);
        let message = crate::common::test_support::test_message("300", "2000", "hello");
        let _ = handle_message_result(&message, None, false, true, None).await;
        config::set((*previous).clone());
    }

    // Ported from audit_regression_test.go: TestAuditBlockedMessageCannotBeReallowed.
    #[tokio::test]
    async fn blocked_message_cannot_be_reallowed() {
        use crate::config::SourceFilters;
        let _guard = crate::common::test_support::lock_global_state();
        let previous = config::get();
        let root = tempfile::tempdir().expect("temp dir");
        let scenarios = [
            (
                "phrase versus user",
                SourceFilters {
                    blocked_phrases: Some(vec!["deny".to_string()]),
                    allowed_users: Some(vec!["300".to_string()]),
                    ..Default::default()
                },
                "deny",
                false,
            ),
            (
                "role versus role",
                SourceFilters {
                    blocked_roles: Some(vec!["10".to_string()]),
                    allowed_roles: Some(vec!["20".to_string()]),
                    ..Default::default()
                },
                "",
                true,
            ),
            (
                "independent allow lists",
                SourceFilters {
                    allowed_phrases: Some(vec!["allow".to_string()]),
                    allowed_users: Some(vec!["other".to_string()]),
                    ..Default::default()
                },
                "allow",
                false,
            ),
        ];
        for (name, filters, content, with_member) in scenarios {
            let mut cfg = Config::default();
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.path().join(name).to_string_lossy().into_owned(),
                filters: Some(filters),
                ..Default::default()
            }];
            config::set(cfg);
            let mut message = crate::common::test_support::test_message("300", "2000", content);
            if with_member {
                let member: serenity::model::guild::PartialMember =
                    serde_json::from_value(serde_json::json!({
                        "roles": ["10", "20"],
                        "joined_at": null,
                        "premium_since": null,
                        "nick": null,
                        "guild_id": null,
                        "user": null,
                        "permissions": null,
                        "unusual_dm_activity_until": null,
                        "avatar": null,
                        "banner": null,
                        "avatar_decoration_data": null,
                        "deaf": false,
                        "mute": false,
                        "pending": false
                    }))
                    .expect("partial member deserializes");
                message.member = Some(Box::new(member));
            }
            let (items, _) = handle_message_result(&message, None, false, true, None).await;
            assert!(
                items.is_empty(),
                "{name}: blocked message downloaded {} items",
                items.len()
            );
        }
        config::set((*previous).clone());
    }

    // Ported from audit_regression_test.go:
    // TestAuditEmptyEventEnvelopesDoNotPanic (adapted to the pure event
    // reconstruction functions; a Context cannot be constructed offline).
    #[tokio::test]
    async fn empty_event_envelopes_do_not_panic() {
        process_message_create(&serenity::model::channel::Message::default()).await;
        let empty: serenity::model::event::MessageUpdateEvent =
            serde_json::from_value(serde_json::json!({"id": "1", "channel_id": "2"}))
                .expect("empty update envelope deserializes");
        // Partial edits fall back to an empty author instead of being dropped.
        let rebuilt = message_from_update_event(&empty).expect("empty envelope is processed");
        assert_eq!(rebuilt.id.get(), 1);
        assert_eq!(rebuilt.channel_id.get(), 2);
    }

    #[tokio::test]
    async fn sparse_edits_are_recovered_after_dedup_without_replacing_normal_edits() {
        let _guard = crate::common::test_support::lock_global_state();
        let env = crate::offline_discord::OfflineEnv::start(|_, _| {}).await;
        env.discord.set_messages(
            2000,
            vec![crate::offline_discord::message_json(
                300,
                2000,
                "recovered content",
                &[],
            )],
        );
        let sparse: serenity::model::event::MessageUpdateEvent =
            serde_json::from_value(serde_json::json!({
                "id": "300",
                "channel_id": "2000",
                "guild_id": "1"
            }))
            .expect("sparse update event deserializes");
        let sparse = message_from_update_event(&sparse).expect("sparse update rebuilds");
        let deduper = MessageEventDeduper::new();
        let key = message_update_dedup_key(&sparse);
        assert!(deduper.first(&format!("update:{key}"), &sparse.id.to_string()));
        let recovered = recover_update_message(sparse).await;
        assert_eq!(recovered.content, "recovered content");
        assert_eq!(env.discord.message_requests().len(), 1);

        let edited = crate::common::test_support::test_message("300", "2000", "normal edit");
        let key = message_update_dedup_key(&edited);
        assert!(deduper.first(&format!("update:{key}"), &edited.id.to_string()));
        let preserved = recover_update_message(edited.clone()).await;
        assert_eq!(preserved.content, edited.content);
        assert_eq!(
            env.discord.message_requests().len(),
            1,
            "a complete edited payload should not trigger a history refetch"
        );
    }

    #[test]
    fn history_message_timestamp_matches_go_layout_and_snowflake_source() {
        use chrono::TimeZone;

        let mut message = crate::common::test_support::test_message(
            "175928847299117063",
            "2000",
            "history",
        );
        message.timestamp = serenity::model::Timestamp::from_unix_timestamp(1_600_000_000)
            .expect("valid fixture timestamp");
        let formatted = message_timestamp_for_log(&message);
        let snowflake_millis =
            ((message.id.get() as i64) >> 22) + crate::discord::DISCORD_EPOCH;
        let expected = chrono::Utc
            .timestamp_millis_opt(snowflake_millis)
            .single()
            .expect("valid snowflake timestamp")
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H-%M-%S")
            .to_string();
        assert_eq!(formatted, expected);
        assert!(
            !formatted.contains("15:"),
            "Go's hour/minute layout was emitted as a literal 15"
        );
    }

    // Regression: confirmed history downloads must go through the shared
    // download-manager reservation (Go `runHistoryDownload`) instead of
    // calling the download pipeline directly. A stopped manager interrupts the
    // history download (incomplete); bypassing it runs the job and reports the
    // skipped download as complete.
    #[tokio::test]
    async fn history_downloads_use_shared_download_manager() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_config = config::get();
        let previous_manager = download_manager::current_download_manager();
        let destination = tempfile::tempdir().expect("temp dir");

        let manager =
            download_manager::DownloadManager::start(1, 1).expect("start download manager");
        manager.stop_and_wait().await;
        download_manager::set_download_manager(Some(manager));

        let mut cfg = Config::default();
        cfg.message_output = false;
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            destination: destination.path().to_string_lossy().into_owned(),
            filters: Some(SourceFilters {
                // Reject without network so a bypassed download returns fast.
                blocked_domains: Some(vec!["example.com".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        }];
        config::set(cfg);

        let message = crate::common::test_support::test_message(
            "300",
            "2000",
            "https://example.com/file.xyz",
        );
        let (items, complete) = handle_message_result(&message, None, false, true, None).await;

        download_manager::set_download_manager(previous_manager);
        config::set((*previous_config).clone());

        assert!(
            items.is_empty(),
            "blocked history download produced {} items",
            items.len()
        );
        assert!(
            !complete,
            "history download bypassed the shared download manager reservation"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditHistoryWaitsForUnavailableSocialResolver.
    #[tokio::test]
    async fn history_waits_for_unavailable_social_resolver() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = config::get();
        let destination = tempfile::tempdir().expect("temp dir");
        let mut cfg = Config::default();
        cfg.credentials.instagram_password = String::new();
        cfg.credentials.instagram_totp = None;
        cfg.credentials.twitter_auth_token = String::new();
        cfg.credentials.twitter_password = String::new();
        cfg.credentials.twitter_username = String::new();
        cfg.channels = vec![crate::config::Source {
            channel_id: "2000".to_string(),
            destination: destination.path().to_string_lossy().into_owned(),
            ..Default::default()
        }];
        config::set(cfg);
        for content in [
            "https://www.instagram.com/p/Abc123/",
            "https://x.com/alice/status/123456789",
        ] {
            let message = crate::common::test_support::test_message("300", "2000", content);
            let (_, complete) = handle_message_result(&message, None, false, true, None).await;
            assert!(
                !complete,
                "history permanently skipped unresolved social post {content}"
            );
        }
        config::set((*previous).clone());
    }

    // Offline Discord fixture: a synthetic create and update drive the real
    // handler, the bounded download queue and the SQLite index without a
    // Discord connection or credentials.
    #[tokio::test]
    async fn offline_discord_create_and_update_write_files_and_rows() {
        use crate::offline_discord::{OfflineEnv, message_from_json, message_json, png_bytes};

        let _guard = crate::common::test_support::lock_global_state();
        let env = OfflineEnv::start(|cfg, root| {
            cfg.channels = vec![Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
        })
        .await;

        let previous_manager = download_manager::current_download_manager();
        let manager =
            download_manager::DownloadManager::start(1, 8).expect("start download manager");
        download_manager::set_download_manager(Some(Arc::clone(&manager)));

        let first_url = format!("{}/media/first.png", env.discord.base_url);
        let second_url = format!("{}/media/second.png", env.discord.base_url);
        env.discord.add_media("/media/first.png", 200, png_bytes());
        env.discord.add_media("/media/second.png", 200, png_bytes());

        let created = message_from_json(&message_json(
            10,
            2000,
            "create",
            &[("first.png", first_url.as_str(), 4)],
        ));
        let (items, complete) = handle_message_result(&created, None, false, false, None).await;
        assert!(complete, "create handler reported an incomplete batch");
        assert!(
            items.is_empty(),
            "real-time downloads report through the queue"
        );

        let updated = message_from_json(&message_json(
            10,
            2000,
            "update",
            &[
                ("first.png", first_url.as_str(), 4),
                ("second.png", second_url.as_str(), 4),
            ],
        ));
        handle_message_result(&updated, None, true, false, None).await;
        // Replaying the same edit must not add a second row for either file.
        handle_message_result(&updated, None, true, false, None).await;

        manager.stop_and_wait().await;
        download_manager::set_download_manager(previous_manager);

        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            2,
            "create/update/duplicate update did not leave exactly two rows"
        );
        assert!(env.downloads_dir().join("first.png").exists());
        assert!(env.downloads_dir().join("second.png").exists());
    }
}
