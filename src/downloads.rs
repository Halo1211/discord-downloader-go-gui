//! Discord media discovery and bounded download pipeline.
//!
//! This is the Rust port of the download collection and persistence portions
//! of `downloads.go`. Discord state is supplied as Serenity messages; all
//! output paths are sanitized, network bodies are size-limited, and completed
//! files are promoted from a same-directory temporary file.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Datelike, NaiveDateTime, Utc};
use futures::StreamExt;
use linkify::{LinkFinder, LinkKind};
use parking_lot::Mutex;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use serenity::http::Http;
use serenity::model::channel::{Message, MessageSnapshot, ReactionType};
use serenity::model::id::GuildId;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::common;
use crate::config::{self, Config, Source, SourceFilters, SourceLog};
use crate::database::{self, DownloadItem};

/// The downloader refuses loopback/private hosts (SSRF protection). Tests run
/// against local HTTP servers, so they may opt in explicitly; release builds
/// have no such switch.
#[cfg(test)]
static ALLOW_PRIVATE_TEST_HOSTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn set_allow_private_test_hosts(allow: bool) {
    ALLOW_PRIVATE_TEST_HOSTS.store(allow, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) fn allow_private_test_hosts() -> bool {
    ALLOW_PRIVATE_TEST_HOSTS.load(std::sync::atomic::Ordering::SeqCst)
}

static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static URL_LINK_FINDER: LazyLock<LinkFinder> = LazyLock::new(|| {
    // BUGFIX(review #29b): LinkFinder's URL detection differs from Go's xurls
    // in edge cases (trailing punctuation, certain URL patterns). The finder
    // is configured to find URLs mirroring xurls behavior as closely as possible
    // within the constraints of the LinkFinder crate API.
    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    finder
});
static CUSTOM_EMOJI_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"<(a?):([A-Za-z0-9_]+):([0-9]+)>")
        .expect("static custom emoji regex must compile")
});
/// Unicode general category "Other Punctuation" (Po). xurls' end character
/// class is the IRI set minus Po, so a trailing Po character is not part of a
/// URL even though linkify accepts it.
static UNICODE_OTHER_PUNCTUATION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\p{Po}").expect("static Unicode punctuation regex must compile")
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileItem {
    pub link: String,
    pub filename: String,
    pub attachment_id: String,
    pub time: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DownloadStatus {
    Success,
    Ignored,
    Skipped,
    SkippedDuplicate,
    SkippedDetectedDuplicate,
    SkippedUnpermittedDomain,
    SkippedUnpermittedExtension,
    SkippedUnpermittedFilename,
    SkippedUnpermittedReaction,
    SkippedUnpermittedType,
    Failed,
    FailedInvalidSource,
    FailedInvalidPath,
    FailedCreatingSubfolder,
    FailedRequest,
    FailedResponse,
    FailedHttpCode,
    FailedForbidden,
    FailedNotFound,
    FailedRead,
    FailedWrite,
    FailedDatabase,
    FailedTooLarge,
}

impl DownloadStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Success => "Succeeded",
            Self::Ignored => "Ignored",
            Self::Skipped => "Skipped",
            Self::SkippedDuplicate => "Skipped - Duplicate",
            Self::SkippedDetectedDuplicate => "Skipped - Detected Duplicate",
            Self::SkippedUnpermittedDomain => "Skipped - Unpermitted Domain",
            Self::SkippedUnpermittedExtension => "Skipped - Unpermitted File Extension",
            Self::SkippedUnpermittedFilename => "Skipped - Unpermitted Filename Content",
            Self::SkippedUnpermittedReaction => "Skipped - Unpermitted Message Reaction",
            Self::SkippedUnpermittedType => "Skipped - Unpermitted File Type",
            Self::Failed => "Failed",
            Self::FailedInvalidSource => "Failed - Invalid Source",
            Self::FailedInvalidPath => "Failed - Invalid Path",
            Self::FailedCreatingSubfolder => "Failed - Error Mapping Subfolder(s)",
            Self::FailedRequest => "Failed - Error Requesting",
            Self::FailedResponse => "Failed - Error Downloading Data",
            Self::FailedHttpCode => "Failed - BAD CONNECTION",
            Self::FailedForbidden => "Failed - 403 UNAVAILABLE",
            Self::FailedNotFound => "Failed - 404 NOT FOUND",
            Self::FailedRead => "Failed - Error Reading Data",
            Self::FailedWrite => "Failed - Error Saving File",
            Self::FailedDatabase => "Failed - Error Saving to Database",
            Self::FailedTooLarge => "Failed - File Exceeds Configured Size Limit",
        }
    }

    /// Whether a failed download is worth retrying (Go
    /// `downloadStatusRetryable`): bad HTTP code, request/response/read
    /// errors and file-write errors are transient; 403/404, invalid
    /// source/path, too-large and database errors are permanent.
    fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::FailedHttpCode
                | Self::FailedRequest
                | Self::FailedResponse
                | Self::FailedRead
                | Self::FailedWrite
        )
    }

    /// Go `getDownloadStatusShort`.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Success => "DOWNLOADED",
            Self::Ignored => "IGNORED",
            status if (status as u8) >= (Self::Failed as u8) => "FAILED",
            status if (status as u8) >= (Self::Skipped as u8) => "SKIPPED",
            _ => "UNKNOWN",
        }
    }

    pub(crate) fn is_failure(self) -> bool {
        matches!(
            self,
            Self::Failed
                | Self::FailedInvalidSource
                | Self::FailedInvalidPath
                | Self::FailedCreatingSubfolder
                | Self::FailedRequest
                | Self::FailedResponse
                | Self::FailedHttpCode
                | Self::FailedForbidden
                | Self::FailedNotFound
                | Self::FailedRead
                | Self::FailedWrite
                | Self::FailedDatabase
                | Self::FailedTooLarge
        )
    }
}

#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub status: DownloadStatus,
    pub bytes_written: u64,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
    /// Server-suggested retry delay parsed from `Retry-After` (Go
    /// `downloadHTTPStatusError.retryAfter`); zero when absent.
    pub retry_after: Duration,
    /// Attempts actually performed by the retry loop (0 for failures that
    /// never reached it); used by the "gave up" notice like Go's counter.
    pub attempts: u32,
}

impl DownloadOutcome {
    fn status(status: DownloadStatus) -> Self {
        Self {
            status,
            bytes_written: 0,
            path: None,
            error: None,
            retry_after: Duration::ZERO,
            attempts: 0,
        }
    }

    fn error(status: DownloadStatus, error: impl ToString) -> Self {
        Self {
            status,
            bytes_written: 0,
            path: None,
            error: Some(error.to_string()),
            retry_after: Duration::ZERO,
            attempts: 0,
        }
    }
}

/// A queued download owns the message and source snapshot so configuration
/// reloads cannot change its filters half-way through a transfer.
#[derive(Clone)]
pub struct DownloadRequest {
    pub input_url: String,
    pub suggested_filename: String,
    pub destination: PathBuf,
    pub message: Option<Arc<Message>>,
    pub file_time: DateTime<Utc>,
    /// When this download was requested (Go `downloadRequestStruct.StartTime`),
    /// used by `{{downloadTime}}`/`{{downloadTimeLong}}`.
    pub start_time: DateTime<Utc>,
    pub history: bool,
    pub emoji: bool,
    pub manual: bool,
    pub attachment_id: String,
    pub source: Source,
    pub http: Option<Arc<Http>>,
}

fn message_time(message: &Message) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&message.timestamp.to_string())
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn append_attachment_links(
    links: &mut Vec<FileItem>,
    attachments: &[serenity::model::channel::Attachment],
    time: DateTime<Utc>,
) {
    links.extend(attachments.iter().map(|attachment| FileItem {
        link: attachment.url.clone(),
        filename: attachment.filename.clone(),
        attachment_id: attachment.id.to_string(),
        time,
    }));
}

fn append_embed_links(
    links: &mut Vec<FileItem>,
    embeds: &[serenity::model::channel::Embed],
    time: DateTime<Utc>,
) {
    for embed in embeds {
        if let Some(url) = embed.url.as_ref().filter(|url| !url.is_empty()) {
            links.push(FileItem {
                link: url.clone(),
                filename: String::new(),
                attachment_id: String::new(),
                time,
            });
        }
        if let Some(image) = &embed.image {
            if !image.url.is_empty() {
                links.push(FileItem {
                    link: image.url.clone(),
                    filename: String::new(),
                    attachment_id: String::new(),
                    time,
                });
            }
        }
        if let Some(video) = &embed.video {
            if !video.url.is_empty() {
                links.push(FileItem {
                    link: video.url.clone(),
                    filename: String::new(),
                    attachment_id: String::new(),
                    time,
                });
            }
        }
    }
}

fn append_text_links(links: &mut Vec<FileItem>, text: &str, time: DateTime<Utc>) {
    for link in URL_LINK_FINDER.links(text) {
        let value = trim_url_trailing_punctuation(link.as_str());
        if !value.is_empty() {
            links.push(FileItem {
                link: value.to_string(),
                filename: String::new(),
                attachment_id: String::new(),
                time,
            });
        }
    }
}

/// Trim trailing punctuation the way Go's `xurls.Strict` does: sentence
/// punctuation is dropped, but a closing bracket that balances an opening
/// one inside the URL (Wikipedia-style `..._(disambiguation)`) is kept.
/// Non-ASCII "Other Punctuation" (CJK full stops and commas, ellipsis, ...)
/// is also dropped because xurls' end class excludes it.
/// BUGFIX(review #29b): the previous blanket `trim_end_matches` removed every
/// closing bracket, changing which links were extracted.
fn trim_url_trailing_punctuation(url: &str) -> &str {
    let mut end = url.len();
    while end > 0 {
        let candidate = &url[..end];
        let Some(last) = candidate.chars().last() else {
            break;
        };
        let unbalanced = |open: char, close: char| {
            candidate.chars().filter(|c| *c == close).count()
                > candidate.chars().filter(|c| *c == open).count()
        };
        let drop = match last {
            '.' | ',' | '!' | '?' | ';' | ':' => true,
            ')' => unbalanced('(', ')'),
            ']' => unbalanced('[', ']'),
            '}' => unbalanced('{', '}'),
            // xurls' end class excludes non-ASCII "Other Punctuation" (CJK
            // full stops, full-width commas, ellipsis, ...), while linkify
            // accepts it as a URL character. Paired brackets and quotes have
            // other categories (Pe/Pf/...) and stay, matching xurls.
            last if !last.is_ascii() => {
                let mut buffer = [0u8; 4];
                UNICODE_OTHER_PUNCTUATION.is_match(last.encode_utf8(&mut buffer))
            }
            _ => false,
        };
        if !drop {
            break;
        }
        end -= last.len_utf8();
    }
    &url[..end]
}

fn append_snapshot_links(
    links: &mut Vec<FileItem>,
    snapshot: &MessageSnapshot,
    time: DateTime<Utc>,
) {
    // BUGFIX(review3 #15): Go timestamps forwarded-message links with the
    // receiving message's timestamp, not the snapshot's own timestamp.
    append_attachment_links(links, &snapshot.attachments, time);
    append_embed_links(links, &snapshot.embeds, time);
    append_text_links(links, &snapshot.content, time);
}

/// Collects Discord attachments, embed URLs/images/videos, forwarded-message
/// snapshots, message URLs, custom emoji assets, and sticker images.
pub fn get_raw_links(message: &Message) -> Vec<FileItem> {
    let mut links = Vec::new();
    let time = message_time(message);
    append_attachment_links(&mut links, &message.attachments, time);
    append_embed_links(&mut links, &message.embeds, time);
    for snapshot in &message.message_snapshots {
        append_snapshot_links(&mut links, snapshot, time);
    }
    append_text_links(&mut links, &message.content, time);

    let config = config::get();
    for captures in CUSTOM_EMOJI_RE.captures_iter(&message.content) {
        let Some(name) = captures.get(2).map(|capture| capture.as_str()) else {
            continue;
        };
        let Some(id) = captures.get(3).map(|capture| capture.as_str()) else {
            continue;
        };
        let animated = captures
            .get(1)
            .is_some_and(|capture| !capture.as_str().is_empty());
        let webp = config.ignore_emojis_webp.unwrap_or(false);
        let extension = if webp {
            "webp"
        } else if animated {
            "gif"
        } else {
            "png"
        };
        let suffix = if animated && webp {
            "?animated=true"
        } else {
            ""
        };
        links.push(FileItem {
            link: format!("https://cdn.discordapp.com/emojis/{id}.{extension}{suffix}"),
            filename: format!("Emoji {name}"),
            attachment_id: String::new(),
            time,
        });
    }
    for sticker in &message.sticker_items {
        links.push(FileItem {
            link: format!("https://media.discordapp.net/stickers/{}.png", sticker.id),
            filename: format!("Sticker {}", sticker.name),
            attachment_id: String::new(),
            time,
        });
    }

    let mut seen = HashSet::new();
    links.retain(|item| !item.link.is_empty() && seen.insert(item.link.clone()));
    links
}

/// Outcome of resolving a message against the configured source rules.
///
/// Go's `getSource` returns `emptySourceConfig` both when no rule matched and
/// when an allow rule was rejected by a blacklist. The two cases must stay
/// distinguishable: a blacklisted message has to be ignored, while a plain
/// miss still falls back to the default source for non-download callers.
#[derive(Debug, Clone)]
pub struct ResolvedSource {
    pub source: Source,
    pub matched: bool,
    pub blocked: bool,
}

impl ResolvedSource {
    fn none() -> Self {
        Self {
            source: Source::default(),
            matched: false,
            blocked: false,
        }
    }

    fn blocked() -> Self {
        Self {
            source: Source::default(),
            matched: true,
            blocked: true,
        }
    }
}

/// Channel metadata Go's `getSource` reads from the session state (or REST):
/// the channel's parent, the resolved category (thread parent's parent) and
/// the guild id. BUGFIX(review #12): gateway messages previously resolved
/// against `None`, so category/thread/parent rules never applied.
#[derive(Debug, Clone, Default)]
pub struct SourceChannelInfo {
    pub parent_id: Option<String>,
    pub category_id: Option<String>,
    pub guild_id: Option<String>,
}

/// Resolves source rules from the loaded configuration. Exact channel rules
/// take precedence over user, server and the catch-all source.
pub fn source_for_message(message: &Message, cfg: &Config) -> Source {
    resolve_source_for_message(message, None, cfg).source
}

/// Full resolution result used by the message handler to tell a blacklisted
/// message apart from one that simply matched no rule (review #1).
pub fn resolve_source_for_message(
    message: &Message,
    category_id: Option<&str>,
    cfg: &Config,
) -> ResolvedSource {
    let info = SourceChannelInfo {
        category_id: category_id.map(str::to_string),
        ..SourceChannelInfo::default()
    };
    resolve_source_for_message_with_channel_info(message, &info, cfg)
}

/// Resolution with the channel info Go obtains before matching
/// (`chinfo.ParentID` / thread-parent category / guild id).
pub fn resolve_source_for_message_with_channel_info(
    message: &Message,
    info: &SourceChannelInfo,
    cfg: &Config,
) -> ResolvedSource {
    let channel = message.channel_id.to_string();
    let guild = info
        .guild_id
        .clone()
        .filter(|guild| !guild.is_empty())
        .or_else(|| message.guild_id.map(|id| id.to_string()))
        .unwrap_or_default();
    let user = message.author.id.to_string();
    let parent = info.parent_id.as_deref().unwrap_or("");
    // Go: categoryID := chinfo.ParentID (threads replace it with the
    // thread parent's ParentID before this point).
    let category = info
        .category_id
        .as_deref()
        .or(info.parent_id.as_deref())
        .unwrap_or("");

    let defaulted = |source: &Source| {
        let mut selected = source.clone();
        config::source_default(&mut selected, cfg);
        ResolvedSource {
            source: selected,
            matched: true,
            blocked: false,
        }
    };
    let blocked = |ids: &Option<Vec<String>>, values: &[&str]| {
        ids.as_ref().is_some_and(|ids| {
            ids.iter()
                .any(|id| values.iter().any(|value| !value.is_empty() && id == value))
        })
    };

    // Exact channel matches do not require a Discord API lookup. Go also
    // matches the channel's parent (nested text channel under a configured
    // channel).
    for item in &cfg.channels {
        if item.channel_id == channel
            || (!parent.is_empty() && item.channel_id == parent)
            || item.channel_ids.as_ref().is_some_and(|ids| {
                ids.iter()
                    .any(|id| id == &channel || (!parent.is_empty() && id == parent))
            })
        {
            return defaulted(item);
        }
    }

    // Category
    if !category.is_empty() {
        for item in &cfg.categories {
            if item.category_id != category
                && !item
                    .category_ids
                    .as_ref()
                    .is_some_and(|ids| ids.iter().any(|id| id == category))
            {
                continue;
            }
            if blocked(&item.category_blacklist, &[&channel, parent]) {
                return ResolvedSource::blocked();
            }
            return defaulted(item);
        }
    }

    // Server
    if !guild.is_empty() {
        for item in &cfg.servers {
            if item.server_id != guild
                && !item
                    .server_ids
                    .as_ref()
                    .is_some_and(|ids| ids.iter().any(|id| id == &guild))
            {
                continue;
            }
            if blocked(&item.server_blacklist, &[&channel, parent, category]) {
                return ResolvedSource::blocked();
            }
            return defaulted(item);
        }
    }

    // User
    for item in &cfg.users {
        if item.user_id == user
            || item
                .user_ids
                .as_ref()
                .is_some_and(|ids| ids.iter().any(|id| id == &user))
        {
            return defaulted(item);
        }
    }

    // All
    if let Some(all) = &cfg.all {
        if blocked(&cfg.all_blacklist_channels, &[&channel, parent])
            || (!category.is_empty()
                && blocked(&cfg.all_blacklist_categories, &[&category, &channel]))
            || (!guild.is_empty() && blocked(&cfg.all_blacklist_servers, &[&guild]))
            || blocked(&cfg.all_blacklist_users, &[&user])
        {
            return ResolvedSource::blocked();
        }
        return defaulted(all);
    }

    ResolvedSource::none()
}

fn resolve_destination(source: &Source) -> PathBuf {
    // Go passes the configured destination through unchanged; an empty one is
    // rejected later as downloadFailedInvalidPath (old/downloads.go:1172).
    PathBuf::from(&source.destination)
}

/// Resolve a message to its source rule using the global configuration
/// (Go `getSource`).
pub fn get_source(message: &Message) -> Source {
    source_for_message(message, &config::get())
}

