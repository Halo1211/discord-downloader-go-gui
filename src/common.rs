//! Port of `common.go`, `common-str.go`, `common-time.go` and `regex.go`.
//!
//! Everything here is shared plumbing: the log line formatter (`lg`) and
//! log sinks, the JSON HTTP helpers, the GitHub release check, the
//! string/path sanitizers, the duration formatting helpers and the
//! compiled URL regular expressions.
//!
//! The Go binary keeps a single mutable `config` global. This port keeps
//! an immutable snapshot behind an `RwLock<Arc<Config>>` (see
//! [`crate::config::get`]), so helpers that read settings take a cheap
//! snapshot instead of racing with a reload.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow};
use chrono::{DateTime, Local, NaiveDate, TimeDelta, TimeZone, Utc};
use colored::Colorize;
use once_cell::sync::{Lazy, OnceCell};
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use serde::de::DeserializeOwned;
use url::Url;

use crate::config::{self, Source, SourceLog};

/// Test-only helpers shared by the ported Go regression tests. The Go suite
/// ran sequentially per package; Rust runs tests in parallel, so tests that
/// mutate process-wide state must hold this lock.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};

    static GLOBAL_STATE_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_global_state() -> MutexGuard<'static, ()> {
        GLOBAL_STATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A serenity user for tests (models have no public constructors).
    pub(crate) fn test_user(id: &str) -> serenity::model::user::User {
        let mut user = serenity::model::user::User::default();
        user.id =
            serenity::model::id::UserId::new(id.parse().expect("test user id must be numeric"));
        user.name = "tester".to_string();
        user
    }

    /// A serenity message built from defaults, for handler/command tests.
    pub(crate) fn test_message(
        author_id: &str,
        channel_id: &str,
        content: &str,
    ) -> serenity::model::channel::Message {
        let mut message = serenity::model::channel::Message::default();
        message.author = test_user(author_id);
        message.channel_id = serenity::model::id::ChannelId::new(
            channel_id.parse().expect("test channel id must be numeric"),
        );
        message.content = content.to_string();
        message
    }
}

// ---------------------------------------------------------------------
// URL regular expressions (regex.go)
// ---------------------------------------------------------------------

pub const REGEXP_URL_TWITTER: &str = r"^https?:\/\/pbs(-[0-9]+)?\.twimg\.com\/media\/[A-Za-z0-9_-]+(?:\.(jpg|jpeg|png|gif|webp|mp4))?(?::[a-z]+)?(?:\?[^#]*)?(?:#.*)?$";
pub const REGEXP_URL_TWITTER_STATUS: &str = r"^https?://(?:www\.)?(?:twitter\.com|mobile\.twitter\.com|x\.com|fxtwitter\.com|(?:c\.)?vxtwitter\.com)/(?:[A-Za-z0-9_.-]+/status/|statuses/|i/web/status/)(?P<id>[0-9]+)(?:/(?:photo|video)/[0-9]+)?/?(?:\?[^#]*)?(?:#.*)?$";
pub const REGEXP_URL_INSTAGRAM: &str =
    r"^https?:\/\/(www\.)?instagram\.com\/p\/[^/?#]+\/?(?:\?[^#]*)?(?:#.*)?$";
pub const REGEXP_URL_INSTAGRAM_REEL: &str =
    r"^https?:\/\/(www\.)?instagram\.com\/reel\/[^/?#]+\/?(?:\?[^#]*)?(?:#.*)?$";
pub const REGEXP_URL_INSTAGRAM_TV: &str =
    r"^https?:\/\/(www\.)?instagram\.com\/tv\/[^/?#]+\/?(?:\?[^#]*)?(?:#.*)?$";
pub const REGEXP_URL_IMGUR_SINGLE: &str = r"^http(s?):\/\/(i\.)?imgur\.com\/[A-Za-z0-9]+(\.gifv)?$";
pub const REGEXP_URL_IMGUR_ALBUM: &str =
    r"^http(s?):\/\/imgur\.com\/(a\/|gallery\/|r\/[^\/]+\/)[A-Za-z0-9]+(#[A-Za-z0-9]+)?$";
pub const REGEXP_URL_STREAMABLE: &str = r"^http(s?):\/\/(www\.)?streamable\.com\/([0-9a-z]+)$";
pub const REGEXP_URL_GFYCAT: &str = r"^http(s?):\/\/gfycat\.com\/(gifs\/detail\/)?[A-Za-z]+$";
pub const REGEXP_URL_FLICKR_PHOTO: &str = r"^http(s)?:\/\/(www\.)?flickr\.com\/photos\/([0-9]+)@([A-Z0-9]+)\/([0-9]+)(\/)?(\/in\/album-([0-9]+)(\/)?)?$";
pub const REGEXP_URL_FLICKR_ALBUM: &str = r"^http(s)?:\/\/(www\.)?flickr\.com\/photos\/(([0-9]+)@([A-Z0-9]+)|[A-Za-z0-9]+)\/(albums\/(with\/)?|(sets\/)?)([0-9]+)(\/)?$";
pub const REGEXP_URL_FLICKR_ALBUM_SHORT: &str = r"^http(s)?:\/\/((www\.)?flickr\.com\/gp\/[0-9]+@[A-Z0-9]+\/[A-Za-z0-9]+|flic\.kr\/s\/[a-zA-Z0-9]+)$";
pub const REGEXP_URL_TISTORY: &str =
    r"^http(s?):\/\/t[0-9]+\.daumcdn\.net\/cfile\/tistory\/([A-Z0-9]+?)(\?original)?$";
pub const REGEXP_URL_TISTORY_LEGACY: &str =
    r"^http(s?):\/\/[a-z0-9]+\.uf\.tistory\.com\/(image|original)\/[A-Z0-9]+$";
pub const REGEXP_URL_TISTORY_LEGACY_WITH_CDN: &str = r"^http(s)?:\/\/[0-9a-z]+.daumcdn.net\/[a-z]+\/[a-zA-Z0-9\.]+\/\?scode=mtistory&fname=http(s?)%3A%2F%2F[a-z0-9]+\.uf\.tistory\.com%2F(image|original)%2F[A-Z0-9]+$";
pub const REGEXP_URL_POSSIBLE_TISTORY_SITE: &str =
    r"^http(s)?:\/\/[0-9a-zA-Z\.-]+\/(m\/)?(photo\/)?[0-9]+$";
pub const REGEXP_URL_REDDIT_POST: &str = r"^http(s?):\/\/(www\.)?reddit\.com\/r\/([0-9a-zA-Z'_]+)?\/comments\/([0-9a-zA-Z'_]+)\/?([0-9a-zA-Z'_]+)?(.*)?$";

/// All compiled URL regexes, mirroring the Go globals in `regex.go`.
pub struct Regexes {
    pub twitter: Regex,
    pub twitter_status: Regex,
    pub instagram: Regex,
    pub instagram_reel: Regex,
    pub instagram_tv: Regex,
    pub imgur_single: Regex,
    pub imgur_album: Regex,
    pub streamable: Regex,
    pub gfycat: Regex,
    pub flickr_photo: Regex,
    pub flickr_album: Regex,
    pub flickr_album_short: Regex,
    pub tistory: Regex,
    pub tistory_legacy: Regex,
    pub tistory_legacy_with_cdn: Regex,
    pub possible_tistory_site: Regex,
    pub reddit_post: Regex,
}

