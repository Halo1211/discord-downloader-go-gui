#![allow(dead_code)]
// Tests intentionally hold a serialisation lock across awaits and build
// fixtures as `T::default()` followed by field assignments; both patterns
// are test-only, so the corresponding lints are allowed under cfg(test).
// Production code is still linted (and gated in CI) without these allows.
#![cfg_attr(
    test,
    allow(clippy::await_holding_lock, clippy::field_reassign_with_default)
)]
#![recursion_limit = "256"]
#![cfg_attr(windows, windows_subsystem = "windows")]
//! Port of the Go `main.go`: process startup, the GUI/runtime handshake, the
//! downloader runtime and the shutdown sequence.
//!
//! The flow mirrors the Go original:
//! * runtime flags are parsed first (they select the settings file base),
//! * logging is initialized into [`crate::gui_logs`],
//! * the configuration is loaded and its runtime credentials validated,
//! * the dashboard is started when enabled, and the runtime waits for its
//!   Start button unless auto-start is configured or the GUI is disabled,
//! * the database and download workers are brought up, the URL regexes are
//!   compiled and Discord is connected through [`crate::discord`],
//! * Ctrl+C (or an exit request from the desktop window) drives the same
//!   graceful shutdown as the Go signal loop.
//!
//! BUGFIX(review #13): the runtime startup sequence now initializes uptime
//! at process start (via `common::START_TIME`) rather than on first/api/status
//! call, matching Go's signal loop initialization pattern.

mod commands;
mod common;
mod config;
mod database;
mod discord;
mod download_manager;
mod downloads;
mod duplo_preview;
mod gui;
mod gui_config;
mod gui_desktop;
mod gui_logs;
mod gui_native;
mod handlers;
mod history;
#[cfg(test)]
mod offline_discord;
mod parse;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use tokio::sync::{mpsc, watch};

use history::HistoryStatus;

/// One-shot shutdown broadcast shared by the Ctrl+C listener, the desktop
/// window exit handler and the main runtime wait (Go's `loop` channel).
static SHUTDOWN_TX: OnceLock<watch::Sender<bool>> = OnceLock::new();
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set once automatic history was started (Go `autoHistoryInitiated`).
static AUTO_HISTORY_INITIATED: AtomicBool = AtomicBool::new(false);

/// Bounded total wait for the startup/background tasks at shutdown
/// (Go's `runtimeBackgroundWG.Wait()` had no bound; a stuck emoji download
/// must not hang exit, so timed-out tasks are aborted instead).
const STARTUP_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

fn auto_history_initiated() -> bool {
    AUTO_HISTORY_INITIATED.load(Ordering::SeqCst)
}

fn set_auto_history_initiated(value: bool) {
    AUTO_HISTORY_INITIATED.store(value, Ordering::SeqCst);
}

fn shutdown_sender() -> &'static watch::Sender<bool> {
    SHUTDOWN_TX.get_or_init(|| watch::channel(false).0)
}

/// Ask the runtime to stop. Safe to call from any thread and any number of
/// times; only the first request is broadcast.
pub(crate) fn request_shutdown() {
    if !SHUTDOWN_REQUESTED.swap(true, Ordering::SeqCst) {
        shutdown_sender().send_replace(true);
    }
}

pub(crate) fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

/// Wait until shutdown was requested (immediately when it already was).
async fn wait_for_shutdown(receiver: &mut watch::Receiver<bool>) {
    let _ = receiver.wait_for(|requested| *requested).await;
}

/// The Windows GUI subsystem means the exe has no console window of its
/// own (no extra CMD next to the GUI). When it is launched from a
/// terminal, attach to that terminal so CLI output still works; when it
/// is launched from Explorer there is simply no console. In CLI-only mode
/// (`--no-gui`) a missing console is allocated instead, so a double-clicked
/// headless run remains visible.
#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn AllocConsole() -> i32;
    }
    let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0;
    if !attached && std::env::args().any(|arg| arg == "--no-gui") {
        let _ = unsafe { AllocConsole() };
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console();
    // Go sets startTime in init(), before configuration loading (old/main.go:267).
    let _ = crate::common::START_TIME.set(Local::now());

    if let Some(args) = duplo_preview::parse_preview_args(std::env::args_os().skip(1))? {
        return duplo_preview::run(args);
    }

    // Must run before anything reads the configuration: the positional /
    // --config argument selects which settings file is loaded. `args_os` +
    // lossy keeps non-Unicode argv from panicking.
    let flags = gui::parse_runtime_args(
        std::env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned()),
    );
    config::set_config_file_base(flags.config_file_base);

    init_logging();
    common::log_line(&common::lg(
        "Main",
        "",
        common::hi_green,
        format!(
            "Welcome to {} v{}",
            config::PROJECT_NAME,
            config::PROJECT_VERSION
        ),
    ));

    // Mirrors the Go init(): Discord API setup and the history job store
    // exist before any configuration or gateway work.
    discord::configure_discord_api();
    history::init_history_jobs();

    let config_error = match config::load_config() {
        Ok(()) => match config::validate_runtime_credentials(&config::get()) {
            Ok(()) => None,
            Err(err) => Some(format!("{err:#}")),
        },
        Err(err) => Some(format!("{err:#}")),
    };
    if let Some(err) = config_error.as_deref() {
        gui::set_gui_startup_issue(err);
    }

    // Go applies GOMAXPROCS(config.ProcessLimit) once the settings are known;
    // the Rust equivalent is the Tokio worker count. Unlike GOMAXPROCS, Tokio
    // spawns one OS thread per worker, so cap the count at the parallelism the
    // machine actually offers (the configured value still drives history
    // workers elsewhere).
    let worker_threads = (config::get().process_limit.max(1) as usize).min(
        std::thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(1),
    );
    let mut runtime_builder = tokio::runtime::Builder::new_multi_thread();
    runtime_builder.enable_all();
    runtime_builder.worker_threads(worker_threads);
    let runtime = runtime_builder.build()?;
    runtime.block_on(run(config_error))?;
    Ok(())
}

