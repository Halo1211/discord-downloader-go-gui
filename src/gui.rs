//! Port of the Go `gui.go` server logic (the page markup itself lives in
//! `rust/assets/index.html` and is embedded, never edited here).
//!
//! Behaviour mirrored from the Go source:
//! * axum router on tokio with the same routes: `/`, `/api/status`,
//!   `/api/logs` (handler lives in [`crate::gui_logs`]), `/api/config`
//!   (delegated verbatim to [`crate::gui_config::handle`]),
//!   `/api/runtime/start`, `/api/history/cancel`, plus a fallback that
//!   reproduces the Go page handler's 404 for any other path.
//! * The same JSON field names/shapes as the Go structs/maps; errors are
//!   always `{"ok":false,"error":"..."}` and successes that carry a
//!   message are `{"ok":true,"message":"..."}`.
//! * Security headers on every response, a loopback-only `Host` check
//!   (DNS-rebinding guard), and loopback-only binding validated before
//!   listen.
//! * A random 32-byte base64url (unpadded) token generated at server
//!   start, embedded into the page as `{{GUI_TOKEN}}` (HTML-escaped) and
//!   required back in the `X-DDG-GUI-Token` header for the log/config
//!   endpoints and both POST endpoints. Comparison is constant-time and
//!   fails closed while no token exists.
//! * A 16 KiB request-body limit on the JSON bodies this module decodes,
//!   with Go-identical error wording and rejection of trailing JSON
//!   values / unknown fields.
//! * Runtime state (`initializing`/`waiting`/`starting`/`running`/
//!   `stopping`) with the one-shot start signal the main loop waits on,
//!   startup-issue reporting, and `parseRuntimeArgs` flag handling.
//! * The logo `{{GUI_LOGO}}` placeholder is replaced with
//!   `../assets/logo.svg` via `include_str!`.
//!
//! Configuration is read through `crate::config::get()` (snake_case
//! fields). Download-queue stats and the download total are read
//! directly, as in Go, via `crate::download_manager` and
//! `crate::database`. The remaining live telemetry (Discord
//! session/user readiness, history jobs, last-activity times,
//! bound-source counts) is obtained via a provider installed with
//! [`set_status_provider`], and history cancellation via
//! [`set_history_cancel_handler`]; both seams default to the Go
//! "nothing started yet" values (no jobs, bot username `"Starting"`,
//! history store absent => 404) so the dashboard is fully functional
//! before the runtime starts. The lead wires the real subsystems into
//! those two setters from `main`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{
    HeaderMap, HeaderValue, Method, StatusCode,
    header::{
        ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, REFERRER_POLICY,
        X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
    },
};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::any;
use axum::{Extension, Router};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::RwLock;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot};

/// Mirrors `guiRequestBodyLimit` in the Go source.
// BUGFIX(final #20): limits JSON request bodies to 16 KiB, matching
/// Go's GUI_REQUEST_BODY_LIMIT. Same error wording on rejection.
pub const GUI_REQUEST_BODY_LIMIT: usize = 16 * 1024;

/// Per-request budget for the dashboard (Go sets a 15s WriteTimeout; the
/// handler future includes reading the request body, covering ReadTimeout).
const GUI_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Carries the per-request timeout into [`request_timeout_middleware`].
#[derive(Clone, Copy)]
struct RequestTimeout(Duration);

/// Mirrors `guiShutdownTimeout` in the Go source.
pub const GUI_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// `projectVersion` from the Go `vars.go`; the dashboard renders it as
/// `v<version>`. Single source of truth: `config::PROJECT_VERSION`.
pub const PROJECT_VERSION: &str = crate::config::PROJECT_VERSION;

const GUI_HTML: &str = include_str!("../assets/index.html");
const GUI_LOGO_SVG: &str = include_str!("../assets/logo.svg");
const TOKEN_HEADER: &str = "X-DDG-GUI-Token";

// ---------------------------------------------------------------------
// Shared response helpers (also used by gui_logs / gui_config handlers)
// ---------------------------------------------------------------------

fn respond(
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
) -> Response {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    match builder.body(Body::from(body)) {
        Ok(response) => response,
        Err(_) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    ok: bool,
    error: String,
}

/// JSON response with the Go `guiWriteJSON` content type
/// (`application/json; charset=utf-8`, trailing newline like Go's
/// `json.Encoder`).
pub fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let body = match serde_json::to_vec(value) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            bytes
        }
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to encode response",
            );
        }
    };
    respond(
        status,
        vec![(CONTENT_TYPE.as_str(), "application/json; charset=utf-8")],
        body,
    )
}

/// `{"ok":false,"error":message}` with the given status, like Go
/// `guiWriteError`.
pub fn error_response(status: StatusCode, message: &str) -> Response {
    json_response(
        status,
        &ErrorBody {
            ok: false,
            error: message.to_string(),
        },
    )
}

/// 405 JSON error with an `Allow` header, like Go `guiMethodNotAllowed`.
pub fn method_not_allowed(allowed: &str) -> Response {
    let mut response = error_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    if let Ok(value) = HeaderValue::from_str(allowed) {
        response.headers_mut().insert(ALLOW, value);
    }
    response
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn gui_time(value: Option<DateTime<Utc>>) -> String {
    match value {
        // Go's time.RFC3339 keeps the value's location; the port stores Utc
        // instants, so render them in the local zone like Go's time.Now().
        Some(time) => time
            .with_timezone(&chrono::Local)
            .to_rfc3339_opts(SecondsFormat::Secs, false),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------
// Token
// ---------------------------------------------------------------------

static GUI_TOKEN: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new(String::new()));
static GUI_URL: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new(String::new()));

pub fn gui_url() -> String {
    GUI_URL.read().clone()
}

/// Current dashboard token (empty before the server starts). The native
/// desktop GUI talks to the same loopback API as the web page, so it needs
/// the token the page normally receives through `{{GUI_TOKEN}}`.
pub fn gui_token() -> String {
    GUI_TOKEN.read().clone()
}

fn generate_gui_token() -> String {
    // BUGFIX(final #19): generates a 32-random-byte token encoded as unpadded
    // base64url, exactly like Go's `base64.RawURLEncoding.EncodeToString(rand.Read(32))`.
    // 32 random bytes -> 43 chars of unpadded base64url, exactly like
    // Go's `base64.RawURLEncoding.EncodeToString` over `rand.Read`.
    let bytes: [u8; 32] = rand::random();
    URL_SAFE_NO_PAD.encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// BUGFIX(final #1): constant-time comparison of X-DDG-GUI-Token header against stored token.
// Mirrors Go's subtle.ConstantTimeCompare; prevents timing attacks.

/// Constant-time check of the `X-DDG-GUI-Token` header the dashboard JS
/// sends. Fails closed when no token has been generated yet. Mirrors Go
/// `guiAuthorized`.
pub fn gui_authorized(headers: &HeaderMap) -> bool {
    let token = GUI_TOKEN.read();
    if token.is_empty() {
        return false;
    }
    let Some(provided) = headers.get(TOKEN_HEADER) else {
        return false;
    };
    let Ok(provided) = provided.to_str() else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), token.as_bytes())
}

/// Serialises tests that mutate the process-wide GUI globals (token,
/// runtime state, CLI flags, config-file path, status seams). Go tests
/// ran sequentially and saved/restored those globals; Rust tests run in
/// parallel threads, so they must take the shared lock instead.
#[cfg(test)]
pub(crate) fn gui_test_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::common::test_support::lock_global_state()
}

/// Test-only token setter (production tokens are minted in [`start_gui`]).
#[cfg(test)]
pub(crate) fn set_gui_token_for_test(token: &str) {
    *GUI_TOKEN.write() = token.to_string();
}

// ---------------------------------------------------------------------
// Runtime state, startup issue, and the start signal
// ---------------------------------------------------------------------

static RUNTIME_STATE: LazyLock<RwLock<String>> =
    LazyLock::new(|| RwLock::new("initializing".to_string()));
static STARTUP_ISSUE: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new(String::new()));

struct RuntimeStartChannel {
    tx: RwLock<mpsc::Sender<()>>,
    rx: RwLock<Option<mpsc::Receiver<()>>>,
}

static RUNTIME_START: LazyLock<RuntimeStartChannel> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<()>(1);
    RuntimeStartChannel {
        tx: RwLock::new(tx),
        rx: RwLock::new(Some(rx)),
    }
});

pub fn set_gui_startup_issue(issue: &str) {
    *STARTUP_ISSUE.write() = issue.trim().to_string();
}

pub fn get_gui_startup_issue() -> String {
    STARTUP_ISSUE.read().clone()
}

pub fn set_gui_runtime_state(state: &str) {
    *RUNTIME_STATE.write() = state.to_string();
}

pub fn get_gui_runtime_state() -> String {
    RUNTIME_STATE.read().clone()
}

