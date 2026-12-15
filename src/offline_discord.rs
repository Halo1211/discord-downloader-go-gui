//! Test-only offline Discord fixture.
//!
//! The fixture installs a serenity [`Http`] client whose API traffic is sent
//! to a loopback axum server instead of Discord. Production code never sets
//! the proxy, so the real network policy is untouched; only the injected
//! adapter in tests is redirected. Synthetic messages, channels, guilds and
//! local media are served from temporary state, which keeps the tests free of
//! credentials and external connections.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use axum::Router;
use axum::extract::{Path as AxumPath, Query};
use axum::http::{StatusCode, Uri, header::CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use parking_lot::Mutex;
use serde_json::{Value, json};
use serenity::cache::Cache;
use serenity::http::HttpBuilder;
use serenity::model::channel::{ChannelType, GuildChannel, Message};
use serenity::model::event::GuildCreateEvent;
use serenity::model::guild::{Guild, Member};
use serenity::model::id::{ChannelId, GuildId, UserId};
use serenity::model::user::User;
use tempfile::TempDir;
use tokio::sync::Semaphore;

use crate::config::{self, Config};
use crate::database;

/// One `GET /channels/{id}/messages` call, recorded so tests can assert the
/// pagination cursor actually used on resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MessageRequest {
    pub channel_id: u64,
    pub before: Option<u64>,
    pub limit: u8,
}

#[derive(Clone)]
struct MediaFixture {
    status: Arc<AtomicU16>,
    body: Arc<Vec<u8>>,
    content_type: Arc<str>,
    gate: Option<MediaGate>,
}

/// Blocks the first media request until the test releases it, so a
/// cancellation can be requested at a controlled point in a history page.
#[derive(Clone)]
pub(crate) struct MediaGate {
    active: Arc<AtomicBool>,
    arrived: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl MediaGate {
    /// Waits until the gated media request has reached the server.
    pub(crate) async fn wait_until_requested(&self) {
        self.arrived
            .acquire()
            .await
            .expect("media gate arrival permit")
            .forget();
    }

    /// Lets the gated request continue.
    pub(crate) fn release(&self) {
        self.release.add_permits(1);
    }
}

#[derive(Default)]
struct FakeState {
    channels: HashMap<u64, Value>,
    guilds: HashMap<u64, Value>,
    members: HashMap<(u64, u64), Value>,
    /// Messages per channel, newest first, exactly as Discord paginates.
    messages: HashMap<u64, Vec<Value>>,
    media: HashMap<String, MediaFixture>,
    message_requests: Vec<MessageRequest>,
}

/// Aborts the fixture's axum server when the last handle is dropped.
struct ServerTask(tokio::task::JoinHandle<()>);

impl Drop for ServerTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Loopback Discord API and media server used by the offline tests.
#[derive(Clone)]
pub(crate) struct OfflineDiscord {
    pub(crate) base_url: String,
    state: Arc<Mutex<FakeState>>,
    _server: Arc<ServerTask>,
}

impl OfflineDiscord {
    pub(crate) async fn start() -> Self {
        let state: Arc<Mutex<FakeState>> = Arc::new(Mutex::new(FakeState::default()));

        let messages_route = {
            let state = Arc::clone(&state);
            move |AxumPath(channel): AxumPath<u64>, query: Query<HashMap<String, String>>| {
                let state = Arc::clone(&state);
                async move { serve_messages(state, channel, query.0).await }
            }
        };
        let channel_route = {
            let state = Arc::clone(&state);
            move |AxumPath(channel): AxumPath<u64>| {
                let state = Arc::clone(&state);
                async move { serve_channel(state, channel).await }
            }
        };
        let guild_route = {
            let state = Arc::clone(&state);
            move |AxumPath(guild): AxumPath<u64>| {
                let state = Arc::clone(&state);
                async move { serve_guild(state, guild).await }
            }
        };
        let member_route = {
            let state = Arc::clone(&state);
            move |AxumPath((guild, user)): AxumPath<(u64, u64)>| {
                let state = Arc::clone(&state);
                async move { serve_member(state, guild, user).await }
            }
        };
        let media_fallback = {
            let state = Arc::clone(&state);
            move |uri: Uri| {
                let state = Arc::clone(&state);
                async move { serve_media(state, uri.path().to_string()).await }
            }
        };

        let app = Router::new()
            .route("/api/v10/channels/{channel}/messages", get(messages_route))
            .route("/api/v10/channels/{channel}", get(channel_route))
            .route("/api/v10/guilds/{guild}", get(guild_route))
            .route("/api/v10/guilds/{guild}/members/{user}", get(member_route))
            .route(
                "/api/v10/guilds/{guild}/threads/active",
                get(active_threads),
            )
            .route(
                "/api/v10/channels/{channel}/threads/archived/{kind}",
                get(archived_threads),
            )
            .route(
                "/api/v10/channels/{channel}/users/@me/threads/archived/private",
                get(archived_threads),
            )
            .fallback(media_fallback);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind offline Discord fixture");
        let address = listener.local_addr().expect("offline Discord address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            base_url: format!("http://{address}"),
            state,
            _server: Arc::new(ServerTask(server)),
        }
    }

