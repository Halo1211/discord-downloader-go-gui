//! Port of `config.go` and `vars.go`.
//!
//! The Go program keeps one mutable `config` global. This port keeps an
//! immutable snapshot behind a read-write lock: [`get`] hands out an
//! [`Arc<Config>`] cheaply, and a reload swaps in a fresh snapshot
//! ([`set`]) so readers never observe a half-applied configuration.
//!
//! Loading mirrors the Go pipeline exactly: pick `settings.yaml`/`.yml`/
//! `.jsonc`/`.json`, decode into the defaults (JSON, JSONC with comments
//! stripped, or YAML), retry legacy unescaped Windows paths after a JSON
//! failure,
//! substitute `_constants`, restore required pointers, apply per-source
//! defaults, clamp invalid values, validate, then cache a redacted copy
//! under the cache directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use notify::Watcher;
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::common;

// ---------------------------------------------------------------------
// Project constants (vars.go)
// ---------------------------------------------------------------------

pub const PROJECT_NAME: &str = "discord-downloader-go-gui";
pub const PROJECT_LABEL: &str = "Discord Downloader Go GUI";
pub const PROJECT_REPO_BASE: &str = "Halo1211/discord-downloader-go-gui";
pub const PROJECT_REPO_URL: &str = "https://github.com/Halo1211/discord-downloader-go-gui";
pub const PROJECT_ICON: &str = "https://cdn.discordapp.com/icons/780985109608005703/9dc25f1b91e6d92664590254e0797fad.webp?size=256";
pub const PROJECT_VERSION: &str = env!("CARGO_PKG_VERSION"); // Semantic Versioning
pub const BUILT_IN_DEFAULT_REACT: &str = "✅";
pub const LIMIT_MSG: usize = 2000;

pub const PLACEHOLDER_TOKEN: &str = "REPLACE_WITH_YOUR_TOKEN_OR_DELETE_LINE";
pub const PLACEHOLDER_EMAIL: &str = "REPLACE_WITH_YOUR_EMAIL_OR_DELETE_LINE";
pub const PLACEHOLDER_PASSWORD: &str = "REPLACE_WITH_YOUR_PASSWORD_OR_DELETE_LINE";

// ---------------------------------------------------------------------
// Defaults (config.go)
// ---------------------------------------------------------------------

pub const DEF_CONFIG_AUTH_TWITTER: bool = true;
pub const DEF_CONFIG_AUTH_INSTAGRAM: bool = true;
pub const DEF_CONFIG_DEBUG: bool = false;
pub const DEF_CONFIG_COMMAND_PREFIX: &str = "ddg ";
pub const DEF_CONFIG_SCAN_OWN_MESSAGES: bool = false;
pub const DEF_CONFIG_GITHUB_UPDATE_CHECKING: bool = true;
pub const DEF_CONFIG_PRESENCE_ENABLED: bool = true;
pub const DEF_CONFIG_PRESENCE_STATUS: &str = "idle";
pub const DEF_CONFIG_PRESENCE_TYPE: i64 = 0;
pub const DEF_CONFIG_REACT_WHEN_DOWNLOADED: bool = false;
pub const DEF_CONFIG_INFLATE_DOWNLOAD_COUNT: i64 = 0;
pub const DEF_CONFIG_PROCESS_LIMIT: i64 = 32;
pub const DEF_CONFIG_DISCORD_TIMEOUT: i64 = 180;
pub const DEF_CONFIG_DOWNLOAD_TIMEOUT: i64 = 60;
pub const DEF_CONFIG_DOWNLOAD_RETRY_MAX: i64 = 2;
pub const DEF_CONFIG_DOWNLOAD_WORKERS: i64 = 4;
pub const DEF_CONFIG_DOWNLOAD_QUEUE_SIZE: i64 = 256;
pub const DEF_CONFIG_DOWNLOAD_MAX_FILE_SIZE: i64 = 512 * 1024 * 1024;
pub const DEF_CONFIG_DOWNLOAD_MAX_REDIRECTS: i64 = 5;
pub const DEF_CONFIG_HISTORY_DOWNLOAD_WORKERS: i64 = 4;
pub const DEF_CONFIG_HISTORY_MANAGER_RATE: i64 = 5;
pub const DEF_CONFIG_CHECKUP_RATE: i64 = 30;
pub const DEF_CONFIG_CONNECTION_CHECK_RATE: i64 = 5;
pub const DEF_CONFIG_PRESENCE_REFRESH_RATE: i64 = 3;
pub const DEF_CONFIG_FILENAME_DATE_FORMAT: &str = "2006-01-02_15-04-05";
pub const DEF_CONFIG_FILENAME_FORMAT: &str = "{{date}} {{file}}";
pub const DEF_CONFIG_HISTORY_MAX_JOBS: i64 = 3;

pub const MAX_CONFIG_DOWNLOAD_RETRY: i64 = 100;
pub const MAX_CONFIG_DOWNLOAD_WORKERS: i64 = 128;
pub const MAX_CONFIG_DOWNLOAD_QUEUE_SIZE: i64 = 1_000_000;
pub const MAX_CONFIG_HISTORY_JOBS: i64 = 64;
pub const MAX_CONFIG_HISTORY_DOWNLOAD_WORKER: i64 = 128;

// ---------------------------------------------------------------------
// Serde helpers
// ---------------------------------------------------------------------

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

/// Accept an explicit `null` for a non-pointer slice field, like Go's
/// encoding/json does (leaving the default value in place).
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

// ---------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    // Login
    pub token: String,
    pub email: String,
    pub password: String,
    // APIs
    #[serde(rename = "twitterEnabled")]
    pub twitter_auth_enabled: Option<bool>,
    #[serde(rename = "twitterUsername")]
    pub twitter_username: String,
    #[serde(rename = "twitterPassword")]
    pub twitter_password: String,
    #[serde(rename = "twitter2FA", skip_serializing_if = "String::is_empty")]
    pub twitter_2fa: String,
    #[serde(rename = "twitterProxy", skip_serializing_if = "String::is_empty")]
    pub twitter_proxy: String,
    #[serde(rename = "twitterAuthToken")]
    pub twitter_auth_token: String,
    #[serde(rename = "twitterCT0")]
    pub twitter_ct0: String,
    #[serde(rename = "instagramEnabled")]
    pub instagram_auth_enabled: Option<bool>,
    #[serde(rename = "instagramUsername")]
    pub instagram_username: String,
    #[serde(rename = "instagramPassword")]
    pub instagram_password: String,
    #[serde(rename = "instagramTOTP", skip_serializing_if = "Option::is_none")]
    pub instagram_totp: Option<String>,
    #[serde(rename = "instagramProxy", skip_serializing_if = "String::is_empty")]
    pub instagram_proxy: String,
    #[serde(
        rename = "instagramProxyInsecure",
        skip_serializing_if = "Option::is_none"
    )]
    pub instagram_proxy_insecure: Option<bool>,
    #[serde(
        rename = "instagramProxyForceHTTP2",
        skip_serializing_if = "Option::is_none"
    )]
    pub instagram_proxy_force_http2: Option<bool>,
    #[serde(rename = "flickrApiKey")]
    pub flickr_api_key: String,
}

impl Default for Credentials {
    fn default() -> Self {
        Credentials {
            token: PLACEHOLDER_TOKEN.to_string(),
            email: PLACEHOLDER_EMAIL.to_string(),
            password: PLACEHOLDER_PASSWORD.to_string(),
            twitter_auth_enabled: Some(DEF_CONFIG_AUTH_TWITTER),
            twitter_username: String::new(),
            twitter_password: String::new(),
            twitter_2fa: String::new(),
            twitter_proxy: String::new(),
            twitter_auth_token: String::new(),
            twitter_ct0: String::new(),
            instagram_auth_enabled: Some(DEF_CONFIG_AUTH_INSTAGRAM),
            instagram_username: String::new(),
            instagram_password: String::new(),
            instagram_totp: None,
            instagram_proxy: String::new(),
            instagram_proxy_insecure: None,
            instagram_proxy_force_http2: None,
            flickr_api_key: String::new(),
        }
    }
}

// ---------------------------------------------------------------------
// Admin channels
// ---------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminChannel {
    // Specify target command channels
    #[serde(rename = "channel")]
    pub channel_id: String,
    #[serde(rename = "channels", skip_serializing_if = "Option::is_none")]
    pub channel_ids: Option<Vec<String>>,
    #[serde(rename = "logProgram")]
    pub log_program: Option<bool>,
    #[serde(rename = "logStatus")]
    pub log_status: Option<bool>,
    #[serde(rename = "logErrors")]
    pub log_errors: Option<bool>,
    #[serde(rename = "unlockCommands")]
    pub unlock_commands: Option<bool>,
    #[serde(rename = "commandPrefix", skip_serializing_if = "Option::is_none")]
    pub command_prefix: Option<String>,
}

// ---------------------------------------------------------------------
// Source filters / log configuration
// ---------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceFilters {
    #[serde(rename = "blockedPhrases", skip_serializing_if = "Option::is_none")]
    pub blocked_phrases: Option<Vec<String>>,
    #[serde(rename = "allowedPhrases", skip_serializing_if = "Option::is_none")]
    pub allowed_phrases: Option<Vec<String>>,

    #[serde(rename = "blockedUsers", skip_serializing_if = "Option::is_none")]
    pub blocked_users: Option<Vec<String>>,
    #[serde(rename = "allowedUsers", skip_serializing_if = "Option::is_none")]
    pub allowed_users: Option<Vec<String>>,

    #[serde(rename = "blockedRoles", skip_serializing_if = "Option::is_none")]
    pub blocked_roles: Option<Vec<String>>,
    #[serde(rename = "allowedRoles", skip_serializing_if = "Option::is_none")]
    pub allowed_roles: Option<Vec<String>>,

    #[serde(rename = "blockedLinkContent", skip_serializing_if = "Option::is_none")]
    pub blocked_link_content: Option<Vec<String>>,
    #[serde(rename = "allowedLinkContent", skip_serializing_if = "Option::is_none")]
    pub allowed_link_content: Option<Vec<String>>,

    #[serde(rename = "blockedDomains", skip_serializing_if = "Option::is_none")]
    pub blocked_domains: Option<Vec<String>>,
    #[serde(rename = "allowedDomains", skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,

    #[serde(rename = "blockedExtensions", skip_serializing_if = "Option::is_none")]
    pub blocked_extensions: Option<Vec<String>>,
    #[serde(rename = "allowedExtensions", skip_serializing_if = "Option::is_none")]
    pub allowed_extensions: Option<Vec<String>>,

    #[serde(rename = "blockedFilenames", skip_serializing_if = "Option::is_none")]
    pub blocked_filenames: Option<Vec<String>>,
    #[serde(rename = "allowedFilenames", skip_serializing_if = "Option::is_none")]
    pub allowed_filenames: Option<Vec<String>>,

    #[serde(rename = "blockedReactions", skip_serializing_if = "Option::is_none")]
    pub blocked_reactions: Option<Vec<String>>,
    #[serde(rename = "allowedReactions", skip_serializing_if = "Option::is_none")]
    pub allowed_reactions: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceLog {
    pub destination: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subfolders: Option<Vec<String>>,
    #[serde(rename = "subfoldersFallback", skip_serializing_if = "Option::is_none")]
    pub subfolders_fallback: Option<Vec<String>>,
    #[serde(rename = "filenameFormat", skip_serializing_if = "Option::is_none")]
    pub filename_format: Option<String>,
    #[serde(
        rename = "filepathNormalizeText",
        skip_serializing_if = "Option::is_none"
    )]
    pub filepath_normalize_text: Option<bool>,
    #[serde(
        rename = "filepathStripSymbols",
        skip_serializing_if = "Option::is_none"
    )]
    pub filepath_strip_symbols: Option<bool>,

    #[serde(rename = "prefix", skip_serializing_if = "Option::is_none")]
    pub line_prefix: Option<String>,
    #[serde(rename = "suffix", skip_serializing_if = "Option::is_none")]
    pub line_suffix: Option<String>,
    #[serde(rename = "content", skip_serializing_if = "Option::is_none")]
    pub line_content: Option<String>,

    #[serde(rename = "filterDuplicates")]
    pub filter_duplicates: Option<bool>,

    #[serde(rename = "logDownloads")]
    pub log_downloads: Option<bool>,
    #[serde(rename = "logFailures")]
    pub log_failures: Option<bool>,
}