/// Whether a finished download should get a reaction. History downloads use
/// the history-specific setting; a per-source override always wins.
pub fn should_react_to_download(history_download: bool, source: &Source, cfg: &Config) -> bool {
    if history_download {
        source
            .react_when_downloaded_history
            .unwrap_or(cfg.react_when_downloaded_history)
    } else {
        source
            .react_when_downloaded
            .unwrap_or(cfg.react_when_downloaded)
    }
}

/// Pick a random eligible custom emoji, or `fallback`. Animated emoji and
/// blacklisted `name:id` values are skipped (Go `chooseDownloadReaction`).
/// Minimal emoji identity for [`choose_download_reaction`]. Serenity's
/// `EmojiIdentifier` is `#[non_exhaustive]`, so callers convert into this
/// plain structure instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionEmoji {
    pub id: String,
    pub name: String,
    pub animated: bool,
}

impl ReactionEmoji {
    /// Go `discordgo.Emoji.APIName`.
    pub fn api_name(&self) -> String {
        if self.id.is_empty() {
            self.name.clone()
        } else {
            format!("{}:{}", self.name, self.id)
        }
    }
}

/// Pick a random eligible custom emoji, or `fallback`. Animated emoji and
/// blacklisted `name:id` values are skipped (Go `chooseDownloadReaction`).
pub fn choose_download_reaction(
    emojis: &[Option<ReactionEmoji>],
    blacklist: &[String],
    fallback: &str,
) -> String {
    let eligible: Vec<String> = emojis
        .iter()
        .flatten()
        .filter(|emoji| !emoji.animated)
        .map(ReactionEmoji::api_name)
        .filter(|formatted| !formatted.is_empty() && !common::string_in_slice(formatted, blacklist))
        .collect();
    if eligible.is_empty() {
        return fallback.to_string();
    }
    eligible[rand::random_range(0..eligible.len())].clone()
}

/// Drop links already stored for this channel unless the source allows
/// duplicates (Go `pruneCompletedLinks`).
pub fn prune_completed_links(
    link_list: HashMap<String, String>,
    message: &Message,
    cfg: &Config,
) -> HashMap<String, String> {
    let source = source_for_message(message, cfg);
    let channel_id = message.channel_id.to_string();
    let save_possible_duplicates = source
        .save_possible_duplicates
        .unwrap_or(cfg.save_possible_duplicates);
    let mut new_list = HashMap::new();
    for (link, filename) in link_list {
        let test_link = normalize_download_url(&link);
        let already_downloaded = database::db_has_download(&test_link, &channel_id);
        if !already_downloaded || save_possible_duplicates {
            new_list.insert(link, filename);
        } else if cfg.debug {
            tracing::info!("Found URL has already been downloaded for this channel: {link}");
        }
    }
    new_list
}

fn filter_link_content(link: &str, filters: Option<&SourceFilters>) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if filters
        .blocked_link_content
        .as_ref()
        .is_some_and(|phrases| {
            phrases
                .iter()
                .any(|phrase| !phrase.is_empty() && link.contains(phrase))
        })
    {
        return false;
    }
    filters.allowed_link_content.as_ref().is_none_or(|phrases| {
        phrases
            .iter()
            .any(|phrase| !phrase.is_empty() && link.contains(phrase))
    })
}

fn hostname(url: &str) -> anyhow::Result<String> {
    // BUGFIX: the WHATWG parser collapses `https:///missing-host` into
    // host `missing-host`, accepting a URL whose authority Go's
    // `validDownloadURL` rejects as host-less. Check the raw authority
    // is non-empty before parsing.
    if let Some((_, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            bail!("download URL is missing a host");
        }
    }
    let parsed = Url::parse(url).context("invalid download URL")?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("unsupported download URL scheme {:?}", parsed.scheme());
    }
    parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .filter(|host| !host.is_empty())
        .ok_or_else(|| anyhow!("download URL is missing a host"))
}

fn domain_allowed(domain: &str, filters: Option<&SourceFilters>) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    let blocked = filters.blocked_domains.as_ref().is_some_and(|domains| {
        domains
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(domain))
    });
    if blocked {
        return false;
    }
    filters.allowed_domains.as_ref().is_none_or(|domains| {
        domains
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(domain))
    })
}

/// Server-directed retry delay (Go `responseRetryAfter`): a numeric
/// `Retry-After`/`X-RateLimit-Reset-After` in seconds, capped at five
/// minutes, or an HTTP date in the future. Zero when neither is usable.
fn response_retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    for name in ["Retry-After", "X-RateLimit-Reset-After"] {
        let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if let Ok(seconds) = value.parse::<f64>() {
            if seconds > 0.0 {
                // Go converts through `time.Duration`, truncating toward
                // zero; a value that truncates to nothing (or overflows
                // the five-minute cap) is reported as the cap itself.
                let nanos = (seconds * 1_000_000_000.0) as i64;
                if nanos <= 0 || nanos > 300_000_000_000 {
                    return Duration::from_secs(300);
                }
                return Duration::from_nanos(nanos as u64);
            }
            continue;
        }
        let retry_time = DateTime::parse_from_rfc2822(value)
            .ok()
            .map(|date| date.with_timezone(&Utc))
            .or_else(|| parse_http_retry_date(value));
        if let Some(retry_time) = retry_time {
            if let Ok(delay) = retry_time.signed_duration_since(Utc::now()).to_std() {
                if !delay.is_zero() {
                    return delay;
                }
            }
        }
    }
    Duration::ZERO
}

/// Parse the two obsolete HTTP-date formats accepted by Go's `http.ParseTime`.
// BUGFIX(review-2026-12): Retry-After also accepts RFC 850 and ANSI C dates.
fn parse_http_retry_date(value: &str) -> Option<DateTime<Utc>> {
    // RFC 850 uses a two-digit year. Chrono's `%y` pivot differs from Go's
    // `time.Parse`, and RFC 7231 additionally treats dates over 50 years in
    // the future as belonging to the previous century.
    if let Some(date) = value.strip_suffix(" GMT") {
        let year_suffix = date
            .split_whitespace()
            .nth(1)?
            .rsplit_once('-')?
            .1
            .parse::<i32>()
            .ok()?;
        if let Ok(mut parsed) = NaiveDateTime::parse_from_str(date, "%A, %d-%b-%y %H:%M:%S") {
            let mut year = if year_suffix >= 69 {
                1900 + year_suffix
            } else {
                2000 + year_suffix
            };
            if year > Utc::now().year() + 50 {
                year -= 100;
            }
            parsed = parsed.with_year(year)?;
            return Some(parsed.and_utc());
        }
    }

    // ANSI C's asctime form has no zone marker; HTTP defines it as GMT.
    chrono::NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
        .ok()
        .map(|parsed| parsed.and_utc())
}

/// Bounds a retry delay (Go `boundedDownloadRetryDelay`): at most
/// `configured_timeout_secs` (itself capped at 30s) and at least one
/// second. A non-positive configured timeout leaves the 30s cap.
fn bounded_download_retry_delay(delay: Duration, configured_timeout_secs: i64) -> Duration {
    let mut maximum = Duration::from_secs(30);
    if configured_timeout_secs > 0 {
        let timeout =
            common::safe_configured_duration(configured_timeout_secs, Duration::from_secs(1));
        if timeout < maximum {
            maximum = timeout;
        }
    }
    if delay.is_zero() {
        return Duration::from_secs(1);
    }
    delay.min(maximum)
}

/// Clamps the configured retry count (Go
/// `effectiveDownloadRetryAttempts`): at least one attempt, at most
/// `MAX_CONFIG_DOWNLOAD_RETRY`.
fn effective_download_retry_attempts(configured: i64) -> i64 {
    configured.clamp(1, config::MAX_CONFIG_DOWNLOAD_RETRY)
}

async fn get_response(
    start_url: &str,
    source: &Source,
    max_redirects: usize,
    timeout: Duration,
) -> anyhow::Result<Response> {
    let mut current = Url::parse(start_url).context("invalid download URL")?;
    for redirect_count in 0..=max_redirects {
        if current.scheme() != "http" && current.scheme() != "https" {
            bail!("redirect uses unsupported scheme {:?}", current.scheme());
        }
        let domain = current
            .host_str()
            .ok_or_else(|| anyhow!("download URL is missing a host"))?;
        if !domain_allowed(domain, source.filters.as_ref()) {
            bail!("redirected to unpermitted domain {domain}");
        }
        let port = current
            .port_or_known_default()
            .ok_or_else(|| anyhow!("download URL has no valid port"))?;
        // BUGFIX: message links are untrusted input. Reject private, loopback
        // and reserved DNS results, and pin the HTTP client to the validated
        // addresses so DNS rebinding cannot turn a public URL into an SSRF.
        let addresses = tokio::net::lookup_host((domain, port))
            .await
            .with_context(|| format!("resolve download host {domain}"))?
            .collect::<Vec<_>>();
        #[cfg(test)]
        let private_allowed = ALLOW_PRIVATE_TEST_HOSTS.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let private_allowed = false;
        if !private_allowed
            && (addresses.is_empty()
                || addresses
                    .iter()
                    .any(|address| !is_public_unicast(address.ip())))
        {
            bail!("download host resolves to a non-public address");
        }
        let client = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(domain, &addresses)
            .build()
            .context("create pinned download client")?;
        let response = client
            .get(current.clone())
            // BUGFIX(review3 #19): Go sends its Firefox `sneakyUserAgent`;
            // the port sent a bot-looking UA that CDNs can reject.
            .header(USER_AGENT, crate::parse::SNEAKY_USER_AGENT)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|error| error.without_url())?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        if redirect_count == max_redirects {
            bail!("too many redirects (limit {max_redirects})");
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| anyhow!("redirect response has no valid Location header"))?;
        current = current.join(location).context("invalid redirect URL")?;
    }
    bail!("redirect processing exceeded the configured limit")
}

pub(crate) fn is_public_unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            let in_range = |network: [u8; 4], prefix: u8| {
                let mask = u32::MAX << (32 - prefix);
                u32::from(ip) & mask == u32::from(std::net::Ipv4Addr::from(network)) & mask
            };
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                // BUGFIX(review3 #4): 240.0.0.0/4 and other reserved blocks
                // were accepted, allowing SSRF to reserved/non-global hosts.
                && !in_range([100, 64, 0, 0], 10) // carrier-grade NAT
                && !in_range([192, 0, 0, 0], 24) // IETF protocol assignments
                && !in_range([192, 0, 2, 0], 24) // documentation
                && !in_range([192, 88, 99, 0], 24) // 6to4 relay anycast
                && !in_range([198, 18, 0, 0], 15) // benchmarking
                && !in_range([198, 51, 100, 0], 24) // documentation
                && !in_range([203, 0, 113, 0], 24) // documentation
                && !in_range([240, 0, 0, 0], 4) // reserved (includes broadcast)
                && octets[0] != 0
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            let documentation = (segments[0] == 0x2001 && segments[1] == 0x0db8)
                // RFC 9637 documentation prefix: 3fff::/20.
                || (segments[0] == 0x3fff && segments[1] & 0xf000 == 0);
            let site_local = segments[0] & 0xffc0 == 0xfec0; // fec0::/10
            let discard_only =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0; // 100::/64
            // Reject transition ranges instead of relying on platform tunnel
            // behavior: their embedded IPv4 destinations can be private.
            // BUGFIX(review-2026-12): IPv6 transition/documentation/discard
            // prefixes were previously accepted as public download targets.
            // NAT64 (64:ff9b::/96, 64:ff9b:1::/48) and the deprecated
            // IPv4-compatible ::/96 embed an IPv4 destination the platform may
            // route to, just like 6to4/Teredo.
            let nat64 = segments[0] == 0x0064
                && segments[1] == 0xff9b
                && (segments[2] == 1
                    || segments[2..6].iter().all(|segment| *segment == 0));
            let ipv4_compatible = segments[..6].iter().all(|segment| *segment == 0);
            let transition = segments[0] == 0x2002 // 6to4, 2002::/16
                || (segments[0] == 0x2001 && segments[1] == 0) // Teredo, 2001::/32
                || nat64
                || ipv4_compatible;
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_unique_local()
                && !ip.is_unicast_link_local()
                && !ip.is_multicast()
                && !documentation
                && !site_local
                && !discard_only
                && !transition
                && ip
                    .to_ipv4_mapped()
                    .is_none_or(|mapped| is_public_unicast(IpAddr::V4(mapped)))
        }
    }
}
fn extension(filename: &str) -> String {
    // BUGFIX(review3 #18): Path::extension treats ".bashrc" as having no
    // extension, while Go's filepath.Ext returns ".bashrc"; use the Go port.
    common::go_filepath_ext(filename).to_lowercase()
}

/// Full extension suggestion for a sniffed MIME type (Go
/// `mime.ExtensionsByType(contentType)[0]`). Serenity/image use their own
/// tables, so this covers the types the sniffer can produce plus common
/// declared types.
fn mime_extension(mime: &str) -> Option<&'static str> {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    Some(match mime.as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        "video/mp4" => ".mp4",
        "video/webm" => ".webm",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/wav" | "audio/x-wav" => ".wav",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "application/pdf" => ".pdf",
        "application/json" => ".json",
        "application/zip" => ".zip",
        _ => return None,
    })
}

/// Sniffed content type of a download body.
struct ContentType {
    mime: String,
    base: String,
    is_html: bool,
}

fn content_type_base(head: &[u8], declared: Option<&str>) -> ContentType {
    // BUGFIX(review3 #17): keep the full MIME type so a no-extension download
    // gets the real extension (".gif", ".jpg", ...) instead of a hard-coded
    // ".png"/".mp4"/".mp3"/".txt" per top-level category.
    let sniffed = if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if head.starts_with(b"ID3") {
        Some("audio/mpeg")
    } else if head.starts_with(b"OggS") {
        Some("audio/ogg")
    } else if head.starts_with(b"\x1a\x45\xdf\xa3") {
        Some("video/webm")
    } else if head.starts_with(b"ftyp") || head.get(4..8) == Some(b"ftyp") {
        Some("video/mp4")
    } else if head.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else {
        None
    };
    let prefix = String::from_utf8_lossy(&head[..head.len().min(512)]).to_ascii_lowercase();
    let html = prefix.contains("<html") || prefix.contains("<!doctype html");
    let mime = if let Some(sniffed) = sniffed {
        sniffed.to_string()
    } else if html {
        "text/html".to_string()
    } else if std::str::from_utf8(head).is_ok()
        && !head.iter().any(|byte| {
            *byte == 0 || (*byte < 0x20 && !matches!(*byte, b'\n' | b'\r' | b'\t' | 0x0c))
        })
    {
        "text/plain".to_string()
    } else {
        // Keep a useful fallback for uncommon but valid MIME types while
        // avoiding trust in a remote server's declared type for recognizable
        // binary data.
        declared
            .map(|mime| mime.trim().to_ascii_lowercase())
            .filter(|mime| !mime.is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_string())
    };
    let base = mime
        .split('/')
        .next()
        .unwrap_or("application")
        .trim()
        .to_string();
    ContentType {
        is_html: mime.contains("html"),
        base: if base.is_empty() {
            "application".to_string()
        } else {
            base
        },
        mime,
    }
}

fn header_filename(response: &Response) -> Option<String> {
    let value = response.headers().get(CONTENT_DISPOSITION)?.to_str().ok()?;
    content_disposition_filename(value)
}

/// Parse the `filename` parameter of a `Content-Disposition` header with the
/// semantics of Go's `mime.ParseMediaType` (which the Go downloader relies
/// on): quoted values may contain `;` and escaped quotes, parameter names are
/// case-insensitive, RFC 5987 `filename*` values are percent-decoded and
/// plain `filename` values are kept verbatim.
///
/// BUGFIX(review3 #7): the old hand parser naively split on `;` and
/// percent-decoded every filename, corrupting literal `%20` sequences and
/// mis-parsing quoted separators.
fn content_disposition_filename(disposition: &str) -> Option<String> {
    let bytes = disposition.as_bytes();
    let mut index = 0usize;
    // Skip the media type.
    while index < bytes.len() && bytes[index] != b';' {
        index += 1;
    }
    let mut params: Vec<(String, String)> = Vec::new();
    while index < bytes.len() {
        if bytes[index] == b';' {
            index += 1;
        }
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && bytes[index] != b';' {
            index += 1;
        }
        let key = disposition[key_start..index].trim().to_ascii_lowercase();
        if index >= bytes.len() || bytes[index] == b';' {
            continue;
        }
        index += 1; // '='
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value: Vec<u8> = Vec::new();
        if index < bytes.len() && bytes[index] == b'"' {
            index += 1;
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' if index + 1 < bytes.len() => {
                        value.push(bytes[index + 1]);
                        index += 2;
                    }
                    b'"' => {
                        index += 1;
                        break;
                    }
                    other => {
                        value.push(other);
                        index += 1;
                    }
                }
            }
        } else {
            let start = index;
            while index < bytes.len() && bytes[index] != b';' {
                index += 1;
            }
            value.extend_from_slice(&bytes[start..index]);
        }
        let value = String::from_utf8_lossy(&value).trim().to_string();
        params.push((key, value));
    }

    // RFC 5987 extended values replace the plain parameter of the same base
    // name (Go's mime package exposes the decoded value as `filename`).
    let mut extended: Vec<(String, String)> = Vec::new();
    let mut continuations: Vec<(u32, String)> = Vec::new();
    for (key, value) in &params {
        let Some(rest) = key.strip_prefix("filename*") else {
            continue;
        };
        if rest.is_empty() {
            let encoded = value.splitn(3, '\'').nth(2).unwrap_or(value);
            extended.push(("filename".to_string(), percent_decode(encoded)));
        } else if let Ok(number) = rest.trim_end_matches('*').parse::<u32>() {
            let decoded = if rest.ends_with('*') {
                percent_decode(value.splitn(3, '\'').nth(2).unwrap_or(value))
            } else {
                value.clone()
            };
            continuations.push((number, decoded));
        }
    }
    continuations.sort_by_key(|(number, _)| *number);
    if !continuations.is_empty() {
        extended.push((
            "filename".to_string(),
            continuations
                .into_iter()
                .map(|(_, value)| value)
                .collect::<String>(),
        ));
    }
    for (key, value) in extended {
        params.retain(|(existing, _)| existing != &key);
        params.push((key, value));
    }

    params
        .into_iter()
        .rev()
        .find_map(|(key, value)| (key == "filename" && !value.is_empty()).then_some(value))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        // BUGFIX: this used to slice the input `str` at `index + 1..index + 3`,
        // which panics whenever a multi-byte UTF-8 character follows a `%`
        // (for example `%日`). Decode the two bytes as ASCII hex instead,
        // which never splits a character.
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(code) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                decoded.push(code);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn random_letters(length: usize) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    (0..length)
        .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
        .collect()
}