impl Regexes {
    fn compile() -> Result<Self, regex::Error> {
        Ok(Regexes {
            twitter: Regex::new(REGEXP_URL_TWITTER)?,
            twitter_status: Regex::new(REGEXP_URL_TWITTER_STATUS)?,
            instagram: Regex::new(REGEXP_URL_INSTAGRAM)?,
            instagram_reel: Regex::new(REGEXP_URL_INSTAGRAM_REEL)?,
            instagram_tv: Regex::new(REGEXP_URL_INSTAGRAM_TV)?,
            imgur_single: Regex::new(REGEXP_URL_IMGUR_SINGLE)?,
            imgur_album: Regex::new(REGEXP_URL_IMGUR_ALBUM)?,
            streamable: Regex::new(REGEXP_URL_STREAMABLE)?,
            gfycat: Regex::new(REGEXP_URL_GFYCAT)?,
            flickr_photo: Regex::new(REGEXP_URL_FLICKR_PHOTO)?,
            flickr_album: Regex::new(REGEXP_URL_FLICKR_ALBUM)?,
            flickr_album_short: Regex::new(REGEXP_URL_FLICKR_ALBUM_SHORT)?,
            tistory: Regex::new(REGEXP_URL_TISTORY)?,
            tistory_legacy: Regex::new(REGEXP_URL_TISTORY_LEGACY)?,
            tistory_legacy_with_cdn: Regex::new(REGEXP_URL_TISTORY_LEGACY_WITH_CDN)?,
            possible_tistory_site: Regex::new(REGEXP_URL_POSSIBLE_TISTORY_SITE)?,
            reddit_post: Regex::new(REGEXP_URL_REDDIT_POST)?,
        })
    }
}

static REGEXES: once_cell::sync::OnceCell<Regexes> = once_cell::sync::OnceCell::new();

/// Compile every URL regex, mirroring Go `compileRegex`. Idempotent.
pub fn compile_regex() -> anyhow::Result<()> {
    if REGEXES.get().is_none() {
        let compiled = Regexes::compile()?;
        let _ = REGEXES.set(compiled);
    }
    Ok(())
}

/// Access the compiled regexes. The built-in patterns are constants, so a
/// failure here can only be a programming error; `compile_regex` is the
/// checked entry point.
pub fn regexes() -> &'static Regexes {
    REGEXES
        .get_or_init(|| Regexes::compile().expect("built-in URL regular expressions must compile"))
}

// ---------------------------------------------------------------------
// Colours (the subset of fatih/color the Go source uses)
// ---------------------------------------------------------------------

pub fn red(text: &str) -> String {
    text.red().to_string()
}
pub fn hi_red(text: &str) -> String {
    text.bright_red().to_string()
}
pub fn yellow(text: &str) -> String {
    text.yellow().to_string()
}
pub fn hi_yellow(text: &str) -> String {
    text.bright_yellow().to_string()
}
pub fn green(text: &str) -> String {
    text.green().to_string()
}
pub fn hi_green(text: &str) -> String {
    text.bright_green().to_string()
}
pub fn cyan(text: &str) -> String {
    text.cyan().to_string()
}
pub fn hi_cyan(text: &str) -> String {
    text.bright_cyan().to_string()
}
pub fn blue(text: &str) -> String {
    text.blue().to_string()
}
pub fn hi_blue(text: &str) -> String {
    text.bright_blue().to_string()
}
pub fn magenta(text: &str) -> String {
    text.magenta().to_string()
}
pub fn hi_magenta(text: &str) -> String {
    text.bright_magenta().to_string()
}

// ---------------------------------------------------------------------
// Logging (common.go)
// ---------------------------------------------------------------------

type LogCapture = std::sync::Arc<dyn Fn(&str) + Send + Sync>;
type LogForwarder = std::sync::Arc<dyn Fn(&str, &str) + Send + Sync>;

static LOG_FILE: Lazy<Mutex<Option<std::fs::File>>> = Lazy::new(|| Mutex::new(None));
static LOG_CAPTURE: Lazy<RwLock<Option<LogCapture>>> = Lazy::new(|| RwLock::new(None));
static LOG_FORWARDER: Lazy<RwLock<Option<LogForwarder>>> = Lazy::new(|| RwLock::new(None));

/// Install (or clear) the hook that mirrors log lines into Discord admin
/// channels. Mirrors the `botReady` block of Go `lg`; the Discord module
/// registers the real sender once a session is ready.
pub fn set_log_forwarder(forwarder: Option<LogForwarder>) {
    *LOG_FORWARDER.write() = forwarder;
}

/// Install (or clear) an additional in-process log sink (the GUI console
/// uses `gui_logs::runtime_logs`, wired by `log_line`).
pub fn set_log_capture(capture: Option<LogCapture>) {
    *LOG_CAPTURE.write() = capture;
}

/// Redirect log output to a file (or back to the terminal when `path` is
/// empty). Mirrors Go `configureLogOutput`; the GUI buffer keeps receiving
/// every line regardless of destination.
pub fn configure_log_output(path: &str) -> anyhow::Result<()> {
    let next = if path.is_empty() {
        None
    } else {
        Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("cannot open log output file {path:?}"))?,
        )
    };
    *LOG_FILE.lock() = next;
    Ok(())
}

/// Print one already-formatted log line to the terminal, the configured log
/// file and the GUI console. Mirrors Go's `log.Println` plus its
/// `MultiWriter(guiRuntimeLogs, MultiWriter(color.Output, file))` output.
pub fn log_line(line: &str) {
    let formatted = format!("{} {}", Local::now().format("%Y/%m/%d %H:%M:%S"), line);
    // Never panic when stdout is closed (EPIPE): a write error only loses the
    // console copy, matching Go's log.Println which ignores write errors.
    {
        use std::io::Write;
        let _ = writeln!(std::io::stdout().lock(), "{formatted}");
    }
    if let Some(file) = LOG_FILE.lock().as_mut() {
        use std::io::Write;
        let _ = writeln!(file, "{formatted}");
    }
    crate::gui_logs::runtime_logs().write_bytes(format!("{formatted}\n").as_bytes());
    // BUGFIX(review #15): clone the capture callback out of the lock before
    // invoking it, so concurrent log_line calls cannot interleave fragments.
    // BUGFIX(review #30): same invariant - never call a capture sink while
    // holding the non-reentrant RwLock (a sink that logs would deadlock).
    let capture = LOG_CAPTURE.read().clone();
    if let Some(capture) = capture {
        capture(&formatted);
    }
}