    /// Installs the fixture as the process-wide Discord session.
    pub(crate) fn install_session(&self) {
        let http = Arc::new(
            HttpBuilder::new("Bot offline-discord-fixture")
                .proxy(self.base_url.clone())
                .ratelimiter_disabled(true)
                .build(),
        );

        let mut guild = Guild::default();
        guild.id = GuildId::new(1);
        guild.name = "Offline Guild".to_string();
        // The fixture bot owns the guild so permission checks succeed from
        // cache alone, without a member REST request.
        guild.owner_id = UserId::new(300);

        let mut channel = GuildChannel::default();
        channel.id = ChannelId::new(2000);
        channel.guild_id = GuildId::new(1);
        channel.name = "offline-channel".to_string();
        channel.kind = ChannelType::Text;
        guild.channels.insert(channel.id, channel);

        let mut member = Member::default();
        member.user = crate::common::test_support::test_user("300");
        guild.members.insert(UserId::new(300), member);

        let cache = Cache::new();
        // GuildCreateEvent is non-exhaustive and #[serde(transparent)] over
        // Guild, so build it by deserializing the guild value directly
        // instead of a struct literal or a {"guild": ...} wrapper.
        let guild_value = serde_json::to_value(&guild).expect("offline guild fixture serializes");
        let mut event: GuildCreateEvent =
            serde_json::from_value(guild_value).expect("offline guild-create fixture deserializes");
        cache.update(&mut event);
        crate::discord::install_test_session(http, Arc::new(cache));
    }

    /// Replaces the channel message pages. Messages must be newest first.
    pub(crate) fn set_messages(&self, channel_id: u64, messages: Vec<Value>) {
        self.state.lock().messages.insert(channel_id, messages);
    }

    pub(crate) fn add_channel(&self, channel_id: u64, channel: Value) {
        self.state.lock().channels.insert(channel_id, channel);
    }

    pub(crate) fn add_guild(&self, guild_id: u64, guild: Value) {
        self.state.lock().guilds.insert(guild_id, guild);
    }

    pub(crate) fn add_member(&self, guild_id: u64, user_id: u64, member: Value) {
        self.state
            .lock()
            .members
            .insert((guild_id, user_id), member);
    }

    pub(crate) fn add_media(&self, path: &str, status: u16, body: Vec<u8>) {
        self.state.lock().media.insert(
            path.to_string(),
            MediaFixture {
                status: Arc::new(AtomicU16::new(status)),
                body: Arc::new(body),
                content_type: Arc::from("application/octet-stream"),
                gate: None,
            },
        );
    }

    pub(crate) fn set_media_status(&self, path: &str, status: u16) {
        if let Some(media) = self.state.lock().media.get(path) {
            media.status.store(status, Ordering::SeqCst);
        }
    }

    /// Gates the first request for `path` until [`MediaGate::release`] runs.
    pub(crate) fn gate_media(&self, path: &str) -> MediaGate {
        let mut state = self.state.lock();
        let media = state
            .media
            .get_mut(path)
            .unwrap_or_else(|| panic!("media fixture {path} must exist before gating"));
        let gate = MediaGate {
            active: Arc::new(AtomicBool::new(true)),
            arrived: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
        };
        media.gate = Some(gate.clone());
        gate
    }

    pub(crate) fn message_requests(&self) -> Vec<MessageRequest> {
        self.state.lock().message_requests.clone()
    }
}

async fn serve_messages(
    state: Arc<Mutex<FakeState>>,
    channel: u64,
    query: HashMap<String, String>,
) -> Response {
    let before = query.get("before").and_then(|value| value.parse().ok());
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 100);
    let mut guard = state.lock();
    guard.message_requests.push(MessageRequest {
        channel_id: channel,
        before,
        limit: limit as u8,
    });
    let messages = guard.messages.get(&channel).cloned().unwrap_or_default();
    let page: Vec<Value> = messages
        .into_iter()
        .filter(|message| {
            let id = message
                .get("id")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            before.is_none_or(|cursor| id < cursor)
        })
        .take(limit)
        .collect();
    axum::Json(page).into_response()
}