fn filename_date(request: &DownloadRequest) -> String {
    let cfg = config::get();
    let layout = request
        .source
        .filename_date_format
        .as_deref()
        .filter(|layout| !layout.is_empty())
        .unwrap_or(&cfg.filename_date_format);
    let chrono_layout = crate::discord::go_layout_to_chrono(layout);
    request.file_time.format(&chrono_layout).to_string()
}

/// Expand the download template keys shared by filenames, subfolders and link
/// logs. This mirrors Go `dataKeysDownload` (review #10) instead of the old
/// handful of hard-coded replacements.
fn expand_download_template(
    template: &str,
    request: &DownloadRequest,
    kind: &str,
    name: &str,
    building_filename: bool,
    file_path: Option<&std::path::Path>,
) -> String {
    let message = request.message.as_deref();
    let cfg = config::get();
    let username = message.map(|m| m.author.name.clone()).unwrap_or_default();
    let username_no_lead_period = username.trim_start_matches('.').to_string();
    let channel_id = message
        .map(|m| m.channel_id.to_string())
        .unwrap_or_default();
    let guild_id = message
        .map(|m| m.guild_id.map(|g| g.to_string()).unwrap_or_default())
        .unwrap_or_default();
    // Go falls back to the raw IDs when the channel/guild is not in the session
    // state, and only replaces them with names when the lookup succeeds.
    let mut channel_name = channel_id.clone();
    let mut category_id = channel_id.clone();
    let mut category_name = channel_id.clone();
    if !channel_id.is_empty() {
        if let Some(channel) = crate::discord::cached_channel_info(&channel_id) {
            if !channel.name.is_empty() {
                channel_name = channel.name;
            }
            category_id = channel.parent_id.clone();
            if !category_id.is_empty() {
                if let Some(category) = crate::discord::cached_channel_info(&category_id) {
                    if !category.name.is_empty() {
                        category_name = category.name;
                    }
                }
            }
        }
    }
    let mut server_name = guild_id.clone();
    if !guild_id.is_empty() {
        if let Some(name) = crate::discord::cached_guild_name(&guild_id) {
            if !name.is_empty() {
                server_name = name;
            }
        }
    }
    let domain = hostname(&request.input_url).unwrap_or_else(|_| "unknown".to_string());
    let message_content = message.map(|m| m.content.clone()).unwrap_or_default();
    let clean = |value: String| {
        if building_filename {
            common::clear_path_illegal_chars(&value)
        } else {
            value
        }
    };
    let now = request.start_time;
    let replacements = [
        ("{{date}}", filename_date(request)),
        ("{{file}}", name.to_string()),
        ("{{filename}}", name.to_string()),
        ("{{fileType}}", kind.to_string()),
        (
            "{{fileSize}}",
            file_path
                .and_then(|path| std::fs::metadata(path).ok())
                .map(|metadata| humanize_bytes(metadata.len()))
                .unwrap_or_else(|| "unknown".to_string()),
        ),
        ("{{attachmentID}}", request.attachment_id.clone()),
        (
            "{{messageID}}",
            message.map(|m| m.id.to_string()).unwrap_or_default(),
        ),
        (
            "{{userID}}",
            message.map(|m| m.author.id.to_string()).unwrap_or_default(),
        ),
        ("{{username}}", username.clone()),
        ("{{usernameNoLeadPeriod}}", username_no_lead_period),
        ("{{channelID}}", channel_id.clone()),
        ("{{channelName}}", channel_name),
        ("{{categoryID}}", category_id),
        ("{{categoryName}}", category_name),
        ("{{serverID}}", guild_id),
        ("{{serverName}}", server_name),
        ("{{message}}", clean(message_content)),
        ("{{downloadTime}}", common::time_since_short(now)),
        ("{{downloadTimeLong}}", common::time_since(now)),
        ("{{url}}", clean(request.input_url.clone())),
        ("{{domain}}", domain),
        ("{{nanoID}}", random_letters(21)),
        ("{{shortID}}", random_letters(9)),
        ("{{botUsername}}", crate::discord::bot_username()),
        ("{{year}}", request.file_time.format("%Y").to_string()),
        ("{{monthNum}}", request.file_time.format("%m").to_string()),
        ("{{dayOfMonth}}", request.file_time.format("%d").to_string()),
        ("{{hour}}", request.file_time.format("%H").to_string()),
        ("{{minute}}", request.file_time.format("%M").to_string()),
        ("{{second}}", request.file_time.format("%S").to_string()),
        (
            "{{timestamp}}",
            request.file_time.format("%Y-%m-%d_%H-%M-%S").to_string(),
        ),
        (
            "{{timestampYYYYMMDD}}",
            request.file_time.format("%Y-%m-%d").to_string(),
        ),
        (
            "{{timestampHHMMSS}}",
            request.file_time.format("%H-%M-%S").to_string(),
        ),
    ];
    let mut formatted = template.to_string();
    for (key, value) in replacements {
        formatted = formatted.replace(key, &value);
    }
    let _ = cfg;
    // Go's dataKeysDownload always ends with dataKeys(ret), expanding the
    // generic keys ({{count}}, {{uptime}}, {{timeNow...}}, {{numServers}},
    // ...) after the download-specific ones.
    crate::discord::data_keys(&formatted)
}

/// Go `humanize.Bytes` (dustin/go-humanize): 1000-based units with one
/// decimal below 10 and none above, e.g. `1.5 MB`, `10 kB`, `5 B`.
fn humanize_bytes(bytes: u64) -> String {
    const SIZES: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 10 {
        return format!("{bytes} B");
    }
    let exponent = (bytes as f64).log(1000.0).floor();
    let exponent = exponent.clamp(0.0, (SIZES.len() - 1) as f64) as i32;
    let value = ((bytes as f64) / 1000f64.powi(exponent) * 10.0 + 0.5).floor() / 10.0;
    let suffix = SIZES[exponent as usize];
    if value < 10.0 {
        format!("{value:.1} {suffix}")
    } else {
        format!("{value:.0} {suffix}")
    }
}

fn filename_template(name: &str, request: &DownloadRequest, kind: &str) -> String {
    let template = request
        .source
        .filename_format
        .as_deref()
        .filter(|format| !format.is_empty())
        .unwrap_or("{{date}} {{file}}");
    // BUGFIX(review3 #13): Go's {{fileType}} in a filename is the file
    // extension (".jpg"), not the content category ("image"); the category
    // plus "s" is only used for subfolder expansion.
    let _ = kind;
    let file_type = extension(name);
    // Go saves exactly the expanded template and never appends the original
    // extension (old/discord.go:1386-1393); `{{file}}` already carries it.
    expand_download_template(template, request, &file_type, name, true, None)
}

fn reaction_filter_passes(message: &Message, filters: Option<&SourceFilters>) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if filters.allowed_reactions.is_none() && filters.blocked_reactions.is_none() {
        return true;
    }
    let allowed = filters.allowed_reactions.as_ref();
    let blocked = filters.blocked_reactions.as_ref();
    let mut found_allowed = allowed.is_none();
    for reaction in &message.reactions {
        let (id, name) = match &reaction.reaction_type {
            ReactionType::Custom { id, name, .. } => {
                (id.to_string(), name.as_deref().unwrap_or("").to_string())
            }
            ReactionType::Unicode(value) => (value.clone(), value.clone()),
            _ => (String::new(), String::new()),
        };
        if blocked.is_some_and(|items| items.iter().any(|item| item == &id || item == &name)) {
            return false;
        }
        if allowed.is_some_and(|items| items.iter().any(|item| item == &id || item == &name)) {
            found_allowed = true;
        }
    }
    found_allowed
}

fn filename_allowed(filename: &str, filters: Option<&SourceFilters>) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if filters.blocked_filenames.as_ref().is_some_and(|phrases| {
        phrases
            .iter()
            .any(|phrase| !phrase.is_empty() && phrase != " " && filename.contains(phrase))
    }) {
        return false;
    }
    filters.allowed_filenames.as_ref().is_none_or(|phrases| {
        phrases
            .iter()
            .any(|phrase| !phrase.is_empty() && phrase != " " && filename.contains(phrase))
    })
}

fn extension_allowed(ext: &str, filters: Option<&SourceFilters>) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if filters
        .blocked_extensions
        .as_ref()
        .is_some_and(|items| common::string_in_slice(ext, items))
    {
        return false;
    }
    filters
        .allowed_extensions
        .as_ref()
        .is_none_or(|items| common::string_in_slice(ext, items))
}

fn normalize_jpeg_extension(ext: &mut String) -> bool {
    let alias = matches!(ext.as_str(), ".jfif" | ".jpglarge" | ".jpeglarge");
    if alias {
        *ext = ".jpg".to_string();
    }
    alias
}

fn subfolder_components(source: &Source, kind: &str, request: &DownloadRequest) -> Vec<String> {
    let format = |folder: &str| -> String {
        // BUGFIX(review #10): subfolders now expand the full download key set
        // (date, server/channel names, url, IDs, ...) instead of four keys.
        let file_type = format!("{kind}s");
        let value = expand_download_template(folder, request, &file_type, "", false, None);
        common::safe_path_component(&common::clear_source_field(&value, source))
    };

    let Some(subfolders) = source.subfolders.as_deref() else {
        return Vec::new();
    };
    let mut components = Vec::with_capacity(subfolders.len());
    for subfolder in subfolders {
        let formatted = format(subfolder);
        // BUGFIX: Go falls back to SubfoldersFallback when a template could
        // not be resolved (it still contains {{...}}); the port silently
        // created a literal "{{...}}" directory instead.
        if formatted.contains("{{") && formatted.contains("}}") {
            if let Some(fallback) = source.subfolders_fallback.as_deref() {
                return fallback.iter().map(|folder| format(folder)).collect();
            }
        }
        components.push(formatted);
    }
    components
}

/// Whether an outcome may be written to the source link log (Go
/// `shouldLogLinkStatus`): every status above `downloadSuccess` —
/// failures and skips alike — is governed by `LogFailures`; only a
/// plain success uses `LogDownloads`.
fn should_log_link_status(status: DownloadStatus, log: Option<&SourceLog>) -> bool {
    let Some(log) = log else {
        return false;
    };
    if status != DownloadStatus::Success {
        log.log_failures.unwrap_or(false)
    } else {
        log.log_downloads.unwrap_or(false)
    }
}

/// Go `dataKeys_DownloadStatus` for one finished download.
fn expand_download_status(
    template: &str,
    request: &DownloadRequest,
    result: &DownloadOutcome,
) -> String {
    let filename = result
        .path
        .as_ref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| request.suggested_filename.clone());
    let ext = extension(&filename);
    let directory = result
        .path
        .as_ref()
        .and_then(|path| path.parent())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| request.destination.display().to_string());
    template
        .replace("{{downloadStatus}}", result.status.short_label())
        .replace("{{downloadStatusLong}}", result.status.label())
        .replace("{{downloadFilename}}", &filename)
        .replace("{{downloadExt}}", &ext)
        .replace("{{downloadPath}}", &directory)
}

/// Go `Message.ContentWithMoreMentionsReplaced`: render user, role and
/// channel mentions with their names where the message carries them. Used by
/// the link-log `{{msgContent}}` key (review #10).
pub(crate) fn content_with_more_mentions_replaced(message: &Message) -> String {
    let mut content = message.content.clone();
    for user in &message.mentions {
        content = content.replace(&format!("<@{}>", user.id), &format!("@{}", user.name));
        content = content.replace(&format!("<@!{}>", user.id), &format!("@{}", user.name));
    }
    for role_id in &message.mention_roles {
        let replacement = crate::discord::cached_role_name(message.guild_id, *role_id)
            .map(|name| format!("@{name}"))
            .unwrap_or_else(|| format!("@{role_id}"));
        content = content.replace(&format!("<@&{role_id}>"), &replacement);
    }
    for channel in &message.mention_channels {
        content = content.replace(&format!("<#{}>", channel.id), &format!("#{}", channel.name));
    }
    content
}

/// Go's `{{embedDesc}}` source: the first embed's description, or an empty
/// string when that embed has none (later embeds are never considered).
fn first_embed_description(message: &Message) -> Option<&str> {
    message
        .embeds
        .first()
        .map(|embed| embed.description.as_deref().unwrap_or(""))
}

fn log_link_result(source: &Source, request: &DownloadRequest, result: &DownloadOutcome) {
    let Some(log) = source.log_links.as_ref() else {
        return;
    };
    if log.destination.is_empty() {
        return;
    }
    // BUGFIX: statuses above success (including skips) were governed by
    // LogDownloads here; Go routes them all through LogFailures.
    if !should_log_link_status(result.status, Some(log)) {
        return;
    }
    let Some(message) = request.message.as_deref() else {
        return;
    };
    let expand = |template: &str| -> String {
        let status_expanded = expand_download_status(template, request, result);
        let message_expanded = expand_download_template(
            &status_expanded,
            request,
            &extension(&request.suggested_filename),
            &request.suggested_filename,
            false,
            result.path.as_deref(),
        );
        message_expanded
            .replace("{{link}}", &request.input_url)
            .replace(
                "{{msgContent}}",
                &content_with_more_mentions_replaced(message),
            )
    };
    let prefix = expand(log.line_prefix.as_deref().unwrap_or(""));
    let suffix = expand(log.line_suffix.as_deref().unwrap_or(""));
    let mut content = expand(log.line_content.as_deref().unwrap_or("{{link}}"));
    // BUGFIX: {{embedDesc}} was never substituted. Go uses the first
    // non-nil embed's description.
    // BUGFIX(review3 #16): Go takes the first embed even when its
    // description is empty; skipping to a later embed with text diverged.
    if let Some(description) = first_embed_description(message) {
        content = content.replace("{{embedDesc}}", description);
    }
    let line = format!("\n{prefix}{content}{suffix}");
    let mut path = PathBuf::from(&log.destination);
    // Go re-renders SubfoldersFallback when a subfolder template still has an
    // unresolved key (old/downloads.go:982-999); otherwise the sanitized
    // unresolved component is kept.
    let mut subfolders: Vec<String> = Vec::new();
    for component in log.subfolders.as_deref().unwrap_or_default().iter() {
        let rendered = common::clear_source_log_field(&expand(component), log);
        if rendered.contains("{{") && rendered.contains("}}") {
            if let Some(fallback) = log.subfolders_fallback.as_ref() {
                subfolders.clear();
                for subfolder in fallback {
                    let rendered = common::clear_source_log_field(&expand(subfolder), log);
                    subfolders.push(common::safe_path_component(&rendered));
                }
                break;
            }
        }
        subfolders.push(common::safe_path_component(&rendered));
    }
    for component in subfolders {
        path.push(component);
    }
    let filename = expand(
        log.filename_format
            .as_deref()
            .filter(|format| !format.is_empty())
            .unwrap_or("{{channelID}}.txt"),
    );
    let mut filename = common::safe_path_component(&common::clear_source_log_field(&filename, log));
    if !filename.contains('.') {
        filename.push_str(".txt");
    }
    path.push(filename);
    if let Some(parent) = path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            tracing::warn!(
                "Unable to create download log directory {}: {error}",
                parent.display()
            );
            return;
        }
    }
    // BUGFIX(review3 #11): reuse the shared append helper so the duplicate
    // check also covers the final record (Go appends "\n" to the haystack)
    // and concurrent appends from real-time/history downloads are serialized
    // by the process-wide log mutex.
    match crate::handlers::append_source_log_line(
        &path,
        &line,
        log.filter_duplicates.unwrap_or(false),
        true,
    ) {
        Ok(_) => {}
        Err(error) => tracing::warn!("Unable to append download log {}: {error}", path.display()),
    }
}

async fn perform_download(request: DownloadRequest) -> DownloadOutcome {
    let logged = request.clone();
    let outcome = perform_download_inner(request).await;
    // BUGFIX: early failures (invalid source, unpermitted domain, empty
    // destination) returned before the link log was written, so those
    // outcomes never reached the source log. Go logs every outcome the
    // status/flags allow for, including invalid-source failures.
    log_link_result(&logged.source, &logged, &outcome);

    // BUGFIX(review #10): sendErrorMessages was configurable but no code ever
    // sent a failure notice. Mirror Go: notify the source channel and the
    // admin error log for real-time failures.
    if outcome.status.is_failure() && !logged.history && !logged.emoji {
        let cfg = config::get();
        if logged
            .source
            .send_error_messages
            .unwrap_or(cfg.send_error_messages)
        {
            let mut content = format!("Gave up trying to download\n<{}>\n", logged.input_url);
            if outcome.attempts > 0 {
                content.push_str(&format!("after {} failed attempts...\n", outcome.attempts));
            }
            content.push_str(&format!("\n``{}``", outcome.status.label()));
            if let Some(error) = outcome.error.as_deref() {
                content.push_str(&format!("\n```ERROR: {error}```"));
            }
            if let Some(message) = logged.message.as_deref() {
                let _ = crate::discord::reply_embed(message, "Download Failure", &content).await;
            }
            // Go only reports to the admin error log when the status
            // actually carries an error (`if status.Error != nil`).
            if let Some(error) = outcome.error.as_deref() {
                crate::discord::send_error_message(&format!(
                    "**{}**\n\n{error}",
                    outcome.status.label()
                ))
                .await;
            }
        }
    }
    outcome
}