// ---------------------------------------------------------------------
// Source configuration
// ---------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    // ~
    #[serde(rename = "user", skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    #[serde(rename = "users", skip_serializing_if = "Option::is_none")]
    pub user_ids: Option<Vec<String>>,
    #[serde(rename = "server", skip_serializing_if = "String::is_empty")]
    pub server_id: String,
    #[serde(rename = "servers", skip_serializing_if = "Option::is_none")]
    pub server_ids: Option<Vec<String>>,
    #[serde(rename = "serverBlacklist", skip_serializing_if = "Option::is_none")]
    pub server_blacklist: Option<Vec<String>>,
    #[serde(rename = "category", skip_serializing_if = "String::is_empty")]
    pub category_id: String,
    #[serde(rename = "categories", skip_serializing_if = "Option::is_none")]
    pub category_ids: Option<Vec<String>>,
    #[serde(rename = "categoryBlacklist", skip_serializing_if = "Option::is_none")]
    pub category_blacklist: Option<Vec<String>>,
    #[serde(rename = "channel", skip_serializing_if = "String::is_empty")]
    pub channel_id: String,
    #[serde(rename = "channels", skip_serializing_if = "Option::is_none")]
    pub channel_ids: Option<Vec<String>>,
    pub destination: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,

    // Setup
    pub enabled: Option<bool>,
    pub save: Option<bool>,
    #[serde(rename = "allowCommands")]
    pub allow_commands: Option<bool>,
    #[serde(rename = "scanEdits")]
    pub scan_edits: Option<bool>,
    #[serde(rename = "ignoreBots")]
    pub ignore_bots: Option<bool>,
    #[serde(rename = "commandPrefix")]
    pub command_prefix: Option<String>,
    #[serde(rename = "ignoreEmojis")]
    pub ignore_emojis: Option<bool>,
    #[serde(rename = "ignoreStickers")]
    pub ignore_stickers: Option<bool>,

    #[serde(rename = "sendErrorMessages")]
    pub send_error_messages: Option<bool>,
    #[serde(rename = "sendFileToChannel")]
    pub send_file_to_channel: Option<String>,
    #[serde(rename = "sendFileToChannels", skip_serializing_if = "Option::is_none")]
    pub send_file_to_channels: Option<Vec<String>>,
    #[serde(rename = "sendFileDirectly", skip_serializing_if = "Option::is_none")]
    pub send_file_directly: Option<bool>,
    #[serde(rename = "sendFileCaption", skip_serializing_if = "Option::is_none")]
    pub send_file_caption: Option<String>,

    // Appearance
    #[serde(rename = "presenceEnabled")]
    pub presence_enabled: Option<bool>,
    #[serde(rename = "reactWhenDownloaded")]
    pub react_when_downloaded: Option<bool>,
    #[serde(rename = "reactWhenDownloadedEmoji")]
    pub react_when_downloaded_emoji: Option<String>,
    #[serde(rename = "reactWhenDownloadedHistory")]
    pub react_when_downloaded_history: Option<bool>,
    #[serde(
        rename = "blacklistReactEmojis",
        skip_serializing_if = "Option::is_none"
    )]
    pub blacklist_react_emojis: Option<Vec<String>>,
    #[serde(rename = "historyTyping", skip_serializing_if = "Option::is_none")]
    pub history_typing: Option<bool>,
    #[serde(rename = "embedColor", skip_serializing_if = "Option::is_none")]
    pub embed_color: Option<String>,

    // History
    #[serde(rename = "autoHistory")]
    pub auto_history: Option<bool>,
    #[serde(rename = "autoHistoryBefore")]
    pub auto_history_before: Option<String>,
    #[serde(rename = "autoHistorySince")]
    pub auto_history_since: Option<String>,
    #[serde(rename = "sendAutoHistoryStatus")]
    pub send_auto_history_status: Option<bool>,
    #[serde(rename = "sendHistoryStatus")]
    pub send_history_status: Option<bool>,
    #[serde(rename = "outputHistoryStatus")]
    pub output_history_status: Option<bool>,
    #[serde(rename = "outputHistoryErrors")]
    pub output_history_errors: Option<bool>,

    // Rules for Saving
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subfolders: Option<Vec<String>>,
    #[serde(rename = "subfoldersFallback", skip_serializing_if = "Option::is_none")]
    pub subfolders_fallback: Option<Vec<String>>,
    #[serde(rename = "filenameDateFormat")]
    pub filename_date_format: Option<String>,
    #[serde(rename = "filenameFormat")]
    pub filename_format: Option<String>,
    #[serde(
        rename = "filepathNormalizeText",
        skip_serializing_if = "Option::is_none"
    )]
    pub filepath_normalize_text: Option<bool>,
    #[serde(
        rename = "filepathStripSymbols",
        skip_serializing_if = "Option::is_none"
    )]
    pub filepath_strip_symbols: Option<bool>,
    #[serde(rename = "saveImages")]
    pub save_images: Option<bool>,
    #[serde(rename = "saveVideos")]
    pub save_videos: Option<bool>,
    #[serde(rename = "saveAudioFiles")]
    pub save_audio_files: Option<bool>,
    #[serde(rename = "saveTextFiles")]
    pub save_text_files: Option<bool>,
    #[serde(rename = "saveOtherFiles")]
    pub save_other_files: Option<bool>,
    #[serde(rename = "savePossibleDuplicates")]
    pub save_possible_duplicates: Option<bool>,
    #[serde(rename = "delayHandling", skip_serializing_if = "Option::is_none")]
    pub delay_handling: Option<i64>,
    #[serde(
        rename = "delayHandlingHistory",
        skip_serializing_if = "Option::is_none"
    )]
    pub delay_handling_history: Option<i64>,
    pub filters: Option<SourceFilters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplo: Option<bool>,
    #[serde(rename = "duploThreshold", skip_serializing_if = "Option::is_none")]
    pub duplo_threshold: Option<f64>,

    // Misc Rules
    #[serde(rename = "logLinks", skip_serializing_if = "Option::is_none")]
    pub log_links: Option<SourceLog>,
    #[serde(rename = "logMessages", skip_serializing_if = "Option::is_none")]
    pub log_messages: Option<SourceLog>,
}

// ---------------------------------------------------------------------
// Main configuration
// ---------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(rename = "_constants")]
    pub constants: Option<HashMap<String, String>>,

    // Logins
    pub credentials: Credentials,

    // Owner Settings
    #[serde(deserialize_with = "null_to_default")]
    pub admins: Vec<String>,
    #[serde(rename = "adminChannels", deserialize_with = "null_to_default")]
    pub admin_channels: Vec<AdminChannel>,

    // Path Overwrites
    #[serde(
        rename = "overwriteCachePath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_cache_path: String,
    #[serde(
        rename = "overwriteHistoryPath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_history_path: String,
    #[serde(
        rename = "overwriteDuploPath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_duplo_path: String,
    #[serde(
        rename = "overwriteTwitterPath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_twitter_path: String,
    #[serde(
        rename = "overwriteInstagramPath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_instagram_path: String,
    #[serde(
        rename = "overwriteConstantsPath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_constants_path: String,
    #[serde(
        rename = "overwriteDatabasePath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_database_path: String,
    #[serde(
        rename = "overwriteDatabaseBackupsPath",
        skip_serializing_if = "String::is_empty"
    )]
    pub overwrite_database_backups_path: String,

    // Logging
    pub verbose: bool,
    pub debug: bool,
    #[serde(rename = "debugExtra")]
    pub debug_extra: bool,
    #[serde(rename = "settingsOutput")]
    pub log_settings: bool,
    #[serde(rename = "logOutput", skip_serializing_if = "String::is_empty")]
    pub log_output: String,
    #[serde(rename = "logIndent")]
    pub log_indent: bool,
    #[serde(rename = "messageOutput")]
    pub message_output: bool,
    #[serde(rename = "messageOutputHistory")]
    pub message_output_history: bool,
    #[serde(rename = "discordLogLevel")]
    pub discord_log_level: i64,

    // Program Settings
    #[serde(rename = "processLimit")]
    pub process_limit: i64,
    #[serde(rename = "githubUpdateChecking")]
    pub github_update_checking: bool,
    #[serde(rename = "exitOnBadConnection")]
    pub exit_on_bad_connection: bool,
    #[serde(rename = "watchSettings")]
    pub watch_settings: bool,
    // BUGFIX(config review): no `skip_serializing_if = "is_false"` on the
    // true-default booleans below (`guiEnabled`, `guiOpenBrowser`,
    // `connectionCheck`, `sendFileDirectly`, `historyTyping`); an explicit
    // `false` must serialize so a reload cannot revert it to the default.
    #[serde(rename = "guiEnabled")]
    pub gui_enabled: bool,
    #[serde(rename = "guiAddress", skip_serializing_if = "String::is_empty")]
    pub gui_address: String,
    #[serde(rename = "guiOpenBrowser")]
    pub gui_open_browser: bool,
    #[serde(rename = "guiAutoStart", skip_serializing_if = "is_false")]
    pub gui_auto_start: bool,
    #[serde(rename = "guiCloseToTray")]
    pub gui_close_to_tray: bool,
    #[serde(rename = "guiStartMinimized", skip_serializing_if = "is_false")]
    pub gui_start_minimized: bool,
    #[serde(rename = "backupDatabaseOnStart")]
    pub backup_database_on_start: bool,
    #[serde(rename = "checkupRate", skip_serializing_if = "is_zero_i64")]
    pub checkup_rate: i64,
    #[serde(rename = "connectionCheck")]
    pub connection_check: bool,
    #[serde(rename = "connectionCheckRate", skip_serializing_if = "is_zero_i64")]
    pub connection_check_rate: i64,
    #[serde(rename = "historyManagerRate", skip_serializing_if = "is_zero_i64")]
    pub history_manager_rate: i64,
    #[serde(
        rename = "inflateDownloadCount",
        skip_serializing_if = "Option::is_none"
    )]
    pub inflate_download_count: Option<i64>,
    #[serde(rename = "europeanNumbers", skip_serializing_if = "is_false")]
    pub european_numbers: bool,

    // Discord
    #[serde(rename = "scanEdits")]
    pub scan_edits: bool,
    #[serde(rename = "ignoreBots")]
    pub ignore_bots: bool,
    #[serde(rename = "scanOwnMessages")]
    pub scan_own_messages: bool,
    #[serde(rename = "allowCommands")]
    pub allow_commands: bool,
    #[serde(rename = "allowGeneralCommands")]
    pub allow_general_commands: bool,
    #[serde(rename = "commandPrefix")]
    pub command_prefix: String,
    #[serde(rename = "commandTagging")]
    pub command_tagging: bool,
    #[serde(rename = "discordTimeout")]
    pub discord_timeout: i64,
    #[serde(rename = "downloadTimeout")]
    pub download_timeout: i64,
    #[serde(rename = "downloadRetryMax")]
    pub download_retry_max: i64,
    #[serde(rename = "downloadWorkers")]
    pub download_workers: i64,
    #[serde(rename = "downloadQueueSize")]
    pub download_queue_size: i64,
    #[serde(rename = "downloadMaxFileSize")]
    pub download_max_file_size: i64,
    #[serde(rename = "downloadMaxRedirects")]
    pub download_max_redirects: i64,
    #[serde(rename = "sendErrorMessages")]
    pub send_error_messages: bool,
    #[serde(rename = "ignoreEmojis")]
    pub ignore_emojis: bool,
    #[serde(rename = "ignoreStickers")]
    pub ignore_stickers: bool,
    #[serde(rename = "ignoreEmojisWEBP")]
    pub ignore_emojis_webp: Option<bool>,

    // Discord Emojis & Stickers
    #[serde(rename = "emojisServers")]
    pub emojis_servers: Option<Vec<String>>,
    #[serde(rename = "emojisFilenameFormat")]
    pub emojis_filename_format: String,
    #[serde(rename = "emojisDestination")]
    pub emojis_destination: Option<String>,
    #[serde(rename = "stickersServers")]
    pub stickers_servers: Option<Vec<String>>,
    #[serde(rename = "stickersFilenameFormat")]
    pub stickers_filename_format: String,
    #[serde(rename = "stickersDestination")]
    pub stickers_destination: Option<String>,

    // File Forwarding to Discord Channel
    #[serde(rename = "sendFileToChannel")]
    pub send_file_to_channel: String,
    #[serde(
        rename = "sendFileToChannels",
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_to_default"
    )]
    pub send_file_to_channels: Vec<String>,
    #[serde(rename = "sendFileDirectly")]
    pub send_file_directly: bool,
    #[serde(rename = "sendFileCaption", skip_serializing_if = "String::is_empty")]
    pub send_file_caption: String,

    // Discord Presence
    #[serde(rename = "presenceEnabled")]
    pub presence_enabled: bool,
    #[serde(rename = "presenceStatus")]
    pub presence_status: String,
    #[serde(rename = "presenceType")]
    pub presence_type: i64,
    #[serde(rename = "presenceLabel")]
    pub presence_label: Option<String>,
    #[serde(rename = "presenceDetails")]
    pub presence_details: Option<String>,
    #[serde(rename = "presenceState")]
    pub presence_state: Option<String>,
    #[serde(rename = "presenceRefreshRate", skip_serializing_if = "is_zero_i64")]
    pub presence_refresh_rate: i64,

    // Discord Appearance
    #[serde(rename = "reactWhenDownloaded")]
    pub react_when_downloaded: bool,
    #[serde(rename = "reactWhenDownloadedEmoji")]
    pub react_when_downloaded_emoji: Option<String>,
    #[serde(rename = "reactWhenDownloadedHistory")]
    pub react_when_downloaded_history: bool,
    #[serde(
        rename = "overwriteDefaultReaction",
        skip_serializing_if = "Option::is_none"
    )]
    pub overwrite_default_reaction: Option<String>,
    #[serde(rename = "historyTyping")]
    pub history_typing: bool,
    #[serde(rename = "embedColor", skip_serializing_if = "Option::is_none")]
    pub embed_color: Option<String>,

    // History
    #[serde(rename = "historyMaxJobs")]
    pub history_max_jobs: i64,
    #[serde(rename = "historyDownloadWorkers")]
    pub history_download_workers: i64,
    #[serde(rename = "autoHistory")]
    pub auto_history: bool,
    #[serde(rename = "autoHistoryExit")]
    pub auto_history_exit: bool,
    #[serde(rename = "autoHistoryBefore")]
    pub auto_history_before: String,
    #[serde(rename = "autoHistorySince")]
    pub auto_history_since: String,
    #[serde(rename = "sendAutoHistoryStatus")]
    pub send_auto_history_status: bool,
    #[serde(rename = "sendHistoryStatus")]
    pub send_history_status: bool,
    #[serde(rename = "outputHistoryStatus")]
    pub output_history_status: bool,
    #[serde(rename = "outputHistoryErrors")]
    pub output_history_errors: bool,
    #[serde(rename = "historyRequestCount")]
    pub history_request_count: i64,
    #[serde(rename = "historyRequestDelay")]
    pub history_request_delay: i64,

    // Rules for Saving
    pub save: bool,
    #[serde(deserialize_with = "null_to_default")]
    pub subfolders: Vec<String>,
    #[serde(
        rename = "subfoldersFallback",
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_to_default"
    )]
    pub subfolders_fallback: Vec<String>,
    #[serde(rename = "filenameDateFormat")]
    pub filename_date_format: String,
    #[serde(rename = "filenameFormat")]
    pub filename_format: String,
    #[serde(rename = "filepathNormalizeText", skip_serializing_if = "is_false")]
    pub filepath_normalize_text: bool,
    #[serde(rename = "filepathStripSymbols", skip_serializing_if = "is_false")]
    pub filepath_strip_symbols: bool,
    #[serde(rename = "saveImages")]
    pub save_images: bool,
    #[serde(rename = "saveVideos")]
    pub save_videos: bool,
    #[serde(rename = "saveAudioFiles")]
    pub save_audio_files: bool,
    #[serde(rename = "saveTextFiles")]
    pub save_text_files: bool,
    #[serde(rename = "saveOtherFiles")]
    pub save_other_files: bool,
    #[serde(rename = "savePossibleDuplicates")]
    pub save_possible_duplicates: bool,
    #[serde(rename = "delayHandling", skip_serializing_if = "is_zero_i64")]
    pub delay_handling: i64,
    #[serde(rename = "delayHandlingHistory", skip_serializing_if = "is_zero_i64")]
    pub delay_handling_history: i64,
    pub filters: Option<SourceFilters>,
    #[serde(skip_serializing_if = "is_false")]
    pub duplo: bool,
    #[serde(rename = "duploThreshold", skip_serializing_if = "is_zero_f64")]
    pub duplo_threshold: f64,

    // Misc Rules
    #[serde(rename = "logLinks", skip_serializing_if = "Option::is_none")]
    pub log_links: Option<SourceLog>,
    #[serde(rename = "logMessages", skip_serializing_if = "Option::is_none")]
    pub log_messages: Option<SourceLog>,

    // Sources
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all: Option<Source>,
    #[serde(rename = "allBlacklistUsers", skip_serializing_if = "Option::is_none")]
    pub all_blacklist_users: Option<Vec<String>>,
    #[serde(
        rename = "allBlacklistServers",
        skip_serializing_if = "Option::is_none"
    )]
    pub all_blacklist_servers: Option<Vec<String>>,
    #[serde(
        rename = "allBlacklistCategories",
        skip_serializing_if = "Option::is_none"
    )]
    pub all_blacklist_categories: Option<Vec<String>>,
    #[serde(
        rename = "allBlacklistChannels",
        skip_serializing_if = "Option::is_none"
    )]
    pub all_blacklist_channels: Option<Vec<String>>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_to_default"
    )]
    pub users: Vec<Source>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_to_default"
    )]
    pub servers: Vec<Source>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_to_default"
    )]
    pub categories: Vec<Source>,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_to_default"
    )]
    pub channels: Vec<Source>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            constants: None,
            credentials: Credentials::default(),
            admins: Vec::new(),
            admin_channels: Vec::new(),

            overwrite_cache_path: String::new(),
            overwrite_history_path: String::new(),
            overwrite_duplo_path: String::new(),
            overwrite_twitter_path: String::new(),
            overwrite_instagram_path: String::new(),
            overwrite_constants_path: String::new(),
            overwrite_database_path: String::new(),
            overwrite_database_backups_path: String::new(),

            verbose: false,
            debug: DEF_CONFIG_DEBUG,
            debug_extra: false,
            log_settings: true,
            log_output: String::new(),
            log_indent: true,
            message_output: true,
            message_output_history: false,
            discord_log_level: 0, // discordgo.LogError

            process_limit: DEF_CONFIG_PROCESS_LIMIT,
            github_update_checking: DEF_CONFIG_GITHUB_UPDATE_CHECKING,
            exit_on_bad_connection: false,
            watch_settings: true,
            gui_enabled: true,
            gui_address: "127.0.0.1:7744".to_string(),
            gui_open_browser: true,
            gui_auto_start: false,
            gui_close_to_tray: true,
            gui_start_minimized: false,
            backup_database_on_start: false,
            checkup_rate: DEF_CONFIG_CHECKUP_RATE,
            connection_check: true,
            connection_check_rate: DEF_CONFIG_CONNECTION_CHECK_RATE,
            history_manager_rate: DEF_CONFIG_HISTORY_MANAGER_RATE,
            inflate_download_count: Some(DEF_CONFIG_INFLATE_DOWNLOAD_COUNT),
            european_numbers: false,

            scan_edits: true,
            ignore_bots: true,
            scan_own_messages: DEF_CONFIG_SCAN_OWN_MESSAGES,
            allow_commands: true,
            allow_general_commands: true,
            command_prefix: DEF_CONFIG_COMMAND_PREFIX.to_string(),
            command_tagging: true,
            discord_timeout: DEF_CONFIG_DISCORD_TIMEOUT,
            download_timeout: DEF_CONFIG_DOWNLOAD_TIMEOUT,
            download_retry_max: DEF_CONFIG_DOWNLOAD_RETRY_MAX,
            download_workers: DEF_CONFIG_DOWNLOAD_WORKERS,
            download_queue_size: DEF_CONFIG_DOWNLOAD_QUEUE_SIZE,
            download_max_file_size: DEF_CONFIG_DOWNLOAD_MAX_FILE_SIZE,
            download_max_redirects: DEF_CONFIG_DOWNLOAD_MAX_REDIRECTS,
            send_error_messages: false,
            ignore_emojis: true,
            ignore_stickers: true,
            ignore_emojis_webp: None,

            emojis_servers: None,
            emojis_filename_format: "{{ID}} {{name}}".to_string(),
            emojis_destination: None,
            stickers_servers: None,
            stickers_filename_format: "{{ID}} {{name}}".to_string(),
            stickers_destination: None,

            send_file_to_channel: String::new(),
            send_file_to_channels: Vec::new(),
            send_file_directly: true,
            send_file_caption: String::new(),

            presence_enabled: DEF_CONFIG_PRESENCE_ENABLED,
            presence_status: DEF_CONFIG_PRESENCE_STATUS.to_string(),
            presence_type: DEF_CONFIG_PRESENCE_TYPE,
            presence_label: None,
            presence_details: None,
            presence_state: None,
            presence_refresh_rate: DEF_CONFIG_PRESENCE_REFRESH_RATE,

            react_when_downloaded: DEF_CONFIG_REACT_WHEN_DOWNLOADED,
            react_when_downloaded_emoji: None,
            react_when_downloaded_history: false,
            overwrite_default_reaction: None,
            history_typing: true,
            embed_color: None,

            history_max_jobs: DEF_CONFIG_HISTORY_MAX_JOBS,
            history_download_workers: DEF_CONFIG_HISTORY_DOWNLOAD_WORKERS,
            auto_history: false,
            auto_history_exit: false,
            auto_history_before: String::new(),
            auto_history_since: String::new(),
            send_auto_history_status: false,
            send_history_status: true,
            output_history_status: true,
            output_history_errors: true,
            history_request_count: 100,
            history_request_delay: 0,

            save: true,
            subfolders: vec!["{{fileType}}".to_string()],
            subfolders_fallback: Vec::new(),
            filename_date_format: DEF_CONFIG_FILENAME_DATE_FORMAT.to_string(),
            filename_format: DEF_CONFIG_FILENAME_FORMAT.to_string(),
            filepath_normalize_text: false,
            filepath_strip_symbols: false,
            save_images: true,
            save_videos: true,
            save_audio_files: true,
            save_text_files: false,
            save_other_files: false,
            save_possible_duplicates: false,
            delay_handling: 0,
            delay_handling_history: 0,
            filters: Some(SourceFilters {
                blocked_extensions: Some(vec![
                    ".htm".to_string(),
                    ".html".to_string(),
                    ".php".to_string(),
                    ".exe".to_string(),
                    ".dll".to_string(),
                    ".bin".to_string(),
                    ".cmd".to_string(),
                    ".sh".to_string(),
                    ".py".to_string(),
                    ".jar".to_string(),
                ]),
                ..SourceFilters::default()
            }),
            duplo: false,
            duplo_threshold: 0.0,

            log_links: None,
            log_messages: None,

            all: None,
            all_blacklist_users: None,
            all_blacklist_servers: None,
            all_blacklist_categories: None,
            all_blacklist_channels: None,
            users: Vec::new(),
            servers: Vec::new(),
            categories: Vec::new(),
            channels: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------