/// The Go `lg` format helper: colour the group prefix, apply the `> `/`? `
/// line prefix, honour `logIndent`, and colour the message itself.
///
/// `color_fn` is the fatih/color function (for example [`hi_red`]).
pub fn lg(
    group: &str,
    subgroup: &str,
    color_fn: impl Fn(&str) -> String,
    line: impl std::fmt::Display,
) -> String {
    let line = line.to_string();
    let group_lower = group.to_lowercase();
    let subgroup_lower = subgroup.to_lowercase();

    let mut color_prefix = group.to_string();
    match group_lower.as_str() {
        "main" => color_prefix = String::new(),
        "verbose" => {
            color_prefix = if subgroup.is_empty() {
                "[VERBOSE]".bright_blue().to_string()
            } else {
                format!("[VERBOSE | {subgroup}]").bright_blue().to_string()
            }
        }
        "debug" => {
            color_prefix = if subgroup.is_empty() {
                "[DEBUG]".bright_yellow().to_string()
            } else {
                format!("[DEBUG | {subgroup}]").bright_yellow().to_string()
            }
        }
        "debug2" => {
            color_prefix = if subgroup.is_empty() {
                "[DEBUG2]".yellow().to_string()
            } else {
                format!("[DEBUG2 | {subgroup}]").yellow().to_string()
            }
        }
        "test" => {
            color_prefix = if subgroup.is_empty() {
                "[TEST]".bright_yellow().to_string()
            } else {
                format!("[TEST | {subgroup}]").bright_yellow().to_string()
            }
        }
        "info" => {
            color_prefix = if subgroup.is_empty() {
                "[Info]".cyan().to_string()
            } else {
                format!("[Info | {subgroup}]").cyan().to_string()
            }
        }
        "version" => {
            color_prefix = if subgroup.is_empty() {
                "[Version]".bright_green().to_string()
            } else {
                format!("[Version | {subgroup}]").bright_green().to_string()
            }
        }
        "settings" => {
            color_prefix = if subgroup.is_empty() {
                "[Settings]".green().to_string()
            } else {
                format!("[Settings | {subgroup}]").green().to_string()
            }
        }
        "database" => {
            color_prefix = if subgroup.is_empty() {
                "[Database]".bright_yellow().to_string()
            } else {
                format!("[Database | {subgroup}]")
                    .bright_yellow()
                    .to_string()
            }
        }
        "setup" => {
            color_prefix = if subgroup.is_empty() {
                "[Setup]".bright_green().to_string()
            } else {
                format!("[Setup | {subgroup}]").bright_green().to_string()
            }
        }
        "checkup" => {
            color_prefix = if subgroup.is_empty() {
                "[Checkup]".bright_green().to_string()
            } else {
                format!("[Checkup | {subgroup}]").bright_green().to_string()
            }
        }
        "discord" => {
            color_prefix = if subgroup.is_empty() {
                "[Discord]".bright_blue().to_string()
            } else {
                format!("[Discord | {subgroup}]").bright_blue().to_string()
            }
        }
        "history" => {
            color_prefix = if subgroup.is_empty() {
                "[History]".bright_cyan().to_string()
            } else {
                format!("[History | {subgroup}]").bright_cyan().to_string()
            }
        }
        "command" => {
            color_prefix = if subgroup.is_empty() {
                "[Commands]".bright_green().to_string()
            } else {
                format!("[Command : {subgroup}]").bright_green().to_string()
            }
        }
        "download" => {
            color_prefix = if subgroup.is_empty() {
                "[Downloads]".green().to_string()
            } else {
                format!("[Downloads | {subgroup}]").green().to_string()
            }
        }
        "message" => {
            color_prefix = if subgroup.is_empty() {
                "[Messages]".cyan().to_string()
            } else {
                format!("[Messages | {subgroup}]").cyan().to_string()
            }
        }
        "regex" => {
            color_prefix = if subgroup.is_empty() {
                "[Regex]".yellow().to_string()
            } else {
                format!("[Regex | {subgroup}]").yellow().to_string()
            }
        }
        "api" => {
            color_prefix = if subgroup.is_empty() {
                "[APIs]".bright_magenta().to_string()
            } else {
                format!("[API | {subgroup}]").bright_magenta().to_string()
            }
        }
        _ => {}
    }

    let forwarder = LOG_FORWARDER.read().clone();
    if let Some(forwarder) = forwarder {
        let mut simple_prefix = group.to_string();
        if !subgroup.is_empty() {
            simple_prefix.push(':');
            simple_prefix.push_str(subgroup);
        }
        forwarder(&simple_prefix, &line);
    }

    let mut prefix_prefix = "> ".to_string(); // prefix prefix :)
    if group_lower == "debug"
        || subgroup_lower == "debug"
        || group_lower == "debug2"
        || subgroup_lower == "debug2"
    {
        prefix_prefix = "? ".yellow().to_string();
    }
    if group_lower == "verbose" || subgroup_lower == "verbose" {
        prefix_prefix = "? ".bright_blue().to_string();
    }

    if !color_prefix.is_empty() {
        color_prefix.push(' ');
    }
    let tab_prefix = if config::get().log_indent { "\t" } else { "" };
    format!(
        "{tab_prefix}{prefix_prefix}{color_prefix}{}",
        color_fn(&line)
    )
}

// ---------------------------------------------------------------------
// JSON HTTP helpers (common.go)
// ---------------------------------------------------------------------

static JSON_HTTP_CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default()
});

/// Shared client for the JSON helpers (30 second timeout, like Go
/// `jsonHTTPClient`).
pub fn json_http_client() -> &'static reqwest::Client {
    &JSON_HTTP_CLIENT
}

/// GET a URL and decode the JSON body (Go `getJSON`).
pub async fn get_json<T: DeserializeOwned>(url: &str) -> anyhow::Result<T> {
    get_json_with_client(&JSON_HTTP_CLIENT, url).await
}

/// Client-parameterised `get_json`, used by the regression tests to prove
/// the request honours the client's timeout (Go `jsonHTTPClient.Timeout`).
async fn get_json_with_client<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> anyhow::Result<T> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| safe_json_request_error(url, err))?;
    if !response.status().is_success() {
        return Err(anyhow!(
            "GET {}: unexpected HTTP status {}",
            safe_json_endpoint(url),
            response.status()
        ));
    }
    decode_json_response(response, url).await
}

/// Upper bound for a decoded JSON response body. Resolver pages are small;
/// the cap only stops a hostile or broken endpoint from buffering forever.
const MAX_JSON_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Decode a JSON body from a stream with a byte cap, so a huge response does
/// not get buffered in memory before failing.
async fn decode_json_response<T: DeserializeOwned>(
    response: reqwest::Response,
    url: &str,
) -> anyhow::Result<T> {
    use futures::StreamExt;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len() + chunk.len() > MAX_JSON_RESPONSE_BYTES {
            return Err(anyhow!(
                "GET {}: response body exceeds {MAX_JSON_RESPONSE_BYTES} bytes",
                safe_json_endpoint(url)
            ));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(Into::into)
}

/// GET a URL with extra headers and decode the JSON body (Go
/// `getJSONwithHeaders`).
pub async fn get_json_with_headers<T: DeserializeOwned>(
    url: &str,
    headers: &HashMap<String, String>,
) -> anyhow::Result<T> {
    let mut request = JSON_HTTP_CLIENT.get(url);
    for (key, value) in headers {
        request = request.header(key, value);
    }
    let response = request
        .send()
        .await
        .map_err(|err| safe_json_request_error(url, err))?;
    if !response.status().is_success() {
        return Err(anyhow!(
            "GET {}: unexpected HTTP status {}",
            safe_json_endpoint(url),
            response.status()
        ));
    }
    decode_json_response(response, url).await
}

/// URL without query/fragment (and therefore without API keys), mirroring
/// Go `safeJSONEndpoint`.
pub fn safe_json_endpoint(raw_url: &str) -> String {
    match Url::parse(raw_url) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) if !host.is_empty() => {
                format!("{}://{}{}", parsed.scheme(), host, parsed.path())
            }
            _ => "request URL".to_string(),
        },
        Err(_) => "request URL".to_string(),
    }
}