/// Install the process-wide tracing subscriber so events from the ported
/// modules land in the dashboard console (and on the terminal).
fn init_logging() {
    gui_logs::init_gui_log_capture();
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let writer = std::io::stdout.and(gui_logs::writer_factory);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_target(false)
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Wire the runtime-owned state into the GUI seams documented by
/// [`crate::gui`]: the `/api/status` snapshot and history cancellation.
fn install_gui_bindings() {
    gui::set_status_provider(|| {
        let cfg = config::get();
        let telemetry = discord::runtime_telemetry_snapshot();
        let history_jobs = match history::get_history_jobs_store() {
            Some(store) => store
                .snapshot()
                .into_iter()
                .map(|pair| {
                    let history::HistoryJobPair { key, value } = pair;
                    gui::HistoryJobSnapshot {
                        channel_id: key,
                        status: gui_history_status(value.status),
                        origin_user: value.origin_user,
                        target_before: value.target_before,
                        target_since: value.target_since,
                        download_count: value.download_count,
                        download_size: value.download_size,
                        added: Some(DateTime::<Utc>::from(value.added)),
                        updated: Some(DateTime::<Utc>::from(value.updated)),
                    }
                })
                .collect(),
            None => Vec::new(),
        };
        gui::GuiStatusSnapshot {
            bot_ready: discord::bot_ready(),
            guild_count: discord::discord_guild_count(),
            username: discord::current_discord_user().map(|user| user.name),
            last_download: telemetry.last_download,
            last_message: telemetry.last_message,
            history_jobs,
            bound_channels: cfg.bound_channels_count() as i64,
            bound_categories: cfg.bound_categories_count() as i64,
            bound_servers: cfg.bound_servers_count() as i64,
            bound_users: cfg.bound_users_count() as i64,
            config_file: Some(config::config_file_path().display().to_string()),
        }
    });

    gui::set_history_cancel_handler(|channel_id| match history::get_history_jobs_store() {
        Some(store) => store.request_cancel(channel_id),
        None => (false, false),
    });
}

fn gui_history_status(status: HistoryStatus) -> gui::HistoryJobStatus {
    match status {
        HistoryStatus::Waiting => gui::HistoryJobStatus::Waiting,
        HistoryStatus::Running => gui::HistoryJobStatus::Running,
        HistoryStatus::AbortRequested => gui::HistoryJobStatus::AbortRequested,
        HistoryStatus::AbortCompleted => gui::HistoryJobStatus::AbortCompleted,
        HistoryStatus::ErrorReadMessageHistoryPerms => {
            gui::HistoryJobStatus::ErrorReadMessageHistoryPerms
        }
        HistoryStatus::ErrorRequesting => gui::HistoryJobStatus::ErrorRequesting,
        HistoryStatus::ErrorDownloading => gui::HistoryJobStatus::ErrorDownloading,
        HistoryStatus::CompletedNoMoreMessages => gui::HistoryJobStatus::CompletedNoMoreMessages,
        HistoryStatus::CompletedToBeforeFilter => gui::HistoryJobStatus::CompletedToBeforeFilter,
        HistoryStatus::CompletedToSinceFilter => gui::HistoryJobStatus::CompletedToSinceFilter,
    }
}

/// The asynchronous half of `main.go`, running inside the Tokio runtime.
async fn run(config_error: Option<String>) -> Result<()> {
    let mut shutdown = shutdown_sender().subscribe();
    spawn_shutdown_listener();
    install_gui_bindings();
    gui_desktop::set_desktop_exit_handler(request_shutdown);

    if gui::should_start_gui()
        && let Err(err) = gui::start_gui().await {
            common::log_line(&common::lg(
                "GUI",
                "Startup",
                common::hi_red,
                format!("Unable to start GUI: {err:#}"),
            ));
        }
    if config_error.is_some() && gui::gui_server_running().await {
        common::log_line(&common::lg(
            "GUI",
            "Setup",
            common::hi_yellow,
            format!(
                "Dashboard is staying open for setup: {}",
                config_error.as_deref().unwrap_or_default()
            ),
        ));
    }

    if !wait_for_runtime_start(config_error.as_deref(), &mut shutdown).await {
        let had_gui = gui::gui_server_running().await;
        gui::shutdown_gui().await;
        if had_gui || shutdown_requested() {
            return Ok(());
        }
        common::proper_exit().await;
    }

    // CRITICAL INIT: the downloader must never run without its database.
    if let Err(err) = database::open_database() {
        common::log_line(&common::lg(
            "Database",
            "Startup",
            common::hi_red,
            format!(
                "Download database is unavailable; refusing to start an unsafe downloader session: {err:#}"
            ),
        ));
        common::proper_exit().await;
    }
    if !database::database_ready() {
        common::log_line(&common::lg(
            "Database",
            "Startup",
            common::hi_red,
            "Download database is unavailable; refusing to start an unsafe downloader session",
        ));
        common::proper_exit().await;
    }

    let startup_config = config::get();
    if let Err(err) = download_manager::start_download_manager(
        startup_config.download_workers.max(1) as usize,
        startup_config.download_queue_size.max(1) as usize,
    ) {
        common::log_line(&common::lg(
            "Downloads",
            "Startup",
            common::hi_red,
            format!("Unable to start the download manager: {err:#}"),
        ));
        common::proper_exit().await;
    }
    drop(startup_config);

    if config::get().github_update_checking {
        log_update_status().await;
    }

    // Gateway messages can arrive during login, so their URL parsers must be
    // ready before the Discord connection is opened.
    if let Err(err) = common::compile_regex() {
        common::log_line(&common::lg(
            "Regex",
            "",
            common::hi_red,
            format!("Error initializing:\t{err}"),
        ));
        common::proper_exit().await;
    }

    if !connect_discord(&mut shutdown).await {
        if shutdown_requested() {
            run_shutdown(None, Vec::new()).await;
            return Ok(());
        }
        common::proper_exit().await;
    }

    // BUGFIX(review #3): start the history manager loop so queued history
    // jobs are actually claimed and executed.
    let history_manager = tokio::spawn(history::run_history_manager(shutdown.clone()));
    // BUGFIX: `auto_history_exit` was never read, so the Go manager-loop
    // auto-exit (old/main.go: "Exiting due to auto history completion...")
    // never fired. The watcher polls the same predicate from this module
    // because the history manager itself lives in `history.rs`.
    let auto_history_exit_watcher = spawn_auto_history_exit_watcher(shutdown.clone());

    gui::set_gui_runtime_state("running");

    // BUGFIX(review #13): start the background loops Go runs after the bot
    // becomes functional (presence refresh, connection check with reconnect,
    // debug checkup) and queue the configured auto-history jobs.
    let background_loops = spawn_runtime_background_loops(shutdown.clone());
    queue_auto_history_jobs();
    // Constants cache and the 5s-delayed emoji/sticker archiving (Go's
    // `[Loops] Cache Constants` and `Download Emojis & Stickers` blocks).
    // BUGFIX: keep the handles and await them in `run_shutdown` (Go tracks
    // both in `runtimeBackgroundWG`); dropping them left the tasks detached
    // to race the database/GUI shutdown.
    let constants_task = tokio::spawn(async {
        discord::write_constants_cache();
    });
    let mut emoji_shutdown = shutdown.clone();
    let emoji_task = tokio::spawn(async move {
        tokio::select! {
            _ = wait_for_shutdown(&mut emoji_shutdown) => return,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
        discord::sync_discord_emojis_and_stickers().await;
    });

    common::log_line(&common::lg(
        "Version",
        "",
        common::magenta,
        version_string(),
    ));
    common::log_line(&common::lg(
        "Info",
        "",
        common::hi_cyan,
        "** NEED HELP? discord-downloader-go Discord Server: https://discord.gg/6Z6FJZVaDV **",
    ));

    let guild_count = discord::discord_guild_count();
    common::log_line(&common::lg(
        "Main",
        "",
        common::hi_green,
        format!(
            "{} v{} is online with access to {} server{}",
            config::PROJECT_LABEL,
            config::PROJECT_VERSION,
            guild_count,
            common::plural_s(guild_count.max(0) as usize)
        ),
    ));
    common::log_line(&common::lg("Main", "", common::red, "CTRL+C to exit..."));

    tokio::spawn(async {
        discord::send_status_message(discord::SendStatusType::Startup).await;
    });

    if let Err(err) = config::start_settings_watcher() {
        common::log_line(&common::lg(
            "Settings",
            "Watcher",
            common::hi_red,
            format!("Error starting the settings watcher:\t{err:#}"),
        ));
    }

    if config::get().backup_database_on_start {
        // BUGFIX(final #2): run the blocking checkpoint/walk/ZIP backup off the
        // async runtime thread.
        if let Err(err) = database::backup_database_async().await {
            common::log_line(&common::lg(
                "Database",
                "Backup",
                common::hi_red,
                format!("Error backing up database:\t{err:#}"),
            ));
        }
    }

    // The dashboard, the desktop window and Ctrl+C all funnel into the same
    // shutdown broadcast; block until one of them asks to stop.
    wait_for_shutdown(&mut shutdown).await;
    run_shutdown(
        Some(history_manager),
        // Startup tasks first so a hanging background reconnect cannot
        // starve their share of the shared shutdown deadline.
        vec![
            constants_task,
            emoji_task,
            background_loops,
            auto_history_exit_watcher,
        ],
    )
    .await;
    Ok(())
}

/// Listen for Ctrl+C (and, on Unix, SIGTERM/SIGQUIT) and turn it into a
/// shutdown request (Go's `signal.Notify(loop, ...)` + `<-loop`).
fn spawn_shutdown_listener() {
    tokio::spawn(async {
        wait_for_shutdown_signal().await;
        request_shutdown();
    });
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigquit = signal(SignalKind::quit()).ok();
        tokio::select! {
            result = tokio::signal::ctrl_c() => log_signal_error(result),
            _ = async {
                match sigterm.as_mut() {
                    Some(stream) => { stream.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match sigquit.as_mut() {
                    Some(stream) => { stream.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        log_signal_error(tokio::signal::ctrl_c().await);
    }
}

fn log_signal_error(result: std::io::Result<()>) {
    if let Err(err) = result {
        common::log_line(&common::lg(
            "Main",
            "",
            common::hi_red,
            format!("Unable to listen for shutdown signals: {err}"),
        ));
    }
}

/// Keep the control surface available without opening the database or
/// connecting to Discord until the dashboard asks to start. Mirrors Go
/// `waitForRuntimeStart`, including the settings reload on a manual start.
async fn wait_for_runtime_start(
    config_error: Option<&str>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    if !gui::gui_server_running().await {
        gui::set_gui_runtime_state("starting");
        return config_error.is_none();
    }
    if config_error.is_none() && gui::should_auto_start_gui_runtime() {
        gui::set_gui_runtime_state("starting");
        return true;
    }

    gui::set_gui_runtime_state("waiting");
    common::log_line(&common::lg(
        "GUI",
        "Runtime",
        common::hi_cyan,
        "Runtime is waiting for the Start button",
    ));

    let mut start_receiver = gui::take_runtime_start_receiver();
    loop {
        tokio::select! {
            _ = wait_for_shutdown(shutdown) => {
                gui::set_gui_runtime_state("stopping");
                return false;
            }
            _ = wait_for_start_signal(&mut start_receiver) => {
                gui::set_gui_runtime_state("starting");
                common::log_line(&common::lg(
                    "GUI",
                    "Runtime",
                    common::hi_green,
                    "Start requested; reloading settings before startup",
                ));
                let reloaded = config::load_config()
                    .and_then(|()| config::validate_runtime_credentials(&config::get()));
                match reloaded {
                    Ok(()) => {
                        gui::set_gui_startup_issue("");
                        return true;
                    }
                    Err(err) => {
                        let message = format!("{err:#}");
                        gui::set_gui_startup_issue(&message);
                        gui::set_gui_runtime_state("waiting");
                        common::log_line(&common::lg(
                            "GUI",
                            "Runtime",
                            common::hi_red,
                            format!("Unable to start: {message}"),
                        ));
                    }
                }
            }
        }
    }
}

/// Resolve when the dashboard sends its one-shot start signal. Without a
/// receiver (already consumed) this never resolves, leaving only shutdown.
async fn wait_for_start_signal(receiver: &mut Option<mpsc::Receiver<()>>) {
    match receiver {
        Some(receiver) => {
            let _ = receiver.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Connect Discord with the Go retry budget (five attempts, three seconds
/// apart) while staying responsive to a shutdown request.
async fn connect_discord(shutdown: &mut watch::Receiver<bool>) -> bool {
    for attempt in 1..=5 {
        if shutdown_requested() {
            return false;
        }
        match discord::bot_load_discord().await {
            Ok(()) => return true,
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Login",
                    common::hi_red,
                    format!("Error logging in (attempt {attempt}/5): {err:#}"),
                ));
                if attempt < 5 {
                    tokio::select! {
                        _ = wait_for_shutdown(shutdown) => return false,
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                }
            }
        }
    }
    false
}

async fn log_update_status() {
    let latest_is_current = common::is_latest_github_release().await;
    let latest = common::latest_github_release();
    if latest.is_empty() {
        common::log_line(&common::lg(
            "Version",
            "UPDATE",
            common::yellow,
            "Unable to check for updates (GitHub release information unavailable)",
        ));
    } else if latest_is_current {
        common::log_line(&common::lg(
            "Version",
            "UPDATE",
            common::green,
            format!(
                "You are on the latest version, v{}",
                config::PROJECT_VERSION
            ),
        ));
    } else {
        common::log_line(&common::lg(
            "Version",
            "UPDATE",
            common::hi_green,
            "***\tUPDATE AVAILABLE\t***",
        ));
        common::log_line(&common::lg(
            "Version",
            "UPDATE",
            common::hi_green,
            format!(
                "You are on v{}, latest is {latest} - see {}/releases/latest",
                config::PROJECT_VERSION,
                config::PROJECT_REPO_URL
            ),
        ));
    }
}

fn version_string() -> String {
    format!(
        "{}/{} / serenity v{} (API v{})",
        std::env::consts::OS,
        std::env::consts::ARCH,
        discord::SERENITY_VERSION,
        discord::DISCORD_API_VERSION
    )
}

/// Ticker period for a configured rate (Go `safeConfiguredDuration(value,
/// time.Minute)`), never zero.
fn ticker_interval(value: i64) -> tokio::time::Interval {
    let period = common::safe_configured_duration(value.max(1), Duration::from_secs(60));
    let period = if period.is_zero() {
        Duration::from_secs(60)
    } else {
        period
    };
    // Like a Go Ticker, the first tick happens after one period.
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Go's `[Loops] Tickers` block: presence refresh, connection check with
/// reconnect, and the debug checkup line.
fn spawn_runtime_background_loops(
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let cfg = config::get();
    let mut presence = ticker_interval(cfg.presence_refresh_rate);
    let mut connection = ticker_interval(cfg.connection_check_rate);
    let mut checkup = ticker_interval(cfg.checkup_rate);
    let connection_check = cfg.connection_check;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                _ = presence.tick() => {
                    discord::update_discord_presence();
                }
                _ = connection.tick() => {
                    if connection_check && !discord::bot_ready() {
                        reconnect_discord(&mut shutdown).await;
                    }
                }
                _ = checkup.tick() => {
                    if config::get().debug {
                        let telemetry = discord::runtime_telemetry_snapshot();
                        common::log_line(&common::lg(
                            "Checkup",
                            "",
                            common::yellow,
                            format!(
                                "{} uptime, {} history jobs waiting{}",
                                common::time_since(common::start_time()),
                                history::get_history_jobs_store()
                                    .map(|store| store
                                        .snapshot()
                                        .iter()
                                        .filter(|pair| pair.value.status == HistoryStatus::Waiting)
                                        .count())
                                    .unwrap_or(0),
                                telemetry.last_message.map(|last| format!(
                                    ", last message {} ago",
                                    common::time_since_short(last)
                                )).unwrap_or_default(),
                            ),
                        ));
                    }
                }
            }
        }
    })
}

/// Reconnect a lost Discord gateway session with Go's five attempts and
/// three-second spacing, staying responsive to shutdown.
async fn reconnect_discord(shutdown: &mut watch::Receiver<bool>) {
    common::log_line(&common::lg(
        "Discord",
        "",
        common::hi_yellow,
        "Discord connection lost; reconnecting...",
    ));
    // BUGFIX: Go's doReconnect checks ExitOnBadConnection after closing
    // the connection and requests shutdown instead of reopening
    // (old/main.go). The port never read the flag, so with it enabled a
    // dead gateway was retried on every connection-check tick forever
    // while the dashboard stayed "running" but never ready.
    if config::get().exit_on_bad_connection {
        common::log_line(&common::lg(
            "Discord",
            "Reconnect",
            common::hi_red,
            "ExitOnBadConnection is enabled; shutting down",
        ));
        request_shutdown();
        return;
    }
    for attempt in 1..=5 {
        if *shutdown.borrow() {
            return;
        }
        match discord::bot_load_discord().await {
            Ok(()) => {
                gui::set_gui_startup_issue("");
                discord::set_last_updated(Utc::now());
                discord::update_discord_presence();
                common::log_line(&common::lg(
                    "Discord",
                    "",
                    common::hi_green,
                    "Reconnected! The bot should resume working.",
                ));
                discord::send_status_message(discord::SendStatusType::Reconnect).await;
                return;
            }
            Err(err) => {
                common::log_line(&common::lg(
                    "Discord",
                    "Reconnect",
                    common::hi_yellow,
                    format!("Reconnect attempt {attempt} failed: {err:#}"),
                ));
                if attempt < 5 {
                    tokio::select! {
                        _ = wait_for_shutdown(shutdown) => return,
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                }
            }
        }
    }
    gui::set_gui_startup_issue("Discord reconnect failed after 5 attempts");
}

/// Queue auto-history jobs for every registered channel whose source enables
/// it (Go's `Autorun History` block).
fn queue_auto_history_jobs() {
    let cfg = config::get();
    let snapshot = discord::history_channel_snapshot();
    let jobs = auto_history_jobs_from_snapshot(&cfg, &snapshot);
    let mut queued = 0usize;
    for job in jobs {
        let Some(store) = history::get_history_jobs_store() else {
            continue;
        };
        if store.queue(job.target_channel_id.clone(), job) {
            queued += 1;
        }
    }
    set_auto_history_initiated(true);
    if queued > 0 {
        common::log_line(&common::lg(
            "History",
            "Autorun",
            common::hi_yellow,
            format!(
                "History Autoruns completed (for {queued} channel{})",
                common::plural_s(queued)
            ),
        ));
    }
}

/// Resolve autorun sources from the same cached channel snapshot used to
/// expand registered server/category descendants.
// BUGFIX(review-2026-12): preserve channel parent/category/guild metadata when
// matching autorun sources, as Go getSource does for registered channels.
fn auto_history_jobs_from_snapshot(
    cfg: &config::Config,
    snapshot: &discord::HistoryChannelSnapshot,
) -> Vec<history::HistoryJob> {
    let mut jobs = Vec::new();
    for channel_id in crate::commands::registered_channels_from_snapshot(cfg, snapshot) {
        let channel_info = snapshot
            .channels
            .iter()
            .find(|channel| channel.id == channel_id);
        let Some(source) =
            crate::commands::resolve_source_for_registered_channel(cfg, &channel_id, channel_info)
        else {
            continue;
        };
        if source.source.auto_history != Some(true) {
            continue;
        }
        let now = std::time::SystemTime::now();
        jobs.push(history::HistoryJob {
            status: HistoryStatus::Waiting,
            origin_user: "AUTORUN".to_string(),
            origin_channel: "AUTORUN".to_string(),
            target_channel_id: channel_id,
            target_before: source.source.auto_history_before.unwrap_or_default(),
            target_since: source.source.auto_history_since.unwrap_or_default(),
            added: now,
            updated: now,
            ..Default::default()
        });
    }
    jobs
}

/// Job counts for the auto-history-exit predicate (Go's
/// `historyJobs.Len()` plus its waiting/running tallies).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct HistoryJobCounts {
    total: usize,
    waiting: usize,
    running: usize,
}

fn history_job_counts(jobs: &[history::HistoryJobPair]) -> HistoryJobCounts {
    let mut counts = HistoryJobCounts {
        total: jobs.len(),
        ..Default::default()
    };
    for job in jobs {
        match job.value.status {
            HistoryStatus::Waiting => counts.waiting += 1,
            HistoryStatus::Running => counts.running += 1,
            _ => {}
        }
    }
    counts
}

/// Go manager-loop condition (old/main.go): exit only when auto-exit is
/// enabled, auto-history was initiated, at least one job exists, and none
/// is still waiting or running. `total == 0` (no configured jobs) must not
/// exit, and a job claimed this tick shows up as `Running` in the snapshot,
/// which subsumes Go's `newJobCount == 0` guard.
fn should_auto_history_exit(
    auto_history_exit: bool,
    initiated: bool,
    counts: HistoryJobCounts,
) -> bool {
    auto_history_exit && initiated && counts.total > 0 && counts.waiting == 0 && counts.running == 0
}

fn auto_history_exit_ready() -> bool {
    let counts = history::get_history_jobs_store()
        .map(|store| history_job_counts(&store.snapshot()))
        .unwrap_or_default();
    should_auto_history_exit(
        config::get().auto_history_exit,
        auto_history_initiated(),
        counts,
    )
}

/// Poll at the history-manager rate and request shutdown once every
/// auto-history job has finished (Go checks this at the end of each
/// manager-loop iteration and calls `requestShutdown()`).
fn spawn_auto_history_exit_watcher(
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let rate = Duration::from_secs(config::get().history_manager_rate.max(1) as u64);
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                _ = tokio::time::sleep(rate) => {}
            }
            if auto_history_exit_ready() {
                common::log_line(&common::lg(
                    "History",
                    "",
                    common::hi_cyan,
                    "Exiting due to auto history completion...",
                ));
                request_shutdown();
                return;
            }
        }
    })
}

/// Await startup/background tasks within one shared deadline (Go awaits
/// `runtimeBackgroundWG`). The tasks cooperatively observe the runtime
/// stopping flag; any still running at the deadline are aborted and not
/// awaited again, so a stuck download cannot hang shutdown.
async fn await_startup_tasks(tasks: Vec<tokio::task::JoinHandle<()>>, budget: Duration) {
    let deadline = tokio::time::Instant::now() + budget;
    for mut task in tasks {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) if err.is_panic() => {
                common::log_line(&common::lg(
                    "Main",
                    "Shutdown",
                    common::hi_red,
                    format!("Startup task panicked during shutdown: {err}"),
                ));
            }
            Ok(Err(_)) => {}
            Err(_) => {
                common::log_line(&common::lg(
                    "Main",
                    "Shutdown",
                    common::hi_red,
                    "Startup task did not stop in time; aborting it",
                ));
                task.abort();
            }
        }
    }
}