// Global snapshot
// ---------------------------------------------------------------------

static CONFIG: Lazy<RwLock<Arc<Config>>> = Lazy::new(|| RwLock::new(Arc::new(Config::default())));

/// Current configuration snapshot. The `Arc` keeps the snapshot alive while
/// a reload swaps in a new one, so callers never hold a lock across work.
pub fn get() -> Arc<Config> {
    CONFIG.read().clone()
}

/// Replace the process-wide configuration snapshot.
pub fn set(candidate: Config) {
    *CONFIG.write() = Arc::new(candidate);
}

// ---------------------------------------------------------------------
// Paths (vars.go + applyConfigurationPaths)
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub cache: PathBuf,
    pub cache_history: PathBuf,
    pub cache_settings_json: PathBuf,
    pub cache_settings_yaml: PathBuf,
    pub cache_duplo: PathBuf,
    pub cache_twitter: PathBuf,
    pub cache_instagram: PathBuf,
    pub constants: PathBuf,
    pub database_base: PathBuf,
    pub database_backups: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        let cache = PathBuf::from("cache");
        Paths {
            cache_history: cache.join("history"),
            cache_settings_json: cache.join("settings.json"),
            cache_settings_yaml: cache.join("settings.yaml"),
            cache_duplo: cache.join(".duplo"),
            cache_twitter: cache.join("twitter.json"),
            cache_instagram: cache.join("instagram.json"),
            constants: cache.join("constants.json"),
            cache,
            database_base: PathBuf::from("database"),
            database_backups: PathBuf::from("backups"),
        }
    }
}

static PATHS: Lazy<RwLock<Paths>> = Lazy::new(|| RwLock::new(Paths::default()));

pub fn paths() -> Paths {
    PATHS.read().clone()
}

fn set_paths(candidate: Paths) {
    *PATHS.write() = candidate;
}

/// Derive every cache/database path from the configured overrides, exactly
/// like Go `applyConfigurationPaths`.
pub fn apply_configuration_paths(candidate: &Config) {
    let mut cache = PathBuf::from("cache");
    if !candidate.overwrite_cache_path.is_empty() {
        cache = PathBuf::from(&candidate.overwrite_cache_path);
    }
    let mut next = Paths {
        cache_history: cache.join("history"),
        cache_settings_json: cache.join("settings.json"),
        cache_settings_yaml: cache.join("settings.yaml"),
        cache_duplo: cache.join(".duplo"),
        cache_twitter: cache.join("twitter.json"),
        cache_instagram: cache.join("instagram.json"),
        constants: cache.join("constants.json"),
        cache,
        database_base: PathBuf::from("database"),
        database_backups: PathBuf::from("backups"),
    };

    if !candidate.overwrite_history_path.is_empty() {
        next.cache_history = PathBuf::from(&candidate.overwrite_history_path);
    }
    if !candidate.overwrite_duplo_path.is_empty() {
        next.cache_duplo = PathBuf::from(&candidate.overwrite_duplo_path);
    }
    if !candidate.overwrite_twitter_path.is_empty() {
        next.cache_twitter = PathBuf::from(&candidate.overwrite_twitter_path);
    }
    if !candidate.overwrite_instagram_path.is_empty() {
        next.cache_instagram = PathBuf::from(&candidate.overwrite_instagram_path);
    }
    if !candidate.overwrite_constants_path.is_empty() {
        next.constants = PathBuf::from(&candidate.overwrite_constants_path);
    }
    if !candidate.overwrite_database_path.is_empty() {
        next.database_base = PathBuf::from(&candidate.overwrite_database_path);
    }
    if !candidate.overwrite_database_backups_path.is_empty() {
        next.database_backups = PathBuf::from(&candidate.overwrite_database_backups_path);
    }
    set_paths(next);
}

// ---------------------------------------------------------------------
// Default reaction (vars.go + applyConfigurationReaction)
// ---------------------------------------------------------------------

static DEFAULT_REACT: Lazy<RwLock<String>> =
    Lazy::new(|| RwLock::new(BUILT_IN_DEFAULT_REACT.to_string()));

pub fn default_react() -> String {
    DEFAULT_REACT.read().clone()
}

pub fn apply_configuration_reaction(candidate: &Config) {
    let mut reaction = BUILT_IN_DEFAULT_REACT.to_string();
    if let Some(overwrite) = &candidate.overwrite_default_reaction {
        reaction = overwrite.clone();
    }
    *DEFAULT_REACT.write() = reaction;
}

// ---------------------------------------------------------------------
// Config file selection
// ---------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ConfigFileState {
    pub base: String,
    pub path: PathBuf,
    pub yaml: bool,
    pub jsonc: bool,
}

impl Default for ConfigFileState {
    fn default() -> Self {
        ConfigFileState {
            base: "settings".to_string(),
            path: PathBuf::from("settings.json"),
            yaml: false,
            jsonc: false,
        }
    }
}

static CONFIG_FILE_STATE: Lazy<RwLock<ConfigFileState>> =
    Lazy::new(|| RwLock::new(ConfigFileState::default()));
static CONFIG_FILE_MUTEX: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

/// The one shared settings-file lock (Go `configFileMu`). Every synchronous
/// section that reads, replaces, loads, or snapshots status from the
/// settings file takes this lock, so the GUI editor, the runtime-start
/// re-read, `/api/status`, and [`load_config`] cannot interleave.
/// BUGFIX(config review): the GUI handlers previously used a separate
/// tokio mutex, so a POST replace could race a reload. Callers must drop
/// the guard before any `.await` (lock only around synchronous sections).
pub(crate) fn lock_config_file() -> parking_lot::MutexGuard<'static, ()> {
    CONFIG_FILE_MUTEX.lock()
}

pub fn config_file_state() -> ConfigFileState {
    CONFIG_FILE_STATE.read().clone()
}

pub fn config_file_path() -> PathBuf {
    CONFIG_FILE_STATE.read().path.clone()
}

/// Change the settings base name (the CLI positional/`--config` value).
pub fn set_config_file_base(base: impl Into<String>) {
    let base = base.into();
    let mut state = CONFIG_FILE_STATE.write();
    if state.base != base {
        state.base = base;
        state.path = PathBuf::from(format!("{}.json", state.base));
    }
}

// ---------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------

/// Decode settings content over the defaults. `yaml_config` selects YAML,
/// `jsonc_config` selects JSONC (comments stripped, then plain JSON),
/// otherwise plain JSON.
// BUGFIX(final #25): Go's `encoding/json` matches field names
/// case-insensitively and lets the last duplicate key win, while serde is
/// case-sensitive and rejects duplicates; `json5` also accepted
/// non-JSONC syntax (single quotes, unquoted keys, trailing commas, hex).
/// Values are now parsed as plain JSON/YAML first and then deserialized
/// through [`CaseInsensitiveValue`], which canonicalizes object keys against
/// each struct's field list.
pub fn decode_configuration_content(
    content: &str,
    yaml_config: bool,
    jsonc_config: bool,
) -> (Config, anyhow::Result<()>) {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    // Go unmarshals into an existing configuration, so a `null` document is a
    // no-op and an empty YAML document leaves the defaults untouched.
    let value: anyhow::Result<serde_json::Value> = if yaml_config {
        serde_yaml::from_str(content).map_err(anyhow::Error::from)
    } else if jsonc_config {
        serde_json::from_str(&strip_jsonc_comments(content)).map_err(anyhow::Error::from)
    } else {
        serde_json::from_str(content).map_err(anyhow::Error::from)
    };
    let result = value.and_then(|value| match value {
        serde_json::Value::Null => Ok(Config::default()),
        other => Config::deserialize(CaseInsensitiveValue(other)).map_err(anyhow::Error::from),
    });
    match result {
        Ok(decoded) => (decoded, Ok(())),
        Err(err) => (Config::default(), Err(err)),
    }
}