/// Atomically (under the same lock acquisition as the Go original)
/// moves `waiting -> starting` and queues the one-shot signal when the
/// runtime is actually waiting. Returns whether the signal was sent.
pub fn request_gui_runtime_start() -> bool {
    let mut state = RUNTIME_STATE.write();
    if *state != "waiting" {
        return false;
    }
    let mut tx = RUNTIME_START.tx.write();
    match tx.try_send(()) {
        Ok(()) => {
            *state = "starting".to_string();
            true
        }
        Err(mpsc::error::TrySendError::Full(())) => false,
        Err(mpsc::error::TrySendError::Closed(())) => {
            // BUGFIX: the receiver end was taken and dropped (its only
            // owners are the main loop and tests), after which every start
            // request failed even though the runtime was still waiting.
            // Recreate the channel and deliver the signal on the fresh
            // one; the next `take_runtime_start_receiver` receives it.
            let (fresh_tx, fresh_rx) = mpsc::channel::<()>(1);
            *RUNTIME_START.rx.write() = Some(fresh_rx);
            let _ = fresh_tx.try_send(());
            *tx = fresh_tx;
            *state = "starting".to_string();
            true
        }
    }
}

/// Take the receiver end of the start channel (once). The main loop
/// awaits it while the runtime state is `waiting`; a signal queued
/// before the receiver is taken is retained by the buffered channel.
pub fn take_runtime_start_receiver() -> Option<mpsc::Receiver<()>> {
    RUNTIME_START.rx.write().take()
}

// ---------------------------------------------------------------------
// CLI flags (parseRuntimeArgs)
// ---------------------------------------------------------------------

/// Mirror of the Go `guiFlag*` globals plus the positional/--config
/// settings base (`configFileBase`, default `"settings"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliFlags {
    pub config_file_base: String,
    pub gui_enabled: bool,
    pub gui_disabled: bool,
    pub gui_address: String,
    pub gui_open: bool,
    pub gui_open_was_set: bool,
    pub gui_browser: bool,
    pub gui_auto_start: bool,
    pub no_tray: bool,
    pub start_minimized: bool,
}

impl Default for CliFlags {
    fn default() -> Self {
        CliFlags {
            config_file_base: "settings".to_string(),
            gui_enabled: false,
            gui_disabled: false,
            gui_address: String::new(),
            gui_open: false,
            gui_open_was_set: false,
            gui_browser: false,
            gui_auto_start: false,
            no_tray: false,
            start_minimized: false,
        }
    }
}

static CLI_FLAGS: LazyLock<RwLock<CliFlags>> = LazyLock::new(|| RwLock::new(CliFlags::default()));

pub fn cli_flags() -> CliFlags {
    CLI_FLAGS.read().clone()
}

/// Faithful port of Go `parseRuntimeArgs`: flags may be repeated (last
/// wins), `--config`/`--gui-address` consume the next argument verbatim,
/// `--config=`/`--gui-address=` take the suffix, and the first bare
/// (non-flag) argument is preserved as the positional settings base.
/// Updates the module-level flags (like the Go globals) and returns the
/// resulting snapshot so `main` can apply `config_file_base` to the
/// config module.
pub fn parse_runtime_args<I, S>(args: I) -> CliFlags
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    let mut flags = CLI_FLAGS.read().clone();
    let mut positional_config_set = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--gui" => flags.gui_enabled = true,
            "--no-gui" => flags.gui_disabled = true,
            "--gui-open" => {
                flags.gui_open = true;
                flags.gui_open_was_set = true;
            }
            "--no-gui-open" => {
                flags.gui_open = false;
                flags.gui_open_was_set = true;
            }
            "--gui-browser" => flags.gui_browser = true,
            "--gui-auto-start" => flags.gui_auto_start = true,
            "--no-tray" => flags.no_tray = true,
            "--start-minimized" => flags.start_minimized = true,
            "--gui-address" if i + 1 < args.len() => {
                i += 1;
                flags.gui_address = args[i].clone();
            }
            "--config" if i + 1 < args.len() => {
                i += 1;
                flags.config_file_base = args[i].clone();
                positional_config_set = true;
            }
            _ if arg.starts_with("--gui-address=") => {
                flags.gui_address = arg["--gui-address=".len()..].to_string();
            }
            _ if arg.starts_with("--config=") => {
                flags.config_file_base = arg["--config=".len()..].to_string();
                positional_config_set = true;
            }
            _ if !arg.starts_with('-') && !positional_config_set => {
                // Preserve the original positional settings-base argument.
                flags.config_file_base = arg.clone();
                positional_config_set = true;
            }
            _ => {}
        }
        i += 1;
    }
    *CLI_FLAGS.write() = flags.clone();
    flags
}

pub fn should_start_gui() -> bool {
    let flags = cli_flags();
    if flags.gui_disabled {
        return false;
    }
    flags.gui_enabled || crate::config::get().gui_enabled
}

pub fn effective_gui_address() -> String {
    let flags = cli_flags();
    if !flags.gui_address.trim().is_empty() {
        return flags.gui_address.trim().to_string();
    }
    crate::config::get().gui_address.trim().to_string()
}

pub fn should_open_gui_browser() -> bool {
    let flags = cli_flags();
    if flags.gui_open_was_set {
        return flags.gui_open;
    }
    crate::config::get().gui_open_browser
}

pub fn should_close_gui_to_tray() -> bool {
    !cli_flags().no_tray && crate::config::get().gui_close_to_tray
}

pub fn should_start_gui_minimized() -> bool {
    cli_flags().start_minimized || crate::config::get().gui_start_minimized
}

pub fn should_auto_start_gui_runtime() -> bool {
    cli_flags().gui_auto_start || crate::config::get().gui_auto_start
}

// ---------------------------------------------------------------------
// Address validation / Host check
// ---------------------------------------------------------------------

/// `validOptionalPort` from Go's `net.SplitHostPort`: empty or all digits.
fn valid_optional_port(port: &str) -> bool {
    port.is_empty() || port.bytes().all(|byte| byte.is_ascii_digit())
}

fn split_host_port(address: &str) -> std::result::Result<(String, String), String> {
    if let Some(rest) = address.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err("missing ']' in host".to_string());
        };
        let host = &rest[..close];
        let port = rest[close + 1..]
            .strip_prefix(':')
            .ok_or_else(|| "missing port".to_string())?;
        if !valid_optional_port(port) {
            return Err("invalid port".to_string());
        }
        return Ok((host.to_string(), port.to_string()));
    }
    let Some((host, port)) = address.rsplit_once(':') else {
        return Err("missing port".to_string());
    };
    if host.contains(':') || host.contains('[') || host.contains(']') {
        return Err("too many colons in address".to_string());
    }
    if !valid_optional_port(port) {
        return Err("invalid port".to_string());
    }
    Ok((host.to_string(), port.to_string()))
}

/// Loopback-only listener validation, mirroring Go
/// `validateLocalGUIAddress` (same error wording).
// BUGFIX(final #6): validates GUI stays on localhost to protect Discord
/// credentials. Same error wording as Go's validateLocalGUIAddress.
pub fn validate_local_gui_address(address: &str) -> Result<()> {
    let address = address.trim();
    if address.is_empty() {
        return Err(anyhow!("GUI address cannot be empty"));
    }
    let (host, port_text) = split_host_port(address)
        .map_err(|err| anyhow!("GUI address must use host:port format: {err}"))?;
    if port_text.is_empty() || !port_text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(anyhow!(
            "GUI address must use a numeric port between 0 and 65535"
        ));
    }
    let port: u32 = port_text
        .parse()
        .map_err(|_| anyhow!("GUI address must use a numeric port between 0 and 65535"))?;
    if port > 65535 {
        return Err(anyhow!(
            "GUI address must use a numeric port between 0 and 65535"
        ));
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(());
    }
    match host.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() => Ok(()),
        _ => Err(anyhow!(
            "GUI address must remain on localhost to protect Discord credentials"
        )),
    }
}

/// DNS-rebinding guard, mirroring Go `guiRequestHostAllowed`: the
/// `Host` must be `localhost` or a loopback IP literal (with or
/// without a port / brackets).
// BUGFIX(final #2): Host header must be localhost or loopback IP.
// Mirrors Go's guiRequestHostAllowed; rejects non-loopback hosts.
pub fn gui_request_host_allowed(host_port: &str) -> bool {
    let trimmed = host_port.trim();
    let host = match split_host_port(trimmed) {
        Ok((host, _)) => host,
        Err(_) => trimmed.trim_matches(|c| c == '[' || c == ']').to_string(),
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    matches!(host.parse::<IpAddr>(), Ok(ip) if ip.is_loopback())
}

fn browser_url_for_listener(addr: SocketAddr) -> String {
    let addr = if addr.ip().is_unspecified() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
    } else {
        addr
    };
    format!("http://{addr}")
}