/// Sleep for a retry delay but return early (true) when the runtime is
/// stopping, mirroring Go's `waitForRuntimeStop` in the download retry loop.
async fn wait_for_retry_or_stop(delay: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        if crate::history::runtime_is_stopping() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

/// Perceptual difference hash (dHash, 64 bits) used by the duplicate-image
/// filter. Stored big-endian so catalogs are comparable byte-wise.
pub(crate) fn duplo_hash(image: &image::DynamicImage) -> Vec<u8> {
    let grayscale = image.to_luma8();
    let resized = image::imageops::resize(&grayscale, 9, 8, image::imageops::FilterType::Triangle);
    let mut hash = 0u64;
    let mut bit = 0u32;
    for y in 0..8 {
        for x in 0..8 {
            let left = resized.get_pixel(x, y)[0];
            let right = resized.get_pixel(x + 1, y)[0];
            if left > right {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash.to_be_bytes().to_vec()
}

/// Distance between two image hashes normalized to `0.0..=1.0`
/// (0 = identical), matching the "lower score = more similar" comparison
/// Go's Duplo uses against `duploThreshold`.
pub(crate) fn duplo_score(left: &[u8], right: &[u8]) -> f64 {
    match (left.get(..8), right.get(..8)) {
        (Some(left), Some(right)) => {
            let distance: u32 = left
                .iter()
                .zip(right)
                .map(|(left, right)| (left ^ right).count_ones())
                .sum();
            f64::from(distance) / 64.0
        }
        _ => f64::INFINITY,
    }
}

/// Removes an uncommitted Duplo hash when a download returns before the
/// database insert (Go's deferred `duploCatalog.Delete(downloadID)`).
struct DuploReservation {
    id: i64,
    committed: bool,
}

impl Drop for DuploReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        database::with_duplo_catalog(|catalog| {
            if let Some(catalog) = catalog {
                catalog.delete(self.id);
            }
        });
    }
}

/// True for an empty destination or an absolute path with no normal
/// component (filesystem root, Windows drive root, UNC share root).
fn destination_is_root(destination: &std::path::Path) -> bool {
    if destination.as_os_str().is_empty() {
        return true;
    }
    destination.has_root()
        && !destination
            .components()
            .any(|component| matches!(component, std::path::Component::Normal(_)))
}

fn should_log_download_error(
    source: &Source,
    status: DownloadStatus,
    config: &Config,
) -> bool {
    // BUGFIX: Go gates HTTP response-status logs with outputHistoryErrors for
    // both history and live downloads; request/read/write errors are unaffected.
    if matches!(
        status,
        DownloadStatus::FailedHttpCode
            | DownloadStatus::FailedForbidden
            | DownloadStatus::FailedNotFound
    )
    {
        source
            .output_history_errors
            .unwrap_or(config.output_history_errors)
    } else {
        true
    }
}

async fn perform_download_inner(mut request: DownloadRequest) -> DownloadOutcome {
    if request.input_url.trim().is_empty() {
        return DownloadOutcome::error(DownloadStatus::FailedInvalidSource, "empty URL");
    }
    if !request.emoji && request.message.is_none() {
        return DownloadOutcome::error(
            DownloadStatus::FailedInvalidSource,
            "download request is missing its Discord message",
        );
    }
    let domain = match hostname(&request.input_url) {
        Ok(domain) => domain,
        Err(error) => return DownloadOutcome::error(DownloadStatus::FailedInvalidSource, error),
    };
    if !domain_allowed(&domain, request.source.filters.as_ref()) {
        return DownloadOutcome::status(DownloadStatus::SkippedUnpermittedDomain);
    }
    // BUGFIX(review3 #12): Go rejects an empty path and the filesystem root;
    // also reject drive/UNC roots so a misconfigured source cannot write to
    // the root of a volume.
    if destination_is_root(&request.destination) {
        return DownloadOutcome::status(DownloadStatus::FailedInvalidPath);
    }

    let config = config::get();
    let max_size = config.download_max_file_size.max(0) as u64;
    let timeout = Duration::from_secs(config.download_timeout.max(1) as u64);
    let attempts = effective_download_retry_attempts(config.download_retry_max) as usize;
    let mut last = DownloadOutcome::status(DownloadStatus::Failed);
    for attempt in 0..attempts {
        last = try_download(timeout, &mut request, &config, max_size).await;
        last.attempts = (attempt + 1) as u32;
        // BUGFIX: FailedWrite was missing from the inline retryable set,
        // so transient write failures were never retried, unlike Go.
        if !last.status.is_retryable() || attempt + 1 == attempts {
            break;
        }
        // BUGFIX: the server's Retry-After hint was ignored and the
        // backoff base was 500ms instead of Go's 1s<<attempt plus jitter.
        let delay = if last.retry_after > Duration::ZERO {
            last.retry_after
        } else {
            Duration::from_secs(1u64 << attempt.min(5))
                + Duration::from_millis(u64::from(rand::random_range(0..1000u32)))
        };
        // BUGFIX(review #27): the backoff sleep ignored the shutdown signal;
        // Go waits through `waitForRuntimeStop`, so shutdown can be delayed by
        // up to the whole retry delay otherwise.
        if wait_for_retry_or_stop(bounded_download_retry_delay(delay, config.download_timeout))
            .await
        {
            break;
        }
    }
    if should_log_download_error(&request.source, last.status, &config) {
        if let Some(error) = last.error.as_deref() {
            tracing::warn!(
                "Download {}: {} ({error})",
                request.input_url,
                last.status.label()
            );
        }
    }
    last
}

/// Download status for an unsuccessful HTTP response (Go's non-2xx switch):
/// only 403 and 404 are permanent; everything else is the retryable code.
fn http_status_download_status(status: StatusCode) -> DownloadStatus {
    match status {
        StatusCode::FORBIDDEN => DownloadStatus::FailedForbidden,
        StatusCode::NOT_FOUND => DownloadStatus::FailedNotFound,
        _ => DownloadStatus::FailedHttpCode,
    }
}

async fn try_download(
    timeout: Duration,
    request: &mut DownloadRequest,
    config: &Config,
    max_size: u64,
) -> DownloadOutcome {
    let max_redirects = config.download_max_redirects.max(0) as usize;
    let response =
        match get_response(&request.input_url, &request.source, max_redirects, timeout).await {
            Ok(response) => response,
            Err(error) => return DownloadOutcome::error(DownloadStatus::FailedResponse, error),
        };
    let domain = response
        .url()
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let status = response.status();
    if !status.is_success() {
        let mut outcome = DownloadOutcome::error(
            // BUGFIX(review3 #10): Go treats every non-2xx other than 403/404
            // as the retryable `downloadFailedCode`, not just 5xx/429;
            // 400/401/418/422/451 etc. were permanent after one attempt here.
            http_status_download_status(status),
            format!("HTTP {status}"),
        );
        outcome.retry_after = response_retry_after(response.headers());
        return outcome;
    }
    if response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|size| size > max_size)
    {
        return DownloadOutcome::error(
            DownloadStatus::FailedTooLarge,
            format!("content length exceeds configured limit of {max_size} bytes"),
        );
    }
    if let Err(error) = fs::create_dir_all(&request.destination) {
        return DownloadOutcome::error(DownloadStatus::FailedInvalidPath, error);
    }

    let mut temp = match NamedTempFile::new_in(&request.destination) {
        Ok(temp) => temp,
        Err(error) => return DownloadOutcome::error(DownloadStatus::FailedWrite, error),
    };
    let std_file = match temp.reopen() {
        Ok(file) => file,
        Err(error) => return DownloadOutcome::error(DownloadStatus::FailedWrite, error),
    };
    let mut file = tokio::fs::File::from_std(std_file);
    let declared_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let disposition_name = header_filename(&response);
    let final_url = response.url().clone();
    let mut stream = response.bytes_stream();
    let mut total = 0u64;
    let mut head = Vec::with_capacity(512);
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                return DownloadOutcome::error(DownloadStatus::FailedRead, error.without_url());
            }
        };
        total = match total.checked_add(chunk.len() as u64) {
            Some(total) => total,
            None => return DownloadOutcome::status(DownloadStatus::FailedTooLarge),
        };
        if total > max_size {
            return DownloadOutcome::error(
                DownloadStatus::FailedTooLarge,
                format!("response exceeds configured limit of {max_size} bytes"),
            );
        }
        if head.len() < 512 {
            let take = (512 - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
        }
        if let Err(error) = file.write_all(&chunk).await {
            return DownloadOutcome::error(DownloadStatus::FailedWrite, error);
        }
    }
    if let Err(error) = file.sync_all().await {
        return DownloadOutcome::error(DownloadStatus::FailedWrite, error);
    }
    drop(file);

    let content = content_type_base(&head, declared_type.as_deref());
    let mut content_kind = content.base.clone();
    let is_html = content.is_html;
    let mut filename = if !request.suggested_filename.is_empty() {
        request.suggested_filename.clone()
    } else {
        disposition_name.unwrap_or_else(|| common::filename_from_url(final_url.as_str()))
    };
    if filename.is_empty() || filename == "." || filename == "/" {
        filename = "download".to_string();
    }
    if !filename_allowed(&filename, request.source.filters.as_ref()) {
        return DownloadOutcome::status(DownloadStatus::SkippedUnpermittedFilename);
    }

    let mut ext = extension(&filename);
    if ext.is_empty() {
        if let Some(suggested) = mime_extension(&content.mime) {
            filename.push_str(suggested);
            ext = suggested.to_string();
        }
    }
    // BUGFIX(review-2026-12): Go normalizes these JPEG aliases before
    // evaluating extension filters and content-type overrides.
    let jpeg_alias = normalize_jpeg_extension(&mut ext);
    if matches!(ext.as_str(), ".mov" | ".mp4" | ".webm" | ".mkv") {
        content_kind = "video".to_string();
    } else if matches!(ext.as_str(), ".psd" | ".nef" | ".dng" | ".tif" | ".tiff") {
        content_kind = "image".to_string();
    }
    if !extension_allowed(&ext, request.source.filters.as_ref()) {
        return DownloadOutcome::status(DownloadStatus::SkippedUnpermittedExtension);
    }
    let permitted_type = match content_kind.as_str() {
        "image" => request.source.save_images.unwrap_or(config.save_images),
        "video" => request.source.save_videos.unwrap_or(config.save_videos),
        "audio" => request
            .source
            .save_audio_files
            .unwrap_or(config.save_audio_files),
        "text" => {
            request
                .source
                .save_text_files
                .unwrap_or(config.save_text_files)
                && !is_html
        }
        _ => {
            request
                .source
                .save_other_files
                .unwrap_or(config.save_other_files)
                && !is_html
        }
    };
    if !permitted_type {
        return DownloadOutcome::status(DownloadStatus::SkippedUnpermittedType);
    }
    if let Some(message) = request.message.as_deref() {
        if !reaction_filter_passes(message, request.source.filters.as_ref()) {
            return DownloadOutcome::status(DownloadStatus::SkippedUnpermittedReaction);
        }
    }

    // Duplicate Image Filter (Go's Duplo block). BUGFIX(review3 #6): the
    // perceptual duplicate check was entirely absent, so `duplo` and
    // `duploThreshold` had no effect.
    let duplo_enabled = request.source.duplo.unwrap_or(config.duplo);
    let duplo_threshold = request
        .source
        .duplo_threshold
        .unwrap_or(config.duplo_threshold);
    let mut duplo_reservation: Option<DuploReservation> = None;
    if duplo_enabled && content_kind == "image" && ext != ".gif" && ext != ".webp" {
        let decoded = image::ImageReader::open(temp.path())
            .map_err(|error| error.to_string())
            .and_then(|reader| {
                reader
                    .with_guessed_format()
                    .map_err(|error| error.to_string())
            })
            .and_then(|reader| reader.decode().map_err(|error| error.to_string()));
        match decoded {
            Ok(image) => {
                let hash = duplo_hash(&image);
                let download_id = database::next_cached_download_id();
                let duplicate = database::with_duplo_catalog(|catalog| {
                    let catalog = catalog.get_or_insert_with(database::DuploCatalog::new);
                    let mut matches: Vec<f64> = catalog
                        .iter()
                        .map(|(_, existing)| duplo_score(&hash, existing))
                        .collect();
                    matches.sort_by(|left, right| {
                        left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal)
                    });
                    if let Some(score) = matches.first() {
                        if *score < duplo_threshold {
                            tracing::info!(
                                "Duplicate detected (Score of {score}) found at {}",
                                request.input_url
                            );
                            return true;
                        }
                    }
                    catalog.add(download_id, hash);
                    false
                });
                if duplicate {
                    return DownloadOutcome::status(DownloadStatus::SkippedDetectedDuplicate);
                }
                duplo_reservation = Some(DuploReservation {
                    id: download_id,
                    committed: false,
                });
            }
            Err(error) => {
                tracing::warn!("Error converting buffer to image for hashing:\t{error}");
            }
        }
    }

    if !request.emoji {
        filename = filename_template(&filename, request, &content_kind);
    }
    filename = common::safe_path_component(&common::clear_source_field(&filename, &request.source));
    filename = common::limit_filename_bytes(&filename, 255);
    if jpeg_alias {
        // BUGFIX: `extension()` lowercases, so stripping it from a
        // mixed-case filename like "PHOTO.JFIF" failed and produced
        // "PHOTO.JFIF.jpg" instead of "PHOTO.jpg".
        let original_extension = Path::new(&filename)
            .extension()
            .map(|value| format!(".{}", value.to_string_lossy()))
            .unwrap_or_default();
        let stem = filename
            .strip_suffix(&original_extension)
            .unwrap_or(&filename);
        filename = format!("{stem}.jpg");
    }

    let mut destination = request.destination.clone();
    if !request.emoji {
        for component in subfolder_components(&request.source, &content_kind, request) {
            destination.push(component);
        }
    }
    if let Err(error) = fs::create_dir_all(&destination) {
        // BUGFIX(review-2026-12): Go treats subfolder mapping failures as
        // permanent, unlike transient failures while writing the file.
        return DownloadOutcome::error(DownloadStatus::FailedCreatingSubfolder, error);
    }
    let mut output = destination.join(&filename);
    let _guard = WRITE_LOCK.lock();
    if output.exists() {
        if !request
            .source
            .save_possible_duplicates
            .unwrap_or(config.save_possible_duplicates)
        {
            return DownloadOutcome::status(DownloadStatus::SkippedDuplicate);
        }
        let original = output.clone();
        let mut index = 1u64;
        loop {
            let candidate = common::filename_with_suffix(
                original
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .as_ref(),
                &format!("-{index}"),
                255,
            );
            output = original.with_file_name(candidate);
            if !output.exists() {
                break;
            }
            index = index.saturating_add(1);
        }
    }
    let stored_filename = output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| filename.clone());

    let save = request.source.save.unwrap_or(config.save);
    if save {
        if let Err(error) = temp.as_file_mut().sync_all() {
            return DownloadOutcome::error(DownloadStatus::FailedWrite, error);
        }
        if let Err(error) = temp.persist_noclobber(&output) {
            return DownloadOutcome::error(DownloadStatus::FailedWrite, error.error);
        }
        // BUGFIX(review #10): Go calls os.Chtimes so saved files carry the
        // message time. std::fs::File::set_times is the portable equivalent.
        let file_time = std::time::UNIX_EPOCH
            + Duration::from_millis(request.file_time.timestamp_millis().max(0) as u64);
        if let Ok(file) = OpenOptions::new().write(true).open(&output) {
            let times = std::fs::FileTimes::new()
                .set_accessed(file_time)
                .set_modified(file_time);
            if let Err(error) = file.set_times(times) {
                tracing::warn!(
                    "Error while changing metadata date {}: {error}",
                    output.display()
                );
            }
        }
    }
    let channel_id = request
        .message
        .as_deref()
        .map(|message| message.channel_id.to_string())
        .unwrap_or_else(|| crate::download_manager::DEFAULT_CHANNEL_ID.to_string());
    let user_id = request
        .message
        .as_deref()
        .map(|message| message.author.id.to_string())
        .unwrap_or_else(|| {
            // Go stores the bot's own user ID for message-less emoji/sticker
            // downloads (review #28), not an empty string.
            if request.emoji {
                crate::discord::discord_user_id()
            } else {
                String::new()
            }
        });
    let record = DownloadItem {
        url: request.input_url.clone(),
        time: Utc::now(),
        destination: output.to_string_lossy().into_owned(),
        filename: stored_filename.clone(),
        channel_id,
        user_id,
    };
    if let Err(error) = database::db_insert_download(&record) {
        if save {
            if let Err(remove_error) = fs::remove_file(&output) {
                tracing::warn!(
                    "Failed to remove untracked download {}: {remove_error}",
                    output.display()
                );
            }
        }
        return DownloadOutcome::error(DownloadStatus::FailedDatabase, error);
    }
    // The record is persisted: keep the reserved perceptual hash.
    if let Some(reservation) = duplo_reservation.as_mut() {
        reservation.committed = true;
    }

    drop(_guard);
    if !request.emoji {
        maybe_react(&request).await;
    }

    // BUGFIX(review #10): forwarding to configured channels was never
    // implemented even though the GUI exposes the settings.
    if !request.history && !request.emoji {
        let mut channels: Vec<String> = Vec::new();
        if let Some(channel) = request.source.send_file_to_channel.as_ref() {
            if !channel.is_empty() {
                channels.push(channel.clone());
            }
        }
        if let Some(extra) = request.source.send_file_to_channels.as_ref() {
            for channel in extra {
                if !channel.is_empty() && !channels.iter().any(|existing| existing == channel) {
                    channels.push(channel.clone());
                }
            }
        }
        if !channels.is_empty() {
            let caption = request
                .source
                .send_file_caption
                .as_deref()
                .map(|caption| {
                    expand_download_template(
                        caption,
                        &request,
                        &content_kind,
                        &stored_filename,
                        false,
                        Some(output.as_path()),
                    )
                    .replace("\\r", "\r")
                    .replace("\\n", "\n")
                })
                .unwrap_or_default();
            for channel in channels {
                let send_directly = request.source.send_file_directly.unwrap_or(false);
                let result = if send_directly {
                    crate::discord::send_file_to_channel(&channel, &output, &caption).await
                } else {
                    crate::discord::send_download_embed(
                        &channel,
                        &format!("Downloaded: {stored_filename}"),
                        &request.input_url,
                        &caption,
                    )
                    .await
                };
                if let Err(error) = result {
                    tracing::warn!("File log message failed to send: {error}");
                }
            }
        }
    }
    if !request.history {
        tracing::info!(
            "Downloaded {} from {} to {}",
            content_kind.to_uppercase(),
            domain,
            output.display()
        );
    } else {
        tracing::info!(
            "HISTORY downloaded {} from {} to {}",
            content_kind.to_uppercase(),
            domain,
            output.display()
        );
    }
    // BUGFIX(review #10): advance the dashboard's "last download" telemetry
    // and refresh presence after a real-time download, like Go does.
    crate::discord::set_last_download(Utc::now());
    if !request.history {
        crate::discord::set_last_updated(Utc::now());
        if request
            .source
            .presence_enabled
            .unwrap_or(config.presence_enabled)
        {
            crate::discord::update_discord_presence();
        }
    }
    let mut outcome = DownloadOutcome::status(DownloadStatus::Success);
    outcome.bytes_written = if save { total } else { 0 };
    outcome.path = Some(output);
    outcome
}