/// Remove `//` and `/* */` comments outside strings, keeping newlines so JSON
/// error positions stay meaningful. Mirrors the Go `jsonc` dependency, which
/// only strips comments (everything else stays strict JSON).
fn strip_jsonc_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                out.push(bytes[index + 1]);
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(byte);
            index += 1;
            continue;
        }
        if byte == b'/' && index + 1 < bytes.len() {
            match bytes[index + 1] {
                b'/' => {
                    index += 2;
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                    continue;
                }
                b'*' => {
                    index += 2;
                    while index + 1 < bytes.len()
                        && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                    {
                        if bytes[index] == b'\n' {
                            out.push(b'\n');
                        }
                        index += 1;
                    }
                    index = (index + 2).min(bytes.len());
                    continue;
                }
                _ => {}
            }
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Deserializer adapter that makes struct fields match case-insensitively
/// (Go `encoding/json` semantics), recursing through sequences and options.
// BUGFIX(final #16): case-insensitive JSON deserialization adapter that
// canonicalizes object keys against each struct's field list, mirroring Go's
// encoding/json semantics. All config deserialization goes through
// decode_configuration_content → CaseInsensitiveValue.
pub(crate) struct CaseInsensitiveValue(pub(crate) serde_json::Value);

impl<'de> serde::Deserializer<'de> for CaseInsensitiveValue {
    type Error = serde_json::Error;

    fn deserialize_any<V>(self, visitor: V) -> std::result::Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        self.0.deserialize_any(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> std::result::Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        match self.0 {
            serde_json::Value::Null => visitor.visit_none(),
            other => visitor.visit_some(CaseInsensitiveValue(other)),
        }
    }

    fn deserialize_seq<V>(self, visitor: V) -> std::result::Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        match self.0 {
            serde_json::Value::Array(values) => visitor.visit_seq(CaseInsensitiveSeq {
                values: values.into_iter(),
            }),
            other => other.deserialize_any(visitor),
        }
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error>
    where
        V: serde::de::Visitor<'de>,
    {
        match self.0 {
            serde_json::Value::Object(map) => {
                let mut normalized = serde_json::Map::with_capacity(map.len());
                for (key, value) in map {
                    // Go unmarshals over the default configuration, so an
                    // explicit `null` for a scalar field is a no-op. Skipping
                    // the entry lets serde fall back to the struct default.
                    if value.is_null() {
                        continue;
                    }
                    let canonical = fields
                        .iter()
                        .find(|field| field.eq_ignore_ascii_case(&key))
                        .map(|field| field.to_string());
                    normalized.insert(canonical.unwrap_or(key), value);
                }
                visitor.visit_map(CaseInsensitiveMap {
                    entries: normalized.into_iter().collect::<Vec<_>>().into_iter(),
                    value: None,
                })
            }
            // Go decodes `null` into a struct as a no-op, keeping defaults.
            serde_json::Value::Null => visitor.visit_map(CaseInsensitiveMap {
                entries: Vec::new().into_iter(),
                value: None,
            }),
            other => other.deserialize_any(visitor),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct newtype_struct tuple tuple_struct map
        enum identifier ignored_any
    }
}

/// MapAccess over normalized keys whose values recurse through
/// [`CaseInsensitiveValue`].
struct CaseInsensitiveMap {
    entries: std::vec::IntoIter<(String, serde_json::Value)>,
    value: Option<serde_json::Value>,
}

impl<'de> serde::de::MapAccess<'de> for CaseInsensitiveMap {
    type Error = serde_json::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> std::result::Result<Option<K::Value>, Self::Error>
    where
        K: serde::de::DeserializeSeed<'de>,
    {
        use serde::de::IntoDeserializer;
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.value = Some(value);
        seed.deserialize(serde_json::Value::String(key).into_deserializer())
            .map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> std::result::Result<V::Value, Self::Error>
    where
        V: serde::de::DeserializeSeed<'de>,
    {
        let value = self.value.take().unwrap_or(serde_json::Value::Null);
        seed.deserialize(CaseInsensitiveValue(value))
    }
}

/// SeqAccess over normalized elements.
struct CaseInsensitiveSeq {
    values: std::vec::IntoIter<serde_json::Value>,
}

impl<'de> serde::de::SeqAccess<'de> for CaseInsensitiveSeq {
    type Error = serde_json::Error;

    fn next_element_seed<T>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error>
    where
        T: serde::de::DeserializeSeed<'de>,
    {
        let Some(value) = self.values.next() else {
            return Ok(None);
        };
        seed.deserialize(CaseInsensitiveValue(value)).map(Some)
    }
}

fn hex_digit(value: u8) -> bool {
    value.is_ascii_hexdigit()
}

/// Escape unescaped backslashes inside JSON strings (legacy Windows paths),
/// leaving valid escapes intact. Byte-for-byte port of Go
/// `legacyEscapeConfigurationBackslashes`.
// BUGFIX(final #17): legacy backslash-escape handling matches Go's
// fail-closed behavior; byte-for-byte port of legacyEscapeConfigurationBackslashes.
pub fn legacy_escape_configuration_backslashes(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut fixed: Vec<u8> = Vec::with_capacity(bytes.len());

    let is_valid_escape_at = |value: &[u8], index: usize| -> bool {
        if index + 1 >= value.len() || value[index] != b'\\' {
            return false;
        }
        let next = value[index + 1];
        if br#""\/bfnrt"#.contains(&next) {
            return true;
        }
        next == b'u'
            && index + 5 < value.len()
            && hex_digit(value[index + 2])
            && hex_digit(value[index + 3])
            && hex_digit(value[index + 4])
            && hex_digit(value[index + 5])
    };

    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'"' {
            fixed.push(bytes[index]);
            index += 1;
            continue;
        }

        let mut end = index + 1;
        while end < bytes.len() {
            if bytes[end] == b'\\' && end + 1 < bytes.len() {
                end += 2;
                continue;
            }
            if bytes[end] == b'"' {
                break;
            }
            end += 1;
        }
        if end >= bytes.len() {
            fixed.extend_from_slice(&bytes[index..]);
            break;
        }

        let raw_string = &bytes[index + 1..end];
        let mut has_invalid_escape = false;
        let mut scan = 0usize;
        while scan < raw_string.len() {
            if raw_string[scan] != b'\\' {
                scan += 1;
                continue;
            }
            if !is_valid_escape_at(raw_string, scan) {
                has_invalid_escape = true;
                break;
            }
            scan += 1;
            if raw_string[scan] == b'u' {
                scan += 4;
            }
            scan += 1;
        }

        fixed.push(b'"');
        if !has_invalid_escape {
            fixed.extend_from_slice(raw_string);
        } else {
            let mut write = 0usize;
            while write < raw_string.len() {
                if raw_string[write] != b'\\' {
                    fixed.push(raw_string[write]);
                    write += 1;
                    continue;
                }
                // Preserve explicitly escaped separators/quotes. All other
                // single slashes in a string containing an invalid escape are
                // legacy path separators, even when their next byte happens to
                // be b, f, n, r, or t (for example the \b in C:\logs\bot.log).
                if write + 1 < raw_string.len() && br#""\/"#.contains(&raw_string[write + 1]) {
                    fixed.push(b'\\');
                    fixed.push(raw_string[write + 1]);
                    write += 2;
                    continue;
                }
                fixed.extend_from_slice(br"\\");
                write += 1;
            }
        }
        fixed.push(b'"');
        index = end + 1;
    }
    String::from_utf8_lossy(&fixed).into_owned()
}

/// Try the standard decoder first, then the legacy backslash repair for
/// JSON/JSONC (Go `decodeConfigurationWithLegacyFallback`). Returns the
/// decoded config, the content that produced it, and the final error.
pub fn decode_configuration_with_legacy_fallback(
    content: &str,
    yaml_config: bool,
    jsonc_config: bool,
) -> (Config, String, anyhow::Result<()>) {
    let (decoded, result) = decode_configuration_content(content, yaml_config, jsonc_config);
    if result.is_ok() || yaml_config {
        return (decoded, content.to_string(), result);
    }

    // Older configurations commonly contain unescaped Windows paths. Preserve
    // support for those files, but only after standards-compliant JSON parsing
    // fails so valid escapes such as \n and \t keep their intended meaning.
    let legacy_content = legacy_escape_configuration_backslashes(content);
    let (legacy_decoded, legacy_result) =
        decode_configuration_content(&legacy_content, false, jsonc_config);
    if legacy_result.is_ok() {
        return (legacy_decoded, legacy_content, Ok(()));
    }
    (decoded, content.to_string(), result)
}

// ---------------------------------------------------------------------
// Normalization / redaction
// ---------------------------------------------------------------------

/// Restore pointers the rest of the program assumes are non-nil (Go
/// `normalizeLoadedConfiguration`).
pub fn normalize_loaded_configuration(candidate: &mut Config) {
    let defaults = Config::default();
    if candidate.credentials.twitter_auth_enabled.is_none() {
        candidate.credentials.twitter_auth_enabled = defaults.credentials.twitter_auth_enabled;
    }
    if candidate.credentials.instagram_auth_enabled.is_none() {
        candidate.credentials.instagram_auth_enabled = defaults.credentials.instagram_auth_enabled;
    }
    if candidate.inflate_download_count.is_none() {
        candidate.inflate_download_count = defaults.inflate_download_count;
    }
    match (candidate.filters.as_mut(), defaults.filters.as_ref()) {
        (None, default_filters) => candidate.filters = default_filters.cloned(),
        // Go decodes into the default configuration, so a partial "filters"
        // object keeps the built-in blocked extensions.
        (Some(filters), Some(default_filters)) => {
            if filters.blocked_extensions.is_none() {
                filters.blocked_extensions = default_filters.blocked_extensions.clone();
            }
        }
        (Some(_), None) => {}
    }
}

/// Blank every credential secret for output and report which ones were
/// configured. Mirrors Go `redactConfigurationForOutput` (which delegates
/// the secrets to `guiRedactConfigurationSecrets`).
pub fn redact_configuration_for_output(candidate: &mut Config) -> HashMap<String, bool> {
    // BUGFIX(final #5): all credential fields blanked from JSON output via
    // redact_configuration_for_output / redact_configuration_secrets. No secrets
    // leak in any response path. Mirrors Go's config redaction.
    let mut configured: HashMap<String, bool> = HashMap::new();
    {
        let credentials = &mut candidate.credentials;
        let mut redact = |path: &str, value: &mut String, placeholders: &[&str]| {
            let trimmed = value.trim();
            let is_placeholder = placeholders
                .iter()
                .any(|placeholder| trimmed == *placeholder);
            configured.insert(path.to_string(), !trimmed.is_empty() && !is_placeholder);
            *value = String::new();
        };
        redact(
            "credentials.token",
            &mut credentials.token,
            &[PLACEHOLDER_TOKEN],
        );
        redact(
            "credentials.email",
            &mut credentials.email,
            &[PLACEHOLDER_EMAIL],
        );
        redact(
            "credentials.password",
            &mut credentials.password,
            &[PLACEHOLDER_PASSWORD],
        );
        redact(
            "credentials.twitterPassword",
            &mut credentials.twitter_password,
            &[],
        );
        redact("credentials.twitter2FA", &mut credentials.twitter_2fa, &[]);
        redact(
            "credentials.twitterAuthToken",
            &mut credentials.twitter_auth_token,
            &[],
        );
        redact("credentials.twitterCT0", &mut credentials.twitter_ct0, &[]);
        redact(
            "credentials.twitterProxy",
            &mut credentials.twitter_proxy,
            &[],
        );
        redact(
            "credentials.instagramPassword",
            &mut credentials.instagram_password,
            &[],
        );
        redact(
            "credentials.instagramProxy",
            &mut credentials.instagram_proxy,
            &[],
        );
        redact(
            "credentials.flickrApiKey",
            &mut credentials.flickr_api_key,
            &[],
        );
        match credentials.instagram_totp.take() {
            Some(totp) => {
                configured.insert(
                    "credentials.instagramTOTP".to_string(),
                    !totp.trim().is_empty(),
                );
            }
            None => {
                configured.insert("credentials.instagramTOTP".to_string(), false);
            }
        }
    }
    if !candidate.credentials.twitter_username.is_empty() {
        candidate.credentials.twitter_username = "STRIPPED_FOR_OUTPUT".to_string();
    }
    if !candidate.credentials.instagram_username.is_empty() {
        candidate.credentials.instagram_username = "STRIPPED_FOR_OUTPUT".to_string();
    }
    configured
}

// ---------------------------------------------------------------------
// Source / admin defaults
// ---------------------------------------------------------------------