// ---------------------------------------------------------------------
// Status snapshot seam (wired by main to the real subsystems)
// ---------------------------------------------------------------------
// BUGFIX(final #22): history job status enum order mirrors Go's
/// `historyStatus` iota order with same labels and counting logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryJobStatus {
    Waiting,
    Running,
    AbortRequested,
    AbortCompleted,
    ErrorReadMessageHistoryPerms,
    ErrorRequesting,
    ErrorDownloading,
    CompletedNoMoreMessages,
    CompletedToBeforeFilter,
    CompletedToSinceFilter,
    #[default]
    Unknown,
}

impl HistoryJobStatus {
    /// Go `historyStatusLabel` wording, verbatim.
    pub fn label(&self) -> &'static str {
        match self {
            HistoryJobStatus::Waiting => "Waiting...",
            HistoryJobStatus::Running => "Currently Downloading...",
            HistoryJobStatus::AbortRequested => "Abort Requested...",
            HistoryJobStatus::AbortCompleted => "Aborted...",
            HistoryJobStatus::ErrorReadMessageHistoryPerms => "ERROR: Cannot Read Message History",
            HistoryJobStatus::ErrorRequesting => "ERROR: Message Requests Failed",
            HistoryJobStatus::ErrorDownloading => "ERROR: Downloads Could Not Be Completed",
            HistoryJobStatus::CompletedNoMoreMessages => "COMPLETE: No More Messages",
            HistoryJobStatus::CompletedToBeforeFilter => "COMPLETE: Exceeded Before Date Filter",
            HistoryJobStatus::CompletedToSinceFilter => "COMPLETE: Exceeded Since Date Filter",
            HistoryJobStatus::Unknown => "Unknown",
        }
    }
}

/// One history job as reported by `/api/status` before mapping to the
/// wire view (labels and waiting/running/completed/failed counting are
/// applied by the status handler, exactly like the Go original).
#[derive(Debug, Clone, Default)]
pub struct HistoryJobSnapshot {
    pub channel_id: String,
    pub status: HistoryJobStatus,
    pub origin_user: String,
    pub target_before: String,
    pub target_since: String,
    pub download_count: i64,
    pub download_size: i64,
    pub added: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
}

/// Everything `/api/status` needs from the main-owned runtime state
/// (Discord session readiness/guilds/username, history jobs,
/// last-activity times, bound-source counts). Download-queue stats and
/// the download total are read directly from the download-manager and
/// database modules by the status handler, as in Go. The default value
/// is the pre-start snapshot (Go `nil` session behaviour: not ready,
/// zero counts).
#[derive(Debug, Clone, Default)]
pub struct GuiStatusSnapshot {
    pub bot_ready: bool,
    pub guild_count: i64,
    pub username: Option<String>,
    pub last_download: Option<DateTime<Utc>>,
    pub last_message: Option<DateTime<Utc>>,
    pub history_jobs: Vec<HistoryJobSnapshot>,
    pub bound_channels: i64,
    pub bound_categories: i64,
    pub bound_servers: i64,
    pub bound_users: i64,
    pub config_file: Option<String>,
}

type StatusProvider = Arc<dyn Fn() -> GuiStatusSnapshot + Send + Sync>;
type HistoryCancelHandler = Arc<dyn Fn(&str) -> (bool, bool) + Send + Sync>;

static STATUS_PROVIDER: LazyLock<RwLock<Option<StatusProvider>>> =
    LazyLock::new(|| RwLock::new(None));
static HISTORY_CANCEL_HANDLER: LazyLock<RwLock<Option<HistoryCancelHandler>>> =
    LazyLock::new(|| RwLock::new(None));
static CONFIG_FILE_PATH: LazyLock<RwLock<String>> =
    LazyLock::new(|| RwLock::new("settings.json".to_string()));

/// Install the closure `main` uses to feed live telemetry (Discord
/// session/user readiness, history jobs, last-activity times,
/// bound-source counts) into `/api/status`.
pub fn set_status_provider<F>(provider: F)
where
    F: Fn() -> GuiStatusSnapshot + Send + Sync + 'static,
{
    *STATUS_PROVIDER.write() = Some(std::sync::Arc::new(provider));
}

/// Install the history-cancellation closure. It receives the trimmed
/// channel ID and returns `(found, changed)` like Go
/// `historyJobs.RequestCancel`. Left unset, cancellation answers 404,
/// mirroring a nil history store.
pub fn set_history_cancel_handler<F>(handler: F)
where
    F: Fn(&str) -> (bool, bool) + Send + Sync + 'static,
{
    *HISTORY_CANCEL_HANDLER.write() = Some(std::sync::Arc::new(handler));
}

/// Remove any installed status provider, restoring the pre-start
/// snapshot behaviour of [`current_status_snapshot`].
pub fn clear_status_provider() {
    *STATUS_PROVIDER.write() = None;
}

/// Remove any installed history-cancellation handler; cancellation then
/// answers 404 again, mirroring a nil history store.
pub fn clear_history_cancel_handler() {
    *HISTORY_CANCEL_HANDLER.write() = None;
}

pub fn set_config_file_path(path: impl Into<String>) {
    *CONFIG_FILE_PATH.write() = path.into();
}

pub fn config_file_path() -> String {
    CONFIG_FILE_PATH.read().clone()
}

fn current_status_snapshot() -> GuiStatusSnapshot {
    // Clone out of the lock first: a provider that re-enters
    // set/clear_status_provider would otherwise deadlock.
    let provider = STATUS_PROVIDER.read().clone();
    match provider {
        Some(provider) => provider(),
        None => GuiStatusSnapshot::default(),
    }
}

// ---------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------

/// `GET /` page (and the fallback for unknown paths, mirroring the Go
/// mux: non-`/` paths 404, non-GET on `/` is a JSON 405).
pub async fn page_handler(req: Request) -> Response {
    if req.uri().path() != "/" {
        return respond(
            StatusCode::NOT_FOUND,
            vec![(CONTENT_TYPE.as_str(), "text/plain; charset=utf-8")],
            b"404 page not found\n".to_vec(),
        );
    }
    if *req.method() != Method::GET {
        return method_not_allowed("GET");
    }
    let token = GUI_TOKEN.read().clone();
    let page = GUI_HTML
        .replace("{{GUI_TOKEN}}", &html_escape(&token))
        .replace("{{GUI_LOGO}}", GUI_LOGO_SVG);
    respond(
        StatusCode::OK,
        vec![(CONTENT_TYPE.as_str(), "text/html; charset=utf-8")],
        page.into_bytes(),
    )
}

#[derive(Serialize)]
struct HistoryJobView {
    #[serde(rename = "channelId")]
    channel_id: String,
    status: String,
    origin: String,
    #[serde(rename = "before", skip_serializing_if = "String::is_empty")]
    before: String,
    #[serde(rename = "since", skip_serializing_if = "String::is_empty")]
    since: String,
    #[serde(rename = "downloadCount")]
    download_count: i64,
    #[serde(rename = "downloadSize")]
    download_size: i64,
    added: String,
    updated: String,
}

#[derive(Serialize)]
struct RuntimeView {
    state: String,
}

#[derive(Serialize)]
struct BotView {
    ready: bool,
    #[serde(rename = "guildCount")]
    guild_count: i64,
    username: String,
}

#[derive(Serialize)]
struct DownloadsView {
    total: i64,
    workers: i64,
    queued: i64,
    #[serde(rename = "inFlight")]
    in_flight: i64,
    #[serde(rename = "queueStopped")]
    queue_stopped: bool,
    #[serde(rename = "lastDownload")]
    last_download: String,
    #[serde(rename = "lastMessage")]
    last_message: String,
}

#[derive(Serialize)]
struct HistoryView {
    waiting: i64,
    running: i64,
    completed: i64,
    failed: i64,
    jobs: Vec<HistoryJobView>,
}

#[derive(Serialize)]
struct ConfigView {
    file: String,
    #[serde(rename = "watchSettings")]
    watch_settings: bool,
    #[serde(rename = "downloadTimeout")]
    download_timeout: i64,
    #[serde(rename = "downloadRetryMax")]
    download_retry_max: i64,
    #[serde(rename = "maxFileSize")]
    max_file_size: i64,
    #[serde(rename = "historyMaxJobs")]
    history_max_jobs: i64,
    #[serde(rename = "boundChannels")]
    bound_channels: i64,
    #[serde(rename = "boundCategories")]
    bound_categories: i64,
    #[serde(rename = "boundServers")]
    bound_servers: i64,
    #[serde(rename = "boundUsers")]
    bound_users: i64,
}

#[derive(Serialize)]
struct StatusResponse {
    version: &'static str,
    #[serde(rename = "startupIssue")]
    startup_issue: String,
    #[serde(rename = "uptimeSeconds")]
    uptime_seconds: i64,
    runtime: RuntimeView,
    bot: BotView,
    downloads: DownloadsView,
    history: HistoryView,
    config: ConfigView,
}

/// `GET /api/status` — same shape as the Go `guiStatusHandler` map.
pub async fn status_handler(method: Method) -> Response {
    if method != Method::GET {
        return method_not_allowed("GET");
    }
    status_response()
}