/// Strip the full URL from request errors when it may contain credentials,
/// mirroring Go `safeJSONRequestError`.
fn safe_json_request_error(raw_url: &str, err: reqwest::Error) -> anyhow::Error {
    match Url::parse(raw_url) {
        Ok(parsed)
            if parsed.query().map(|query| query.is_empty()).unwrap_or(true)
                && parsed.username().is_empty()
                && parsed.password().is_none() =>
        {
            // No credentials in the URL, so the original error (including the
            // URL) is safe to surface, exactly like the Go version.
            anyhow::Error::new(err)
        }
        _ => anyhow!(
            "GET {}: request failed ({})",
            safe_json_endpoint(raw_url),
            std::any::type_name::<reqwest::Error>()
        ),
    }
}

// ---------------------------------------------------------------------
// GitHub release check (common.go)
// ---------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct GithubReleaseApiObject {
    #[serde(default)]
    tag_name: String,
}

static LATEST_GITHUB_RELEASE: Lazy<RwLock<String>> = Lazy::new(|| RwLock::new(String::new()));

pub fn latest_github_release() -> String {
    LATEST_GITHUB_RELEASE.read().clone()
}

/// Fetch the newest release tag, or an empty string on failure (Go
/// `getLatestGithubRelease`).
pub async fn get_latest_github_release() -> String {
    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        config::PROJECT_REPO_BASE
    );
    match get_json::<GithubReleaseApiObject>(&url).await {
        Ok(release) => release.tag_name,
        Err(err) => {
            log_line(&lg(
                "API",
                "Github",
                hi_red,
                format!("Error fetching current Release JSON: {err}"),
            ));
            String::new()
        }
    }
}

/// Compare the running version against the newest GitHub release (Go
/// `isLatestGithubRelease`). Unparseable or unavailable releases are
/// treated as up to date, exactly like the Go version.
pub async fn is_latest_github_release() -> bool {
    let latest = get_latest_github_release().await;
    *LATEST_GITHUB_RELEASE.write() = latest.clone();
    if latest.is_empty() {
        return true;
    }
    let this_version = match parse_lenient_version(config::PROJECT_VERSION) {
        Some(version) => version,
        None => {
            log_line(&lg(
                "API",
                "Github",
                hi_red,
                format!("Error parsing current version: {}", config::PROJECT_VERSION),
            ));
            return true;
        }
    };
    let latest_version = match parse_lenient_version(&latest) {
        Some(version) => version,
        None => {
            log_line(&lg(
                "API",
                "Github",
                hi_red,
                format!("Error parsing latest version: {latest}"),
            ));
            return true;
        }
    };
    latest_version <= this_version
}

/// Lenient version tag parsed like Go's `hashicorp/go-version`: optional
/// leading `v`, any number of numeric segments (`1.1`, `v1.2.3.4`), optional
/// pre-release suffix. Missing segments compare as zero.
struct LenientVersion {
    segments: Vec<u64>,
    pre: Option<String>,
}

impl PartialEq for LenientVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for LenientVersion {}

impl Ord for LenientVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let len = self.segments.len().max(other.segments.len());
        for index in 0..len {
            let left = self.segments.get(index).copied().unwrap_or(0);
            let right = other.segments.get(index).copied().unwrap_or(0);
            match left.cmp(&right) {
                std::cmp::Ordering::Equal => {}
                ordering => return ordering,
            }
        }
        match (&self.pre, &other.pre) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(left), Some(right)) => left.cmp(right),
        }
    }
}

impl PartialOrd for LenientVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_lenient_version(text: &str) -> Option<LenientVersion> {
    let text = text.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre.to_string())),
        None => (text, None),
    };
    if core.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    for segment in core.split('.') {
        let digits: String = segment.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        segments.push(digits.parse::<u64>().ok()?);
    }
    Some(LenientVersion { segments, pre })
}

// ---------------------------------------------------------------------
// Start time, uptime and exit (common.go)
// ---------------------------------------------------------------------

pub(crate) static START_TIME: OnceCell<DateTime<Local>> = OnceCell::new();

pub fn start_time() -> DateTime<Local> {
    START_TIME.get().copied().unwrap_or_else(Local::now)
}

/// Time elapsed since the process started (Go `uptime`).
pub fn uptime() -> TimeDelta {
    let start = START_TIME.get().copied().unwrap_or(Local::now());
    Local::now().signed_duration_since(start)
}

/// Log the uptime, wait 15 seconds and exit with status 1 (Go
/// `properExit`).
///
// BUGFIX(final #9): the wait is asynchronous when called from inside a
/// Tokio runtime, so shutdown logging and other tasks keep running.
pub async fn proper_exit() -> ! {
    log_line(&lg(
        "Main",
        "",
        hi_red,
        format!(
            "[EXIT IN 15 SECONDS] Uptime was {}...",
            time_since(start_time())
        ),
    ));
    log_line(&hi_cyan(
        "----------------------------------------------------",
    ));
    wait_before_exit(Duration::from_secs(15)).await;
    std::process::exit(1)
}

async fn wait_before_exit(duration: Duration) {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::time::sleep(duration).await;
    } else {
        std::thread::sleep(duration);
    }
}

// ---------------------------------------------------------------------
// String helpers (common-str.go)
// ---------------------------------------------------------------------

const PATH_BLACKLIST: [&str; 9] = ["/", "\\", "<", ">", ":", "\"", "|", "?", "*"];

/// Case-insensitive membership test (Go `strings.EqualFold` semantics for
/// the Unicode simple case mappings).
pub fn string_in_slice<T: AsRef<str>>(a: &str, list: &[T]) -> bool {
    list.iter().any(|b| equal_fold(a, b.as_ref()))
}