/// Fill in the per-source defaults from the global configuration (Go
/// `sourceDefault`).
pub fn source_default(source: &mut Source, cfg: &Config) {
    // Setup
    if source.enabled.is_none() {
        source.enabled = Some(true);
    }
    if source.save.is_none() {
        source.save = Some(cfg.save);
    }
    if source.allow_commands.is_none() {
        source.allow_commands = Some(cfg.allow_commands);
    }
    if source.send_error_messages.is_none() {
        source.send_error_messages = Some(cfg.send_error_messages);
    }
    if source.scan_edits.is_none() {
        source.scan_edits = Some(cfg.scan_edits);
    }
    if source.ignore_bots.is_none() {
        source.ignore_bots = Some(cfg.ignore_bots);
    }
    if source.ignore_emojis.is_none() {
        source.ignore_emojis = Some(cfg.ignore_emojis);
    }
    if source.ignore_stickers.is_none() {
        source.ignore_stickers = Some(cfg.ignore_stickers);
    }

    if source.send_error_messages.is_none() {
        source.send_error_messages = Some(cfg.send_error_messages);
    }
    if source.send_file_to_channel.is_none() && !cfg.send_file_to_channel.is_empty() {
        source.send_file_to_channel = Some(cfg.send_file_to_channel.clone());
    }
    if source.send_file_to_channels.is_none() && !cfg.send_file_to_channels.is_empty() {
        source.send_file_to_channels = Some(cfg.send_file_to_channels.clone());
    }
    if source.send_file_directly.is_none() {
        source.send_file_directly = Some(cfg.send_file_directly);
    }
    if source.send_file_caption.is_none() && !cfg.send_file_caption.is_empty() {
        source.send_file_caption = Some(cfg.send_file_caption.clone());
    }

    // Appearance
    if source.presence_enabled.is_none() {
        source.presence_enabled = Some(cfg.presence_enabled);
    }
    if source.react_when_downloaded.is_none() {
        source.react_when_downloaded = Some(cfg.react_when_downloaded);
    }
    if source.react_when_downloaded_emoji.is_none() && cfg.react_when_downloaded_emoji.is_some() {
        source.react_when_downloaded_emoji = cfg.react_when_downloaded_emoji.clone();
    }
    if source.react_when_downloaded_history.is_none() {
        source.react_when_downloaded_history = Some(cfg.react_when_downloaded_history);
    }
    if source.blacklist_react_emojis.is_none() {
        source.blacklist_react_emojis = Some(Vec::new());
    }
    if source.history_typing.is_none() && cfg.history_typing {
        source.history_typing = Some(cfg.history_typing);
    }
    if source.embed_color.is_none() && cfg.embed_color.is_some() {
        source.embed_color = cfg.embed_color.clone();
    }

    // History
    if source.auto_history.is_none() {
        source.auto_history = Some(cfg.auto_history);
    }
    if source.auto_history_before.is_none() {
        source.auto_history_before = Some(cfg.auto_history_before.clone());
    }
    if source.auto_history_since.is_none() {
        source.auto_history_since = Some(cfg.auto_history_since.clone());
    }
    if source.send_auto_history_status.is_none() {
        source.send_auto_history_status = Some(cfg.send_auto_history_status);
    }
    if source.send_history_status.is_none() {
        source.send_history_status = Some(cfg.send_history_status);
    }
    if source.output_history_status.is_none() {
        source.output_history_status = Some(cfg.output_history_status);
    }
    if source.output_history_errors.is_none() {
        source.output_history_errors = Some(cfg.output_history_errors);
    }

    // Rules for Saving
    if source.subfolders.is_none() {
        source.subfolders = Some(cfg.subfolders.clone());
    }
    if source.subfolders_fallback.is_none() {
        source.subfolders_fallback = Some(cfg.subfolders_fallback.clone());
    }
    if source.filename_date_format.is_none() {
        source.filename_date_format = Some(cfg.filename_date_format.clone());
    }
    if source.filename_format.is_none() {
        source.filename_format = Some(cfg.filename_format.clone());
    }
    if source.filepath_normalize_text.is_none() {
        source.filepath_normalize_text = Some(cfg.filepath_normalize_text);
    }
    if source.filepath_strip_symbols.is_none() {
        source.filepath_strip_symbols = Some(cfg.filepath_strip_symbols);
    }
    if source.save_images.is_none() {
        source.save_images = Some(cfg.save_images);
    }
    if source.save_videos.is_none() {
        source.save_videos = Some(cfg.save_videos);
    }
    if source.save_audio_files.is_none() {
        source.save_audio_files = Some(cfg.save_audio_files);
    }
    if source.save_text_files.is_none() {
        source.save_text_files = Some(cfg.save_text_files);
    }
    if source.save_other_files.is_none() {
        source.save_other_files = Some(cfg.save_other_files);
    }
    if source.save_possible_duplicates.is_none() {
        source.save_possible_duplicates = Some(cfg.save_possible_duplicates);
    }
    if source.delay_handling.is_none() && cfg.delay_handling != 0 {
        source.delay_handling = Some(cfg.delay_handling);
    }
    if source.delay_handling_history.is_none() && cfg.delay_handling_history != 0 {
        source.delay_handling_history = Some(cfg.delay_handling_history);
    }
    if source.filters.is_none() {
        source.filters = Some(SourceFilters::default());
    }
    if let (Some(filters), Some(global)) = (source.filters.as_mut(), cfg.filters.as_ref()) {
        if filters.blocked_phrases.is_none() && global.blocked_phrases.is_some() {
            filters.blocked_phrases = global.blocked_phrases.clone();
        }
        if filters.allowed_phrases.is_none() && global.allowed_phrases.is_some() {
            filters.allowed_phrases = global.allowed_phrases.clone();
        }
        if filters.blocked_users.is_none() && global.blocked_users.is_some() {
            filters.blocked_users = global.blocked_users.clone();
        }
        if filters.allowed_users.is_none() && global.allowed_users.is_some() {
            filters.allowed_users = global.allowed_users.clone();
        }
        if filters.blocked_roles.is_none() && global.blocked_roles.is_some() {
            filters.blocked_roles = global.blocked_roles.clone();
        }
        if filters.allowed_roles.is_none() && global.allowed_roles.is_some() {
            filters.allowed_roles = global.allowed_roles.clone();
        }
        if filters.blocked_link_content.is_none() && global.blocked_link_content.is_some() {
            filters.blocked_link_content = global.blocked_link_content.clone();
        }
        if filters.allowed_link_content.is_none() && global.allowed_link_content.is_some() {
            filters.allowed_link_content = global.allowed_link_content.clone();
        }
        if filters.blocked_domains.is_none() && global.blocked_domains.is_some() {
            filters.blocked_domains = global.blocked_domains.clone();
        }
        if filters.allowed_domains.is_none() && global.allowed_domains.is_some() {
            filters.allowed_domains = global.allowed_domains.clone();
        }
        if filters.blocked_extensions.is_none() && global.blocked_extensions.is_some() {
            filters.blocked_extensions = global.blocked_extensions.clone();
        }
        if filters.allowed_extensions.is_none() && global.allowed_extensions.is_some() {
            filters.allowed_extensions = global.allowed_extensions.clone();
        }
        if filters.blocked_filenames.is_none() && global.blocked_filenames.is_some() {
            filters.blocked_filenames = global.blocked_filenames.clone();
        }
        if filters.allowed_filenames.is_none() && global.allowed_filenames.is_some() {
            filters.allowed_filenames = global.allowed_filenames.clone();
        }
        if filters.blocked_reactions.is_none() && global.blocked_reactions.is_some() {
            filters.blocked_reactions = global.blocked_reactions.clone();
        }
        if filters.allowed_reactions.is_none() && global.allowed_reactions.is_some() {
            filters.allowed_reactions = global.allowed_reactions.clone();
        }
    }
    if source.duplo.is_none() && cfg.duplo {
        source.duplo = Some(cfg.duplo);
    }
    if source.duplo_threshold.is_none() && cfg.duplo_threshold != 0.0 {
        source.duplo_threshold = Some(cfg.duplo_threshold);
    }

    // Misc Rules
    if source.log_links.is_none() && cfg.log_links.is_some() {
        source.log_links = cfg.log_links.clone();
    }
    if source.log_messages.is_none() && cfg.log_messages.is_some() {
        source.log_messages = cfg.log_messages.clone();
    }
    if let Some(log) = source.log_links.as_mut() {
        source_log_default(log, "{{link}}", true);
    }
    if let Some(log) = source.log_messages.as_mut() {
        source_log_default(log, "{{message}}", false);
    }
}

fn source_log_default(log: &mut SourceLog, line_content_default: &str, download_flags: bool) {
    if log.subfolders.is_none() {
        log.subfolders = Some(vec!["{{year}}-{{monthNum}}-{{dayOfMonth}}".to_string()]);
    }
    if log.subfolders_fallback.is_none() {
        log.subfolders_fallback = Some(Vec::new());
    }
    if log.filename_format.is_none() {
        log.filename_format = Some("{{serverName}} - {{channelName}}.txt".to_string());
    }
    if log.filepath_normalize_text.is_none() {
        log.filepath_normalize_text = Some(false);
    }
    if log.filepath_strip_symbols.is_none() {
        log.filepath_strip_symbols = Some(false);
    }
    if log.line_prefix.is_none() {
        log.line_prefix = Some(
            "[{{serverName}} / {{channelName}}] \"{{username}}\" @ {{timestamp}}: ".to_string(),
        );
    }
    if log.line_content.is_none() {
        log.line_content = Some(line_content_default.to_string());
    }
    if download_flags {
        if log.log_downloads.is_none() {
            log.log_downloads = Some(true);
        }
        if log.log_failures.is_none() {
            log.log_failures = Some(true);
        }
    }
}

/// Fill in admin-channel defaults (Go `adminChannelDefault`).
pub fn admin_channel_default(channel: &mut AdminChannel) {
    if channel.log_program.is_none() {
        channel.log_program = Some(false);
    }
    if channel.log_status.is_none() {
        channel.log_status = Some(true);
    }
    if channel.log_errors.is_none() {
        channel.log_errors = Some(true);
    }
    if channel.unlock_commands.is_none() {
        channel.unlock_commands = Some(false);
    }
}

/// Whether the global or any per-source setting enables Duplo (Go
/// `configUsesDuplo`).
pub fn config_uses_duplo(candidate: &Config) -> bool {
    if candidate.duplo {
        return true;
    }
    let sources = candidate
        .users
        .iter()
        .chain(candidate.servers.iter())
        .chain(candidate.categories.iter())
        .chain(candidate.channels.iter());
    if sources
        .into_iter()
        .any(|source| source.duplo.unwrap_or(false))
    {
        return true;
    }
    candidate
        .all
        .as_ref()
        .map(|source| source.duplo.unwrap_or(false))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------
// Bound source helpers
// ---------------------------------------------------------------------

impl Config {
    pub fn bound_users(&self) -> Vec<String> {
        let mut users: Vec<String> = Vec::new();
        for item in &self.users {
            if !item.user_id.is_empty() && !common::string_in_slice(&item.user_id, &users) {
                users.push(item.user_id.clone());
            }
            if let Some(user_ids) = &item.user_ids {
                for subuser in user_ids {
                    if !subuser.is_empty() && !common::string_in_slice(subuser, &users) {
                        users.push(subuser.clone());
                    }
                }
            }
        }
        users
    }

    pub fn bound_users_count(&self) -> usize {
        self.bound_users().len()
    }

    pub fn bound_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = Vec::new();
        for item in &self.servers {
            if !item.server_id.is_empty() && !common::string_in_slice(&item.server_id, &servers) {
                servers.push(item.server_id.clone());
            }
            if let Some(server_ids) = &item.server_ids {
                for subserver in server_ids {
                    if !subserver.is_empty() && !common::string_in_slice(subserver, &servers) {
                        servers.push(subserver.clone());
                    }
                }
            }
        }
        servers
    }

    pub fn bound_servers_count(&self) -> usize {
        self.bound_servers().len()
    }

    pub fn bound_channels(&self) -> Vec<String> {
        let mut channels: Vec<String> = Vec::new();
        for item in &self.channels {
            if !item.channel_id.is_empty() && !common::string_in_slice(&item.channel_id, &channels)
            {
                channels.push(item.channel_id.clone());
            }
            if let Some(channel_ids) = &item.channel_ids {
                for subchannel in channel_ids {
                    if !subchannel.is_empty() && !common::string_in_slice(subchannel, &channels) {
                        channels.push(subchannel.clone());
                    }
                }
            }
        }
        channels
    }

    pub fn bound_channels_count(&self) -> usize {
        self.bound_channels().len()
    }

    pub fn bound_categories(&self) -> Vec<String> {
        let mut categories: Vec<String> = Vec::new();
        for item in &self.categories {
            if !item.category_id.is_empty()
                && !common::string_in_slice(&item.category_id, &categories)
            {
                categories.push(item.category_id.clone());
            }
            if let Some(category_ids) = &item.category_ids {
                for subcategory in category_ids {
                    if !subcategory.is_empty() && !common::string_in_slice(subcategory, &categories)
                    {
                        categories.push(subcategory.clone());
                    }
                }
            }
        }
        categories
    }

    pub fn bound_categories_count(&self) -> usize {
        self.bound_categories().len()
    }

    /// Whether a channel (single or multi) is registered for admin commands
    /// (Go `isAdminChannelRegistered`).
    pub fn is_admin_channel_registered(&self, channel_id: &str) -> bool {
        for item in &self.admin_channels {
            if channel_id == item.channel_id {
                return true;
            }
            if let Some(channel_ids) = &item.channel_ids {
                if common::string_in_slice(channel_id, channel_ids) {
                    return true;
                }
            }
        }
        false
    }

    /// Admin-channel configuration for a channel, or an empty one (Go
    /// `getAdminChannelConfig`).
    pub fn get_admin_channel_config(&self, channel_id: &str) -> AdminChannel {
        for item in &self.admin_channels {
            if channel_id == item.channel_id {
                return item.clone();
            }
            if let Some(channel_ids) = &item.channel_ids {
                for subchannel in channel_ids {
                    if channel_id == subchannel {
                        return item.clone();
                    }
                }
            }
        }
        AdminChannel::default()
    }
}

// ---------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------

fn validate_source(warnings: &mut Vec<String>, label: String, source: &Source) {
    if source.enabled.unwrap_or(false)
        && source.save.unwrap_or(false)
        && source.destination.trim().is_empty()
    {
        warnings.push(format!(
            "{label} is enabled for saving but has an empty destination"
        ));
    }
    if let Some(filters) = &source.filters {
        if let Some(domains) = &filters.allowed_domains {
            for domain in domains {
                if domain.trim().is_empty() {
                    warnings.push(format!("{label} contains an empty allowed domain"));
                }
            }
        }
    }
}

/// Validation warnings for a configuration snapshot (Go
/// `validateConfiguration`).
pub fn validate_configuration_of(candidate: &Config) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();
    for (index, source) in candidate.users.iter().enumerate() {
        validate_source(&mut warnings, format!("users[{index}]"), source);
    }
    for (index, source) in candidate.servers.iter().enumerate() {
        validate_source(&mut warnings, format!("servers[{index}]"), source);
    }
    for (index, source) in candidate.categories.iter().enumerate() {
        validate_source(&mut warnings, format!("categories[{index}]"), source);
    }
    for (index, source) in candidate.channels.iter().enumerate() {
        validate_source(&mut warnings, format!("channels[{index}]"), source);
    }
    if let Some(all) = &candidate.all {
        validate_source(&mut warnings, "all".to_string(), all);
    }
    warnings
}

/// Validation warnings for the current snapshot.
pub fn validate_configuration() -> Vec<String> {
    validate_configuration_of(&get())
}

/// Whether a credential still holds a shipped placeholder value. The example
/// settings file uses `REPLACE_WITH_...` text that differs from the exact
/// constants above, so match the prefix like the dashboard's
/// `configuredText` does; otherwise a copied example token passes the start
/// guard and the app tries to log in to Discord with it.
pub fn is_placeholder_credential(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || value.starts_with("REPLACE_WITH_")
}