/// Synchronous status section. BUGFIX(config review): takes the shared
/// settings-file lock for the whole section, like Go's `configFileMu`
/// in `guiStatusHandler`, so a manual-start reload (or a settings save)
/// cannot interleave with the config/telemetry snapshot. The guard is
/// dropped inside this synchronous fn, never held across `.await`.
fn status_response() -> Response {
    let _guard = crate::config::lock_config_file();
    let cfg = crate::config::get();
    let snapshot = current_status_snapshot();

    let mut waiting: i64 = 0;
    let mut running: i64 = 0;
    let mut completed: i64 = 0;
    let mut failed: i64 = 0;
    let mut history_views = Vec::with_capacity(snapshot.history_jobs.len());
    for job in &snapshot.history_jobs {
        match job.status {
            HistoryJobStatus::Waiting => waiting += 1,
            HistoryJobStatus::Running | HistoryJobStatus::AbortRequested => running += 1,
            HistoryJobStatus::ErrorReadMessageHistoryPerms
            | HistoryJobStatus::ErrorRequesting
            | HistoryJobStatus::ErrorDownloading => failed += 1,
            HistoryJobStatus::AbortCompleted
            | HistoryJobStatus::CompletedNoMoreMessages
            | HistoryJobStatus::CompletedToBeforeFilter
            | HistoryJobStatus::CompletedToSinceFilter => completed += 1,
            HistoryJobStatus::Unknown => {}
        }
        history_views.push(HistoryJobView {
            channel_id: job.channel_id.clone(),
            status: job.status.label().to_string(),
            origin: job.origin_user.clone(),
            before: job.target_before.clone(),
            since: job.target_since.clone(),
            download_count: job.download_count,
            download_size: job.download_size,
            added: gui_time(job.added),
            updated: gui_time(job.updated),
        });
    }

    let username = match &snapshot.username {
        Some(username) => username.clone(),
        None => "Starting".to_string(),
    };

    // Download queue + total, read directly like the Go handler
    // (`currentDownloadManager().stats()`, `dbCachedDownloadCount()`).
    let (workers, queued, in_flight, queue_stopped) =
        match crate::download_manager::current_download_manager() {
            Some(manager) => {
                let stats = manager.stats();
                (
                    stats.workers as i64,
                    stats.queued as i64,
                    stats.in_flight as i64,
                    stats.stopped,
                )
            }
            None => (0, 0, 0, true),
        };
    let total_downloads = crate::database::db_cached_download_count();

    json_response(
        StatusCode::OK,
        &StatusResponse {
            version: PROJECT_VERSION,
            startup_issue: get_gui_startup_issue(),
            // BUGFIX(final #21): uptime is measured from the process start
            // time shared with `common` (Go's package-level `startTime`), not
            // from a lazy value created on the first `/api/status` read.
            uptime_seconds: crate::common::uptime().num_seconds().max(0),
            runtime: RuntimeView {
                state: get_gui_runtime_state(),
            },
            bot: BotView {
                ready: snapshot.bot_ready,
                guild_count: snapshot.guild_count,
                username,
            },
            downloads: DownloadsView {
                total: total_downloads,
                workers,
                queued,
                in_flight,
                queue_stopped,
                last_download: gui_time(snapshot.last_download),
                last_message: gui_time(snapshot.last_message),
            },
            history: HistoryView {
                waiting,
                running,
                completed,
                failed,
                jobs: history_views,
            },
            config: ConfigView {
                file: snapshot
                    .config_file
                    .clone()
                    .unwrap_or_else(config_file_path),
                watch_settings: cfg.watch_settings,
                download_timeout: cfg.download_timeout as i64,
                download_retry_max: cfg.download_retry_max as i64,
                max_file_size: cfg.download_max_file_size as i64,
                history_max_jobs: cfg.history_max_jobs as i64,
                bound_channels: snapshot.bound_channels,
                bound_categories: snapshot.bound_categories,
                bound_servers: snapshot.bound_servers,
                bound_users: snapshot.bound_users,
            },
        },
    )
}

fn validate_configured_credentials() -> std::result::Result<(), String> {
    // BUGFIX: Go's `guiStartRuntimeHandler` re-reads the settings file
    // (`guiReadConfiguration` under `configFileMu`) and validates that
    // candidate, because a token just saved through `/api/config` is not
    // in the live config snapshot until the runtime actually starts. The
    // Rust port validated the stale in-memory snapshot instead, so a
    // freshly saved valid token was rejected with 422 (and a token since
    // blanked in the file was wrongly accepted).
    //
    // BUGFIX(config review): the re-read takes the one shared
    // settings-file lock (synchronous, dropped before returning), like
    // Go's `configFileMu` — never a separate lock held across `.await`.
    let candidate =
        crate::gui_config::read_configuration_locked().map_err(|err| err.to_string())?;
    let token = candidate.credentials.token.trim();
    if crate::config::is_placeholder_credential(token) {
        return Err("configure a Discord bot token in Settings before starting".to_string());
    }
    Ok(())
}

#[derive(Serialize)]
struct OkMessage {
    ok: bool,
    message: String,
}

/// `POST /api/runtime/start` — token-guarded; validates the configured
/// credentials, then signals a waiting runtime (409 when not waiting).
pub async fn start_runtime_handler(method: Method, headers: HeaderMap) -> Response {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !gui_authorized(&headers) {
        return error_response(StatusCode::FORBIDDEN, "invalid GUI request token");
    }
    if let Err(message) = validate_configured_credentials() {
        set_gui_startup_issue(&message);
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, &message);
    }
    if !request_gui_runtime_start() {
        return error_response(StatusCode::CONFLICT, "runtime is not waiting to start");
    }
    json_response(
        StatusCode::ACCEPTED,
        &OkMessage {
            ok: true,
            message: "runtime start requested".to_string(),
        },
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuiHistoryRequest {
    #[serde(rename = "channelId", default)]
    channel_id: String,
}

async fn read_body_limited(body: Body) -> std::result::Result<Vec<u8>, String> {
    match to_bytes(body, GUI_REQUEST_BODY_LIMIT + 1).await {
        Ok(bytes) => {
            if bytes.len() > GUI_REQUEST_BODY_LIMIT {
                Err(format!(
                    "invalid request: body exceeds {GUI_REQUEST_BODY_LIMIT} bytes"
                ))
            } else {
                Ok(bytes.to_vec())
            }
        }
        Err(err) => {
            let message = err.to_string();
            if message.contains("limit") {
                Err(format!(
                    "invalid request: body exceeds {GUI_REQUEST_BODY_LIMIT} bytes"
                ))
            } else {
                Err(format!("invalid request: failed to read body: {err}"))
            }
        }
    }
}

/// Decode a GUI JSON body with the Go `guiDecodeJSON` rules: at most
/// [`GUI_REQUEST_BODY_LIMIT`] bytes, exactly one JSON value, unknown
/// fields rejected (via the target type's serde attributes).
/// BUGFIX(config review): known fields match case-insensitively like
/// Go's `encoding/json`, via the shared `CaseInsensitiveValue` adapter
/// (e.g. `CHANNELID` for `channelId`), while unknown fields still fail.
pub fn decode_json_limited<T: DeserializeOwned>(bytes: &[u8]) -> std::result::Result<T, String> {
    if bytes.len() > GUI_REQUEST_BODY_LIMIT {
        return Err(format!(
            "invalid request: body exceeds {GUI_REQUEST_BODY_LIMIT} bytes"
        ));
    }
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = serde_json::Value::deserialize(&mut decoder)
        .map_err(|err| format!("invalid request: {err}"))?;
    // Go's guiDecodeJSON decodes a second value only to reject it: a second
    // value is "multiple JSON values are not allowed", trailing garbage keeps
    // its parse error.
    match serde_json::Value::deserialize(&mut decoder) {
        Ok(_) => {
            return Err("invalid request: multiple JSON values are not allowed".to_string());
        }
        Err(err) if err.is_eof() => {}
        Err(err) => return Err(format!("invalid request: {err}")),
    }
    T::deserialize(crate::config::CaseInsensitiveValue(value))
        .map_err(|err| format!("invalid request: {err}"))
}

/// `POST /api/history/cancel` — token-guarded; 404 when the job (or the
/// history store) is absent, 409 when it is no longer active.
pub async fn cancel_history_handler(req: Request) -> Response {
    if *req.method() != Method::POST {
        return method_not_allowed("POST");
    }
    if !gui_authorized(req.headers()) {
        return error_response(StatusCode::FORBIDDEN, "invalid GUI request token");
    }
    let (_, body) = req.into_parts();
    let bytes = match read_body_limited(body).await {
        Ok(bytes) => bytes,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, &message),
    };
    let request: GuiHistoryRequest = match decode_json_limited(&bytes) {
        Ok(request) => request,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, &message),
    };
    let channel_id = request.channel_id.trim().to_string();
    let handler = HISTORY_CANCEL_HANDLER.read().clone();
    let Some(handler) = handler else {
        return error_response(StatusCode::NOT_FOUND, "history job was not found");
    };
    let (found, changed) = handler(&channel_id);
    if !found {
        return error_response(StatusCode::NOT_FOUND, "history job was not found");
    }
    if !changed {
        return error_response(StatusCode::CONFLICT, "history job is not active");
    }
    json_response(
        StatusCode::OK,
        &OkMessage {
            ok: true,
            message: "cancellation requested".to_string(),
        },
    )
}