fn equal_fold(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

/// Thousands-separated integer (Go `formatNumber`).
pub fn format_number(n: i64) -> String {
    let number_separator = if config::get().european_numbers {
        b'.'
    } else {
        b','
    };

    let full = n.to_string();
    let negative = full.starts_with('-');
    let digits = if negative { &full[1..] } else { full.as_str() };
    let in_bytes = digits.as_bytes();
    // Go: int(in[0]/'0') is 1 for every digit and 0 for the '-' sign.
    let first = usize::from(!negative);
    let out_len = (full.len() as isize + (full.len() as isize - 2 + first as isize) / 3) as usize;
    let mut out = vec![0u8; out_len];
    if negative {
        out[0] = b'-';
    }

    let (mut i, mut j) = (in_bytes.len() as isize - 1, out_len as isize - 1);
    let mut k = 0usize;
    loop {
        out[j as usize] = in_bytes[i as usize];
        if i == 0 {
            break;
        }
        k += 1;
        if k == 3 {
            j -= 1;
            out[j as usize] = number_separator;
            k = 0;
        }
        i -= 1;
        j -= 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compact integer (Go `formatNumberShort`): `1.2k`, `3.4m`, ...
pub fn format_number_short(x: i64) -> String {
    let decimal_separator = if config::get().european_numbers {
        ","
    } else {
        "."
    };

    let mut value = x as f64;
    if value.abs() <= 1000.0 {
        return x.to_string();
    }
    let suffixes = ["k", "m", "b", "t", "q", "qi"];
    let mut suffix_index: isize = -1;
    while value.abs() >= 1000.0 && suffix_index < suffixes.len() as isize - 1 {
        value /= 1000.0;
        suffix_index += 1;
    }
    // Preserve the old compact style: at most one decimal, truncated rather
    // than rounded so the displayed tally never exceeds the actual value.
    value = (value * 10.0).trunc() / 10.0;
    let mut formatted = format!("{value:.1}");
    if formatted.ends_with(".0") {
        formatted.truncate(formatted.len() - 2);
    }
    if decimal_separator != "." {
        formatted = formatted.replacen('.', decimal_separator, 1);
    }
    formatted + suffixes[suffix_index.max(0) as usize]
}

/// Plural suffix for a count (Go `pluralS`).
pub fn plural_s(num: usize) -> &'static str {
    if num == 1 { "" } else { "s" }
}

/// Pad with hyphens on both sides (Go `wrapHyphens`).
pub fn wrap_hyphens(i: &str, l: usize) -> String {
    let mut n = i.to_string();
    if n.len() < l {
        n = format!("- {n} -");
        while n.len() < l {
            n = format!("-{n}-");
        }
    }
    n
}

pub fn wrap_hyphens_w(i: &str) -> String {
    wrap_hyphens(i, 90)
}

/// Replace every non-word rune with a space (Go `stripSymbols`; Go's `\w`
/// is ASCII-only).
pub fn strip_symbols(i: &str) -> String {
    static NON_WORD: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"[^0-9A-Za-z_]").expect("valid non-word regex"));
    NON_WORD.replace_all(i, " ").into_owned()
}

// BUGFIX(final #24): True when the string is non-empty and contains only
/// decimal digits (Go `isNumeric`). This port conservatively only accepts
/// ASCII digits to match the Go binary's behavior in practice, as Discord
/// message snowflakes are always purely numeric.
pub fn is_numeric(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    s.chars().all(|character| character.is_ascii_digit())
}

/// Remove path-illegal characters and control characters (Go
/// `clearPathIllegalChars`).
// BUGFIX(review #31): Go uses `os.PathSeparator` and `/` removal; this port
// also blocks `\` and other common path separators to prevent Windows and Unix
// traversal, matching the Go binary's fail-closed approach.
pub fn clear_path_illegal_chars(p: &str) -> String {
    let mut result = p.to_string();
    for key in PATH_BLACKLIST {
        result = result.replace(key, "");
    }
    result
        .chars()
        .filter(|character| !((*character as u32) < 32 || *character == '\u{7f}'))
        .collect()
}

/// Sanitize one path component, guarding against traversal and Windows
/// device names (Go `safePathComponent`).
// BUGFIX(final #18): path component sanitization guarding against
// traversal and Windows device names (CON, PRN, AUX, NUL). Same blacklisted
// characters and reserved device-name detection as the Go binary.
pub fn safe_path_component(value: &str) -> String {
    let mut value = clear_path_illegal_chars(value.trim())
        .trim_end_matches(['.', ' '])
        .to_string();
    if value.is_empty() || value == "." || value == ".." {
        return "_".to_string();
    }
    let base = match value.find('.') {
        Some(dot) => &value[..dot],
        None => value.as_str(),
    };
    let upper_base = base.to_uppercase();
    let mut reserved = matches!(upper_base.as_str(), "CON" | "PRN" | "AUX" | "NUL");
    if upper_base.len() == 4
        && (upper_base.starts_with("COM") || upper_base.starts_with("LPT"))
        && upper_base.as_bytes()[3].is_ascii_digit()
        && upper_base.as_bytes()[3] != b'0'
    {
        reserved = true;
    }
    if reserved {
        value = format!("_{value}");
    }
    value
}

fn absolute_clean(path: &Path) -> std::io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(clean_path(&absolute))
}

fn clean_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = result
                    .components()
                    .next_back()
                    .map(|last| matches!(last, Component::Normal(_)))
                    .unwrap_or(false);
                if can_pop {
                    result.pop();
                } else if !result.has_root() {
                    result.push("..");
                }
            }
            Component::Normal(part) => result.push(part),
        }
    }
    if result.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        result
    }
}

/// True when `target_path` stays inside `base_path` after lexical
/// normalization (Go `pathIsWithinBase`, defined in downloads.go).
pub fn path_is_within_base(base_path: &Path, target_path: &Path) -> bool {
    let Ok(base) = absolute_clean(base_path) else {
        return false;
    };
    let Ok(target) = absolute_clean(target_path) else {
        return false;
    };
    target == base || target.starts_with(&base)
}

/// Join sanitized components under a base directory, refusing escapes
/// (Go `safePathUnderBase`).
pub fn safe_path_under_base(base_path: &Path, components: &[&str]) -> anyhow::Result<PathBuf> {
    let mut target = clean_path(base_path);
    for component in components {
        target = target.join(safe_path_component(component));
    }
    if !path_is_within_base(base_path, &target) {
        return Err(anyhow!("path escapes base directory {:?}", base_path));
    }
    Ok(target)
}

/// Unicode NFKC normalization (Go `clearDiacritics`, which is a
/// `norm.NFKC.String` call despite the name).
pub fn clear_diacritics(p: &str) -> String {
    nfkc(p)
}

/// Remove every non-ASCII rune (Go `clearNonAscii`).
pub fn clear_non_ascii(p: &str) -> String {
    static NON_ASCII: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"[^\x00-\x7F]").expect("valid non-ASCII regex"));
    NON_ASCII.replace_all(p, "").into_owned()
}

/// Collapse repeated spaces (Go `clearDoubleSpaces`).
pub fn clear_double_spaces(p: &str) -> String {
    let mut ret = p.to_string();
    loop {
        ret = ret.replace("  ", " ");
        if !ret.contains("  ") {
            break;
        }
    }
    if ret.is_empty() { p.to_string() } else { ret }
}

/// Trim padding symbols (currently just spaces) (Go `clearPaddedSymbols`).
pub fn clear_padded_symbols(p: &str) -> String {
    p.trim_matches(' ').to_string()
}

/// Sanitize a download source field using the source's filepath rules (Go
/// `clearSourceField`).
pub fn clear_source_field(p: &str, cfg: &Source) -> String {
    let mut ret = clear_path_illegal_chars(p);

    if cfg.filepath_normalize_text.unwrap_or(false) {
        ret = clear_diacritics(&ret);
    }
    if cfg.filepath_strip_symbols.unwrap_or(false) {
        ret = clear_non_ascii(&ret);
    }

    ret = clear_double_spaces(&clear_padded_symbols(&clear_path_illegal_chars(&ret)));

    static ALNUM_SPACE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"[^a-zA-Z0-9 ]+").expect("valid alnum regex"));
    if ALNUM_SPACE.replace_all(&ret, "").is_empty() {
        return clear_path_illegal_chars(p);
    }

    ret
}