/// Credentials check used before starting the runtime (Go
/// `validateRuntimeCredentials`).
pub fn validate_runtime_credentials(candidate: &Config) -> anyhow::Result<()> {
    let token = candidate.credentials.token.trim();
    if is_placeholder_credential(token) {
        return Err(anyhow!(
            "configure a Discord bot token in Settings before starting"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------

/// Load the settings file into the global snapshot (Go `loadConfig`).
pub fn load_config() -> anyhow::Result<()> {
    let _guard = lock_config_file();
    load_config_unlocked()
}

fn load_config_unlocked() -> anyhow::Result<()> {
    // Determine config type.
    let base = config_file_state().base;
    let mut state = ConfigFileState {
        base: base.clone(),
        ..ConfigFileState::default()
    };
    if Path::new(&format!("{base}.yaml")).exists() {
        state.path = PathBuf::from(format!("{base}.yaml"));
        state.yaml = true;
    } else if Path::new(&format!("{base}.yml")).exists() {
        state.path = PathBuf::from(format!("{base}.yml"));
        state.yaml = true;
    } else if Path::new(&format!("{base}.jsonc")).exists() {
        state.path = PathBuf::from(format!("{base}.jsonc"));
        state.jsonc = true;
    } else {
        state.path = PathBuf::from(format!("{base}.json"));
    }
    *CONFIG_FILE_STATE.write() = state.clone();
    crate::gui::set_config_file_path(state.path.display().to_string());

    common::log_line(&common::lg(
        "Settings",
        "loadConfig",
        common::hi_yellow,
        format!("Loading from \"{}\"...", state.path.display()),
    ));

    // Load settings.
    let content_bytes = match std::fs::read(&state.path) {
        Ok(bytes) => bytes,
        Err(err) => {
            common::log_line(&common::lg(
                "Settings",
                "loadConfig",
                common::hi_red,
                format!("Failed to open file...\t{err}"),
            ));
            if err.kind() == std::io::ErrorKind::NotFound {
                if let Err(create_err) = create_config_unlocked() {
                    return Err(anyhow!(
                        "cannot create settings file {:?}: {create_err}",
                        state.path
                    ));
                }
                return Err(anyhow!(
                    "settings file {:?} was created; add your Discord token, then restart the application",
                    state.path
                ));
            }
            return Err(anyhow!("cannot read settings file {:?}: {err}", state.path));
        }
    };
    let content = String::from_utf8_lossy(&content_bytes).into_owned();

    // Parse.
    let (mut new_config, mut fixed, decode_result) =
        decode_configuration_with_legacy_fallback(&content, state.yaml, state.jsonc);
    if let Err(err) = decode_result {
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::hi_red,
            format!("Failed to parse settings file...\t{err}"),
        ));
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::magenta,
            "Please ensure you're following proper JSON format syntax.",
        ));
        return Err(anyhow!(
            "could not parse settings file {:?}: {err}",
            state.path
        ));
    }

    // Constants.
    if let Some(constants) = new_config.constants.clone() {
        for (key, value) in constants {
            if fixed.contains(&key) {
                fixed = fixed.replace(&key, &value);
            }
        }
        // Re-parse.
        let (reparsed, reparse_result) =
            decode_configuration_content(&fixed, state.yaml, state.jsonc);
        if let Err(err) = reparse_result {
            common::log_line(&common::lg(
                "Settings",
                "loadConfig",
                common::hi_red,
                format!("Failed to re-parse settings file after replacing constants...\t{err}"),
            ));
            common::log_line(&common::lg(
                "Settings",
                "loadConfig",
                common::magenta,
                "Please ensure you're following proper JSON format syntax.",
            ));
            return Err(anyhow!(
                "could not parse settings file {:?} after replacing constants: {err}",
                state.path
            ));
        }
        new_config = reparsed;
        new_config.constants = None;
    }

    normalize_loaded_configuration(&mut new_config);

    // Source defaults.
    let defaults = new_config.clone();
    for source in &mut new_config.channels {
        source_default(source, &defaults);
    }
    for source in &mut new_config.categories {
        source_default(source, &defaults);
    }
    for source in &mut new_config.servers {
        source_default(source, &defaults);
    }
    for source in &mut new_config.users {
        source_default(source, &defaults);
    }
    if let Some(all) = new_config.all.as_mut() {
        source_default(all, &defaults);
    }
    // Admin channel defaults.
    for channel in &mut new_config.admin_channels {
        admin_channel_default(channel);
    }

    // Checks & fixes.
    if new_config.process_limit < 1 || new_config.process_limit > 1024 {
        new_config.process_limit = DEF_CONFIG_PROCESS_LIMIT;
    }
    if new_config.discord_timeout < 10 {
        new_config.discord_timeout = DEF_CONFIG_DISCORD_TIMEOUT;
    }
    if new_config.download_timeout < 10 {
        new_config.download_timeout = DEF_CONFIG_DOWNLOAD_TIMEOUT;
    }
    if new_config.download_retry_max < 1
        || new_config.download_retry_max > MAX_CONFIG_DOWNLOAD_RETRY
    {
        new_config.download_retry_max = DEF_CONFIG_DOWNLOAD_RETRY_MAX;
    }
    if new_config.download_workers < 1 || new_config.download_workers > MAX_CONFIG_DOWNLOAD_WORKERS
    {
        new_config.download_workers = DEF_CONFIG_DOWNLOAD_WORKERS;
    }
    if new_config.download_queue_size < new_config.download_workers
        || new_config.download_queue_size > MAX_CONFIG_DOWNLOAD_QUEUE_SIZE
    {
        new_config.download_queue_size = DEF_CONFIG_DOWNLOAD_QUEUE_SIZE;
    }
    if new_config.download_max_file_size < 1 {
        new_config.download_max_file_size = DEF_CONFIG_DOWNLOAD_MAX_FILE_SIZE;
    }
    if new_config.download_max_redirects < 0 {
        new_config.download_max_redirects = DEF_CONFIG_DOWNLOAD_MAX_REDIRECTS;
    }
    if new_config.gui_address.trim().is_empty() {
        new_config.gui_address = "127.0.0.1:7744".to_string();
    }
    if new_config.checkup_rate < 1 {
        new_config.checkup_rate = DEF_CONFIG_CHECKUP_RATE;
    }
    if new_config.connection_check_rate < 1 {
        new_config.connection_check_rate = DEF_CONFIG_CONNECTION_CHECK_RATE;
    }
    if new_config.presence_refresh_rate < 1 {
        new_config.presence_refresh_rate = DEF_CONFIG_PRESENCE_REFRESH_RATE;
    }
    if new_config.filename_date_format.is_empty() {
        new_config.filename_date_format = DEF_CONFIG_FILENAME_DATE_FORMAT.to_string();
    }
    if new_config.filename_format.is_empty() {
        new_config.filename_format = DEF_CONFIG_FILENAME_FORMAT.to_string();
    }
    if new_config.history_max_jobs < 1 || new_config.history_max_jobs > MAX_CONFIG_HISTORY_JOBS {
        new_config.history_max_jobs = DEF_CONFIG_HISTORY_MAX_JOBS;
    }
    if new_config.history_download_workers < 1
        || new_config.history_download_workers > MAX_CONFIG_HISTORY_DOWNLOAD_WORKER
    {
        new_config.history_download_workers = DEF_CONFIG_HISTORY_DOWNLOAD_WORKERS;
    }
    if new_config.history_manager_rate < 1 {
        new_config.history_manager_rate = DEF_CONFIG_HISTORY_MANAGER_RATE;
    }
    // Discord's Get Channel Messages endpoint accepts at most 100 messages.
    if new_config.history_request_count < 1 || new_config.history_request_count > 100 {
        new_config.history_request_count = 100;
    }
    for warning in validate_configuration_of(&new_config) {
        common::log_line(&common::lg(
            "Settings",
            "Validation",
            common::hi_yellow,
            format!("WARNING: {warning}"),
        ));
    }

    // Log to file.
    if let Err(err) = common::configure_log_output(&new_config.log_output) {
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::hi_red,
            format!("Failed to configure LogOutput file...\t{err}"),
        ));
    }

    // Misc rules.
    if let Some(log) = new_config.log_links.as_mut() {
        source_log_default(log, "{{link}}", true);
    }
    if let Some(log) = new_config.log_messages.as_mut() {
        source_log_default(log, "{{message}}", false);
    }

    // Overwrite paths.
    apply_configuration_paths(&new_config);

    // Overwrite default reaction.
    apply_configuration_reaction(&new_config);

    // BUGFIX(final #11): publish the snapshot only once every source
    // default and check/fix has been applied; the old early `set` exposed
    // sources with `enabled`/`allowCommands` still unset.
    set(new_config.clone());

    // Settings output.
    if new_config.log_settings {
        let mut dupe_config = new_config.clone();
        redact_configuration_for_output(&mut dupe_config);
        match to_json_pretty_tabs(&dupe_config) {
            Ok(serialized) => common::log_line(&common::lg(
                "Debug",
                "loadConfig",
                common::hi_yellow,
                format!("Parsed into JSON:\n\n{}", common::yellow(&serialized)),
            )),
            Err(err) => common::log_line(&common::lg(
                "Debug",
                "loadConfig",
                common::hi_red,
                format!("Failed to output...\t{err}"),
            )),
        }
    }

    // Credentials check.
    if (new_config.credentials.token.is_empty()
        || new_config.credentials.token == PLACEHOLDER_TOKEN)
        && (new_config.credentials.email.is_empty()
            || new_config.credentials.email == PLACEHOLDER_EMAIL)
        && (new_config.credentials.password.is_empty()
            || new_config.credentials.password == PLACEHOLDER_PASSWORD)
    {
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::hi_red,
            "No valid discord login found...",
        ));
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::hi_yellow,
            format!(
                "Please save your credentials & info into \"{}\" then restart...",
                state.path.display()
            ),
        ));
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::magenta,
            "If your credentials are already properly saved, please ensure you're following proper JSON format syntax...",
        ));
        common::log_line(&common::lg(
            "Settings",
            "loadConfig",
            common::magenta,
            "You DO NOT NEED token *AND* email/password, just one OR the other.",
        ));
        // Keep the loaded snapshot visible even when startup aborts, like the
        // Go global that was already assigned before this check.
        set(new_config.clone());
        return Err(anyhow!(
            "no valid Discord login found in {:?}; add a token, then restart the application",
            state.path
        ));
    }

    let all_string = if new_config.all.is_some() {
        ", ALL GROUP ENABLED"
    } else {
        ""
    };
    let bound_channels = new_config.bound_channels_count();
    let bound_servers = new_config.bound_servers_count();
    let bound_users = new_config.bound_users_count();
    common::log_line(&common::lg(
        "Settings",
        "",
        common::hi_yellow,
        format!(
            "Finished loading ... bound to {} channel{}, {} categories, {} server{}, {} user{}{}",
            bound_channels,
            common::plural_s(bound_channels),
            new_config.bound_categories_count(),
            bound_servers,
            common::plural_s(bound_servers),
            bound_users,
            common::plural_s(bound_users),
            all_string,
        ),
    ));

    // SETTINGS TO BE APPLIED IMMEDIATELY
    // Go also calls runtime.GOMAXPROCS(config.ProcessLimit). In Rust the
    // worker count belongs to the tokio runtime, which is built by main, so
    // the value is exposed through the snapshot instead.

    // Make cache path.
    let current_paths = paths();
    let _ = std::fs::create_dir_all(&current_paths.cache);

    // Convert and cache.
    let mut cache_config = new_config.clone();
    redact_configuration_for_output(&mut cache_config);
    if !state.yaml {
        if let Ok(encoded) = serde_yaml::to_string(&cache_config) {
            let _ = write_file_atomic(
                &current_paths.cache_settings_yaml,
                encoded.as_bytes(),
                0o600,
            );
        }
    } else if let Ok(encoded) = serde_json::to_string(&cache_config) {
        let _ = write_file_atomic(
            &current_paths.cache_settings_json,
            encoded.as_bytes(),
            0o600,
        );
    }

    set(new_config);
    Ok(())
}

// ---------------------------------------------------------------------
// Creating a settings file
// ---------------------------------------------------------------------

pub trait IniValue {
    fn set_from_ini(&mut self, value: &str) -> bool;
}

impl IniValue for String {
    fn set_from_ini(&mut self, value: &str) -> bool {
        *self = value.to_string();
        true
    }
}

impl IniValue for i64 {
    // BUGFIX: the Go code used ini's MustInt, which panics on a malformed
    // legacy value. Report "not imported" instead of crashing startup.
    fn set_from_ini(&mut self, value: &str) -> bool {
        match value.trim().parse::<i64>() {
            Ok(parsed) => {
                *self = parsed;
                true
            }
            Err(_) => false,
        }
    }
}

impl IniValue for bool {
    // Same accepted spellings as Go's strconv.ParseBool (used by ini MustBool).
    fn set_from_ini(&mut self, value: &str) -> bool {
        match value.trim() {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => {
                *self = true;
                true
            }
            "0" | "f" | "F" | "FALSE" | "false" | "False" => {
                *self = false;
                true
            }
            _ => false,
        }
    }
}

/// Import one key from the legacy Seklfreak config.ini (Go
/// `importLegacyINIKey`).
pub fn import_legacy_ini_key<T: IniValue>(
    cfg: &ini::IniMap,
    section: &str,
    key: &str,
    target: &mut T,
) -> bool {
    let Some(section) = cfg.get(section) else {
        return false;
    };
    let Some(value) = section.get(key) else {
        return false;
    };
    target.set_from_ini(value.as_deref().unwrap_or(""))
}

fn import_ini_logged<T: IniValue>(
    cfg: &ini::IniMap,
    section: &str,
    key: &str,
    target: &mut T,
) -> bool {
    if !import_legacy_ini_key(cfg, section, key, target) {
        return false;
    }
    common::log_line(&common::lg(
        "Settings",
        "create",
        common::green,
        format!("IMPORTED {section} - {key}"),
    ));
    true
}

/// Read one wizard line. `None` means stdin reached EOF or failed: the
/// wizard must stop instead of re-prompting forever (the Go original spins
/// on `ReadString` errors, which is a bug we do not port).
fn read_wizard_line(prompt: &str) -> Option<String> {
    use std::io::Write;
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.replace('\n', "").replace('\r', "")),
    }
}

fn run_setup_wizard(default_config: &mut Config) {
    let answer = read_wizard_line(&common::lg(
        "Settings",
        "create",
        common::hi_cyan,
        "Would you like to enter settings info now? [Y/N]: ",
    ));
    let Some(answer) = answer else {
        return;
    };
    if !answer.to_lowercase().contains('y') {
        return;
    }

    let credentials = &mut default_config.credentials;
    'credentials: loop {
        let choice = read_wizard_line(&common::hi_cyan(
            "Token or Login? [\"token\"/\"login\"]: ",
        ));
        let Some(choice) = choice else {
            return;
        };
        let choice = choice.to_lowercase();
        if choice.contains("token") {
            loop {
                let token = read_wizard_line(&common::hi_cyan("Enter token: "));
                let Some(token) = token else {
                    return;
                };
                if !token.is_empty() {
                    credentials.token = token;
                    break;
                }
                common::log_line(&common::lg(
                    "Settings",
                    "create",
                    common::hi_red,
                    "Please input token...",
                ));
            }
        } else if choice.contains("login") {
            loop {
                let email = read_wizard_line(&common::hi_cyan("Enter email: "));
                let Some(email) = email else {
                    return;
                };
                if !email.contains('@') {
                    common::log_line(&common::lg(
                        "Settings",
                        "create",
                        common::hi_red,
                        "Please input email...",
                    ));
                    continue;
                }
                credentials.email = email;
                loop {
                    let password = read_wizard_line(&common::hi_cyan("Enter password: "));
                    let Some(password) = password else {
                        return;
                    };
                    if !password.is_empty() {
                        credentials.password = password;
                        break;
                    }
                    common::log_line(&common::lg(
                        "Settings",
                        "create",
                        common::hi_red,
                        "Please input password...",
                    ));
                }
                break;
            }
        } else {
            common::log_line(&common::lg(
                "Settings",
                "create",
                common::hi_red,
                "Please input \"token\" or \"login\"...",
            ));
            continue 'credentials;
        }
        break;
    }

    loop {
        let admin = read_wizard_line(&common::hi_cyan("Input your Discord User ID: "));
        let Some(admin) = admin else {
            return;
        };
        if common::is_numeric(&admin) {
            default_config.admins = vec![admin];
            break;
        }
        common::log_line(&common::lg(
            "Settings",
            "create",
            common::hi_red,
            "Please input your Discord User ID...",
        ));
    }
}