/// Parse a configured reaction (`name:id`, `<:name:id>`, `a:name:id`, or a
/// unicode emoji) into serenity's reaction type (review #10).
pub fn reaction_type_for(reaction: &str) -> ReactionType {
    let trimmed = reaction.trim().trim_matches(['<', '>']);
    let mut parts = trimmed.rsplitn(3, ':');
    let id = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    let animated = parts.next().is_some_and(|prefix| prefix == "a");
    if !name.is_empty() {
        if let Ok(id) = id.parse::<u64>() {
            if id != 0 {
                return ReactionType::Custom {
                    animated,
                    id: serenity::model::id::EmojiId::new(id),
                    name: Some(name.to_string()),
                };
            }
        }
    }
    ReactionType::Unicode(reaction.to_string())
}

async fn maybe_react(request: &DownloadRequest) {
    let Some(message) = request.message.as_deref() else {
        return;
    };
    let Some(http) = request.http.as_ref() else {
        return;
    };
    let cfg = config::get();
    let enabled = should_react_to_download(request.history, &request.source, &cfg);
    if !enabled {
        return;
    }
    let configured = request
        .source
        .react_when_downloaded_emoji
        .clone()
        .or_else(|| cfg.react_when_downloaded_emoji.clone())
        .filter(|reaction| !reaction.is_empty());
    let reaction = match configured {
        Some(reaction) => reaction,
        None => {
            // Go picks a random eligible custom guild emoji when no explicit
            // reaction is configured (review #10).
            match message.guild_id {
                Some(guild_id) => match crate::discord::get_server(&guild_id.to_string()).await {
                    Ok(guild) => {
                        let emojis: Vec<Option<ReactionEmoji>> = guild
                            .emojis
                            .iter()
                            .map(|emoji| {
                                Some(ReactionEmoji {
                                    id: emoji.id.clone(),
                                    name: emoji.name.clone(),
                                    animated: emoji.animated,
                                })
                            })
                            .collect();
                        let blacklist = request
                            .source
                            .blacklist_react_emojis
                            .clone()
                            .unwrap_or_default();
                        choose_download_reaction(&emojis, &blacklist, &config::default_react())
                    }
                    Err(_) => config::default_react(),
                },
                None => config::default_react(),
            }
        }
    };
    let reaction = reaction_type_for(&reaction);
    if let Err(error) = message.react(http.as_ref(), reaction).await {
        tracing::warn!(
            "Unable to add download reaction to message {}: {error}",
            message.id
        );
    }
}

enum SocialResolver {
    Enabled,
    Unavailable,
    Disabled,
}

fn social_resolver(link: &str, credentials: &config::Credentials) -> Option<SocialResolver> {
    let regexes = common::regexes();
    let (enabled, configured) = if regexes.instagram.is_match(link)
        || regexes.instagram_reel.is_match(link)
        || regexes.instagram_tv.is_match(link)
    {
        (
            credentials.instagram_auth_enabled,
            !credentials.instagram_password.is_empty() || credentials.instagram_totp.is_some(),
        )
    } else if regexes.twitter_status.is_match(link) {
        (
            credentials.twitter_auth_enabled,
            !credentials.twitter_auth_token.is_empty()
                || !credentials.twitter_password.is_empty()
                || !credentials.twitter_username.is_empty(),
        )
    } else {
        return None;
    };
    Some(match (enabled, configured) {
        (Some(false), _) => SocialResolver::Disabled,
        (_, false) => SocialResolver::Unavailable,
        (_, true) => SocialResolver::Enabled,
    })
}

async fn resolve_url(url: &str) -> HashMap<String, String> {
    let regexes = common::regexes();
    if regexes.twitter.is_match(url) {
        return match crate::parse::get_twitter_urls(url) {
            Ok(links) if !links.is_empty() => links,
            Ok(_) => HashMap::from([(url.to_string(), String::new())]),
            Err(error) => {
                tracing::warn!("Twitter media resolution failed for {url}: {error}");
                HashMap::from([(url.to_string(), String::new())])
            }
        };
    }
    if regexes.twitter_status.is_match(url) {
        return match crate::parse::get_twitter_status_urls(url).await {
            Ok(links) => links,
            Err(error) => {
                tracing::warn!("Twitter status media resolution failed for {url}: {error}");
                HashMap::new()
            }
        };
    }
    if regexes.instagram.is_match(url)
        || regexes.instagram_reel.is_match(url)
        || regexes.instagram_tv.is_match(url)
    {
        return match crate::parse::get_instagram_urls(url).await {
            Ok(links) => links,
            Err(error) => {
                tracing::warn!("Instagram media resolution failed for {url}: {error}");
                HashMap::new()
            }
        };
    }
    if regexes.imgur_single.is_match(url) {
        return resolver_or_original(url, crate::parse::get_imgur_single_urls(url));
    }
    if regexes.imgur_album.is_match(url) {
        return resolver_or_original(url, crate::parse::get_imgur_album_urls(url).await);
    }
    if regexes.streamable.is_match(url) {
        return resolver_or_original(url, crate::parse::get_streamable_urls(url).await);
    }
    if regexes.gfycat.is_match(url) {
        return resolver_or_original(url, crate::parse::get_gfycat_urls(url).await);
    }
    if regexes.flickr_photo.is_match(url) {
        return resolver_or_original(url, crate::parse::get_flickr_photo_urls(url).await);
    }
    if regexes.flickr_album.is_match(url) {
        return resolver_or_original(url, crate::parse::get_flickr_album_urls(url).await);
    }
    if regexes.flickr_album_short.is_match(url) {
        return resolver_or_original(url, crate::parse::get_flickr_album_short_urls(url).await);
    }
    if regexes.tistory.is_match(url) {
        return resolver_or_original(url, crate::parse::get_tistory_urls(url));
    }
    if regexes.tistory_legacy.is_match(url) {
        return resolver_or_original(url, crate::parse::get_legacy_tistory_urls(url));
    }
    if regexes.tistory_legacy_with_cdn.is_match(url) {
        return resolver_or_original(url, crate::parse::get_tistory_with_cdn_urls(url));
    }
    if regexes.possible_tistory_site.is_match(url) {
        return resolver_or_original(url, crate::parse::get_possible_tistory_site_urls(url).await);
    }
    if regexes.reddit_post.is_match(url) {
        return resolver_or_original(url, crate::parse::get_reddit_post_urls(url).await);
    }
    HashMap::from([(url.to_string(), String::new())])
}

fn resolver_or_original(
    input_url: &str,
    result: anyhow::Result<HashMap<String, String>>,
) -> HashMap<String, String> {
    match result {
        Ok(links) if !links.is_empty() => links,
        Ok(_) => HashMap::from([(input_url.to_string(), String::new())]),
        Err(error) => {
            tracing::warn!("Media URL resolution failed for {input_url}: {error}");
            HashMap::from([(input_url.to_string(), String::new())])
        }
    }
}

/// Expands each raw message link through the parse module and preserves
/// attachment filenames and IDs over resolver-suggested names.
pub async fn get_links_by_message(message: &Message) -> Vec<FileItem> {
    let source = source_for_message(message, &config::get());
    links_by_message_with_source(message, &source).await.0
}

fn source_allows_link(link: &str, source: &Source, debug: bool) -> bool {
    if source.ignore_emojis.unwrap_or(false)
        && link.starts_with("https://cdn.discordapp.com/emojis/")
        || source.ignore_stickers.unwrap_or(false)
            && link.starts_with("https://media.discordapp.net/stickers/")
    {
        return false;
    }
    let allowed = filter_link_content(link, source.filters.as_ref());
    if !allowed && debug {
        common::log_line(&common::lg(
            "Debug",
            "Message",
            common::yellow,
            "(FILTER) Filter decided to ignore link...",
        ));
    }
    allowed
}

/// Like [`get_links_by_message`], but resolves links with an already resolved
/// source instead of recomputing it from the global configuration (the
/// caller may have resolved it with channel/category context). Also reports
/// whether any eligible link needs a resolver with missing credentials.
pub(crate) async fn links_by_message_with_source(
    message: &Message,
    source: &Source,
) -> (Vec<FileItem>, bool) {
    let cfg = config::get();
    let channel_id = message.channel_id.to_string();
    let allow_duplicates = source
        .save_possible_duplicates
        .unwrap_or(cfg.save_possible_duplicates);
    let mut resolved = Vec::new();
    let mut complete = true;
    for raw in get_raw_links(message) {
        if !source_allows_link(&raw.link, source, cfg.debug) {
            continue;
        }
        // BUGFIX: filtered or disabled integrations must not hold history
        // checkpoints. An eligible link can still be retried after setup.
        match social_resolver(&raw.link, &cfg.credentials) {
            Some(SocialResolver::Disabled) => continue,
            Some(SocialResolver::Unavailable) => {
                complete = false;
                continue;
            }
            _ => {}
        }
        for (link, suggested) in resolve_url(&raw.link).await {
            if link.is_empty()
                || !source_allows_link(&link, source, cfg.debug)
                || (!allow_duplicates && database::db_has_download(&link, &channel_id))
            {
                continue;
            }
            resolved.push(FileItem {
                link,
                filename: if raw.filename.is_empty() {
                    suggested
                } else {
                    raw.filename.clone()
                },
                attachment_id: raw.attachment_id.clone(),
                time: raw.time,
            });
        }
    }
    let mut seen = HashSet::new();
    resolved.retain(|item| seen.insert(item.link.clone()));
    resolved.sort_by(|left, right| left.link.cmp(&right.link));
    (resolved, complete)
}

/// Resolves a message's links and submits them to the shared bounded
/// download-manager queue. `http` is optional and enables download reactions.
pub async fn enqueue_message_downloads(
    message: Arc<Message>,
    http: Option<Arc<Http>>,
    history: bool,
) -> usize {
    let cfg = config::get();
    let category_id = if let Some(http) = http.as_ref() {
        match message.channel_id.to_channel(http.as_ref()).await {
            Ok(channel) => channel
                .guild()
                .and_then(|guild_channel| guild_channel.parent_id)
                .map(|category| category.to_string()),
            Err(error) => {
                tracing::debug!(
                    "Unable to resolve category for channel {}: {error}",
                    message.channel_id
                );
                None
            }
        }
    } else {
        None
    };
    let resolved = resolve_source_for_message(&message, category_id.as_deref(), &cfg);
    // BUGFIX(review-2026-12): do not fall back to the default source when a
    // message is blacklisted or matched no source rule.
    if !resolved_source_allows_download(&resolved) {
        return 0;
    }
    let source = resolved.source;
    let destination = resolve_destination(&source);
    let (links, _) = links_by_message_with_source(&message, &source).await;
    let mut queued = 0;
    for item in links {
        let request = DownloadRequest {
            input_url: item.link.clone(),
            suggested_filename: item.filename,
            destination: destination.clone(),
            message: Some(Arc::clone(&message)),
            file_time: item.time,
            start_time: Utc::now(),
            history,
            emoji: false,
            manual: false,
            attachment_id: item.attachment_id,
            source: source.clone(),
            http: http.clone(),
        };
        let channel_id = download_request_channel_id(&request);
        let accepted = crate::download_manager::queue_real_time_download(
            &item.link,
            &channel_id,
            move || async move {
                let _ = perform_download(request).await;
            },
        )
        .await;
        if accepted {
            queued += 1;
        }
    }
    queued
}

fn resolved_source_allows_download(resolved: &ResolvedSource) -> bool {
    resolved.matched && !resolved.blocked
}

/// Direct single-URL download entry point used by history/manual callers that
/// already own the URL and do not need message link collection.
pub async fn download_one(request: DownloadRequest) -> DownloadOutcome {
    let started = Instant::now();
    let outcome = perform_download(request).await;
    if outcome.status == DownloadStatus::Success {
        tracing::debug!("Download completed in {:?}", started.elapsed());
    }
    outcome
}

/// Formats status text consistently for command/logging consumers.
pub fn get_download_status(status: DownloadStatus) -> &'static str {
    status.label()
}

/// Normalize Discord CDN URLs using the database's canonical URL semantics.
pub fn normalize_download_url(input_url: &str) -> String {
    database::normalize_download_url(input_url)
}

/// Construct a standalone emoji/sticker request using configured targets.
pub fn emoji_request(url: &str, filename: &str, destination: &Path) -> DownloadRequest {
    let cfg = config::get();
    let mut source = cfg.all.clone().unwrap_or_default();
    config::source_default(&mut source, &cfg);
    DownloadRequest {
        input_url: url.to_string(),
        suggested_filename: filename.to_string(),
        destination: destination.to_path_buf(),
        message: None,
        file_time: Utc::now(),
        start_time: Utc::now(),
        history: false,
        emoji: true,
        manual: true,
        attachment_id: String::new(),
        source,
        http: None,
    }
}

/// Channel scope for coalescing a request (Go
/// `downloadRequestChannelID`): the message's channel, or the default
/// `"0"` scope for message-less (emoji/manual) requests.
pub fn download_request_channel_id(request: &DownloadRequest) -> String {
    match request.message.as_deref() {
        Some(message) => {
            let channel_id = message.channel_id.to_string();
            if channel_id.is_empty() {
                crate::download_manager::DEFAULT_CHANNEL_ID.to_string()
            } else {
                channel_id
            }
        }
        None => crate::download_manager::DEFAULT_CHANNEL_ID.to_string(),
    }
}

/// Coalescing key for a whole request (Go `downloadRequestQueueKey`).
pub fn download_request_queue_key(request: &DownloadRequest) -> String {
    crate::download_manager::download_queue_key(
        &request.input_url,
        &download_request_channel_id(request),
    )
}

/// A cheap check exposed to callers that need Go-compatible URL deduping
/// before queueing.
pub fn already_downloaded(url: &str, channel_id: &str) -> bool {
    database::db_has_download(url, channel_id)
}

/// Returns a parsed URL's hostname, with the same scheme validation used by
/// the actual transfer.
pub fn download_domain(url: &str) -> anyhow::Result<String> {
    hostname(url)
}

/// Resolve the default per-source destination, making the helper public for
/// history and manual-download dispatch.
pub fn destination_for_message(message: &Message) -> PathBuf {
    resolve_destination(&source_for_message(message, &config::get()))
}

/// Returns whether a domain is allowed by a source's current filters.
pub fn source_domain_allowed(source: &Source, domain: &str) -> bool {
    domain_allowed(domain, source.filters.as_ref())
}

/// Keep the ID conversion explicit at the module boundary for history jobs.
pub fn guild_id_string(guild_id: Option<GuildId>) -> String {
    guild_id.map(|id| id.to_string()).unwrap_or_default()
}