/// Request cancellation of every active history job at shutdown, atomically
/// in the store (`Running -> AbortRequested`, `Waiting -> AbortCompleted`,
/// matching Go's exit-region intent).
///
/// BUGFIX: this used to snapshot each job, mutate the copy, and `set` the
/// whole job back. Any update landing between snapshot and `set` — worker
/// progress, a worker's terminal status, a manager claim (`start_waiting`
/// runs until the manager is awaited below), or a GUI cancellation — was
/// overwritten by the stale copy, potentially resurrecting `Running` over
/// `AbortRequested`/a terminal status or `AbortCompleted` over a just-claimed
/// worker. The store transitions each job under its lock instead.
fn cancel_active_history_jobs_at_shutdown() {
    if let Some(store) = history::get_history_jobs_store() {
        store.request_cancel_all_active();
    }
}

/// Orderly shutdown: stop background waits, let history jobs finish their
/// cancellation, drain downloads, close the dashboard and flush the
/// database. Mirrors the exit region of Go `main`.
///
/// BUGFIX(review2 #1): the history manager is awaited (it drains its tracked
/// workers) before the download manager, GUI, Duplo catalog and database are
/// touched, matching Go's `historyManagerWG`/`historyWorkersWG` ordering.
async fn run_shutdown(
    history_manager: Option<tokio::task::JoinHandle<()>>,
    startup_tasks: Vec<tokio::task::JoinHandle<()>>,
) {
    gui::set_gui_runtime_state("stopping");
    history::set_runtime_stopping(true);
    download_manager::signal_background_stop();

    // BUGFIX: Go closes `runtimeBackgroundStop` and waits for
    // `runtimeBackgroundWG` (tickers, constants cache, emoji/sticker sync)
    // before the exit status is sent and dependencies are torn down. The
    // wait is bounded (`STARTUP_TASK_SHUTDOWN_TIMEOUT`) so it cannot hang.
    await_startup_tasks(startup_tasks, STARTUP_TASK_SHUTDOWN_TIMEOUT).await;

    // A stalled Discord connection must not block the rest of shutdown.
    if tokio::time::timeout(
        Duration::from_secs(10),
        discord::send_status_message(discord::SendStatusType::Exit),
    )
    .await
    .is_err()
    {
        common::log_line(&common::lg(
            "Discord",
            "Shutdown",
            common::hi_red,
            "Exit status message timed out",
        ));
    }

    // Request cancellation of the history jobs the Go exit path handles,
    // atomically per current store state (see
    // `cancel_active_history_jobs_at_shutdown`); never a stale snapshot `set`.
    cancel_active_history_jobs_at_shutdown();

    if let Some(mut manager) = history_manager
        && tokio::time::timeout(Duration::from_secs(120), &mut manager)
            .await
            .is_err()
        {
            common::log_line(&common::lg(
                "History",
                "Shutdown",
                common::hi_red,
                "History workers did not stop in time; aborting them",
            ));
            manager.abort();
        }

    if let Some(manager) = download_manager::current_download_manager() {
        manager.stop_and_wait().await;
    }

    gui::shutdown_gui().await;

    // BUGFIX(review #14): close the gateway client before the process exits
    // (Go `session.Close()`), so no events arrive during the drain.
    discord::shutdown_discord().await;

    if let Err(err) = database::save_duplo_catalog() {
        common::log_line(&common::lg(
            "Duplo",
            "Shutdown",
            common::hi_red,
            format!("Error saving duplo catalog: {err:#}"),
        ));
    }

    common::log_line(&common::lg(
        "Database",
        "",
        common::yellow,
        "Closing database...",
    ));
    database::close_database();

    common::log_line(&common::lg("Main", "", common::hi_red, "Exiting... "));
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from bugfix_test.go: TestRequestShutdownIsNonBlockingAndIdempotent.
    #[test]
    fn request_shutdown_is_non_blocking_and_idempotent() {
        let mut receiver = shutdown_sender().subscribe();
        let started = std::time::Instant::now();
        request_shutdown();
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "shutdown request blocked"
        );
        assert!(
            shutdown_requested(),
            "first shutdown request was not queued"
        );
        assert!(
            receiver.has_changed().unwrap_or(false),
            "shutdown signal was not broadcast"
        );
        let _ = receiver.borrow_and_update();
        request_shutdown();
        assert!(
            !receiver.has_changed().unwrap_or(true),
            "duplicate shutdown request was broadcast"
        );
        assert!(
            *shutdown_sender().borrow(),
            "shutdown signal was not available"
        );
    }

    // Regression: Go's doReconnect honours ExitOnBadConnection
    // (old/main.go: requestShutdown + return) instead of retrying forever.
    // The Rust reconnect loop never read the flag, so with it enabled a
    // dead gateway was retried on every connection-check tick while the
    // dashboard stayed "running" but never ready.
    #[tokio::test]
    async fn reconnect_exits_when_exit_on_bad_connection_enabled() {
        let _guard = common::test_support::lock_global_state();
        let previous_cfg = config::get();
        let mut cfg = config::Config::default();
        cfg.exit_on_bad_connection = true;
        config::set(cfg);

        // Reset the one-shot shutdown latch so this test owns it, then
        // restore whatever it held before.
        let previous_requested = SHUTDOWN_REQUESTED.load(Ordering::SeqCst);
        let previous_broadcast = *shutdown_sender().borrow();
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        shutdown_sender().send_replace(false);
        let mut shutdown = shutdown_sender().subscribe();

        let returned =
            tokio::time::timeout(Duration::from_secs(5), reconnect_discord(&mut shutdown)).await;
        let requested = shutdown_requested();
        let broadcast = *shutdown.borrow();

        SHUTDOWN_REQUESTED.store(previous_requested, Ordering::SeqCst);
        shutdown_sender().send_replace(previous_broadcast);
        config::set((*previous_cfg).clone());

        assert!(
            returned.is_ok(),
            "reconnect kept retrying instead of exiting on bad connection"
        );
        assert!(requested, "exit_on_bad_connection did not request shutdown");
        assert!(broadcast, "shutdown was not broadcast to waiters");
    }

    // Regression for review #13: auto-history jobs are queued from the
    // configured sources instead of never running.
    #[test]
    fn auto_history_jobs_are_queued_from_configuration() {
        let _guard = common::test_support::lock_global_state();
        let previous = config::get();
        let mut cfg = config::Config::default();
        cfg.channels = vec![crate::config::Source {
            channel_id: "4321".to_string(),
            auto_history: Some(true),
            auto_history_before: Some("111".to_string()),
            auto_history_since: Some("222".to_string()),
            ..Default::default()
        }];
        config::set(cfg);
        history::init_history_jobs();
        queue_auto_history_jobs();
        let job = history::get_history_jobs_store()
            .expect("history store")
            .get("4321");
        config::set((*previous).clone());
        let job = job.expect("auto-history job was not queued");
        assert_eq!(job.status, HistoryStatus::Waiting);
        assert_eq!(job.origin_user, "AUTORUN");
        assert_eq!(job.target_before, "111");
        assert_eq!(job.target_since, "222");
    }

    #[test]
    fn auto_history_jobs_resolve_server_and_category_sources_from_snapshot() {
        use serenity::all::ChannelType;

        let snapshot = discord::HistoryChannelSnapshot {
            guild_ids: vec!["1".to_string()],
            channels: vec![
                discord::HistoryChannelInfo {
                    id: "11".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: String::new(),
                    category_id: String::new(),
                    kind: ChannelType::Text,
                    can_read_message_history: true,
                },
                discord::HistoryChannelInfo {
                    id: "12".to_string(),
                    guild_id: "1".to_string(),
                    parent_id: "10".to_string(),
                    category_id: "10".to_string(),
                    kind: ChannelType::Text,
                    can_read_message_history: true,
                },
            ],
        };
        let mut cfg = config::Config::default();
        cfg.servers = vec![crate::config::Source {
            server_id: "1".to_string(),
            auto_history: Some(true),
            auto_history_before: Some("server-before".to_string()),
            auto_history_since: Some("server-since".to_string()),
            ..Default::default()
        }];
        cfg.categories = vec![crate::config::Source {
            category_id: "10".to_string(),
            auto_history: Some(true),
            auto_history_before: Some("category-before".to_string()),
            auto_history_since: Some("category-since".to_string()),
            ..Default::default()
        }];

        let jobs = auto_history_jobs_from_snapshot(&cfg, &snapshot);
        assert_eq!(jobs.len(), 2);
        let server_job = jobs
            .iter()
            .find(|job| job.target_channel_id == "11")
            .expect("server descendant should autorun");
        assert_eq!(server_job.target_before, "server-before");
        assert_eq!(server_job.target_since, "server-since");
        let category_job = jobs
            .iter()
            .find(|job| job.target_channel_id == "12")
            .expect("category descendant should autorun");
        assert_eq!(category_job.target_before, "category-before");
        assert_eq!(category_job.target_since, "category-since");
    }

    // Regression for review #13: ticker periods use the configured rate and
    // are never zero (a zero Tokio interval would spin).
    #[tokio::test]
    async fn ticker_interval_is_never_zero() {
        assert!(ticker_interval(0).period() >= Duration::from_secs(60));
        assert_eq!(ticker_interval(5).period(), Duration::from_secs(300));
    }

    // Ported from bugfix_test.go: TestAutoHistoryInitiatedSupportsConcurrentAccess.
    #[test]
    fn auto_history_initiated_supports_concurrent_access() {
        let previous = auto_history_initiated();
        let mut workers = Vec::new();
        for worker in 0..8 {
            workers.push(std::thread::spawn(move || {
                let value = worker % 2 == 0;
                for _ in 0..100 {
                    set_auto_history_initiated(value);
                    let _ = auto_history_initiated();
                }
            }));
        }
        for worker in workers {
            worker.join().expect("auto-history worker");
        }
        set_auto_history_initiated(previous);
    }

    fn job_pair(status: HistoryStatus) -> history::HistoryJobPair {
        history::HistoryJobPair {
            key: "channel".to_string(),
            value: history::HistoryJob {
                status,
                ..Default::default()
            },
        }
    }

    // Go manager loop: counts come from the job snapshot; only Waiting and
    // Running block the auto exit.
    #[test]
    fn history_job_counts_track_total_waiting_and_running() {
        let jobs = vec![
            job_pair(HistoryStatus::Waiting),
            job_pair(HistoryStatus::Running),
            job_pair(HistoryStatus::CompletedNoMoreMessages),
            job_pair(HistoryStatus::AbortCompleted),
        ];
        assert_eq!(
            history_job_counts(&jobs),
            HistoryJobCounts {
                total: 4,
                waiting: 1,
                running: 1,
            }
        );
        assert_eq!(history_job_counts(&[]), HistoryJobCounts::default());
    }

    // Go parity: pending (Waiting) or active (Running) jobs block exit.
    #[test]
    fn auto_history_exit_waits_for_pending_and_active_jobs() {
        for jobs in [
            vec![job_pair(HistoryStatus::Waiting)],
            vec![job_pair(HistoryStatus::Running)],
            vec![
                job_pair(HistoryStatus::CompletedNoMoreMessages),
                job_pair(HistoryStatus::Waiting),
            ],
            vec![
                job_pair(HistoryStatus::CompletedNoMoreMessages),
                job_pair(HistoryStatus::Running),
            ],
        ] {
            assert!(
                !should_auto_history_exit(true, true, history_job_counts(&jobs)),
                "auto exit fired with pending/active jobs: {jobs:?}"
            );
        }
    }

    // Go parity: no jobs at all (no configured auto-history channels, or
    // none queued yet) must not exit, nor may exit fire before initiation
    // or when disabled.
    #[test]
    fn auto_history_exit_requires_jobs_initiation_and_opt_in() {
        assert!(!should_auto_history_exit(
            true,
            true,
            history_job_counts(&[])
        ));
        let finished = history_job_counts(&[job_pair(HistoryStatus::CompletedNoMoreMessages)]);
        assert!(
            !should_auto_history_exit(true, false, finished),
            "auto exit fired before auto-history was initiated"
        );
        assert!(
            !should_auto_history_exit(false, true, finished),
            "auto exit fired with autoHistoryExit disabled"
        );
    }

    // Once every queued job has reached a terminal state, exit fires.
    #[test]
    fn auto_history_exit_fires_when_all_jobs_finished() {
        let jobs = vec![
            job_pair(HistoryStatus::CompletedNoMoreMessages),
            job_pair(HistoryStatus::CompletedToSinceFilter),
            job_pair(HistoryStatus::ErrorRequesting),
            job_pair(HistoryStatus::AbortCompleted),
        ];
        assert!(should_auto_history_exit(
            true,
            true,
            history_job_counts(&jobs)
        ));
    }

    // Startup tasks are awaited, but a task that never stops must be
    // aborted at the deadline instead of hanging shutdown.
    #[tokio::test]
    async fn shutdown_startup_tasks_timeout_aborts_pending_task() {
        let pending = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let started = std::time::Instant::now();
        await_startup_tasks(vec![pending], Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown startup wait hung past its deadline"
        );
    }

    #[tokio::test]
    async fn shutdown_startup_tasks_await_finished_tasks() {
        let finished = tokio::spawn(async {});
        await_startup_tasks(vec![finished], Duration::from_secs(5)).await;
        await_startup_tasks(Vec::new(), Duration::from_secs(5)).await;
    }

    // Regression: shutdown cancellation is an atomic store transition, not
    // a snapshot-and-`set` of whole job copies. Progress landing after any
    // snapshot must survive, and terminal jobs must not be resurrected.
    #[test]
    fn shutdown_history_cancellation_preserves_current_job_state() {
        let _guard = common::test_support::lock_global_state();
        history::init_history_jobs();
        let store = history::get_history_jobs_store().expect("history store");
        let job = |status: HistoryStatus, key: &str| history::HistoryJob {
            status,
            target_channel_id: key.to_string(),
            ..Default::default()
        };
        store.set(
            "shutdown-running".to_string(),
            history::HistoryJob {
                download_count: 5,
                download_size: 100,
                ..job(HistoryStatus::Running, "shutdown-running")
            },
        );
        store.set_progress("shutdown-running", 9, 999);
        store.set(
            "shutdown-waiting".to_string(),
            job(HistoryStatus::Waiting, "shutdown-waiting"),
        );
        store.set(
            "shutdown-done".to_string(),
            job(HistoryStatus::CompletedNoMoreMessages, "shutdown-done"),
        );

        cancel_active_history_jobs_at_shutdown();

        let running = store.get("shutdown-running").expect("job");
        assert_eq!(running.status, HistoryStatus::AbortRequested);
        assert_eq!(
            (running.download_count, running.download_size),
            (9, 999),
            "shutdown cancellation overwrote current progress with a stale copy"
        );
        assert_eq!(
            store.get("shutdown-waiting").expect("job").status,
            HistoryStatus::AbortCompleted
        );
        assert_eq!(
            store.get("shutdown-done").expect("job").status,
            HistoryStatus::CompletedNoMoreMessages,
            "finished job was resurrected by shutdown cancellation"
        );

        for key in ["shutdown-running", "shutdown-waiting", "shutdown-done"] {
            store.set_status(key, HistoryStatus::AbortCompleted);
        }
    }
}