// ---------------------------------------------------------------------
// Security headers + Host check + request timeout middleware
// ---------------------------------------------------------------------

/// BUGFIX(review2 #2): bound how long a dashboard request may take, like
/// Go's Read/Write timeouts on the HTTP server.
// BUGFIX(final #4): per-request timeout middleware covering read+write budget,
// mirroring Go's http.Server ReadHeader/Read/Write/Idle timeouts.
async fn request_timeout_middleware(req: Request, next: Next) -> Response {
    let limit = req
        .extensions()
        .get::<RequestTimeout>()
        .map(|timeout| timeout.0)
        .unwrap_or(GUI_REQUEST_TIMEOUT);
    match tokio::time::timeout(limit, next.run(req)).await {
        Ok(response) => response,
        Err(_) => error_response(StatusCode::REQUEST_TIMEOUT, "request timed out"),
    }
}

async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
        .or_else(|| {
            req.uri()
                .authority()
                .map(|authority| authority.as_str().to_string())
        })
        .unwrap_or_default();
    let mut response = if gui_request_host_allowed(&host) {
        next.run(req).await
    } else {
        error_response(
            StatusCode::FORBIDDEN,
            "GUI requests must use a localhost address",
        )
    };
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'"),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The full dashboard router, with the security-headers/Host-check
/// middleware applied to every route (including the fallback),
/// identically to the Go `guiSecurityHeaders(mux)` wrapping.
// BUGFIX(final #3): security headers on every response.
// Mirrors Go's guiSecurityHeaders; applies CSP, X-Content-Type-Options,
// X-Frame-Options, Referrer-Policy, and Cache-Control headers to all responses.
pub fn router() -> Router {
    router_with_request_timeout(GUI_REQUEST_TIMEOUT)
}

/// BUGFIX(review2 #2): Go's `http.Server` sets ReadHeader/Read/Write/Idle
/// timeouts; axum has no server-level timeout knobs, so a per-request
/// timeout middleware covers the read+write budget (the handler future
/// includes reading the body). The extension carries the budget so tests
/// can use a short one.
fn router_with_request_timeout(request_timeout: Duration) -> Router {
    Router::new()
        .route("/", any(page_handler))
        .route("/api/status", any(status_handler))
        .route("/api/logs", any(crate::gui_logs::logs_handler))
        .route("/api/config", any(crate::gui_config::handle))
        .route("/api/runtime/start", any(start_runtime_handler))
        .route("/api/history/cancel", any(cancel_history_handler))
        .fallback(page_handler)
        .layer(middleware::from_fn(request_timeout_middleware))
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(Extension(RequestTimeout(request_timeout)))
}

// ---------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------

struct ServerHandle {
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

static SERVER: LazyLock<TokioMutex<Option<ServerHandle>>> = LazyLock::new(|| TokioMutex::new(None));

/// Whether the HTTP server is currently running (Go: `guiServer != nil`).
pub async fn gui_server_running() -> bool {
    SERVER.lock().await.is_some()
}

fn open_system_browser(url: &str) {
    // Detached like Go's `go openSystemBrowser(...)`: the launcher can block
    // for the browser's lifetime and must not pin a Tokio worker.
    if let Err(err) = open::that_detached(url) {
        tracing::warn!("Open {url} manually ({err})");
    }
}

/// Bind the loopback listener, mint the token, and serve in a spawned
/// task — mirroring Go `startGUI`. Idempotent: a second call while the
/// server is running is a no-op. After serving starts, the desktop
/// window is launched unless `--gui-browser` was given (falling back to
/// the system browser, asynchronously, when unavailable), subject to
/// the open-browser configuration.
pub async fn start_gui() -> Result<()> {
    let mut server = SERVER.lock().await;
    if server.is_some() {
        return Ok(());
    }
    let address = effective_gui_address();
    validate_local_gui_address(&address)?;
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .with_context(|| format!("bind GUI address {address}"))?;
    let local_addr = listener.local_addr()?;

    *GUI_TOKEN.write() = generate_gui_token();
    let url = browser_url_for_listener(local_addr);
    *GUI_URL.write() = url.clone();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let graceful = axum::serve(listener, router()).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        if let Err(err) = graceful.await {
            tracing::error!("GUI server stopped unexpectedly: {err}");
        }
    });
    *server = Some(ServerHandle {
        shutdown: shutdown_tx,
        task,
    });

    tracing::info!("Dashboard available at {url}");
    // BUGFIX(review #16): release the SERVER mutex before launching the
    // desktop GUI, which blocks on ready_rx.recv(). Use spawn_blocking so
    // it does not freeze a Tokio worker.
    drop(server);
    let flags = cli_flags();
    // BUGFIX(review-2026-12): Go (old/gui.go:256-261) gates both the native
    // window and the browser fallback behind shouldOpenGUIBrowser(); with
    // auto-open disabled no UI is shown on startup.
    if !should_open_gui_browser() {
        return Ok(());
    }
    let desktop_launched = if flags.gui_browser {
        false
    } else {
        let desktop_url = url.clone();
        // BUGFIX: true means the native window is ready, so no browser fallback is needed.
        tokio::task::spawn_blocking(move || crate::gui_desktop::launch_desktop_gui(&desktop_url))
            .await
            .unwrap_or(false)
    };
    if !desktop_launched {
        if !flags.gui_browser {
            tracing::warn!("Native window unavailable; using the system browser");
        }
        tokio::spawn(async move {
            open_system_browser(&url);
        });
    }
    Ok(())
}

/// Gracefully stop the HTTP server (5s budget, then abort), after
/// shutting the desktop window down. Mirrors Go `shutdownGUI`; the
/// token/URL are retained like the Go globals.
pub async fn shutdown_gui() {
    crate::gui_desktop::shutdown_desktop_gui();
    // eframe persists the native window's UI preferences in `on_exit`.
    // The process may exit right after this function, so give the window
    // thread a bounded moment to finish instead of losing them.
    for _ in 0..40 {
        if !crate::gui_desktop::desktop_window_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let handle = {
        let mut server = SERVER.lock().await;
        server.take()
    };
    let Some(mut handle) = handle else {
        return;
    };
    let _ = handle.shutdown.send(());
    match tokio::time::timeout(GUI_SHUTDOWN_TIMEOUT, &mut handle.task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) if err.is_cancelled() => {}
        Ok(Err(err)) => {
            tracing::warn!("GUI shutdown error: {err}");
        }
        Err(_) => {
            handle.task.abort();
            tracing::warn!("GUI shutdown timed out; aborted");
        }
    }
}

// BUGFIX(final #1): regression test for constant-time token comparison.
#[test]
fn constant_time_eq_mirrors_go_behaviour() {
    // Test that constant_time_eq correctly identifies matching and differing tokens.
    let token = "test-token-12345";
    // Matching tokens should return true.
    assert!(constant_time_eq(token.as_bytes(), token.as_bytes()));
    // Different-length tokens should return false.
    assert!(!constant_time_eq(token.as_bytes(), "short".as_bytes()));
    assert!(!constant_time_eq("short".as_bytes(), token.as_bytes()));
    // Same content, different variables should return true.
    let other = token.to_string();
    assert!(constant_time_eq(token.as_bytes(), other.as_bytes()));
    // Different tokens should return false.
    assert!(!constant_time_eq(
        token.as_bytes(),
        "different-token".as_bytes()
    ));
}