/// Retry-aware bounded HTTP downloader's timeout as used by downstream
/// diagnostics.
pub fn configured_timeout() -> Duration {
    common::safe_configured_duration(config::get().download_timeout, Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_logging_uses_source_override_for_live_and_history_downloads() {
        let config = Config {
            output_history_errors: false,
            ..Default::default()
        };
        let source = Source::default();
        assert!(
            !should_log_download_error(&source, DownloadStatus::FailedNotFound, &config),
            "global outputHistoryErrors=false was ignored"
        );
        assert!(
            !should_log_download_error(&source, DownloadStatus::FailedForbidden, &config),
            "outputHistoryErrors=false did not gate live HTTP status logs"
        );
        assert!(
            should_log_download_error(
                &Source {
                    output_history_errors: Some(true),
                    ..Default::default()
                },
                DownloadStatus::FailedForbidden,
                &config
            ),
            "source outputHistoryErrors=true did not override the global setting"
        );
        assert!(
            !should_log_download_error(
                &Source {
                    output_history_errors: Some(false),
                    ..Default::default()
                },
                DownloadStatus::FailedHttpCode,
                &Config {
                    output_history_errors: true,
                    ..Default::default()
                }
            ),
            "source outputHistoryErrors=false did not override the global setting"
        );
        assert!(
            should_log_download_error(&source, DownloadStatus::FailedRequest, &config),
            "outputHistoryErrors suppressed a non-HTTP error"
        );
    }

    #[test]
    fn cdn_signatures_normalize_through_database() {
        let first = normalize_download_url(
            "https://cdn.discordapp.com/attachments/1/2/file.png?ex=a&is=b&hm=c",
        );
        let second = normalize_download_url(
            "https://cdn.discordapp.com/attachments/1/2/file.png?ex=x&is=y&hm=z",
        );
        assert_eq!(first, second);
    }

    #[test]
    fn linkifier_finds_message_urls() {
        let mut links = Vec::new();
        append_text_links(&mut links, "file: https://example.com/a.png", Utc::now());
        assert!(
            links
                .iter()
                .any(|item| item.link == "https://example.com/a.png")
        );
    }

    // Regression: link extraction must honour the source the caller already
    // resolved instead of resolving it again from the global configuration.
    #[tokio::test]
    async fn link_extraction_uses_the_supplied_source() {
        let _guard = crate::common::test_support::lock_global_state();
        let message = crate::common::test_support::test_message(
            "333",
            "222",
            "https://example.com/keep.png https://example.com/drop.png",
        );
        let source = Source {
            filters: Some(SourceFilters {
                blocked_link_content: Some(vec!["drop".to_string()]),
                ..SourceFilters::default()
            }),
            ..Source::default()
        };
        let (links, complete) = links_by_message_with_source(&message, &source).await;
        assert!(complete);
        assert!(
            links.iter().any(|item| item.link.contains("keep")),
            "allowed link was dropped: {links:?}"
        );
        assert!(
            !links.iter().any(|item| item.link.contains("drop")),
            "blocked link was kept: {links:?}"
        );
    }

    // Regression for review #29b: trailing punctuation is trimmed like
    // xurls, but balanced brackets that belong to the URL are kept.
    #[test]
    fn link_trimmer_keeps_balanced_brackets() {
        assert_eq!(
            trim_url_trailing_punctuation(
                "https://en.wikipedia.org/wiki/Rust_(programming_language)"
            ),
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(
            trim_url_trailing_punctuation("https://example.com/a.png)."),
            "https://example.com/a.png"
        );
        assert_eq!(
            trim_url_trailing_punctuation("https://example.com/a.png,"),
            "https://example.com/a.png"
        );
        assert_eq!(
            trim_url_trailing_punctuation("https://example.com/[bracketed]"),
            "https://example.com/[bracketed]"
        );
    }

    // Regression: Go extracts text links with `xurls.Strict` (old/downloads.go),
    // whose end character class is the IRI character set minus Unicode "Other
    // Punctuation" (`allowedUcsCharMinusPunc` in the cached xurls unicode.go).
    // linkify instead accepts a trailing `。`/`，`/`！`/`？`/`…`, turning a
    // valid URL followed by CJK sentence punctuation into a broken link.
    #[test]
    fn link_extraction_drops_trailing_unicode_sentence_punctuation() {
        for (text, expected) in [
            (
                "詳細は https://example.com/page。",
                "https://example.com/page",
            ),
            (
                "链接 https://example.com/page，",
                "https://example.com/page",
            ),
            ("https://example.com/page！", "https://example.com/page"),
            ("https://example.com/page？", "https://example.com/page"),
            ("https://example.com/page…", "https://example.com/page"),
        ] {
            let mut links = Vec::new();
            append_text_links(&mut links, text, Utc::now());
            assert_eq!(
                links.first().map(|item| item.link.as_str()),
                Some(expected),
                "text {text:?}"
            );
        }

        // xurls keeps closing brackets and quotes: they are end characters.
        for text in [
            "https://example.com/page）",
            "https://example.com/page」",
            "https://example.com/page”",
        ] {
            let mut links = Vec::new();
            append_text_links(&mut links, text, Utc::now());
            assert_eq!(
                links.first().map(|item| item.link.as_str()),
                Some(text),
                "text {text:?}"
            );
        }
    }

    // Regression for review #27: the retry backoff must observe shutdown.
    #[tokio::test]
    async fn retry_backoff_observes_shutdown() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = crate::history::runtime_is_stopping();
        crate::history::set_runtime_stopping(true);
        let started = std::time::Instant::now();
        let stopped = wait_for_retry_or_stop(Duration::from_secs(60)).await;
        let elapsed = started.elapsed();
        crate::history::set_runtime_stopping(previous);
        assert!(stopped, "retry wait did not observe shutdown");
        assert!(
            elapsed < Duration::from_millis(200),
            "retry wait blocked for {elapsed:?}"
        );
    }

    // Regression for review3 #4: reserved/non-global literals are rejected,
    // not just private/loopback/link-local ones.
    #[test]
    fn reserved_addresses_are_not_public_unicast() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        for reserved in [
            "240.0.0.1",
            "241.0.0.1",
            "248.0.0.1",
            "254.0.0.1",
            "255.0.0.1",
            "192.0.0.8",
            "192.88.99.1",
            "198.18.0.1",
            "203.0.113.9",
            "100.64.0.1",
            "127.0.0.1",
            "10.0.0.1",
        ] {
            let ip: Ipv4Addr = reserved.parse().expect("ipv4");
            assert!(
                !is_public_unicast(IpAddr::V4(ip)),
                "accepted non-public address {reserved}"
            );
        }
        assert!(is_public_unicast(IpAddr::V4(Ipv4Addr::new(
            93, 184, 216, 34
        ))));
        assert!(!is_public_unicast(IpAddr::V6(
            "2001:db8::1".parse::<Ipv6Addr>().expect("ipv6")
        )));
    }

    // Regression for review-2026-12 finding #1: reject IPv6 transition and
    // special-purpose ranges that are not safe public download destinations.
    #[test]
    fn non_global_ipv6_ranges_are_not_public_unicast() {
        use std::net::Ipv6Addr;
        for address in [
            "2002:7f00:1::1",                       // 6to4 embedding 127.0.0.1
            "2001:0:4136:e378:8000:63bf:3fff:fdd2", // Teredo
            "fec0::1",                              // site-local
            "3fff::1",                              // documentation
            "100::1",                               // discard-only
        ] {
            let ip: Ipv6Addr = address.parse().expect("ipv6");
            assert!(
                !is_public_unicast(IpAddr::V6(ip)),
                "accepted non-public IPv6 address {address}"
            );
        }
        assert!(is_public_unicast(IpAddr::V6(
            "2606:4700:4700::1111".parse().expect("public ipv6")
        )));
    }

    // Regression for review3 #12: root destinations are rejected like Go
    // (empty and filesystem separator), including Windows drive/UNC roots.
    #[test]
    fn root_destinations_are_rejected() {
        use std::path::Path;
        assert!(destination_is_root(Path::new("")));
        assert!(destination_is_root(Path::new("/")));
        #[cfg(windows)]
        {
            for root in [
                "\\",
                "C:\\",
                "C:/",
                "\\\\server\\share\\",
                "\\\\server\\share",
            ] {
                assert!(destination_is_root(Path::new(root)), "accepted root {root}");
            }
        }
        for safe in [
            ".",
            "downloads",
            "/tmp/downloads",
            "relative/sub",
            "C:/downloads",
        ] {
            assert!(
                !destination_is_root(Path::new(safe)),
                "rejected safe path {safe}"
            );
        }
    }

    // Regression for review3 #17/#18: full MIME sniffing drives the
    // suggested extension, and Go's filepath.Ext handles dotfiles.
    #[test]
    fn content_type_and_extension_match_go() {
        let gif = content_type_base(b"GIF89a......", None);
        assert_eq!(gif.mime, "image/gif");
        assert_eq!(gif.base, "image");
        assert_eq!(mime_extension(&gif.mime), Some(".gif"));

        let jpeg = content_type_base(&[0xff, 0xd8, 0xff, 0x00], None);
        assert_eq!(jpeg.mime, "image/jpeg");
        assert_eq!(mime_extension(&jpeg.mime), Some(".jpg"));

        let webp = content_type_base(b"RIFF....WEBP", None);
        assert_eq!(webp.mime, "image/webp");

        let html = content_type_base(b"<!doctype html><html>", None);
        assert!(html.is_html);
        assert_eq!(html.mime, "text/html");

        assert_eq!(extension(".bashrc"), ".bashrc");
        assert_eq!(extension(".gitignore"), ".gitignore");
        assert_eq!(extension("PHOTO.JPG"), ".jpg");
        assert_eq!(extension(".tar.gz"), ".gz");
        assert_eq!(extension("noext"), "");
        assert_eq!(extension("."), ".");
    }

    // Regression for review3 #6: the perceptual duplicate filter hashes
    // images, compares them, and only keeps a reserved hash once committed.
    #[test]
    fn duplo_hash_and_reservation_round_trip() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_catalog = database::with_duplo_catalog(|catalog| std::mem::take(catalog));
        database::with_duplo_catalog(|catalog| *catalog = Some(database::DuploCatalog::new()));

        let mut image = image::RgbaImage::new(16, 16);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 10) as u8, (y * 10) as u8, 128, 255]);
        }
        let first = duplo_hash(&image::DynamicImage::ImageRgba8(image.clone()));
        let second = duplo_hash(&image::DynamicImage::ImageRgba8(image));
        assert_eq!(duplo_score(&first, &second), 0.0, "identical images differ");

        let mut other = image::RgbaImage::new(16, 16);
        for (x, y, pixel) in other.enumerate_pixels_mut() {
            *pixel = image::Rgba([((15 - x) * 17) as u8, 0, ((y * 13) % 255) as u8, 255]);
        }
        let different = duplo_hash(&image::DynamicImage::ImageRgba8(other));
        assert!(duplo_score(&first, &different) > 0.0);

        database::with_duplo_catalog(|catalog| {
            catalog.as_mut().expect("catalog").add(9, first.clone())
        });
        {
            let _reservation = DuploReservation {
                id: 9,
                committed: false,
            };
        }
        assert!(
            database::with_duplo_catalog(|catalog| {
                catalog
                    .as_ref()
                    .and_then(|catalog| catalog.get(9))
                    .is_none()
            }),
            "uncommitted hash was kept"
        );

        database::with_duplo_catalog(|catalog| {
            catalog.as_mut().expect("catalog").add(10, first.clone())
        });
        {
            let mut reservation = DuploReservation {
                id: 10,
                committed: false,
            };
            reservation.committed = true;
        }
        assert!(
            database::with_duplo_catalog(|catalog| {
                catalog
                    .as_ref()
                    .and_then(|catalog| catalog.get(10))
                    .is_some()
            }),
            "committed hash was removed"
        );

        database::with_duplo_catalog(|catalog| *catalog = previous_catalog);
    }

    #[test]
    fn validates_http_schemes_and_domains() {
        assert!(download_domain("https://cdn.discordapp.com/a.png").is_ok());
        assert!(download_domain("file:///C:/secret").is_err());
        let filters = SourceFilters {
            allowed_domains: Some(vec!["cdn.discordapp.com".to_string()]),
            ..SourceFilters::default()
        };
        assert!(domain_allowed("cdn.discordapp.com", Some(&filters)));
        assert!(!domain_allowed("example.com", Some(&filters)));
    }

    fn base_request(input_url: &str) -> DownloadRequest {
        DownloadRequest {
            input_url: input_url.to_string(),
            suggested_filename: String::new(),
            destination: PathBuf::from("."),
            message: None,
            file_time: Utc::now(),
            start_time: Utc::now(),
            history: false,
            emoji: true,
            manual: true,
            attachment_id: String::new(),
            source: Source::default(),
            http: None,
        }
    }

    fn message_with_embeds(embeds_json: &str) -> Message {
        let raw = format!(
            r#"{{"id":"111","channel_id":"222","author":{{"id":"333","username":"tester","discriminator":"0","avatar":null}},"content":"hello","timestamp":"2024-01-01T00:00:00+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"mention_channels":[],"attachments":[],"embeds":{embeds_json},"pinned":false,"type":0}}"#
        );
        serde_json::from_str(&raw).expect("test message deserializes")
    }

    // Regression for review #10: the filename template expands the full Go
    // key set and honours the configured filename date format.
    #[test]
    fn filename_template_expands_go_keys_and_date_format() {
        let _guard = crate::common::test_support::lock_global_state();
        let mut message = crate::common::test_support::test_message("333", "222", "hello world");
        message.id = serenity::model::id::MessageId::new(333);
        let mut request = base_request("https://example.com/a.png");
        request.emoji = false;
        request.message = Some(Arc::new(message));
        request.suggested_filename = "original.png".to_string();
        request.attachment_id = "444".to_string();
        request.file_time = DateTime::parse_from_rfc3339("2024-05-06T07:08:09Z")
            .expect("timestamp")
            .with_timezone(&Utc);
        request.source.filename_format = Some(
            "{{username}}-{{channelID}}-{{messageID}}-{{attachmentID}}-{{date}}-{{domain}}-{{file}}"
                .to_string(),
        );
        request.source.filename_date_format = Some("2006-01-02".to_string());
        let formatted = filename_template("file.png", &request, "image");
        assert!(
            formatted.contains("tester"),
            "username missing: {formatted}"
        );
        assert!(formatted.contains("222"), "channel ID missing: {formatted}");
        assert!(formatted.contains("333"), "message ID missing: {formatted}");
        assert!(
            formatted.contains("444"),
            "attachment ID missing: {formatted}"
        );
        assert!(
            formatted.contains("2024-05-06"),
            "date format ignored: {formatted}"
        );
        assert!(
            formatted.contains("example.com"),
            "domain missing: {formatted}"
        );
        assert!(formatted.contains("file.png"), "file missing: {formatted}");
    }

    // Regression for review3 #13: {{fileType}} is the extension in
    // filenames and the content kind + "s" in subfolders.
    #[test]
    fn file_type_key_is_extension_for_filenames_and_kind_for_subfolders() {
        let _guard = crate::common::test_support::lock_global_state();
        let mut request = base_request("https://example.com/photo.jpg");
        request.source.filename_format = Some("{{fileType}}_{{file}}".to_string());
        let formatted = filename_template("photo.jpg", &request, "image");
        assert!(formatted.starts_with(".jpg_photo"), "got {formatted}");

        let components = subfolder_components(
            &Source {
                subfolders: Some(vec!["{{fileType}}".to_string()]),
                ..Source::default()
            },
            "image",
            &request,
        );
        assert_eq!(components.first().map(String::as_str), Some("images"));
    }

    // Regression for review3 #14: {{downloadTime}} measures from the request
    // start time, not from when the template happens to be rendered.
    #[test]
    fn download_time_keys_use_request_start_time() {
        let _guard = crate::common::test_support::lock_global_state();
        let mut request = base_request("https://example.com/a.png");
        request.source.filename_format = Some("{{downloadTime}}-{{downloadTimeLong}}".to_string());
        request.start_time = Utc::now() - chrono::Duration::hours(2);
        let formatted = filename_template("file.png", &request, "image");
        assert!(
            formatted.contains('h'),
            "short duration missing: {formatted}"
        );
        assert!(
            formatted.contains("hour"),
            "long duration missing: {formatted}"
        );
    }

    // Regression for review3 #15: forwarded-message links keep the original
    // message timestamp instead of the snapshot's own timestamp.
    #[test]
    fn snapshot_links_use_original_message_time() {
        let snapshot: MessageSnapshot = serde_json::from_value(serde_json::json!({
            "content": "https://example.com/forwarded",
            "timestamp": "2020-01-01T00:00:00+00:00",
            "edited_timestamp": null,
            "mentions": [],
            "attachments": [],
            "embeds": [],
            "type": 0
        }))
        .expect("snapshot deserializes");
        let time = DateTime::parse_from_rfc3339("2024-05-06T07:08:09Z")
            .expect("time")
            .with_timezone(&Utc);
        let mut links = Vec::new();
        append_snapshot_links(&mut links, &snapshot, time);
        assert!(!links.is_empty(), "no snapshot links found");
        assert!(
            links.iter().all(|item| item.time == time),
            "snapshot timestamp leaked into link times"
        );
    }

    // Regression for review3 #16: {{embedDesc}} comes from the first embed
    // even when its description is empty.
    #[test]
    fn embed_desc_uses_first_embed() {
        let message = message_with_embeds(r#"[{"description":null},{"description":"later"}]"#);
        assert_eq!(first_embed_description(&message), Some(""));
        let message = message_with_embeds(r#"[{"description":"first"},{"description":"later"}]"#);
        assert_eq!(first_embed_description(&message), Some("first"));
        let message = message_with_embeds("[]");
        assert_eq!(first_embed_description(&message), None);
    }

    // Regression for review #10: without a Discord session the name keys fall
    // back to the raw IDs exactly like Go's getChannel/getServer failures.
    #[test]
    fn download_template_name_keys_fall_back_to_ids_without_session() {
        let _guard = crate::common::test_support::lock_global_state();
        let mut message = crate::common::test_support::test_message("333", "222", "hello");
        message.guild_id = Some(serenity::model::id::GuildId::new(444));
        let mut request = base_request("https://example.com/a.png");
        request.emoji = false;
        request.message = Some(Arc::new(message));
        request.source.filename_format =
            Some("{{channelName}}-{{serverName}}-{{categoryID}}-{{categoryName}}".to_string());
        let formatted = filename_template("file.png", &request, "image");
        assert!(
            formatted.contains("222"),
            "channel fallback missing: {formatted}"
        );
        assert!(
            formatted.contains("444"),
            "server fallback missing: {formatted}"
        );
    }

    // Regression for review #10: {{msgContent}} expands mentions like Go's
    // ContentWithMoreMentionsReplaced instead of leaving raw <@id> tags.
    #[test]
    fn link_log_message_content_replaces_mentions() {
        let mut message =
            crate::common::test_support::test_message("333", "222", "<@555> and <@&777>");
        message.mentions = vec![crate::common::test_support::test_user("555")];
        message.mention_roles = vec![serenity::model::id::RoleId::new(777)];
        let replaced = content_with_more_mentions_replaced(&message);
        assert_eq!(replaced, "@tester and @777");
    }

    #[test]
    fn file_size_template_matches_go_humanize() {
        assert_eq!(humanize_bytes(0), "0 B");
        assert_eq!(humanize_bytes(5), "5 B");
        assert_eq!(humanize_bytes(500), "500 B");
        assert_eq!(humanize_bytes(1000), "1.0 kB");
        assert_eq!(humanize_bytes(1500), "1.5 kB");
        assert_eq!(humanize_bytes(10_000), "10 kB");
        assert_eq!(humanize_bytes(1_000_000), "1.0 MB");
    }

    #[test]
    fn download_template_expands_generic_keys_and_real_file_size() {
        let request = base_request("https://example.com/a.png");
        // Without a saved file the stat fails, exactly like Go.
        let no_file =
            expand_download_template("{{fileSize}}", &request, ".png", "a.png", false, None);
        assert_eq!(no_file, "unknown");

        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        std::io::Write::write_all(&mut file, &[0u8; 1500]).expect("write temp file");
        let with_file = expand_download_template(
            "{{fileSize}}",
            &request,
            ".png",
            "a.png",
            false,
            Some(file.path()),
        );
        assert_eq!(with_file, "1.5 kB");

        // Go's dataKeysDownload ends with dataKeys, so the generic keys are
        // expanded after the download-specific ones.
        let generic = expand_download_template("{{count}}", &request, ".png", "a.png", false, None);
        assert!(
            !generic.contains("{{count}}"),
            "generic key left literal: {generic}"
        );
    }

    // Regression for review #10: link logs expand download-status keys.
    #[test]
    fn download_status_keys_expand_in_link_logs() {
        let request = base_request("https://example.com/a.png");
        let outcome = DownloadOutcome {
            status: DownloadStatus::Success,
            bytes_written: 10,
            path: Some(PathBuf::from("out").join("sub").join("file.png")),
            error: None,
            retry_after: Duration::ZERO,
            attempts: 1,
        };
        let expanded = expand_download_status(
            "{{downloadStatus}}|{{downloadStatusLong}}|{{downloadFilename}}|{{downloadExt}}|{{downloadPath}}",
            &request,
            &outcome,
        );
        assert_eq!(
            expanded,
            format!(
                "DOWNLOADED|Succeeded|file.png|.png|{}",
                PathBuf::from("out").join("sub").display()
            )
        );
        assert_eq!(DownloadStatus::FailedRequest.short_label(), "FAILED");
        assert_eq!(DownloadStatus::SkippedDuplicate.short_label(), "SKIPPED");
    }

    // Regression for review #10: custom emoji reactions are not sent as text.
    #[test]
    fn reaction_type_parses_custom_and_unicode() {
        match reaction_type_for("blob:123456789012345678") {
            ReactionType::Custom { id, name, animated } => {
                assert_eq!(id.get(), 123456789012345678);
                assert_eq!(name.as_deref(), Some("blob"));
                assert!(!animated);
            }
            other => panic!("expected custom reaction, got {other:?}"),
        }
        match reaction_type_for("👍") {
            ReactionType::Unicode(value) => assert_eq!(value, "👍"),
            other => panic!("expected unicode reaction, got {other:?}"),
        }
    }

    // Regression for review #10: subfolders share the full template key set.
    #[test]
    fn subfolder_template_expands_full_key_set() {
        let mut message = crate::common::test_support::test_message("333", "222", "hello");
        message.id = serenity::model::id::MessageId::new(333);
        let mut request = base_request("https://example.com/a.png");
        request.emoji = false;
        request.message = Some(Arc::new(message));
        let source = Source {
            subfolders: Some(vec![
                "{{fileType}}".to_string(),
                "{{username}}".to_string(),
                "{{messageID}}".to_string(),
            ]),
            ..Source::default()
        };
        assert_eq!(
            subfolder_components(&source, "image", &request),
            vec![
                "images".to_string(),
                "tester".to_string(),
                "333".to_string()
            ]
        );
    }

    #[test]
    fn response_retry_after_seconds_and_cap() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Retry-After",
            reqwest::header::HeaderValue::from_static("1.5"),
        );
        assert_eq!(response_retry_after(&headers), Duration::from_millis(1500));

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Retry-After",
            reqwest::header::HeaderValue::from_static("999999999999"),
        );
        assert_eq!(response_retry_after(&headers), Duration::from_secs(300));

        assert_eq!(
            response_retry_after(&reqwest::header::HeaderMap::new()),
            Duration::ZERO
        );
    }

    // Regression for review-2026-12 finding #6: Go's http.ParseTime accepts
    // RFC 850 and ANSI C dates in addition to RFC 1123.
    #[test]
    fn retry_after_parses_rfc850_and_asctime_dates() {
        for value in ["Sunday, 06-Nov-94 08:49:37 GMT", "Sun Nov  6 08:49:37 1994"] {
            let parsed = parse_http_retry_date(value).expect("HTTP date should parse");
            assert_eq!(
                parsed.format("%Y-%m-%d %H:%M:%S").to_string(),
                "1994-11-06 08:49:37"
            );
        }
    }

    #[test]
    fn bounded_retry_delay_is_capped_by_timeout() {
        assert_eq!(
            bounded_download_retry_delay(Duration::from_secs(3600), 7),
            Duration::from_secs(7)
        );
        assert_eq!(
            bounded_download_retry_delay(Duration::from_secs(3600), 0),
            Duration::from_secs(30)
        );
        assert_eq!(
            bounded_download_retry_delay(Duration::ZERO, 7),
            Duration::from_secs(1)
        );
        assert_eq!(
            bounded_download_retry_delay(Duration::from_secs(5), 7),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn effective_retry_attempts_are_bounded() {
        assert_eq!(effective_download_retry_attempts(-1), 1);
        assert_eq!(effective_download_retry_attempts(1), 1);
        assert_eq!(effective_download_retry_attempts(5), 5);
        assert_eq!(
            effective_download_retry_attempts(1_000_000),
            config::MAX_CONFIG_DOWNLOAD_RETRY
        );
    }

    #[test]
    fn download_status_retryable_matches_go() {
        for status in [
            DownloadStatus::FailedHttpCode,
            DownloadStatus::FailedRequest,
            DownloadStatus::FailedResponse,
            DownloadStatus::FailedRead,
            DownloadStatus::FailedWrite,
        ] {
            assert!(status.is_retryable(), "expected {status:?} to be retryable");
        }
        for status in [
            DownloadStatus::FailedForbidden,
            DownloadStatus::FailedNotFound,
            DownloadStatus::FailedInvalidPath,
            DownloadStatus::FailedCreatingSubfolder,
            DownloadStatus::FailedTooLarge,
            DownloadStatus::FailedDatabase,
            DownloadStatus::Success,
            DownloadStatus::SkippedDuplicate,
        ] {
            assert!(
                !status.is_retryable(),
                "expected {status:?} to be permanent"
            );
        }
    }

    // Regression for review-2026-12 finding #2: only a matched, unblocked
    // message source may be submitted to the download queue.
    #[test]
    fn source_resolution_blocks_unmatched_and_blacklisted_messages() {
        assert!(!resolved_source_allows_download(&ResolvedSource {
            source: Source::default(),
            matched: false,
            blocked: false,
        }));
        assert!(!resolved_source_allows_download(&ResolvedSource {
            source: Source::default(),
            matched: true,
            blocked: true,
        }));
        assert!(resolved_source_allows_download(&ResolvedSource {
            source: Source::default(),
            matched: true,
            blocked: false,
        }));
    }

    // Regression for review-2026-12 finding #3: extension policies see the
    // normalized JPEG extension, matching Go's ordering.
    #[test]
    fn jpeg_alias_extension_filters_use_jpg() {
        let filters = SourceFilters {
            allowed_extensions: Some(vec![".jpg".to_string()]),
            ..SourceFilters::default()
        };
        for filename in ["photo.jfif", "photo.jpglarge", "photo.jpeglarge"] {
            let mut ext = extension(filename);
            assert!(normalize_jpeg_extension(&mut ext));
            assert_eq!(ext, ".jpg");
            assert!(extension_allowed(&ext, Some(&filters)));
        }

        let filters = SourceFilters {
            blocked_extensions: Some(vec![".jpg".to_string()]),
            ..SourceFilters::default()
        };
        let mut ext = extension("photo.jfif");
        normalize_jpeg_extension(&mut ext);
        assert!(!extension_allowed(&ext, Some(&filters)));
    }

    // Regression for review3 #10: only 403/404 are permanent HTTP failures;
    // every other non-2xx is the retryable bad-code status like Go.
    #[test]
    fn http_statuses_map_like_go() {
        use axum::http::StatusCode;
        assert_eq!(
            http_status_download_status(StatusCode::FORBIDDEN),
            DownloadStatus::FailedForbidden
        );
        assert_eq!(
            http_status_download_status(StatusCode::NOT_FOUND),
            DownloadStatus::FailedNotFound
        );
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::IM_A_TEAPOT,
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let mapped = http_status_download_status(status);
            assert_eq!(
                mapped,
                DownloadStatus::FailedHttpCode,
                "{status} mapped to {mapped:?}"
            );
            assert!(mapped.is_retryable(), "{status} must be retried like Go");
        }
    }

    #[test]
    fn valid_download_url_requires_http_host() {
        for input in [
            "file:///C:/secret.txt",
            "/relative/path",
            "javascript:alert(1)",
            "https:///missing-host",
        ] {
            assert!(
                hostname(input).is_err(),
                "hostname({input:?}) unexpectedly succeeded"
            );
        }
        for input in [
            "https://example.com/file.png",
            "http://127.0.0.1:8080/file",
            "HTTPS://EXAMPLE.COM/%E6%97%A5%E6%9C%AC%E8%AA%9E.png",
        ] {
            let parsed = Url::parse(input).expect("URL parses");
            assert_eq!(parsed.scheme(), parsed.scheme().to_ascii_lowercase());
            assert!(hostname(input).is_ok(), "hostname({input:?}) failed");
        }
    }

    #[test]
    fn download_domain_allowed_matches_go_filters() {
        let filters = SourceFilters {
            allowed_domains: Some(vec!["cdn.example.com".to_string()]),
            blocked_domains: Some(vec!["bad.example.com".to_string()]),
            ..SourceFilters::default()
        };
        assert!(domain_allowed("CDN.EXAMPLE.COM", Some(&filters)));
        assert!(!domain_allowed("bad.example.com", Some(&filters)));
        assert!(!domain_allowed("other.example.com", Some(&filters)));
    }

    #[test]
    fn should_log_link_status_honors_both_flags() {
        let mut log = SourceLog {
            log_downloads: Some(false),
            log_failures: Some(true),
            ..SourceLog::default()
        };
        assert!(!should_log_link_status(DownloadStatus::Success, Some(&log)));
        assert!(should_log_link_status(
            DownloadStatus::FailedHttpCode,
            Some(&log)
        ));

        log.log_downloads = Some(true);
        log.log_failures = Some(false);
        assert!(should_log_link_status(DownloadStatus::Success, Some(&log)));
        assert!(!should_log_link_status(
            DownloadStatus::FailedHttpCode,
            Some(&log)
        ));

        assert!(!should_log_link_status(DownloadStatus::Success, None));
    }

    #[test]
    fn download_request_queue_key_supports_message_less_downloads() {
        let mut request = base_request("https://cdn.discordapp.com/emojis/123");
        assert_eq!(
            download_request_queue_key(&request),
            crate::download_manager::download_queue_key(
                &request.input_url,
                crate::download_manager::DEFAULT_CHANNEL_ID,
            )
        );

        request.message = Some(Arc::new(message_with_embeds("[]")));
        assert_eq!(
            download_request_queue_key(&request),
            crate::download_manager::download_queue_key(&request.input_url, "222")
        );
    }

    #[test]
    fn percent_decode_does_not_panic_on_multibyte_utf8() {
        // A `%` followed by a multi-byte character must be passed through
        // instead of slicing the string in the middle of a character.
        assert_eq!(percent_decode("%日"), "%日");
        assert_eq!(percent_decode("%é"), "%é");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%E6%97%A5"), "日");
    }

    // Regression for review3 #7: match Go's mime.ParseMediaType semantics.
    #[test]
    fn content_disposition_filenames_match_go_mime_semantics() {
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="literal%20name.txt""#),
            Some("literal%20name.txt".to_string()),
            "plain filename must not be percent-decoded"
        );
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="a;b.txt""#),
            Some("a;b.txt".to_string())
        );
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="a\"b.txt""#),
            Some("a\"b.txt".to_string())
        );
        assert_eq!(
            content_disposition_filename("attachment; filename*=UTF-8''my%20file.txt"),
            Some("my file.txt".to_string())
        );
        assert_eq!(
            content_disposition_filename(
                r#"attachment; filename="plain.txt"; filename*=UTF-8''extended.txt"#
            ),
            Some("extended.txt".to_string()),
            "filename* must win over filename"
        );
        assert_eq!(
            content_disposition_filename(r#"attachment; FILENAME="upper.txt""#),
            Some("upper.txt".to_string())
        );
        assert_eq!(
            content_disposition_filename(r#"attachment; filename="""#),
            None
        );
        assert_eq!(content_disposition_filename("attachment"), None);
    }

    #[tokio::test]
    async fn non_emoji_download_without_message_fails_gracefully() {
        let mut request = base_request("");
        request.emoji = false;
        let outcome = perform_download(request).await;
        assert_eq!(outcome.status, DownloadStatus::FailedInvalidSource);
        assert!(
            outcome.error.is_some(),
            "expected an invalid-source error: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn download_link_log_handles_missing_first_embed_description() {
        let root = tempfile::tempdir().expect("temp dir");
        let mut source = Source::default();
        source.log_links = Some(SourceLog {
            destination: root.path().display().to_string(),
            subfolders: Some(vec![]),
            filename_format: Some("channel.txt".to_string()),
            line_content: Some("{{embedDesc}}".to_string()),
            log_downloads: Some(true),
            log_failures: Some(true),
            ..SourceLog::default()
        });
        let log_path = root.path().join("channel.txt");

        // Go: embeds [nil] — the log file is still written. Serenity cannot
        // represent a nil embed, so the equivalent input is an empty list.
        let mut request = base_request("not-a-url");
        request.emoji = false;
        request.source = source.clone();
        request.message = Some(Arc::new(message_with_embeds("[]")));
        let outcome = perform_download(request).await;
        assert_eq!(outcome.status, DownloadStatus::FailedInvalidSource);
        assert!(
            log_path.exists(),
            "link log not written for message with empty first embed"
        );

        // Go: embeds [nil, {description}] — the first available
        // description is used. The nil entry is omitted for Serenity.
        let mut request = base_request("not-a-url");
        request.emoji = false;
        request.source = source.clone();
        request.message = Some(Arc::new(message_with_embeds(
            r#"[{"type":"rich","description":"available description"}]"#,
        )));
        perform_download(request).await;
        let logged = std::fs::read_to_string(&log_path).expect("link log reads back");
        assert!(
            logged.contains("available description"),
            "link log: {logged:?}"
        );

        // Go: no session, no embeds at all — must not panic.
        let mut request = base_request("not-a-url");
        request.emoji = false;
        request.source = source;
        request.message = Some(Arc::new(message_with_embeds("[]")));
        perform_download(request).await;
    }
}

#[cfg(test)]
mod ported_regression_tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderValue, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};

    fn lock_global_state() -> std::sync::MutexGuard<'static, ()> {
        crate::common::test_support::lock_global_state()
    }

    fn emoji(id: u64, name: &str, animated: bool) -> ReactionEmoji {
        ReactionEmoji {
            animated,
            id: id.to_string(),
            name: name.to_string(),
        }
    }

    fn base_request(input_url: &str, destination: &Path) -> DownloadRequest {
        DownloadRequest {
            input_url: input_url.to_string(),
            suggested_filename: String::new(),
            destination: destination.to_path_buf(),
            message: None,
            file_time: Utc::now(),
            start_time: Utc::now(),
            history: false,
            emoji: true,
            manual: true,
            attachment_id: String::new(),
            source: Source::default(),
            http: None,
        }
    }

    async fn spawn_server(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{address}")
    }

    fn install_database(configure: impl FnOnce(&mut Config)) -> (tempfile::TempDir, Arc<Config>) {
        let root = tempfile::tempdir().expect("temp root");
        let previous = config::get();
        let mut candidate = Config::default();
        candidate.overwrite_database_path =
            root.path().join("database").to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path =
            root.path().join("backups").to_string_lossy().into_owned();
        candidate.gui_enabled = true;
        configure(&mut candidate);
        config::set(candidate);
        config::apply_configuration_paths(&config::get());
        crate::database::open_database().expect("test database");
        (root, previous)
    }

    fn restore_database(previous: Arc<Config>) {
        crate::database::close_database();
        config::set((*previous).clone());
        config::apply_configuration_paths(&previous);
    }

    fn image_png() -> Vec<u8> {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 0, 0, 255]),
        ));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode PNG fixture");
        cursor.into_inner()
    }

    // Ported from bugfix_test.go:
    // TestChooseDownloadReactionFallsBackWhenNoEmojiIsEligible.
    #[test]
    fn choose_download_reaction_falls_back_when_no_emoji_is_eligible() {
        let emojis = [
            Some(emoji(1, "animated", true)),
            Some(emoji(2, "blocked", false)),
            None,
        ];
        let blacklist = ["blocked:2".to_string()];
        assert_eq!(
            choose_download_reaction(&emojis, &blacklist, "fallback"),
            "fallback"
        );
    }

    // Ported from bugfix_test.go: TestChooseDownloadReactionUsesSingleEligibleEmoji.
    #[test]
    fn choose_download_reaction_uses_single_eligible_emoji() {
        let emojis = [Some(emoji(7, "usable", false))];
        assert_eq!(
            choose_download_reaction(&emojis, &[], "fallback"),
            "usable:7"
        );
    }

    // Regression for review3 #19: the download request uses Go's Firefox
    // `sneakyUserAgent`.
    #[tokio::test]
    async fn download_uses_go_user_agent() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|cfg| {
            cfg.save_text_files = true;
            cfg.subfolders = Vec::new();
            cfg.filename_format = "{{file}}".to_string();
        });
        let seen = Arc::new(parking_lot::Mutex::new(String::new()));
        let seen_by_server = Arc::clone(&seen);
        let base = spawn_server(
            Router::new().fallback(move |headers: axum::http::HeaderMap| {
                let seen = Arc::clone(&seen_by_server);
                async move {
                    *seen.lock() = headers
                        .get(USER_AGENT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    ([(CONTENT_TYPE, "text/plain")], "ok")
                }
            }),
        )
        .await;
        let destination = tempfile::tempdir().expect("destination");
        let mut request = base_request(&format!("{base}/file.txt"), destination.path());
        request.emoji = false;
        request.history = true;
        request.message = Some(Arc::new(crate::common::test_support::test_message(
            "300", "2000", "hello",
        )));
        let outcome = perform_download(request).await;
        let user_agent = seen.lock().clone();
        restore_database(previous);
        set_allow_private_test_hosts(false);
        assert_eq!(
            outcome.status,
            DownloadStatus::Success,
            "download failed: {:?}",
            outcome.error
        );
        assert_eq!(user_agent, crate::parse::SNEAKY_USER_AGENT);
    }

    // Ported from bugfix_test.go: TestDownloadLinkContentAllowlistIsEnforced.
    #[test]
    fn download_link_content_allowlist_is_enforced() {
        let filters = SourceFilters {
            allowed_link_content: Some(vec!["cdn.example".to_string()]),
            blocked_link_content: Some(vec!["private".to_string()]),
            ..SourceFilters::default()
        };
        assert!(filter_link_content(
            "https://cdn.example/file.png",
            Some(&filters)
        ));
        assert!(!filter_link_content(
            "https://other.example/file.png",
            Some(&filters)
        ));
        assert!(
            !filter_link_content("https://cdn.example/private/file.png", Some(&filters)),
            "blocklist must take precedence over allowlist"
        );
    }

    // Ported from bugfix_test.go: TestDownloadSubfolderFallbackUsesFallbackTemplates.
    #[test]
    fn download_subfolder_fallback_uses_fallback_templates() {
        let source = Source {
            subfolders: Some(vec!["{{unknownTemplate}}".to_string()]),
            subfolders_fallback: Some(vec!["fallback".to_string(), "{{fileType}}".to_string()]),
            ..Source::default()
        };
        let request = base_request("https://example.com/file.png", Path::new("."));
        assert_eq!(
            subfolder_components(&source, "image", &request),
            vec!["fallback".to_string(), "images".to_string()]
        );
    }

    // Ported from bugfix_test.go: TestDownloadRejectsNonSuccessHTTPStatus.
    #[tokio::test]
    async fn download_rejects_non_success_http_status() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let previous = config::get();
        let mut cfg = Config::default();
        cfg.download_retry_max = 1;
        config::set(cfg);
        let base =
            spawn_server(Router::new().fallback(|| async { StatusCode::NOT_MODIFIED })).await;
        let destination = tempfile::tempdir().expect("destination");
        let outcome = perform_download(base_request(
            &format!("{base}/file.png"),
            destination.path(),
        ))
        .await;
        config::set((*previous).clone());
        set_allow_private_test_hosts(false);
        assert!(
            outcome.status.is_failure(),
            "tryDownload() status = {:?}, want a failure",
            outcome.status
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditRawLinksIgnoreNullMedia (nil attachments/embeds cannot exist in
    // serenity's model, so the equivalent is a message with no media).
    #[test]
    fn raw_links_ignore_null_media() {
        let message = crate::common::test_support::test_message("300", "200", "no media here");
        assert!(get_raw_links(&message).is_empty());
    }

    // Ported from audit_round3_test.go: TestDownloadFinishesWhenDiscordDisconnects.
    #[tokio::test]
    async fn download_finishes_when_discord_disconnects() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|cfg| {
            cfg.save_text_files = true;
            cfg.subfolders = Vec::new();
            cfg.filename_format = "{{file}}".to_string();
        });
        let base = spawn_server(
            Router::new().fallback(|| async { ([(CONTENT_TYPE, "text/plain")], "offline media") }),
        )
        .await;
        let destination = tempfile::tempdir().expect("destination");
        let mut request = base_request(&format!("{base}/file.txt"), destination.path());
        request.emoji = false;
        request.history = true;
        request.message = Some(Arc::new(crate::common::test_support::test_message(
            "300", "2000", "hello",
        )));
        let outcome = perform_download(request).await;
        restore_database(previous);
        set_allow_private_test_hosts(false);
        assert_eq!(
            outcome.status,
            DownloadStatus::Success,
            "download failed after Discord disconnected: {:?}",
            outcome.error
        );
    }

    // Ported from download_integration_test.go:
    // TestDownloadEndToEndWithEncodedFilename.
    #[tokio::test]
    async fn download_end_to_end_with_encoded_filename() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|_| {});
        let image_data = image_png();
        let filenames: HashMap<String, String> = HashMap::from([
            ("my photo.png".to_string(), "my photo.png".to_string()),
            (
                "日本語-한국어-中文.png".to_string(),
                "日本語-한국어-中文.png".to_string(),
            ),
            (
                format!("{}.png", "界".repeat(100)),
                format!("{}.png", "界".repeat(83)),
            ),
            (
                "content-disposition.png".to_string(),
                "C++ Guide.png".to_string(),
            ),
            (
                "rfc5987-unicode.png".to_string(),
                "日本語-한국어-中文%20raw.png".to_string(),
            ),
            ("PHOTO.JFIF".to_string(), "PHOTO.jpg".to_string()),
        ]);
        let routes = Arc::new(filenames.clone());
        let data = Arc::new(image_data.clone());
        let router = Router::new().fallback(move |uri: Uri| {
            let routes = Arc::clone(&routes);
            let data = Arc::clone(&data);
            async move {
                let path = percent_decode(uri.path().trim_start_matches('/'));
                if !routes.contains_key(&path) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                let mut response = Response::new(Body::from((*data).clone()));
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
                if path == "content-disposition.png" {
                    response.headers_mut().insert(
                        CONTENT_DISPOSITION,
                        HeaderValue::from_static("attachment; filename=\"C++ Guide.png\""),
                    );
                }
                if path == "rfc5987-unicode.png" {
                    response.headers_mut().insert(
                        CONTENT_DISPOSITION,
                        HeaderValue::from_static(
                            "attachment; filename*=UTF-8''%E6%97%A5%E6%9C%AC%E8%AA%9E-%ED%95%9C%EA%B5%AD%EC%96%B4-%E4%B8%AD%E6%96%87%2520raw.png",
                        ),
                    );
                }
                response
            }
        });
        let base = spawn_server(router).await;
        let destination = tempfile::tempdir().expect("destination");

        for (source_name, saved_name) in filenames {
            let encoded = Url::parse(&format!("{base}/{source_name}"))
                .expect("source URL")
                .to_string();
            let input_url = format!("{encoded}#first-preview");
            let outcome = perform_download(base_request(&input_url, destination.path())).await;
            assert_eq!(
                outcome.status,
                DownloadStatus::Success,
                "{source_name}: {:?}",
                outcome.error
            );
            assert_eq!(outcome.bytes_written, image_data.len() as u64);
            let saved =
                std::fs::read(destination.path().join(&saved_name)).unwrap_or_else(|error| {
                    let mut entries: Vec<String> = std::fs::read_dir(destination.path())
                        .map(|entries| {
                            entries
                                .filter_map(|entry| entry.ok())
                                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                                .collect()
                        })
                        .unwrap_or_default();
                    entries.sort();
                    panic!("{source_name}: saved file missing: {error}; entries: {entries:?}")
                });
            assert_eq!(saved, image_data, "{source_name}: content differs");
            let probe = format!("{encoded}#another-preview");
            assert!(
                crate::database::db_has_download(
                    &probe,
                    crate::download_manager::DEFAULT_CHANNEL_ID
                ),
                "{source_name}: fragments of the same resource were treated as different downloads"
            );
        }
        restore_database(previous);
        set_allow_private_test_hosts(false);
    }

    // Ported from download_integration_test.go:
    // TestDownloadEndToEndSaveOtherIncludesFontMediaTypes.
    #[tokio::test]
    async fn download_end_to_end_save_other_includes_font_media_types() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|cfg| {
            cfg.save_other_files = true;
        });
        let mut font_data = b"wOFF".to_vec();
        font_data.extend(std::iter::repeat_n(0u8, 64));
        let data = font_data.clone();
        let base = spawn_server(Router::new().fallback(move || {
            let data = data.clone();
            async move { ([(CONTENT_TYPE, "font/woff")], data) }
        }))
        .await;
        let destination = tempfile::tempdir().expect("destination");
        let outcome = perform_download(base_request(
            &format!("{base}/font.woff"),
            destination.path(),
        ))
        .await;
        let saved = std::fs::read(destination.path().join("font.woff"));
        restore_database(previous);
        set_allow_private_test_hosts(false);
        assert_eq!(
            outcome.status,
            DownloadStatus::Success,
            "font download failed: {:?}",
            outcome.error
        );
        assert_eq!(outcome.bytes_written, font_data.len() as u64);
        assert_eq!(saved.expect("saved font"), font_data);
    }

    // Ported from download_integration_test.go:
    // TestDownloadDuplicateSuffixRespectsFilenameLimit.
    #[tokio::test]
    async fn download_duplicate_suffix_respects_filename_limit() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|cfg| {
            cfg.save_possible_duplicates = true;
        });
        let data = image_png();
        let response_data = data.clone();
        let base = spawn_server(Router::new().fallback(move || {
            let data = response_data.clone();
            async move { ([(CONTENT_TYPE, "image/png")], data) }
        }))
        .await;
        let destination = tempfile::tempdir().expect("destination");
        // Keep the integration filename short enough for Windows' MAX_PATH;
        // the 255-byte bound itself is asserted below on the pure helper.
        let source_name = format!("{}.png", "a".repeat(150));
        for attempt in 1..=2 {
            let outcome = perform_download(base_request(
                &format!("{base}/{source_name}"),
                destination.path(),
            ))
            .await;
            assert_eq!(
                outcome.status,
                DownloadStatus::Success,
                "duplicate download {attempt}: {:?}",
                outcome.error
            );
        }
        let duplicate_name = format!("{}-1.png", "a".repeat(150));
        let exists = destination.path().join(&duplicate_name).exists();
        let bounded =
            crate::common::filename_with_suffix(&format!("{}.png", "a".repeat(251)), "-1", 255);
        restore_database(previous);
        set_allow_private_test_hosts(false);
        assert!(exists, "bounded duplicate filename was not saved");
        assert_eq!(
            bounded.len(),
            255,
            "duplicate suffix exceeded the filename limit"
        );
    }

    // Ported from download_integration_test.go:
    // TestDownloadMaxFileSizeAtInt64LimitDoesNotOverflow.
    #[tokio::test]
    async fn download_max_file_size_at_int64_limit_does_not_overflow() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|cfg| {
            cfg.download_max_file_size = i64::MAX;
        });
        let data = image_png();
        let response_data = data.clone();
        let base = spawn_server(Router::new().fallback(move || {
            let data = response_data.clone();
            async move { ([(CONTENT_TYPE, "image/png")], data) }
        }))
        .await;
        let destination = tempfile::tempdir().expect("destination");
        let outcome = perform_download(base_request(
            &format!("{base}/image.png"),
            destination.path(),
        ))
        .await;
        restore_database(previous);
        set_allow_private_test_hosts(false);
        assert_eq!(
            outcome.status,
            DownloadStatus::Success,
            "{:?}",
            outcome.error
        );
        assert_eq!(outcome.bytes_written, data.len() as u64);
    }

    // Ported from audit_regression_test.go:
    // TestAuditHistoryDoesNotPrunePendingRealTimeDownload.
    #[tokio::test]
    async fn history_does_not_prune_pending_real_time_download() {
        let _guard = lock_global_state();
        let previous = crate::download_manager::current_download_manager();
        let manager = crate::download_manager::start_download_manager(1, 1).expect("manager");
        let link = "https://example.com/image.png";
        let message = crate::common::test_support::test_message("300", "2000", "");
        let channel = message.channel_id.to_string();
        assert!(manager.reserve(link, &channel), "reservation failed");
        let kept = prune_completed_links(
            HashMap::from([(link.to_string(), String::new())]),
            &message,
            &Config::default(),
        );
        manager.release(link, &channel);
        manager.stop_and_wait().await;
        crate::download_manager::set_download_manager(previous);
        assert_eq!(
            kept.len(),
            1,
            "pending work was treated as completed; a failure could be skipped by history"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditConcurrentDownloadDoesNotSkipFilePendingDatabaseCommit. The Go
    // test holds the database mutex so the first commit fails after file
    // promotion; here the database is simply unavailable, and the same rule
    // must hold: while a file is not committed, a concurrent request may not
    // report it as a duplicate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_download_does_not_skip_file_pending_database_commit() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let previous = config::get();
        let root = tempfile::tempdir().expect("temp root");
        let mut cfg = Config::default();
        cfg.overwrite_database_path = root.path().join("database").to_string_lossy().into_owned();
        cfg.save_text_files = true;
        cfg.subfolders = Vec::new();
        cfg.filename_format = "{{file}}".to_string();
        cfg.download_retry_max = 1;
        config::set(cfg);
        config::apply_configuration_paths(&config::get());
        crate::database::close_database();

        let base = spawn_server(Router::new().fallback(|| async {
            (
                [(CONTENT_TYPE, "text/plain")],
                "concurrent download fixture",
            )
        }))
        .await;
        let destination = tempfile::tempdir().expect("destination");
        let request = base_request(&format!("{base}/same.txt"), destination.path());
        let first = tokio::spawn(perform_download(request.clone()));
        let second = tokio::spawn(perform_download(request));
        let (first, second) = tokio::join!(first, second);
        let first = first.expect("first task");
        let second = second.expect("second task");
        config::set((*previous).clone());
        config::apply_configuration_paths(&previous);
        set_allow_private_test_hosts(false);
        for outcome in [&first, &second] {
            assert_ne!(
                outcome.status,
                DownloadStatus::SkippedDuplicate,
                "download was skipped for a file later removed after database failure"
            );
            assert_eq!(outcome.status, DownloadStatus::FailedDatabase);
        }
    }

    // Ported from audit_regression_test.go:
    // TestAuditBlockedFilenameCannotBeReallowed.
    #[tokio::test]
    async fn blocked_filename_cannot_be_reallowed() {
        let _guard = lock_global_state();
        set_allow_private_test_hosts(true);
        let (_root, previous) = install_database(|_| {});
        let data = image_png();
        let response_data = data.clone();
        let base = spawn_server(Router::new().fallback(move || {
            let data = response_data.clone();
            async move { ([(CONTENT_TYPE, "image/png")], data) }
        }))
        .await;
        let destination = tempfile::tempdir().expect("destination");
        let mut request = base_request(&format!("{base}/file.png"), destination.path());
        request.suggested_filename = "file.png".to_string();
        request.history = true;
        request.source.filters = Some(SourceFilters {
            blocked_filenames: Some(vec!["file".to_string()]),
            allowed_filenames: Some(vec!["file".to_string()]),
            ..SourceFilters::default()
        });
        let outcome = perform_download(request).await;
        restore_database(previous);
        set_allow_private_test_hosts(false);
        assert_eq!(
            outcome.status,
            DownloadStatus::SkippedUnpermittedFilename,
            "blocked filename was reallowed"
        );
    }

    // Ported from bugfix_test.go:
    // TestGetSourceExactChannelWorksWithoutDiscordState.
    #[test]
    fn get_source_exact_channel_works_without_discord_state() {
        let _guard = lock_global_state();
        let previous = config::get();
        let mut cfg = Config::default();
        cfg.channels = vec![Source {
            channel_id: "2000".to_string(),
            enabled: Some(true),
            ..Default::default()
        }];
        config::set(cfg);
        let exact = crate::common::test_support::test_message("300", "2000", "");
        let missing = crate::common::test_support::test_message("300", "2999", "");
        let exact_result = get_source(&exact).channel_id;
        let missing_result = get_source(&missing).channel_id;
        config::set((*previous).clone());
        assert_eq!(exact_result, "2000");
        assert_eq!(missing_result, "");
    }

    // Ported from audit_regression_test.go:
    // TestAuditServerSourceUsesChannelGuildAndKeepsBlacklist.
    #[test]
    fn server_source_uses_channel_guild_and_keeps_blacklist() {
        let _guard = lock_global_state();
        let previous = config::get();
        let mut cfg = Config::default();
        cfg.servers = vec![Source {
            server_id: "4000".to_string(),
            destination: "server".to_string(),
            ..Default::default()
        }];
        cfg.all = Some(Source {
            destination: "all".to_string(),
            ..Default::default()
        });
        config::set(cfg);
        let mut message = crate::common::test_support::test_message("300", "2000", "");
        message.guild_id = Some(serenity::model::id::GuildId::new(4000));
        let server_destination = get_source(&message).destination;
        let mut blacklisted = config::get().as_ref().clone();
        blacklisted.servers[0].server_blacklist = Some(vec!["2000".to_string()]);
        config::set(blacklisted);
        let blacklisted_destination = get_source(&message).destination;
        config::set((*previous).clone());
        assert_eq!(server_destination, "server");
        assert_eq!(blacklisted_destination, "");
    }

    // Ported from audit_regression_test.go:
    // TestAuditCategoryScopeAndThreadInheritance (category resolution half;
    // the thread's parent is resolved by the caller).
    #[test]
    fn category_scope_prefers_matching_category_and_honors_blacklist() {
        let mut cfg = Config::default();
        cfg.categories = vec![
            Source {
                category_id: "3000".to_string(),
                category_blacklist: Some(vec!["2000".to_string()]),
                destination: "a".to_string(),
                ..Default::default()
            },
            Source {
                category_id: "4000".to_string(),
                destination: "b".to_string(),
                ..Default::default()
            },
        ];
        let message = crate::common::test_support::test_message("300", "2000", "");
        assert_eq!(
            resolve_source_for_message(&message, Some("4000"), &cfg)
                .source
                .destination,
            "b"
        );
        assert_eq!(
            resolve_source_for_message(&message, Some("3000"), &cfg)
                .source
                .destination,
            ""
        );
    }

    // Regression for review #12: the gateway path resolves the channel's
    // parent (nested text channels) and the thread parent's category, like
    // Go's `chinfo.ParentID` handling in getSource.
    #[test]
    fn channel_parent_and_thread_category_match_sources() {
        let mut cfg = Config::default();
        cfg.channels = vec![Source {
            channel_id: "5000".to_string(),
            destination: "parent".to_string(),
            ..Default::default()
        }];
        cfg.categories = vec![Source {
            category_id: "6000".to_string(),
            destination: "category".to_string(),
            ..Default::default()
        }];
        let message = crate::common::test_support::test_message("300", "2000", "");

        let nested = SourceChannelInfo {
            parent_id: Some("5000".to_string()),
            category_id: Some("5000".to_string()),
            guild_id: Some("4000".to_string()),
        };
        assert_eq!(
            resolve_source_for_message_with_channel_info(&message, &nested, &cfg)
                .source
                .destination,
            "parent",
            "a nested text channel did not inherit its parent's source"
        );

        let thread = SourceChannelInfo {
            parent_id: Some("7000".to_string()),
            category_id: Some("6000".to_string()),
            guild_id: Some("4000".to_string()),
        };
        assert_eq!(
            resolve_source_for_message_with_channel_info(&message, &thread, &cfg)
                .source
                .destination,
            "category",
            "a thread did not inherit its parent channel's category"
        );
    }

    // Regression for review #1: a blacklisted catch-all source must report
    // "blocked" and must not be turned into an enabled default download.
    #[test]
    fn blacklisted_source_is_blocked_not_defaulted() {
        let mut cfg = Config::default();
        cfg.all = Some(Source {
            destination: "archive".to_string(),
            ..Default::default()
        });
        cfg.all_blacklist_servers = Some(vec!["4000".to_string()]);
        let mut message = crate::common::test_support::test_message("300", "2000", "");
        message.guild_id = Some(serenity::model::id::GuildId::new(4000));
        let resolved = resolve_source_for_message(&message, None, &cfg);
        assert!(
            resolved.blocked,
            "blacklisted source was not reported blocked"
        );
        assert!(
            resolved.source.destination.is_empty(),
            "blocked source was defaulted to {:?}",
            resolved.source.destination
        );
        assert!(
            !resolved.source.enabled.unwrap_or(false),
            "blocked source was enabled"
        );

        let mut blacklisted_users = cfg.clone();
        blacklisted_users.all_blacklist_servers = None;
        blacklisted_users.all_blacklist_users = Some(vec!["300".to_string()]);
        assert!(
            resolve_source_for_message(&message, None, &blacklisted_users).blocked,
            "allBlacklistUsers was bypassed"
        );

        let mut blacklisted_channels = cfg.clone();
        blacklisted_channels.all_blacklist_servers = None;
        blacklisted_channels.all_blacklist_channels = Some(vec!["2000".to_string()]);
        assert!(
            resolve_source_for_message(&message, None, &blacklisted_channels).blocked,
            "allBlacklistChannels was bypassed"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditAllServerBlacklistUsesChannelGuild.
    #[test]
    fn all_server_blacklist_uses_channel_guild() {
        let mut cfg = Config::default();
        cfg.all = Some(Source {
            destination: "all".to_string(),
            ..Default::default()
        });
        cfg.all_blacklist_servers = Some(vec!["4000".to_string()]);
        let mut message = crate::common::test_support::test_message("300", "2000", "");
        message.guild_id = Some(serenity::model::id::GuildId::new(4000));
        assert_eq!(source_for_message(&message, &cfg).destination, "");
    }

    // Ported from bugfix_test.go:
    // TestHistoryReactionOverrideCanDisableGlobalSetting.
    #[test]
    fn history_reaction_override_can_disable_global_setting() {
        let mut cfg = Config::default();
        cfg.react_when_downloaded = true;
        cfg.react_when_downloaded_history = true;
        let source = Source {
            react_when_downloaded_history: Some(false),
            ..Default::default()
        };
        assert!(
            !should_react_to_download(true, &source, &cfg),
            "per-source history reaction override=false must disable reactions"
        );
        assert!(
            should_react_to_download(false, &source, &cfg),
            "history-only override must not disable real-time reactions"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditURLRewritingDoesNotAlterOtherHostsOrQueries.
    #[tokio::test]
    async fn url_rewriting_does_not_alter_other_hosts_or_queries() {
        let input = "https://example.com/x.com/file.png?return=//x.com&alias=fxtwitter.com";
        let links = resolve_url(input).await;
        assert!(
            links.contains_key(input),
            "unrelated URL was rewritten: {links:?}"
        );
    }
}