async fn serve_channel(state: Arc<Mutex<FakeState>>, channel: u64) -> Response {
    match state.lock().channels.get(&channel).cloned() {
        Some(value) => axum::Json(value).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_guild(state: Arc<Mutex<FakeState>>, guild: u64) -> Response {
    match state.lock().guilds.get(&guild).cloned() {
        Some(value) => axum::Json(value).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_member(state: Arc<Mutex<FakeState>>, guild: u64, user: u64) -> Response {
    match state.lock().members.get(&(guild, user)).cloned() {
        Some(value) => axum::Json(value).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn active_threads() -> axum::Json<Value> {
    axum::Json(json!({ "threads": [], "members": [] }))
}

async fn archived_threads() -> axum::Json<Value> {
    axum::Json(json!({ "threads": [], "has_more": false }))
}

async fn serve_media(state: Arc<Mutex<FakeState>>, path: String) -> Response {
    let fixture = state.lock().media.get(&path).cloned();
    let Some(fixture) = fixture else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(gate) = &fixture.gate {
        if gate.active.swap(false, Ordering::SeqCst) {
            gate.arrived.add_permits(1);
            let _ = gate.release.acquire().await;
        }
    }
    let status =
        StatusCode::from_u16(fixture.status.load(Ordering::SeqCst)).unwrap_or(StatusCode::OK);
    let body = (*fixture.body).clone();
    (
        status,
        [(CONTENT_TYPE, fixture.content_type.to_string())],
        body,
    )
        .into_response()
}

/// Temporary configuration, database and Discord session for one offline
/// test. Dropping it restores every global it touched.
pub(crate) struct OfflineEnv {
    pub(crate) root: TempDir,
    pub(crate) discord: OfflineDiscord,
    previous_config: Arc<Config>,
    previous_user: Option<User>,
    previous_allow_private_hosts: bool,
}

impl OfflineEnv {
    pub(crate) async fn start(configure: impl FnOnce(&mut Config, &Path)) -> Self {
        let root = tempfile::tempdir().expect("offline test root");
        let previous_config = config::get();
        let previous_user = crate::discord::current_discord_user();

        let mut candidate = Config::default();
        candidate.overwrite_database_path =
            root.path().join("database").to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = root
            .path()
            .join("database-backups")
            .to_string_lossy()
            .into_owned();
        candidate.overwrite_history_path =
            root.path().join("history").to_string_lossy().into_owned();
        candidate.gui_enabled = true;
        candidate.message_output = false;
        candidate.download_retry_max = 1;
        candidate.subfolders = Vec::new();
        candidate.filename_format = "{{file}}".to_string();
        candidate.history_request_delay = 0;
        configure(&mut candidate, root.path());

        config::set(candidate);
        config::apply_configuration_paths(&config::get());
        database::open_database().expect("offline test database");
        let previous_allow_private_hosts = crate::downloads::allow_private_test_hosts();
        crate::downloads::set_allow_private_test_hosts(true);
        crate::discord::set_discord_user_for_test(Some(crate::common::test_support::test_user(
            "300",
        )));

        let discord = OfflineDiscord::start().await;
        discord.install_session();

        Self {
            root,
            discord,
            previous_config,
            previous_user,
            previous_allow_private_hosts,
        }
    }

    pub(crate) fn downloads_dir(&self) -> PathBuf {
        self.root.path().join("downloads")
    }
}

impl Drop for OfflineEnv {
    fn drop(&mut self) {
        crate::downloads::set_allow_private_test_hosts(self.previous_allow_private_hosts);
        crate::discord::clear_test_session();
        crate::discord::set_discord_user_for_test(self.previous_user.clone());
        database::close_database();
        config::set((*self.previous_config).clone());
        config::apply_configuration_paths(self.previous_config.as_ref());
    }
}

/// Builds the JSON Discord would send for one message.
pub(crate) fn message_json(
    id: u64,
    channel_id: u64,
    content: &str,
    attachments: &[(&str, &str, usize)],
) -> Value {
    let attachments: Vec<Value> = attachments
        .iter()
        .enumerate()
        .map(|(index, (filename, url, size))| {
            json!({
                "id": (id + index as u64).to_string(),
                "filename": filename,
                "proxy_url": url,
                "size": size,
                "url": url,
            })
        })
        .collect();
    json!({
        "id": id.to_string(),
        "channel_id": channel_id.to_string(),
        "guild_id": "1",
        // Keep the fixture author distinct from the logged-in bot (300).
        "author": { "id": "301", "username": "tester", "bot": false },
        "content": content,
        "timestamp": "2024-01-01T00:00:00+00:00",
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": attachments,
        "embeds": [],
        "pinned": false,
        "type": 0
    })
}

/// Deserializes a fixture message exactly like a gateway payload.
pub(crate) fn message_from_json(value: &Value) -> Message {
    serde_json::from_value(value.clone()).expect("offline Discord message fixture deserializes")
}

/// A tiny valid PNG for download fixtures.
pub(crate) fn png_bytes() -> Vec<u8> {
    let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        2,
        image::Rgba([255, 0, 0, 255]),
    ));
    let mut cursor = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode PNG fixture");
    cursor.into_inner()
}