// Ported from gui_test.go TestGuiAuthorized.
#[tokio::test]
async fn token_auth_fails_closed_and_page_embeds_token() {
    let _guard = gui_test_lock();
    // Fail closed before any token exists.
    *GUI_TOKEN.write() = String::new();
    let mut headers = HeaderMap::new();
    headers.insert(TOKEN_HEADER, HeaderValue::from_static("anything"));
    assert!(!gui_authorized(&headers));

    *GUI_TOKEN.write() = "test-token".to_string();
    headers.insert(TOKEN_HEADER, HeaderValue::from_static("test-token"));
    assert!(gui_authorized(&headers));
    headers.insert(TOKEN_HEADER, HeaderValue::from_static("wrong-token"));
    assert!(!gui_authorized(&headers));
    assert!(!gui_authorized(&HeaderMap::new()));

    let req = Request::builder()
        .uri("http://127.0.0.1:7744/")
        .body(Body::empty())
        .expect("request builds");
    let response = page_handler(req).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    let page = String::from_utf8_lossy(&bytes);
    assert!(page.contains("test-token"), "token embedded in page");
    assert!(page.contains("Discord Archive Console"));
    assert!(!page.contains("{{GUI_TOKEN}}"));
    assert!(!page.contains("{{GUI_LOGO}}"));
    assert!(page.contains("<svg"), "logo svg substituted");

    *GUI_TOKEN.write() = String::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_flags_parsing_mirrors_go() {
        let _guard = gui_test_lock();
        let flags = parse_runtime_args([
            "custom-settings",
            "--gui",
            "--gui-address=127.0.0.1:8899",
            "--no-gui-open",
            "--gui-auto-start",
            "--no-tray",
            "--start-minimized",
        ]);
        assert_eq!(flags.config_file_base, "custom-settings");
        assert!(flags.gui_enabled);
        assert_eq!(flags.gui_address, "127.0.0.1:8899");
        assert!(!flags.gui_open);
        assert!(flags.gui_open_was_set);
        assert!(flags.gui_auto_start);
        assert!(flags.no_tray);
        assert!(flags.start_minimized);

        // --config= form, then a bare positional must not override it.
        let flags = parse_runtime_args(["--config=other-settings", "ignored"]);
        assert_eq!(flags.config_file_base, "other-settings");

        // --no-gui always wins over automatic GUI startup.
        let flags = parse_runtime_args(["--no-gui"]);
        assert!(flags.gui_disabled);
        assert!(!should_start_gui());
    }

    #[test]
    fn local_address_validation_mirrors_go() {
        for address in [
            "0.0.0.0:7744",
            ":7744",
            "192.0.2.10:7744",
            "public.example:7744",
        ] {
            assert!(
                validate_local_gui_address(address).is_err(),
                "accepted non-local {address}"
            );
        }
        for address in [
            "127.0.0.1:0",
            "localhost:7744",
            "[::1]:7744",
            "127.0.0.2:7744",
        ] {
            assert!(
                validate_local_gui_address(address).is_ok(),
                "rejected local {address}"
            );
        }
        assert!(validate_local_gui_address("").is_err());
        assert!(validate_local_gui_address("127.0.0.1").is_err());
        assert!(validate_local_gui_address("127.0.0.1:notaport").is_err());
        assert!(validate_local_gui_address("127.0.0.1:65536").is_err());
    }

    #[test]
    fn host_check_mirrors_go() {
        // BUGFIX(final #2): regression test for DNS-rebinding / loopback guard.
        assert!(gui_request_host_allowed("127.0.0.1:7744"));
        assert!(gui_request_host_allowed("localhost:7744"));
        assert!(gui_request_host_allowed("LOCALHOST"));
        assert!(gui_request_host_allowed("[::1]:7744"));
        assert!(gui_request_host_allowed("::1"));
        assert!(!gui_request_host_allowed("attacker.example:7744"));
        assert!(!gui_request_host_allowed("192.0.2.10:7744"));
        assert!(!gui_request_host_allowed("0.0.0.0:7744"));
        assert!(!gui_request_host_allowed(""));
    }

    #[test]
    fn runtime_start_signalling() {
        let _guard = gui_test_lock();
        set_gui_startup_issue("  some issue  ");
        assert_eq!(get_gui_startup_issue(), "some issue");

        // Not waiting: refused, no signal.
        set_gui_runtime_state("running");
        assert!(!request_gui_runtime_start());

        set_gui_runtime_state("waiting");
        assert!(request_gui_runtime_start());
        assert_eq!(get_gui_runtime_state(), "starting");
        // Second request: no longer waiting.
        assert!(!request_gui_runtime_start());

        let mut receiver = take_runtime_start_receiver().expect("receiver present");
        assert!(receiver.try_recv().is_ok());
        set_gui_startup_issue("");
    }

    #[test]
    fn decode_json_limits_and_trailing_values() {
        let ok: Result<GuiHistoryRequest, String> = decode_json_limited(br#"{"channelId":"123"}"#);
        assert!(ok.is_ok());

        let trailing: Result<GuiHistoryRequest, String> =
            decode_json_limited(br#"{"channelId":"1"} {"channelId":"2"}"#);
        assert!(trailing.is_err());

        let unknown: Result<GuiHistoryRequest, String> =
            decode_json_limited(br#"{"channelId":"1","extra":true}"#);
        assert!(unknown.is_err());

        let mut oversized = br#"{"channelId":"123"}"#.to_vec();
        oversized.resize(GUI_REQUEST_BODY_LIMIT + 1, b' ');
        let err = decode_json_limited::<GuiHistoryRequest>(&oversized).expect_err("oversized");
        assert!(err.contains("body exceeds 16384 bytes"), "got: {err}");
    }

    // BUGFIX(config review): known POST fields match case-insensitively
    // (Go `encoding/json`); unknown fields are still rejected.
    #[test]
    fn decode_json_accepts_case_insensitive_known_fields() {
        let ok: Result<GuiHistoryRequest, String> = decode_json_limited(br#"{"CHANNELID":"123"}"#);
        assert_eq!(ok.expect("case-insensitive field").channel_id, "123");

        let mixed: Result<GuiHistoryRequest, String> =
            decode_json_limited(br#"{"ChannelId":"456"}"#);
        assert_eq!(mixed.expect("mixed-case field").channel_id, "456");

        let unknown: Result<GuiHistoryRequest, String> =
            decode_json_limited(br#"{"CHANNELID":"1","Extra":true}"#);
        assert!(unknown.is_err(), "unknown field must still be rejected");
    }

    #[tokio::test]
    async fn token_auth_fails_closed_and_page_embeds_token() {
        let _guard = gui_test_lock();
        // Fail closed before any token exists.
        *GUI_TOKEN.write() = String::new();
        let mut headers = HeaderMap::new();
        headers.insert(TOKEN_HEADER, HeaderValue::from_static("anything"));
        assert!(!gui_authorized(&headers));

        *GUI_TOKEN.write() = "test-token".to_string();
        headers.insert(TOKEN_HEADER, HeaderValue::from_static("test-token"));
        assert!(gui_authorized(&headers));
        headers.insert(TOKEN_HEADER, HeaderValue::from_static("wrong-token"));
        assert!(!gui_authorized(&headers));
        assert!(!gui_authorized(&HeaderMap::new()));

        let req = Request::builder()
            .uri("http://127.0.0.1:7744/")
            .body(Body::empty())
            .expect("request builds");
        let response = page_handler(req).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let page = String::from_utf8_lossy(&bytes);
        assert!(page.contains("test-token"), "token embedded in page");
        assert!(page.contains("Discord Archive Console"));
        assert!(!page.contains("{{GUI_TOKEN}}"));
        assert!(!page.contains("{{GUI_LOGO}}"));
        assert!(page.contains("<svg"), "logo svg substituted");

        *GUI_TOKEN.write() = String::new();
    }

    #[tokio::test]
    async fn status_ok_before_runtime_ready() {
        let _guard = gui_test_lock();
        clear_status_provider();
        crate::download_manager::set_download_manager(None);
        set_gui_runtime_state("initializing");
        let response = status_handler(Method::GET).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            body.contains(&format!(
                "\"version\":\"{}\"",
                crate::config::PROJECT_VERSION
            )),
            "got: {body}"
        );
        assert!(body.contains("\"queueStopped\":true"), "got: {body}");
        assert!(body.contains("\"username\":\"Starting\""), "got: {body}");
    }

    #[tokio::test]
    async fn status_uptime_uses_process_start_time() {
        let _guard = gui_test_lock();
        clear_status_provider();
        crate::download_manager::set_download_manager(None);
        // The process-wide start time is shared with `common` (Go's package
        // level `startTime`); set it once if this test runs first.
        let _ = crate::common::START_TIME.set(chrono::Local::now() - chrono::Duration::seconds(60));
        let response = status_handler(Method::GET).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).expect("status response is JSON");
        assert!(
            body["uptimeSeconds"].as_i64().unwrap_or(0) >= 60,
            "uptime did not start at process start: {body}"
        );
    }

    // BUGFIX(config review): `/api/status` takes the shared config-file
    // lock for its synchronous snapshot section, like Go's handler.
    #[test]
    fn status_response_waits_for_shared_config_file_lock() {
        use std::sync::mpsc;
        let _guard = gui_test_lock();
        clear_status_provider();
        let old_manager = crate::download_manager::current_download_manager();
        crate::download_manager::set_download_manager(None);

        let (tx, rx) = mpsc::channel::<StatusCode>();
        let lock_guard = crate::config::lock_config_file();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(status_response().status());
        });

        assert_eq!(
            rx.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "status completed while the shared config-file lock was held"
        );
        drop(lock_guard);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("status completes"),
            StatusCode::OK
        );
        worker.join().expect("status thread");
        crate::download_manager::set_download_manager(old_manager);
    }

    async fn raw_http_get(authority: &str, host: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect(authority),
        )
        .await
        .expect("connect within timeout")
        .expect("connect to GUI listener");
        let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response))
            .await
            .expect("read within timeout")
            .expect("read response");
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn start_test_gui() -> (CliFlags, String) {
        let saved_flags = CLI_FLAGS.read().clone();
        let saved_token = GUI_TOKEN.read().clone();
        let mut flags = CliFlags::default();
        flags.gui_address = "127.0.0.1:0".to_string();
        flags.gui_open = false;
        flags.gui_open_was_set = true;
        *CLI_FLAGS.write() = flags;
        start_gui().await.expect("GUI server starts on loopback");
        (saved_flags, saved_token)
    }

    async fn stop_test_gui(saved_flags: CliFlags, saved_token: String) {
        shutdown_gui().await;
        *CLI_FLAGS.write() = saved_flags;
        *GUI_TOKEN.write() = saved_token;
    }

    fn listener_authority() -> String {
        gui_url()
            .strip_prefix("http://")
            .expect("listener URL is http loopback")
            .to_string()
    }

    #[tokio::test]
    async fn gui_request_timeout_returns_408() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = Router::new()
            .route(
                "/slow",
                any(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    "done"
                }),
            )
            .layer(middleware::from_fn(request_timeout_middleware))
            .layer(Extension(RequestTimeout(Duration::from_millis(50))));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let authority = listener.local_addr().expect("listener address").to_string();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut stream = tokio::net::TcpStream::connect(&authority)
            .await
            .expect("connect to test listener");
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .expect("write request");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response))
            .await
            .expect("read within timeout")
            .expect("read response");
        server.abort();

        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 408"), "response: {response}");
    }

    #[tokio::test]
    async fn gui_starts_and_serves_locally() {
        let _guard = gui_test_lock();
        let (saved_flags, saved_token) = start_test_gui().await;
        let authority = listener_authority();
        let response = raw_http_get(&authority, &authority).await;
        stop_test_gui(saved_flags, saved_token).await;
        assert!(response.starts_with("HTTP/1.1 200"), "response: {response}");
        assert!(
            response.contains("Discord Archive Console"),
            "page title missing: {response}"
        );
    }

    #[tokio::test]
    async fn gui_page_security_headers_and_rebinding_rejection() {
        let _guard = gui_test_lock();
        let (saved_flags, saved_token) = start_test_gui().await;
        let authority = listener_authority();
        let token = GUI_TOKEN.read().clone();
        assert!(!token.is_empty(), "server mints a token at start");

        let ok = raw_http_get(&authority, &authority).await;
        let denied = raw_http_get(&authority, "attacker.example:7744").await;
        stop_test_gui(saved_flags, saved_token).await;

        assert!(ok.starts_with("HTTP/1.1 200"), "response: {ok}");
        assert!(ok.contains(&token), "GUI token embedded in the page");
        let lowered = ok.to_ascii_lowercase();
        assert!(
            lowered.contains("x-frame-options: deny"),
            "missing clickjacking protection: {ok}"
        );
        assert!(
            denied.starts_with("HTTP/1.1 403"),
            "rebinding Host must be rejected: {denied}"
        );
        assert!(
            !denied.contains(&token),
            "rebinding response must not leak the GUI token"
        );
    }

    #[test]
    fn no_gui_flag_overrides_automatic_gui() {
        let _guard = gui_test_lock();
        let saved_config = crate::config::get();
        let saved_flags = CLI_FLAGS.read().clone();

        let mut cfg = crate::config::Config::default();
        cfg.gui_enabled = true;
        crate::config::set(cfg);
        *CLI_FLAGS.write() = CliFlags::default();
        assert!(
            should_start_gui(),
            "GUI should start automatically by default"
        );

        parse_runtime_args(["--no-gui"]);
        assert!(
            !should_start_gui(),
            "--no-gui should disable automatic GUI startup"
        );

        crate::config::set((*saved_config).clone());
        *CLI_FLAGS.write() = saved_flags;
    }

    #[test]
    fn local_address_validation_rejects_invalid_ports() {
        for address in [
            "localhost:abc",
            "127.0.0.1:-1",
            "[::1]:65536",
            "localhost:+80",
        ] {
            assert!(
                validate_local_gui_address(address).is_err(),
                "accepted invalid GUI address {address:?}"
            );
        }
    }

    #[tokio::test]
    async fn gui_page_includes_interactive_controls() {
        let req = Request::builder()
            .uri("http://127.0.0.1:7744/")
            .body(Body::empty())
            .expect("request builds");
        let response = page_handler(req).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let page = String::from_utf8_lossy(&bytes);
        for marker in [
            r#"id="runtimeStartButton""#,
            "function startRuntime",
            "/api/runtime/start",
            r#"id="jobsSearch""#,
            r#"data-job-filter="active""#,
            r#"id="liveToggle""#,
            r#"id="copySnapshot""#,
            r#"id="languageSelect""#,
            r#"id="themeSelect""#,
            r#"id="settingsSave""#,
            r#"id="settingsNav""#,
            r#"id="settingsImport""#,
            r#"id="settingsExport""#,
            r#"id="settingsDiscard""#,
            r#"id="consoleOutput""#,
            r#"id="consoleFollow""#,
            r#"id="consoleCopy""#,
            r#"id="consoleClear""#,
            "function refreshConsole",
            r#"id="settingsModeNormal""#,
            r#"id="settingsModeAdvanced""#,
            "function setSettingsMode",
            "function consoleLineKind",
            "byId('liveToggle').addEventListener",
            "byId('copySnapshot').addEventListener",
            "byId('languageSelect').addEventListener",
            "byId('themeSelect').addEventListener",
            "Configuration center",
            "sourceSetupGuide",
            "function addServerGroup",
            "Server \u{2192} channel \u{2192} penyimpanan",
            "Otomatis: server/channel",
            "function automaticChannelSubfolders",
            "{{channelName}}",
            "byId('settingsImport').addEventListener",
            "byId('settingsExport').addEventListener",
            "byId('settingsDiscard').addEventListener",
        ] {
            assert!(
                page.contains(marker),
                "interactive GUI marker {marker:?} is missing"
            );
        }
    }

    #[test]
    fn gui_page_has_no_duplicate_element_ids() {
        let pattern = regex::Regex::new(r#"id="([^"]+)""#).expect("valid id pattern");
        let mut seen = std::collections::HashSet::new();
        for captures in pattern.captures_iter(GUI_HTML) {
            let id = captures[1].to_string();
            assert!(seen.insert(id.clone()), "duplicate GUI element id {id:?}");
        }
    }

    #[tokio::test]
    async fn gui_status_works_before_discord_ready() {
        let _guard = gui_test_lock();
        clear_status_provider();
        let old_manager = crate::download_manager::current_download_manager();
        crate::download_manager::set_download_manager(None);
        let old_state = get_gui_runtime_state();
        set_gui_runtime_state("waiting");

        let response = status_handler(Method::GET).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body = String::from_utf8_lossy(&bytes);

        set_gui_runtime_state(&old_state);
        crate::download_manager::set_download_manager(old_manager);
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("\"ready\":false"),
            "expected not-ready status: {body}"
        );
        assert!(
            body.contains("\"runtime\":{\"state\":\"waiting\"}"),
            "expected waiting runtime status: {body}"
        );
    }

    #[tokio::test]
    async fn gui_status_reports_startup_issue() {
        let _guard = gui_test_lock();
        let old_issue = get_gui_startup_issue();
        clear_status_provider();
        set_gui_startup_issue("settings file needs a Discord token");

        let response = status_handler(Method::GET).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body = String::from_utf8_lossy(&bytes).into_owned();

        set_gui_startup_issue(&old_issue);
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("\"startupIssue\":\"settings file needs a Discord token\""),
            "expected startup issue in status: {body}"
        );
    }

    #[tokio::test]
    async fn gui_status_reports_history_progress() {
        let _guard = gui_test_lock();
        clear_status_provider();
        set_status_provider(|| GuiStatusSnapshot {
            history_jobs: vec![HistoryJobSnapshot {
                channel_id: "123456789012345678".to_string(),
                status: HistoryJobStatus::Running,
                origin_user: "tester".to_string(),
                download_count: 7,
                download_size: 2048,
                added: Some(Utc::now()),
                updated: Some(Utc::now()),
                ..HistoryJobSnapshot::default()
            }],
            ..GuiStatusSnapshot::default()
        });

        let response = status_handler(Method::GET).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        clear_status_provider();

        assert_eq!(status, StatusCode::OK);
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("status is JSON");
        let jobs = value["history"]["jobs"]
            .as_array()
            .expect("history jobs array");
        assert_eq!(jobs.len(), 1, "status value: {value}");
        assert_eq!(
            jobs[0]["downloadCount"].as_i64(),
            Some(7),
            "status value: {value}"
        );
        assert_eq!(
            jobs[0]["downloadSize"].as_i64(),
            Some(2048),
            "status value: {value}"
        );
    }

    fn token_header(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            TOKEN_HEADER,
            HeaderValue::from_str(token).expect("token header value"),
        );
        headers
    }

    #[tokio::test]
    async fn gui_runtime_start_requires_token_and_signals_waiting_runtime() {
        let _guard = gui_test_lock();
        let directory = tempfile::tempdir().expect("temp dir");
        let saved_base = crate::config::config_file_state().base;
        crate::config::set_config_file_base(
            directory.path().join("settings").display().to_string(),
        );
        let settings_path = crate::config::config_file_path();
        let write_candidate = |token: &str| {
            let mut candidate = crate::config::Config::default();
            candidate.credentials.token = token.to_string();
            std::fs::write(
                &settings_path,
                serde_json::to_vec(&candidate).expect("encode candidate"),
            )
            .expect("write candidate settings");
        };
        write_candidate(crate::config::PLACEHOLDER_TOKEN);

        let old_token = GUI_TOKEN.read().clone();
        let old_state = get_gui_runtime_state();
        let old_issue = get_gui_startup_issue();
        *GUI_TOKEN.write() = "start-token".to_string();
        set_gui_runtime_state("waiting");
        let mut start_rx = take_runtime_start_receiver();
        if let Some(receiver) = start_rx.as_mut() {
            while receiver.try_recv().is_ok() {}
        }

        let unauthorized = start_runtime_handler(Method::POST, HeaderMap::new()).await;
        assert_eq!(unauthorized.status(), StatusCode::FORBIDDEN);

        let missing = start_runtime_handler(Method::POST, token_header("start-token")).await;
        assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(get_gui_runtime_state(), "waiting");

        write_candidate("valid-test-token");
        let accepted = start_runtime_handler(Method::POST, token_header("start-token")).await;
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
        assert_eq!(get_gui_runtime_state(), "starting");
        match start_rx.as_mut() {
            Some(receiver) => {
                assert!(
                    receiver.try_recv().is_ok(),
                    "runtime start signal was not delivered"
                );
            }
            None => {
                let mut fresh =
                    take_runtime_start_receiver().expect("fresh start receiver after recreate");
                assert!(
                    fresh.try_recv().is_ok(),
                    "runtime start signal was not delivered"
                );
            }
        }

        let duplicate = start_runtime_handler(Method::POST, token_header("start-token")).await;
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);

        *GUI_TOKEN.write() = old_token;
        set_gui_runtime_state(&old_state);
        set_gui_startup_issue(&old_issue);
        crate::config::set_config_file_base(saved_base);
    }

    fn cancel_history_request(token: Option<&str>, body: &str) -> Request {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/api/history/cancel")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header(TOKEN_HEADER, token);
        }
        builder
            .body(Body::from(body.to_string()))
            .expect("request builds")
    }

    #[tokio::test]
    async fn gui_cancel_waiting_history_job() {
        let _guard = gui_test_lock();
        clear_history_cancel_handler();
        let old_token = GUI_TOKEN.read().clone();
        *GUI_TOKEN.write() = "cancel-token".to_string();

        let store = std::sync::Arc::new(crate::history::HistoryJobStore::new());
        store.set(
            "123456789012345678".to_string(),
            crate::history::HistoryJob {
                status: crate::history::HistoryStatus::Waiting,
                ..crate::history::HistoryJob::default()
            },
        );
        let handler_store = std::sync::Arc::clone(&store);
        set_history_cancel_handler(move |channel_id: &str| {
            handler_store.request_cancel(channel_id)
        });

        // Without the GUI token the mutation is refused before it can act.
        let denied = cancel_history_handler(cancel_history_request(
            None,
            r#"{"channelId":"123456789012345678"}"#,
        ))
        .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            store.get("123456789012345678").expect("job present").status,
            crate::history::HistoryStatus::Waiting
        );

        let response = cancel_history_handler(cancel_history_request(
            Some("cancel-token"),
            r#"{"channelId":"123456789012345678"}"#,
        ))
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            store.get("123456789012345678").expect("job present").status,
            crate::history::HistoryStatus::AbortCompleted
        );

        clear_history_cancel_handler();
        *GUI_TOKEN.write() = old_token;
    }

    #[tokio::test]
    async fn gui_rejects_unauthorized_mutation() {
        // Ported from gui_test.go: TestGUIRejectsUnauthorizedMutation.
        let _guard = gui_test_lock();
        let old_token = GUI_TOKEN.read().clone();
        *GUI_TOKEN.write() = "required-token".to_string();

        let response =
            cancel_history_handler(cancel_history_request(None, r#"{"channelId":"1"}"#)).await;

        *GUI_TOKEN.write() = old_token;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn gui_cancel_before_history_store_exists() {
        let _guard = gui_test_lock();
        clear_history_cancel_handler();
        let old_token = GUI_TOKEN.read().clone();
        *GUI_TOKEN.write() = "test-token".to_string();

        let response = cancel_history_handler(cancel_history_request(
            Some("test-token"),
            r#"{"channelId":"123"}"#,
        ))
        .await;

        *GUI_TOKEN.write() = old_token;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "cancel before runtime initialization must answer 404"
        );
    }

    #[tokio::test]
    async fn gui_config_editor_roundtrip() {
        let _guard = gui_test_lock();
        let directory = tempfile::tempdir().expect("temp dir");
        let saved_base = crate::config::config_file_state().base;
        crate::config::set_config_file_base(
            directory.path().join("settings").display().to_string(),
        );
        let settings_path = crate::config::config_file_path();

        let mut stored = crate::config::Config::default();
        stored.credentials.token = "top-secret-token".to_string();
        stored.credentials.email = "private@example.com".to_string();
        std::fs::write(
            &settings_path,
            serde_json::to_vec_pretty(&stored).expect("encode stored config"),
        )
        .expect("write stored settings");

        let old_token = GUI_TOKEN.read().clone();
        let old_state = get_gui_runtime_state();
        let old_issue = get_gui_startup_issue();
        *GUI_TOKEN.write() = "settings-token".to_string();
        set_gui_runtime_state("waiting");

        let get_request = Request::builder()
            .method(Method::GET)
            .uri("/api/config")
            .header(TOKEN_HEADER, "settings-token")
            .body(Body::empty())
            .expect("GET request builds");
        let get_response = crate::gui_config::handle(get_request).await;
        assert_eq!(get_response.status(), StatusCode::OK);
        let get_bytes = to_bytes(get_response.into_body(), usize::MAX)
            .await
            .expect("GET body reads");
        let get_body = String::from_utf8_lossy(&get_bytes).into_owned();
        assert!(
            get_body.contains("\"overwriteCachePath\":\"\""),
            "GET body: {get_body}"
        );
        assert!(get_body.contains("\"all\":null"), "GET body: {get_body}");
        assert!(get_body.contains("\"prefix\":\"\""), "GET body: {get_body}");
        assert!(
            get_body.contains("\"content\":\"\""),
            "GET body: {get_body}"
        );
        assert!(
            !get_body.contains("top-secret-token"),
            "token leaked: {get_body}"
        );
        assert!(
            !get_body.contains("private@example.com"),
            "email leaked: {get_body}"
        );
        assert!(
            get_body.contains("\"credentials.token\":true"),
            "GET body: {get_body}"
        );
        assert!(
            get_body.contains("\"credentials.email\":true"),
            "GET body: {get_body}"
        );

        let mut candidate = crate::config::Config::default();
        candidate.command_prefix = "archive ".to_string();
        candidate.credentials.token = String::new();
        candidate.credentials.email = String::new();
        let payload = serde_json::json!({ "config": candidate }).to_string();
        let post_request = Request::builder()
            .method(Method::POST)
            .uri("/api/config")
            .header("content-type", "application/json")
            .header(TOKEN_HEADER, "settings-token")
            .body(Body::from(payload))
            .expect("POST request builds");
        let post_response = crate::gui_config::handle(post_request).await;
        assert_eq!(post_response.status(), StatusCode::OK);
        let post_bytes = to_bytes(post_response.into_body(), usize::MAX)
            .await
            .expect("POST body reads");
        let post_body = String::from_utf8_lossy(&post_bytes).into_owned();
        assert!(
            post_body.contains("\"startAppliesRuntime\":true"),
            "POST body: {post_body}"
        );
        assert!(
            get_gui_startup_issue().contains("Start loads runtime settings"),
            "startup issue: {:?}",
            get_gui_startup_issue()
        );

        let backup = std::path::PathBuf::from(format!("{}.bak", settings_path.display()));
        assert!(
            backup.exists(),
            "settings backup was not created at {}",
            backup.display()
        );
        let saved_bytes = std::fs::read(&settings_path).expect("saved settings read back");
        let saved: crate::config::Config =
            serde_json::from_slice(&saved_bytes).expect("saved settings decode");
        assert_eq!(saved.command_prefix, "archive ");
        assert_eq!(saved.credentials.token, "top-secret-token");
        assert_eq!(saved.credentials.email, "private@example.com");

        *GUI_TOKEN.write() = old_token;
        set_gui_runtime_state(&old_state);
        set_gui_startup_issue(&old_issue);
        crate::config::set_config_file_base(saved_base);
    }
}