/// Same as [`clear_source_field`] for log-source configuration (Go
/// `clearSourceLogField`).
pub fn clear_source_log_field(p: &str, cfg: &SourceLog) -> String {
    let mut ret = clear_path_illegal_chars(p);

    if cfg.filepath_normalize_text.unwrap_or(false) {
        ret = clear_diacritics(&ret);
    }
    if cfg.filepath_strip_symbols.unwrap_or(false) {
        ret = clear_non_ascii(&ret);
    }

    ret = clear_double_spaces(&clear_padded_symbols(&clear_path_illegal_chars(&ret)));

    static ALNUM_SPACE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"[^a-zA-Z0-9 ]+").expect("valid alnum regex"));
    if ALNUM_SPACE.replace_all(&ret, "").is_empty() {
        return clear_path_illegal_chars(p);
    }

    ret
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Go `path.Base` (forward slashes only, unlike `filepath.Base`).
fn go_path_base(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let mut trimmed = path;
    while trimmed.len() > 1 && trimmed.ends_with('/') {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if trimmed == "/" {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(index) => trimmed[index + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// Go `path.Clean` for slash-separated paths.
fn go_path_clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => match parts.last() {
                Some(last) if *last != ".." => {
                    parts.pop();
                }
                Some(_) => {
                    if !rooted {
                        parts.push("..");
                    }
                }
                None => {
                    if !rooted {
                        parts.push("..");
                    }
                }
            },
            other => parts.push(other),
        }
    }
    let mut out = String::new();
    if rooted {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() { ".".to_string() } else { out }
}

/// Best-effort filename from a URL (Go `filenameFromURL`): the decoded last
/// path segment when the URL parses, otherwise the historical
/// `path.Clean(path.Base(url-without-query))` fallback.
pub fn filename_from_url(input_url: &str) -> String {
    if let Ok(parsed) = Url::parse(input_url) {
        let path = parsed.path();
        if !path.is_empty() {
            let decoded = percent_decode(path);
            let base = go_path_base(&decoded);
            if base != "." && base != "/" {
                return base;
            }
        }
    }
    let without_fragment = input_url.splitn(2, '#').next().unwrap_or("");
    let without_query = without_fragment.splitn(2, '?').next().unwrap_or("");
    go_path_clean(&go_path_base(without_query))
}

/// Go `filepath.Ext`: the suffix from the final dot in the final path
/// element, including the dot (empty when there is no dot).
pub(crate) fn go_filepath_ext(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut index = path.len();
    while index > 0 {
        index -= 1;
        if bytes[index] == b'/' || bytes[index] == b'\\' {
            return String::new();
        }
        if bytes[index] == b'.' {
            return path[index..].to_string();
        }
    }
    String::new()
}

/// Keep a filename within a byte limit without splitting UTF-8, preferring
/// to retain the extension (Go `limitFilenameBytes`).
pub fn limit_filename_bytes(filename: &str, maximum: usize) -> String {
    if maximum == 0 {
        return String::new();
    }
    if filename.len() <= maximum {
        return filename.to_string();
    }
    let truncate = |value: &str, limit: usize| -> String {
        if limit == 0 {
            return String::new();
        }
        if value.len() <= limit {
            return value.to_string();
        }
        let bytes = value.as_bytes();
        let mut limit = limit;
        while limit > 0 && (bytes[limit] & 0xC0) == 0x80 {
            limit -= 1;
        }
        value[..limit].to_string()
    };

    let extension = go_filepath_ext(filename);
    if extension.is_empty() || extension.len() >= maximum {
        return truncate(filename, maximum);
    }
    let stem = &filename[..filename.len() - extension.len()];
    format!("{}{}", truncate(stem, maximum - extension.len()), extension)
}

/// Append a suffix before the extension while respecting a byte limit (Go
/// `filenameWithSuffix`).
pub fn filename_with_suffix(filename: &str, suffix: &str, maximum: usize) -> String {
    let extension = go_filepath_ext(filename);
    let stem = &filename[..filename.len() - extension.len()];
    let remaining = maximum as isize - extension.len() as isize;
    if remaining <= 0 {
        return limit_filename_bytes(&extension, maximum);
    }
    let remaining = remaining as usize;
    if suffix.len() > remaining {
        let suffix = limit_filename_bytes(suffix, remaining);
        return format!("{suffix}{extension}");
    }
    format!(
        "{}{}{}",
        limit_filename_bytes(stem, remaining - suffix.len()),
        suffix,
        extension
    )
}

/// Hostname of a URL (Go `getDomain`).
pub fn get_domain(input_url: &str) -> anyhow::Result<String> {
    // BUGFIX(review #23): Go returns ("UNKNOWN", err) for malformed URLs and
    // callers record the domain anyway; returning Err here made them record
    // an empty domain instead.
    // Go returns ("UNKNOWN", err) for malformed URLs; callers only record the
    // domain string, so return the usable fallback instead of an empty value.
    let parsed = match Url::parse(input_url) {
        Ok(parsed) => parsed,
        Err(_) => return Ok("UNKNOWN".to_string()),
    };
    match parsed.host() {
        Some(url::Host::Domain(domain)) if !domain.is_empty() => Ok(domain.to_string()),
        Some(url::Host::Ipv4(ip)) => Ok(ip.to_string()),
        Some(url::Host::Ipv6(ip)) => Ok(ip.to_string()),
        _ => Ok("UNKNOWN".to_string()),
    }
}

// ---------------------------------------------------------------------
// Time helpers (common-time.go)
// ---------------------------------------------------------------------

/// Saturating `value * unit`, mirroring Go `safeConfiguredDuration`. A
/// non-positive value/unit yields zero and overflow clamps to the maximum
/// Go duration (~292 years) so timers never become negative.
pub fn safe_configured_duration(value: i64, unit: Duration) -> Duration {
    if value <= 0 || unit.is_zero() {
        return Duration::ZERO;
    }
    const MAXIMUM_DURATION_NANOS: u128 = i64::MAX as u128;
    let total = (value as u128).saturating_mul(unit.as_nanos());
    if total > MAXIMUM_DURATION_NANOS {
        return Duration::from_nanos(i64::MAX as u64);
    }
    Duration::from_nanos(total as u64)
}

/// True for a `YYYY-MM-DD` date (Go `isDate`). Go's `time.Parse` with
/// the `2006-01-02` layout requires a 10-byte zero-padded date, which is
/// stricter than chrono's default numeric parsing.
pub fn is_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return false;
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// Replace long duration unit names with short ones (Go `shortenTime`).
pub fn shorten_time(input: &str) -> String {
    let mut input = input.to_string();
    for (long, short) in [
        (" nanoseconds", "ns"),
        (" nanosecond", "ns"),
        (" microseconds", "μs"),
        (" microsecond", "μs"),
        (" milliseconds", "ms"),
        (" millisecond", "ms"),
        (" seconds", "s"),
        (" second", "s"),
        (" minutes", "m"),
        (" minute", "m"),
        (" hours", "h"),
        (" hour", "h"),
        (" days", "d"),
        (" day", "d"),
        (" weeks", "w"),
        (" week", "w"),
        (" months", "mo"),
        (" month", "mo"),
    ] {
        input = input.replace(long, short);
    }
    input
}

fn duration_to_nanos(duration: TimeDelta) -> i64 {
    duration.num_nanoseconds().unwrap_or_else(|| {
        if duration < TimeDelta::zero() {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

/// Human duration since a timestamp (Go `timeSince`, powered by durafmt).
pub fn time_since<Tz: TimeZone>(input: DateTime<Tz>) -> String {
    let elapsed = Utc::now().signed_duration_since(input.with_timezone(&Utc));
    durafmt_format(duration_to_nanos(elapsed), 0)
}

/// Shortest form of [`time_since`] (Go `timeSinceShort`: durafmt short form
/// plus [`shorten_time`]).
pub fn time_since_short<Tz: TimeZone>(input: DateTime<Tz>) -> String {
    let elapsed = Utc::now().signed_duration_since(input.with_timezone(&Utc));
    shorten_time(&durafmt_format(duration_to_nanos(elapsed), 1))
}

/// Port of hako/durafmt's `Format`: long unit names, optional limit to the
/// first N units. Durations are handled as Go nanoseconds (signed).
fn durafmt_format(nanos: i64, limit_first_n: usize) -> String {
    let mut duration = String::new();
    let mut value_nanos = nanos;
    if value_nanos < 0 {
        duration.push('-');
        value_nanos = value_nanos.wrapping_neg();
    }

    let mut remaining = value_nanos / 1_000; // microseconds
    let mut values = [0i64; 8]; // microseconds, ms, s, min, h, days, weeks, years

    const MICROS_PER_YEAR: i64 = 365 * 24 * 3600 * 1_000_000;
    const MICROS_PER_WEEK: i64 = 7 * 24 * 3600 * 1_000_000;
    const MICROS_PER_DAY: i64 = 24 * 3600 * 1_000_000;
    const MICROS_PER_HOUR: i64 = 3600 * 1_000_000;
    const MICROS_PER_MINUTE: i64 = 60 * 1_000_000;

    values[7] = remaining / MICROS_PER_YEAR;
    remaining -= values[7] * MICROS_PER_YEAR;
    values[6] = remaining / MICROS_PER_WEEK;
    remaining -= values[6] * MICROS_PER_WEEK;
    values[5] = remaining / MICROS_PER_DAY;
    remaining -= values[5] * MICROS_PER_DAY;
    values[4] = remaining / MICROS_PER_HOUR;
    remaining -= values[4] * MICROS_PER_HOUR;
    values[3] = remaining / MICROS_PER_MINUTE;
    remaining -= values[3] * MICROS_PER_MINUTE;
    values[2] = remaining / 1_000_000;
    remaining -= values[2] * 1_000_000;
    values[1] = remaining / 1_000;
    remaining -= values[1] * 1_000;
    values[0] = remaining;

    const UNITS: [&str; 8] = [
        "year",
        "week",
        "day",
        "hour",
        "minute",
        "second",
        "millisecond",
        "microsecond",
    ];
    for i in 0..8 {
        let value = values[7 - i];
        if value > 1 {
            duration.push_str(&format!("{value} {}s ", UNITS[i]));
        } else if value == 1 {
            duration.push_str(&format!("{value} {} ", UNITS[i]));
        } else if value_nanos == 0 && i == 5 {
            // durafmt's zero special case matches the "s" unit in "0s".
            duration.push_str("0 seconds");
        }
    }

    let duration = duration.trim().to_string();
    if limit_first_n > 0 {
        let parts: Vec<&str> = duration.split(' ').collect();
        if parts.len() > limit_first_n * 2 {
            return parts[..limit_first_n * 2].join(" ");
        }
    }
    duration
}

// ---------------------------------------------------------------------
// NFKC normalization
// ---------------------------------------------------------------------

/// Unicode NFKC normalization (Go `clearDiacritics`, which is a
/// `norm.NFKC.String` call despite the name).
fn nfkc(input: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    input.nfkc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_regexes_compile() {
        compile_regex().expect("built-in URL regexes must compile");
        assert!(
            regexes()
                .twitter
                .is_match("https://pbs.twimg.com/media/abc123.jpg")
        );
        assert!(
            regexes()
                .reddit_post
                .is_match("https://www.reddit.com/r/rust/comments/abc123/title/")
        );
    }

    #[test]
    fn lenient_version_ordering_matches_go_version() {
        let parse = |text: &str| parse_lenient_version(text).expect("version parses");
        assert!(parse("1.1") == parse("1.1.0"));
        assert!(parse("v1.2.3.4") > parse("1.2.3.3"));
        assert!(parse("1.2.3-rc.1") < parse("1.2.3"));
        assert!(parse("2") > parse("1.9.9"));
        assert!(parse_lenient_version("not-a-version").is_none());
    }

    #[test]
    fn nfkc_normalizes_compatibility_forms() {
        assert_eq!(clear_diacritics("Ａ"), "A");
        assert_eq!(clear_diacritics("①"), "1");
        assert_eq!(clear_diacritics("e\u{0301}"), "é");
        assert_eq!(clear_diacritics("ﬁ"), "fi");
        assert_eq!(clear_diacritics("한"), "한");
    }

    #[test]
    fn number_formatting_matches_go() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(5), "5");
        assert_eq!(format_number(-5), "-5");
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1_234), "1,234");
        assert_eq!(format_number(-1_234), "-1,234");
        assert_eq!(format_number(1_234_567), "1,234,567");
        assert_eq!(format_number(i64::MIN), "-9,223,372,036,854,775,808");
        assert_eq!(format_number_short(1_001), "1k");
    }

    #[test]
    fn path_helpers_reject_traversal() {
        assert_eq!(safe_path_component(".."), "_");
        assert_eq!(safe_path_component("CON"), "_CON");
        assert_eq!(safe_path_component("lpt1.txt"), "_lpt1.txt");
        assert_eq!(safe_path_component("a/b.png"), "ab.png");
        let base = std::env::temp_dir();
        let target = safe_path_under_base(&base, &["..", "nested\\escape", "file.txt"])
            .expect("components are neutralized");
        assert!(path_is_within_base(&base, &target));
    }

    #[test]
    fn filename_helpers_preserve_unicode_and_extension() {
        let input = format!("{}.png", "界".repeat(100));
        let limited = limit_filename_bytes(&input, 255);
        assert!(limited.len() <= 255);
        assert!(limited.ends_with(".png"));
        let suffixed = filename_with_suffix(&limited, "-123456", 255);
        assert!(suffixed.len() <= 255);
        assert!(suffixed.ends_with("-123456.png"));
    }

    #[test]
    fn duration_formatting_matches_durafmt() {
        assert_eq!(durafmt_format(0, 0), "0 seconds");
        assert_eq!(durafmt_format(20_000_000_000, 0), "20 seconds");
        assert_eq!(
            durafmt_format(3_661_000_000_000, 0),
            "1 hour 1 minute 1 second"
        );
        assert_eq!(durafmt_format(3_661_000_000_000, 1), "1 hour");
    }

    // -----------------------------------------------------------------
    // Ported from bugfix_test.go and common_str_test.go.
    // -----------------------------------------------------------------

    #[test]
    fn is_numeric_accepts_only_decimal_digits() {
        for value in ["0", "123456789012345678"] {
            assert!(is_numeric(value), "isNumeric({value:?}) = false, want true");
        }
        for value in ["", "1.5", "1e6", "-1", "+1", "NaN", "Inf", " 123"] {
            assert!(
                !is_numeric(value),
                "isNumeric({value:?}) = true, want false"
            );
        }
    }

    #[test]
    fn safe_configured_duration_cannot_overflow() {
        assert_eq!(
            safe_configured_duration(5, Duration::from_secs(1)),
            Duration::from_secs(5)
        );
        assert_eq!(
            safe_configured_duration(-1, Duration::from_secs(1)),
            Duration::ZERO
        );
        assert!(
            !safe_configured_duration(i64::MAX, Duration::from_secs(3600)).is_zero(),
            "overflowing duration became zero"
        );
    }

    #[test]
    fn format_number_short_handles_full_int64_range() {
        for value in [1001, -1001, i64::MAX, i64::MIN] {
            assert!(
                !format_number_short(value).is_empty(),
                "formatNumberShort({value}) returned an empty string"
            );
        }
    }

    #[test]
    fn clear_padded_symbols_can_trim_all_spaces() {
        assert_eq!(clear_padded_symbols("   "), "");
    }

    #[tokio::test]
    async fn get_json_honors_client_timeout() {
        use std::time::Instant;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind hanging test server");
        let address = listener.local_addr().expect("test server address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buffer = [0u8; 1024];
                    // Read the request, then never answer it.
                    let _ = socket.read(&mut buffer).await;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .expect("build short-timeout client");
        let started = Instant::now();
        let target: anyhow::Result<serde_json::Value> =
            get_json_with_client(&client, &format!("http://{address}/hanging")).await;
        assert!(
            target.is_err(),
            "getJSON() succeeded despite the server never responding"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "getJSON() timeout took too long: {:?}",
            started.elapsed()
        );
    }

    // BUGFIX(final #30): a capture sink may log again from within the
    // callback; the callback is invoked outside the LOG_CAPTURE lock so
    // this cannot deadlock. The nested log_line invocation correctly
    // triggers the sink, giving 2 total captures (outer + 1 re-entry).
    #[test]
    fn log_capture_can_reenter_logging() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let sink_calls = Arc::clone(&calls);
        set_log_capture(Some(Arc::new(move |line| {
            // Other tests log concurrently to the same process-wide sink.
            if !line.contains("capture line") {
                return;
            }
            if sink_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                log_line("nested capture line");
            }
        })));
        log_line("outer capture line");
        set_log_capture(None);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "nested log line was not delivered to the capture sink"
        );
    }

    // Regression for review #31: the exit delay must yield to the Tokio
    // runtime instead of blocking a worker with a thread sleep.
    #[tokio::test]
    async fn exit_delay_yields_to_the_runtime() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let ran = Arc::new(AtomicBool::new(false));
        let task_ran = Arc::clone(&ran);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            task_ran.store(true, Ordering::SeqCst);
        });
        wait_before_exit(Duration::from_millis(100)).await;
        let yielded = ran.load(Ordering::SeqCst);
        task.abort();
        assert!(yielded, "exit delay blocked the Tokio runtime");
    }

    #[test]
    fn get_domain_parses_hosts() {
        assert_eq!(
            get_domain("https://cdn.discordapp.com/files/image.png?size=large").expect("valid URL"),
            "cdn.discordapp.com"
        );
        assert_eq!(
            get_domain("https://media.example.test/path").expect("valid URL"),
            "media.example.test"
        );
        let domain = get_domain("not a URL").expect("invalid URL should have a domain");
        assert_eq!(domain, "UNKNOWN");
        // Go returns ("UNKNOWN", err) for malformed URLs; the Rust port now returns
        // Ok("UNKNOWN") instead of an error, matching the semantic parity goal.
    }

    #[test]
    fn filename_from_url_decodes_encoded_names_like_go() {
        assert_eq!(
            filename_from_url("https://example.test/path/archive.zip?download=1"),
            "archive.zip"
        );
        assert_eq!(
            filename_from_url("https://example.test/path/my%20photo.png#preview"),
            "my photo.png"
        );
        assert_eq!(
            filename_from_url(
                "https://example.test/%E6%97%A5%E6%9C%AC%E8%AA%9E-%ED%95%9C%EA%B5%AD%EC%96%B4-%E4%B8%AD%E6%96%87.png"
            ),
            "日本語-한국어-中文.png"
        );
    }

    #[test]
    fn safe_path_component_rejects_traversal_and_windows_devices() {
        for (input, want) in [
            ("..", "_"),
            ("... ", "_"),
            ("CON", "_CON"),
            ("lpt1.txt", "_lpt1.txt"),
            ("ok.png", "ok.png"),
            ("a/b.png", "ab.png"),
        ] {
            assert_eq!(
                safe_path_component(input),
                want,
                "safePathComponent({input:?})"
            );
        }
    }

    #[test]
    fn path_is_within_base_rejects_parent_traversal() {
        let base = std::env::temp_dir().join(format!("ddg-path-test-{}", std::process::id()));
        assert!(path_is_within_base(
            &base,
            &base.join("child").join("file.txt")
        ));
        assert!(!path_is_within_base(
            &base,
            &base.join("..").join("escape.txt")
        ));
    }

    #[test]
    fn safe_path_under_base_neutralizes_traversal_components() {
        let base = std::env::temp_dir().join(format!("ddg-safe-test-{}", std::process::id()));
        let got = safe_path_under_base(&base, &["..", r"nested\\escape", "file.txt"])
            .expect("components are neutralized");
        assert!(path_is_within_base(&base, &got));
        assert_eq!(
            got.file_name().and_then(|name| name.to_str()),
            Some("file.txt")
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditHTTPJSONErrorsDoNotExposeAPIKey (common.go half).
    #[tokio::test]
    async fn http_json_errors_do_not_expose_api_key() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let _ = socket.read(&mut buffer).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndenied",
                        )
                        .await;
                });
            }
        });
        let client = reqwest::Client::new();
        let target: anyhow::Result<serde_json::Value> = get_json_with_client(
            &client,
            &format!("http://{address}/?api_key=private-api-key&photo_id=123"),
        )
        .await;
        let error = target.expect_err("401 must be an error");
        assert!(
            !error.to_string().contains("private-api-key"),
            "HTTP error exposed API key: {error}"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditFileLoggingStillFeedsGUIConsole.
    #[test]
    fn file_logging_still_feeds_gui_console() {
        let _guard = crate::common::test_support::lock_global_state();
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("output.log");
        configure_log_output(&path.to_string_lossy()).expect("configure file log");
        let (_, cursor) = crate::gui_logs::runtime_logs().after(0);
        log_line("audit-file-log-marker");
        let (entries, _) = crate::gui_logs::runtime_logs().after(cursor);
        let file = std::fs::read_to_string(&path).unwrap_or_default();
        configure_log_output("").expect("restore terminal log");
        assert!(
            entries
                .iter()
                .any(|entry| entry.text.contains("audit-file-log-marker")),
            "enabling file output disconnected the GUI log console"
        );
        assert!(file.contains("audit-file-log-marker"));
    }
}