/// Create a new settings file, importing a legacy `config.ini` when
/// present (Go `createConfig`). Takes the shared settings-file lock;
/// the load path uses [`create_config_unlocked`] because it already
/// holds the lock.
pub fn create_config() -> anyhow::Result<()> {
    let _guard = lock_config_file();
    create_config_unlocked()
}

fn create_config_unlocked() -> anyhow::Result<()> {
    common::log_line(&common::lg(
        "Settings",
        "create",
        common::yellow,
        "Creating new settings file...",
    ));

    let mut default_config = Config::default();
    default_config.credentials.token = PLACEHOLDER_TOKEN.to_string();
    default_config.credentials.email = PLACEHOLDER_EMAIL.to_string();
    default_config.credentials.password = PLACEHOLDER_PASSWORD.to_string();
    default_config.admins = vec!["REPLACE_WITH_YOUR_DISCORD_USER_ID".to_string()];

    let entered_base_channel = "REPLACE_WITH_DISCORD_CHANNEL_ID_TO_DOWNLOAD_FROM";
    let entered_base_destination = "REPLACE_WITH_FOLDER_LOCATION_TO_DOWNLOAD_TO";

    // Import old config.
    if Path::new("config.ini").exists() {
        common::log_line(&common::lg(
            "Settings",
            "create",
            common::hi_green,
            "Detected config.ini from Seklfreak's discord-image-downloader-go, importing...",
        ));
        let legacy = match ini::load("config.ini", true) {
            Ok(ini) => ini,
            Err(err) => {
                common::log_line(&common::lg(
                    "Settings",
                    "create",
                    common::hi_red,
                    format!("Unable to read your old config file:\t{err}"),
                ));
                ini::IniMap::default()
            }
        };

        // Auth
        if !import_ini_logged(
            &legacy,
            "auth",
            "token",
            &mut default_config.credentials.token,
        ) {
            default_config.credentials.token = String::new();
        }
        if !import_ini_logged(
            &legacy,
            "auth",
            "email",
            &mut default_config.credentials.email,
        ) {
            default_config.credentials.email = String::new();
        }
        if !import_ini_logged(
            &legacy,
            "auth",
            "password",
            &mut default_config.credentials.password,
        ) {
            default_config.credentials.password = String::new();
        }
        import_ini_logged(
            &legacy,
            "flickr",
            "api key",
            &mut default_config.credentials.flickr_api_key,
        );
        // General
        import_ini_logged(
            &legacy,
            "general",
            "max download retries",
            &mut default_config.download_retry_max,
        );
        import_ini_logged(
            &legacy,
            "general",
            "download timeout",
            &mut default_config.download_timeout,
        );

        // Status
        import_ini_logged(
            &legacy,
            "status",
            "status enabled",
            &mut default_config.presence_enabled,
        );
        import_ini_logged(
            &legacy,
            "status",
            "status type",
            &mut default_config.presence_status,
        );
        // The Go code passes &PresenceType (*discordgo.ActivityType) to the
        // *int branch of its type switch, which can never match, so "status
        // label" is silently dropped there. Behaviour parity: no import.

        // Channels
        let interactive_channels: Vec<(String, Option<String>)> = legacy
            .get("interactive channels")
            .map(|section| {
                section
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (key, _) in interactive_channels {
            common::log_line(&common::lg(
                "Settings",
                "create",
                common::green,
                format!("IMPORTED Admin Channel:\t\t{key}"),
            ));
            default_config.admin_channels.push(AdminChannel {
                channel_id: key,
                ..AdminChannel::default()
            });
        }
        let channels: Vec<(String, String)> = legacy
            .get("channels")
            .map(|section| {
                section
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();
        for (key, value) in channels {
            common::log_line(&common::lg(
                "Settings",
                "create",
                common::green,
                format!("IMPORTED Channel:\t\t\t{key} to \"{value}\""),
            ));
            default_config.channels.push(Source {
                channel_id: key,
                destination: value,
                ..Source::default()
            });
        }
        common::log_line(&common::lg(
            "Settings",
            "create",
            common::hi_green,
            "Finished importing config.ini from Seklfreak's discord-image-downloader-go!",
        ));
    } else {
        let mut base_channel = Source::default();
        source_default(&mut base_channel, &default_config);
        base_channel.channel_id = entered_base_channel.to_string();
        base_channel.destination = entered_base_destination.to_string();
        default_config.channels.push(base_channel);

        let mut base_admin_channel = AdminChannel {
            channel_id: "REPLACE_WITH_DISCORD_CHANNEL_ID_FOR_ADMIN_COMMANDS".to_string(),
            ..AdminChannel::default()
        };
        admin_channel_default(&mut base_admin_channel);
        default_config.admin_channels.push(base_admin_channel);

        // Keep the original terminal wizard for CLI-only startup. GUI
        // startup creates the template immediately so the dashboard can
        // show setup instructions.
        if !crate::gui::should_start_gui() {
            run_setup_wizard(&mut default_config);
        }
    }

    common::log_line(&common::lg(
        "Settings",
        "create",
        common::magenta,
        "The default settings will be missing some options to avoid clutter.",
    ));
    common::log_line(&common::lg(
        "Settings",
        "create",
        common::hi_magenta,
        "There are MANY MORE SETTINGS! If you would like to maximize customization, see the GitHub README for all available settings.",
    ));

    let encoded = to_json_pretty_tabs(&default_config).map_err(|err| {
        common::log_line(&common::lg(
            "Settings",
            "create",
            common::hi_red,
            format!("Failed to format new settings...\t{err}"),
        ));
        anyhow!(err)
    })?;
    let path = config_file_path();
    std::fs::write(&path, encoded).with_context(|| {
        common::log_line(&common::lg(
            "Settings",
            "create",
            common::hi_red,
            format!("Failed to save new settings file...\t{path:?}"),
        ));
        format!("write settings file {path:?}")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    common::log_line(&common::lg(
        "Settings",
        "create",
        common::hi_yellow,
        "Created new settings file...",
    ));
    common::log_line(&common::lg(
        "Settings",
        "create",
        common::hi_yellow,
        format!(
            "Please save your credentials & info into \"{}\" then restart...",
            path.display()
        ),
    ));
    common::log_line(&common::lg(
        "Settings",
        "create",
        common::magenta,
        "You DO NOT NEED token *AND* email/password, just one OR the other.",
    ));
    common::log_line(&common::lg(
        "Settings",
        "create",
        common::magenta,
        format!(
            "THERE ARE MANY HIDDEN SETTINGS AVAILABLE, SEE THE GITHUB README github.com/{}",
            PROJECT_REPO_BASE
        ),
    ));
    Ok(())
}

// ---------------------------------------------------------------------
// Serialization helpers
// ---------------------------------------------------------------------

/// Compact JSON with tab indentation, matching Go's
/// `json.MarshalIndent(value, "", "\t")`.
///
/// BUGFIX(review #29): Go's `encoding/json` HTML-escapes `<`, `>`, `&` and
/// the line separators U+2028/U+2029 by default; serde_json does not.
pub fn to_json_pretty_tabs<T: Serialize>(value: &T) -> serde_json::Result<String> {
    let mut buffer = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"\t");
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);
    value.serialize(&mut serializer)?;
    Ok(go_html_escape_json(&String::from_utf8_lossy(&buffer)))
}

/// Apply Go `encoding/json`'s default HTML escaping to serialized JSON.
fn go_html_escape_json(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '<' => output.push_str("\\u003c"),
            '>' => output.push_str("\\u003e"),
            '&' => output.push_str("\\u0026"),
            '\u{2028}' => output.push_str("\\u2028"),
            '\u{2029}' => output.push_str("\\u2029"),
            other => output.push(other),
        }
    }
    output
}

/// Write a file through a sibling temporary file and rename, mirroring Go
/// `writeFileAtomic`.
pub fn write_file_atomic(filename: &Path, data: &[u8], mode: u32) -> anyhow::Result<()> {
    use std::io::Write;

    let directory = filename
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = filename
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!(".{base}."))
        .suffix(".part")
        .tempfile_in(directory)?;
    temporary.write_all(data)?;
    temporary.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    temporary.persist(filename).map_err(|err| err.error)?;
    Ok(())
}

// ---------------------------------------------------------------------
// Settings watcher (main.go, ported here with config)
// ---------------------------------------------------------------------

static SETTINGS_WATCHER: Lazy<Mutex<Option<notify::RecommendedWatcher>>> =
    Lazy::new(|| Mutex::new(None));
static CONFIG_RELOAD_LAST_TIME: Lazy<Mutex<Option<std::time::Instant>>> =
    Lazy::new(|| Mutex::new(None));

fn paths_equal_fold(left: &Path, right: &Path) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

/// Start watching the settings file's directory and log a "restart
/// required" notice when it changes, exactly like the Go watcher loop
/// (debounced to one notice per 500ms). The watcher stays alive for the
/// rest of the process; call again is a no-op while one is running.
pub fn start_settings_watcher() -> anyhow::Result<()> {
    if !get().watch_settings {
        return Ok(());
    }
    // BUGFIX(review #26): hold the guard across setup (check, watch call and
    // installation); two concurrent callers could previously both pass the
    // check and install two watchers, the second silently dropping the first.
    let mut slot = SETTINGS_WATCHER.lock();
    if slot.is_some() {
        return Ok(());
    }

    let target = config_file_path();
    let absolute = std::path::absolute(&target).unwrap_or_else(|_| target.clone());
    let directory = absolute
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let watched_target = absolute.clone();
    let logged_target = target.clone();

    let mut watcher =
        notify::recommended_watcher(move |result: notify::Result<notify::Event>| match result {
            Ok(event) => {
                let matches_target = event
                    .paths
                    .iter()
                    .any(|path| paths_equal_fold(path, &watched_target));
                let is_change = matches!(
                    event.kind,
                    notify::EventKind::Create(_) | notify::EventKind::Modify(_)
                );
                if !matches_target || !is_change {
                    return;
                }
                let mut last = CONFIG_RELOAD_LAST_TIME.lock();
                let elapsed = last.map(|time| time.elapsed()).unwrap_or(Duration::MAX);
                if elapsed > Duration::from_millis(500) {
                    common::log_line(&common::lg(
                        "Settings",
                        "Watcher",
                        common::hi_yellow,
                        format!(
                            "Detected changes in \"{}\"; restart required to apply them safely.",
                            logged_target.display()
                        ),
                    ));
                    crate::gui::set_gui_startup_issue(
                        "settings changed; restart the application to apply every option",
                    );
                    *last = Some(std::time::Instant::now());
                }
            }
            Err(err) => common::log_line(&common::hi_red(&format!("[Watchers] Error:\t{err}"))),
        })?;
    watcher.watch(&directory, notify::RecursiveMode::NonRecursive)?;
    *slot = Some(watcher);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_through_json() {
        let defaults = Config::default();
        let encoded = serde_json::to_string(&defaults).expect("serialize defaults");
        let decoded: Config = serde_json::from_str(&encoded).expect("deserialize defaults");
        assert_eq!(decoded.process_limit, defaults.process_limit);
        assert_eq!(decoded.download_workers, defaults.download_workers);
        assert_eq!(decoded.command_prefix, "ddg ");
    }

    #[test]
    fn explicit_null_scalar_settings_keep_defaults() {
        let defaults = Config::default();
        let (decoded, result) = decode_configuration_content(
            r#"{"verbose": null, "token": null, "admins": null, "processLimit": null}"#,
            false,
            false,
        );
        result.expect("null scalar settings must not fail the load");
        assert_eq!(decoded.verbose, defaults.verbose);
        assert_eq!(decoded.credentials.token, defaults.credentials.token);
        assert_eq!(decoded.admins, defaults.admins);
        assert_eq!(decoded.process_limit, defaults.process_limit);
    }

    // BUGFIX(config review): the five true-default booleans used to carry
    // `skip_serializing_if = "is_false"`, so an explicit `false` was
    // dropped on save and reverted to `true` on the next load.
    #[test]
    fn explicit_false_for_true_default_booleans_survives_round_trip() {
        let defaults = Config::default();
        assert!(defaults.gui_enabled);
        assert!(defaults.gui_open_browser);
        assert!(defaults.connection_check);
        assert!(defaults.send_file_directly);
        assert!(defaults.history_typing);

        let mut candidate = defaults;
        candidate.gui_enabled = false;
        candidate.gui_open_browser = false;
        candidate.connection_check = false;
        candidate.send_file_directly = false;
        candidate.history_typing = false;

        let encoded = serde_json::to_string(&candidate).expect("serialize candidate");
        for field in [
            "guiEnabled",
            "guiOpenBrowser",
            "connectionCheck",
            "sendFileDirectly",
            "historyTyping",
        ] {
            assert!(
                encoded.contains(&format!("\"{field}\":false")),
                "explicit false for {field} was not serialized: {encoded}"
            );
        }

        let (reloaded, result) = decode_configuration_content(&encoded, false, false);
        result.expect("reload of explicit false values");
        assert!(!reloaded.gui_enabled);
        assert!(!reloaded.gui_open_browser);
        assert!(!reloaded.connection_check);
        assert!(!reloaded.send_file_directly);
        assert!(!reloaded.history_typing);
    }

    #[test]
    fn jsonc_comments_are_accepted_without_json5_extensions() {
        let content = r#"{
            // line comment
            /* block comment */
            "processLimit": 7,
            "credentials": {"token": "abc"}
        }"#;
        let (decoded, result) = decode_configuration_content(content, false, true);
        result.expect("JSONC parses");
        assert_eq!(decoded.process_limit, 7);
        assert_eq!(decoded.credentials.token, "abc");
        // Missing fields keep their defaults.
        assert_eq!(decoded.download_workers, DEF_CONFIG_DOWNLOAD_WORKERS);

        // json5-only syntax is rejected, matching Go's comment-only jsonc.
        for json5_only in [
            r#"{"processLimit": 7,}"#,
            r#"{processLimit: 7}"#,
            r#"{'processLimit': 7}"#,
        ] {
            assert!(
                decode_configuration_content(json5_only, false, true)
                    .1
                    .is_err(),
                "accepted non-JSONC syntax: {json5_only}"
            );
        }
    }

    // Regression for review #21: Go's encoding/json matches field names
    // case-insensitively and keeps the last duplicate key.
    #[test]
    fn decoding_matches_go_case_insensitive_duplicate_key_semantics() {
        let (decoded, result) = decode_configuration_content(
            r#"{"ProcessLimit": 7, "processLimit": 9, "Credentials": {"Token": "abc"}}"#,
            false,
            false,
        );
        result.expect("case-insensitive duplicate keys parse");
        assert_eq!(
            decoded.process_limit, 9,
            "last duplicate key must win like Go"
        );
        assert_eq!(decoded.credentials.token, "abc");
    }

    #[test]
    fn legacy_windows_paths_are_repaired() {
        let (decoded, used, result) = decode_configuration_with_legacy_fallback(
            r#"{"logOutput":"C:\logs\bot.log"}"#,
            false,
            false,
        );
        result.expect("legacy JSON parses");
        assert_eq!(decoded.log_output, r"C:\logs\bot.log");
        assert!(used.contains(r"C:\\logs\\bot.log"));

        let (decoded, used, result) = decode_configuration_with_legacy_fallback(
            r#"{"logOutput":"line\nbreak"}"#,
            false,
            false,
        );
        result.expect("valid JSON parses");
        assert_eq!(decoded.log_output, "line\nbreak");
        assert_eq!(used, r#"{"logOutput":"line\nbreak"}"#);
    }

    #[test]
    fn source_defaults_fill_from_global_configuration() {
        let cfg = Config::default();
        let mut source = Source::default();
        source_default(&mut source, &cfg);
        assert_eq!(source.enabled, Some(true));
        assert_eq!(source.save, Some(true));
        assert_eq!(source.subfolders, Some(vec!["{{fileType}}".to_string()]));
        assert!(source.filters.is_some());
        assert_eq!(
            source.filters.as_ref().unwrap().blocked_extensions,
            cfg.filters.as_ref().unwrap().blocked_extensions
        );
    }

    #[test]
    fn paths_follow_overrides() {
        let mut candidate = Config::default();
        candidate.overwrite_cache_path = "custom-cache".to_string();
        apply_configuration_paths(&candidate);
        let current = paths();
        assert!(current.cache_history.starts_with("custom-cache"));
        assert!(current.cache_settings_json.starts_with("custom-cache"));
        apply_configuration_paths(&Config::default());
    }
}

#[cfg(test)]
mod ported_regression_tests {
    use super::*;
    use crate::common::test_support::lock_global_state;

    // Ported from bugfix_test.go: TestConfigurationDecoderPreservesValidJSONEscapes.
    #[test]
    fn configuration_decoder_preserves_valid_json_escapes() {
        let (decoded, used, result) = decode_configuration_with_legacy_fallback(
            r#"{"logOutput":"line\nbreak"}"#,
            false,
            false,
        );
        result.expect("valid JSON parses");
        assert_eq!(decoded.log_output, "line\nbreak");
        assert_eq!(used, r#"{"logOutput":"line\nbreak"}"#);
    }

    // Ported from bugfix_test.go: TestConfigurationDecoderSupportsLegacyWindowsPaths.
    #[test]
    fn configuration_decoder_supports_legacy_windows_paths() {
        let (decoded, _, result) = decode_configuration_with_legacy_fallback(
            r#"{"logOutput":"C:\logs\bot.log"}"#,
            false,
            false,
        );
        result.expect("legacy JSON parses");
        assert_eq!(decoded.log_output, r"C:\logs\bot.log");
    }

    // Ported from bugfix_test.go: TestConfigurationLegacyFallbackPreservesOtherValidEscapes.
    #[test]
    fn configuration_legacy_fallback_preserves_other_valid_escapes() {
        let (decoded, _, result) = decode_configuration_with_legacy_fallback(
            r#"{"logOutput":"C:\logs\bot.log","presenceStatus":"line\nbreak"}"#,
            false,
            false,
        );
        result.expect("legacy JSON parses");
        assert_eq!(decoded.log_output, r"C:\logs\bot.log");
        assert_eq!(decoded.presence_status, "line\nbreak");
    }

    // Ported from bugfix_test.go: TestLegacyINIImportWritesTypedTargets.
    #[test]
    fn legacy_ini_import_writes_typed_targets() {
        let cfg = ini::read(
            "[auth]\ntoken = imported-token\n[general]\ndownload timeout = 42\n[status]\nstatus enabled = false\n",
            true,
        )
        .expect("legacy INI parses");
        let mut token = "old".to_string();
        let mut timeout = 0i64;
        let mut enabled = true;
        assert!(import_legacy_ini_key(&cfg, "auth", "token", &mut token));
        assert_eq!(token, "imported-token");
        assert!(import_legacy_ini_key(
            &cfg,
            "general",
            "download timeout",
            &mut timeout
        ));
        assert_eq!(timeout, 42);
        assert!(import_legacy_ini_key(
            &cfg,
            "status",
            "status enabled",
            &mut enabled
        ));
        assert!(!enabled);
        assert!(!import_legacy_ini_key(&cfg, "missing", "key", &mut token));
    }

    // Ported from bugfix_test.go: TestNormalizeLoadedConfigurationRestoresRequiredPointers.
    #[test]
    fn normalize_loaded_configuration_restores_required_pointers() {
        let mut candidate = Config::default();
        candidate.credentials.twitter_auth_enabled = None;
        candidate.credentials.instagram_auth_enabled = None;
        candidate.inflate_download_count = None;
        candidate.filters = None;
        normalize_loaded_configuration(&mut candidate);
        assert!(candidate.credentials.twitter_auth_enabled.is_some());
        assert!(candidate.credentials.instagram_auth_enabled.is_some());
        assert!(candidate.inflate_download_count.is_some());
        assert!(candidate.filters.is_some());
    }

    // Ported from bugfix_test.go: TestConfigurationOutputRedactsEveryCredentialSecret.
    #[test]
    fn configuration_output_redacts_every_credential_secret() {
        let mut candidate = Config::default();
        candidate.credentials.token = "discord-secret".to_string();
        candidate.credentials.password = "discord-password".to_string();
        candidate.credentials.twitter_password = "twitter-password".to_string();
        candidate.credentials.twitter_2fa = "twitter-2fa".to_string();
        candidate.credentials.twitter_auth_token = "twitter-auth-cookie".to_string();
        candidate.credentials.twitter_ct0 = "twitter-csrf-cookie".to_string();
        candidate.credentials.twitter_proxy = "http://user:pass@proxy.test".to_string();
        candidate.credentials.instagram_password = "instagram-password".to_string();
        candidate.credentials.instagram_totp = Some("instagram-totp-secret".to_string());
        candidate.credentials.instagram_proxy = "http://instagram:pass@proxy.test".to_string();
        candidate.credentials.flickr_api_key = "flickr-secret".to_string();
        redact_configuration_for_output(&mut candidate);
        let encoded = serde_json::to_string(&candidate).expect("serialize redacted");
        for secret in [
            "discord-secret",
            "discord-password",
            "twitter-password",
            "twitter-2fa",
            "twitter-auth-cookie",
            "twitter-csrf-cookie",
            "user:pass",
            "instagram-password",
            "instagram-totp-secret",
            "instagram:pass",
            "flickr-secret",
        ] {
            assert!(
                !encoded.contains(secret),
                "redacted configuration still contains {secret:?}"
            );
        }
    }

    // Ported from bugfix_test.go: TestOverwriteCachePathMovesAllDerivedCacheFiles.
    #[test]
    fn overwrite_cache_path_moves_all_derived_cache_files() {
        let _guard = lock_global_state();
        let mut candidate = Config::default();
        candidate.overwrite_cache_path = std::path::Path::new("custom")
            .join("cache")
            .to_string_lossy()
            .into_owned();
        apply_configuration_paths(&candidate);
        let current = paths();
        let base = std::path::Path::new(&candidate.overwrite_cache_path);
        let derived = [
            ("history", current.cache_history),
            ("json", current.cache_settings_json),
            ("yaml", current.cache_settings_yaml),
            ("duplo", current.cache_duplo),
            ("twitter", current.cache_twitter),
            ("instagram", current.cache_instagram),
            ("constants", current.constants),
        ];
        apply_configuration_paths(&Config::default());
        for (name, got) in derived {
            assert!(
                got.starts_with(base),
                "{name} path {got:?} did not move under cache base {base:?}"
            );
        }
    }

    // Ported from bugfix_test.go: TestConfigurationReloadRestoresBuiltInReaction.
    #[test]
    fn configuration_reload_restores_built_in_reaction() {
        let _guard = lock_global_state();
        let override_value = "custom";
        let mut candidate = Config::default();
        candidate.overwrite_default_reaction = Some(override_value.to_string());
        apply_configuration_reaction(&candidate);
        assert_eq!(default_react(), override_value);
        candidate.overwrite_default_reaction = None;
        apply_configuration_reaction(&candidate);
        assert_eq!(default_react(), BUILT_IN_DEFAULT_REACT);
    }

    // Ported from audit_regression_test.go:
    // TestAuditUnreadableExistingSettingsAreNotReportedAsNew.
    #[test]
    fn unreadable_existing_settings_are_not_reported_as_new() {
        let _guard = lock_global_state();
        let root =
            std::env::temp_dir().join(format!("ddg-unreadable-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp root");
        let base = root.join("settings");
        std::fs::create_dir_all(base.with_extension("json")).expect("settings.json directory");
        set_config_file_base(base.to_string_lossy().into_owned());
        let error = load_config().expect_err("directory is not a settings file");
        set_config_file_base("settings");
        assert!(
            !error.to_string().contains("was created"),
            "unreadable existing settings reported as newly created: {error}"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditInheritedLogsReceiveDefaults.
    #[test]
    fn inherited_logs_receive_defaults() {
        let mut cfg = Config::default();
        cfg.log_links = Some(SourceLog {
            destination: "links".to_string(),
            ..SourceLog::default()
        });
        cfg.log_messages = Some(SourceLog {
            destination: "messages".to_string(),
            ..SourceLog::default()
        });
        let mut source = Source::default();
        source_default(&mut source, &cfg);
        let links = source.log_links.as_ref().expect("inherited links log");
        let messages = source
            .log_messages
            .as_ref()
            .expect("inherited messages log");
        assert!(links.line_content.is_some());
        assert!(links.log_downloads.is_some());
        assert!(messages.line_content.is_some());
    }

    // Ported from audit_regression_test.go:
    // TestAuditFailedSettingsCreationIsNotReportedAsCreated.
    #[test]
    fn failed_settings_creation_is_not_reported_as_created() {
        let _guard = lock_global_state();
        let previous = get();
        let mut gui_config = Config::default();
        gui_config.gui_enabled = true; // no terminal setup wizard during tests
        set(gui_config);
        let base = std::env::temp_dir()
            .join(format!("ddg-missing-parent-{}", std::process::id()))
            .join("settings");
        set_config_file_base(base.to_string_lossy().into_owned());
        let error = load_config().expect_err("creation into a missing parent fails");
        set_config_file_base("settings");
        set((*previous).clone());
        assert!(
            !error.to_string().contains("was created"),
            "failed settings creation reported as successful: {error}"
        );
    }

    // Regression for review #25: the global snapshot must not be published
    // before source defaults are applied.
    #[test]
    fn loaded_sources_are_published_with_defaults_applied() {
        let _guard = lock_global_state();
        let previous = get();
        let root = tempfile::tempdir().expect("temp root");
        let base = root.path().join("settings");
        let cache = root.path().join("cache");
        std::fs::write(
            base.with_extension("json"),
            format!(
                r#"{{"credentials":{{"token":"test-token"}},"overwriteCachePath":{},"channels":[{{"channel":"123","destination":"out"}}]}}"#,
                serde_json::to_string(&cache.to_string_lossy()).expect("json path")
            ),
        )
        .expect("write settings");
        set_config_file_base(base.to_string_lossy().into_owned());
        let result = load_config();
        set_config_file_base("settings");
        let loaded = get();
        let enabled = loaded.channels.first().and_then(|source| source.enabled);
        let save = loaded.channels.first().and_then(|source| source.save);
        set((*previous).clone());
        result.expect("settings load");
        assert_eq!(
            enabled,
            Some(true),
            "source enabled default was not applied before publication"
        );
        assert_eq!(
            save,
            Some(true),
            "source save default was not applied before publication"
        );
    }

    // Regression for review #26: concurrent watcher starts are serialized
    // and install a single watcher.
    #[test]
    fn settings_watcher_start_is_serialized() {
        let _guard = lock_global_state();
        let previous = get();
        let root = tempfile::tempdir().expect("temp root");
        let base = root.path().join("settings");
        std::fs::write(base.with_extension("json"), "{}").expect("write settings");
        set_config_file_base(base.to_string_lossy().into_owned());
        let mut candidate = Config::default();
        candidate.watch_settings = true;
        set(candidate);
        *SETTINGS_WATCHER.lock() = None;

        let handles: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| start_settings_watcher().map_err(|err| err.to_string())))
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("watcher thread"))
            .collect();
        let installed = SETTINGS_WATCHER.lock().is_some();
        *SETTINGS_WATCHER.lock() = None;
        set_config_file_base("settings");
        set((*previous).clone());
        assert!(
            results.iter().all(|result| result.is_ok()),
            "watcher start failed: {results:?}"
        );
        assert!(installed, "no watcher installed");
    }

    // Regression for review #29: Go's encoding/json HTML-escapes these
    // characters by default; serde_json does not.
    #[test]
    fn json_output_escapes_html_like_go() {
        let rendered = to_json_pretty_tabs(&serde_json::json!({
            "text": "<tag>&\u{2028}\u{2029}"
        }))
        .expect("serialize");
        assert!(
            rendered.contains("\\u003ctag\\u003e\\u0026\\u2028\\u2029"),
            "got: {rendered}"
        );
        assert!(
            !rendered.contains('<') && !rendered.contains('&'),
            "unescaped HTML: {rendered}"
        );
    }

    /// A token copied from settings.example.json is a placeholder even
    /// though it differs from the exact PLACEHOLDER_TOKEN constant: the
    /// dashboard already treats any REPLACE_WITH_ value as unconfigured.
    #[test]
    fn runtime_credentials_reject_every_placeholder_form() {
        let mut candidate = Config::default();
        candidate.credentials.token = "REPLACE_WITH_YOUR_DISCORD_BOT_TOKEN".to_string();
        assert!(
            validate_runtime_credentials(&candidate).is_err(),
            "example-file placeholder must not pass the start guard"
        );
        candidate.credentials.token = PLACEHOLDER_TOKEN.to_string();
        assert!(validate_runtime_credentials(&candidate).is_err());
        candidate.credentials.token = "   ".to_string();
        assert!(validate_runtime_credentials(&candidate).is_err());
        candidate.credentials.token = "audit-real-looking-token".to_string();
        assert!(validate_runtime_credentials(&candidate).is_ok());
    }
}
