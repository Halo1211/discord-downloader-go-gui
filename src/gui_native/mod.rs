//! Native desktop dashboard built with egui/eframe.
//!
//! The window replaces the WebView2 view of `assets/index.html` while the
//! loopback HTTP API in [`crate::gui`] keeps serving exactly the same
//! contract. The layout follows the web dashboard: a 64px top bar
//! (brand, global search, connection pill, language/theme pickers), a
//! 240px left rail (navigation + session card), and the
//! Dashboard/Activity/Console/Settings pages in the content area.
//!
//! The window runs on its own thread (`ddg-desktop-gui`) because the
//! Tokio runtime owns the main thread; [`launch`] returns once the window
//! is ready, and [`shutdown`] asks it to close from any thread.

mod api;
mod console_view;
mod settings_text;
mod settings_view;
mod status_view;
mod theme;
mod tray;
mod widgets;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use api::{ApiClient, Event, Request};
use eframe::egui;
use theme::ThemePreset;

use crate::gui_desktop::CloseChoice;

const WINDOW_TITLE: &str = "Discord Downloader Go";
const WINDOW_WIDTH: f32 = 1200.0;
const WINDOW_HEIGHT: f32 = 800.0;
const MIN_WIDTH: f32 = 820.0;
const MIN_HEIGHT: f32 = 560.0;
const RAIL_WIDTH: f32 = 240.0;
/// Below this width the rail collapses into a horizontal navigation strip
/// (the web dashboard's 820px breakpoint).
const RAIL_BREAKPOINT: f32 = 860.0;

static RUNNING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

type ExitHandler = std::sync::Arc<dyn Fn() + Send + Sync + 'static>;

static EXIT_HANDLER: LazyLock<parking_lot::RwLock<Option<ExitHandler>>> =
    LazyLock::new(|| parking_lot::RwLock::new(None));

/// The live egui context, used to wake the window from other threads.
static CONTEXT: LazyLock<Mutex<Option<egui::Context>>> = LazyLock::new(|| Mutex::new(None));

/// Install the callback invoked when the user exits from the window.
pub fn set_exit_handler<F>(handler: F)
where
    F: Fn() + Send + Sync + 'static,
{
    *EXIT_HANDLER.write() = Some(std::sync::Arc::new(handler));
}

fn request_exit() {
    if EXIT_REQUESTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let handler = EXIT_HANDLER.read().clone();
    if let Some(handler) = handler {
        handler();
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async {
            crate::gui::shutdown_gui().await;
        });
    } else {
        STOPPING.store(true, Ordering::SeqCst);
        repaint_now();
    }
}

fn repaint_now() {
    if let Some(ctx) = CONTEXT.lock().ok().and_then(|ctx| ctx.clone()) {
        ctx.request_repaint();
    }
}

/// Where the native dashboard stores its small UI preferences (the
/// equivalent of the web page's `localStorage` entries).
fn prefs_path() -> Option<std::path::PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join("discord-downloader").join("gui-prefs.json"))
}

fn load_prefs() -> serde_json::Value {
    prefs_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// Decode the shipped dashboard logo (`assets/logo.ico`) into an egui
/// texture so the native window shows the same mark as the web page.
fn logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let (rgba, [width, height]) = tray::logo_rgba(72)?;
    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba);
    Some(ctx.load_texture("archive-relay-logo", image, egui::TextureOptions::LINEAR))
}

/// Ask the native window to close. Safe from any thread and when no
/// window is running.
pub fn shutdown() {
    STOPPING.store(true, Ordering::SeqCst);
    repaint_now();
}

/// Whether the native window thread is still running (used by the shutdown
/// path to wait briefly for `on_exit` to persist UI preferences).
pub fn is_running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// Launch the native window on a dedicated thread and block until it is
/// ready (or failed). Returns `false` on non-Windows platforms and when
/// the window cannot be created, so the caller can continue without it.
pub fn launch(url: &str) -> bool {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return true;
    }
    STOPPING.store(false, Ordering::SeqCst);
    EXIT_REQUESTED.store(false, Ordering::SeqCst);

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let url = url.to_string();
    let spawned = std::thread::Builder::new()
        .name("ddg-desktop-gui".to_string())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_desktop(url, ready_tx);
            }));
            RUNNING.store(false, Ordering::SeqCst);
            if outcome.is_err() {
                tracing::error!("desktop window thread panicked");
            }
        });
    if let Err(err) = spawned {
        tracing::error!("Unable to start the desktop window thread: {err}");
        RUNNING.store(false, Ordering::SeqCst);
        return false;
    }
    match ready_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(true) => true,
        _ => {
            RUNNING.store(false, Ordering::SeqCst);
            false
        }
    }
}

fn run_desktop(url: String, ready: std::sync::mpsc::SyncSender<bool>) {
    let close_to_tray = crate::gui::should_close_gui_to_tray();
    let start_minimized = close_to_tray && crate::gui::should_start_gui_minimized();
    crate::gui_desktop::set_window_visible(!start_minimized);
    let icon = egui::IconData {
        rgba: tray::icon_rgba(),
        width: 32,
        height: 32,
    };
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(WINDOW_TITLE)
            .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
            .with_min_inner_size([MIN_WIDTH, MIN_HEIGHT])
            .with_visible(!start_minimized)
            .with_icon(std::sync::Arc::new(icon))
            .with_app_id("discord-downloader"),
        ..Default::default()
    };
    // The Tokio runtime owns the main thread, so the window thread must be
    // allowed to create the event loop off it (the same escape hatch the
    // previous tao window used).
    #[cfg(windows)]
    {
        use winit::platform::windows::EventLoopBuilderExtWindows;
        options.event_loop_builder = Some(Box::new(|builder| {
            builder.with_any_thread(true);
        }));
    }
    let token = crate::gui::gui_token();
    let created = std::sync::Arc::new(AtomicBool::new(false));
    let created_in_window = created.clone();
    let result = eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            created_in_window.store(true, Ordering::SeqCst);
            let _ = ready.try_send(true);
            Ok(Box::new(NativeApp::new(cc, url, token)))
        }),
    );
    if let Err(err) = result {
        tracing::error!("Native dashboard window failed: {err}");
    }
    // Go's `window.Run()` return path sends os.Interrupt: if the window
    // really opened and then closed without the close prompt (platform
    // ended the event loop), stop the application instead of leaving it
    // running headless. A window that never opened falls back to the
    // browser and must not shut the app down.
    if created.load(Ordering::SeqCst) && !STOPPING.load(Ordering::SeqCst) {
        request_exit();
    }
}

// ---------------------------------------------------------------------
// Language
// ---------------------------------------------------------------------

/// Interface language of the native dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Id,
}

impl Lang {
    /// Pick the English or Indonesian variant.
    pub fn pick<'a>(self, en: &'a str, id: &'a str) -> &'a str {
        match self {
            Lang::En => en,
            Lang::Id => id,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Id => "id",
        }
    }

    fn from_name(name: &str) -> Self {
        if name == "id" { Lang::Id } else { Lang::En }
    }
}

// ---------------------------------------------------------------------
// Toasts
// ---------------------------------------------------------------------

struct Toast {
    message: String,
    error: bool,
    shown: Instant,
}

#[derive(Default)]
struct ToastStack {
    items: Vec<Toast>,
}

impl ToastStack {
    fn push(&mut self, message: impl Into<String>, error: bool) {
        let message = message.into();
        self.items.retain(|toast| toast.message != message);
        self.items.push(Toast {
            message,
            error,
            shown: Instant::now(),
        });
        if self.items.len() > 4 {
            self.items.remove(0);
        }
    }

    fn draw(&mut self, ctx: &egui::Context) {
        const LIFETIME: Duration = Duration::from_millis(3200);
        let palette = theme::current_palette();
        self.items.retain(|toast| toast.shown.elapsed() < LIFETIME);
        if self.items.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
            .interactable(false)
            .show(ctx, |ui| {
                for toast in &self.items {
                    let accent = if toast.error {
                        palette.coral
                    } else {
                        palette.mint
                    };
                    egui::Frame::new()
                        .fill(palette.panel)
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .stroke(egui::Stroke::new(1.0, accent))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(&toast.message)
                                    .small()
                                    .color(palette.text),
                            );
                        });
                    ui.add_space(4.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Activity,
    Console,
    Settings,
}

impl Page {
    const ALL: [Page; 4] = [
        Page::Dashboard,
        Page::Activity,
        Page::Console,
        Page::Settings,
    ];

    fn label(self, lang: Lang) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Activity => lang.pick("Scan activity", "Aktivitas pemindaian"),
            Page::Console => lang.pick("Application console", "Console aplikasi"),
            Page::Settings => lang.pick("Configuration center", "Pusat konfigurasi"),
        }
    }

    fn crumb(self, lang: Lang) -> &'static str {
        match self {
            Page::Dashboard => lang.pick(
                "Archive Relay · System health",
                "Archive Relay · Kesehatan sistem",
            ),
            Page::Activity => "Archive Relay · History",
            Page::Console => "Archive Relay · Logs",
            Page::Settings => lang.pick("Archive Relay · Settings", "Archive Relay · Pengaturan"),
        }
    }
}

/// Native dashboard application state.
pub struct NativeApp {
    api: ApiClient,
    lang: Lang,
    theme: ThemePreset,
    page: Page,
    global_search: String,

    status: Option<serde_json::Value>,
    status_error: Option<String>,
    status_pending: bool,
    last_status_poll: Instant,
    auto_refresh: bool,
    status_view: status_view::StatusState,

    logs: Vec<String>,
    log_cursor: u64,
    log_error: Option<String>,
    logs_pending: bool,
    last_logs_poll: Instant,
    log_follow: bool,

    settings: settings_view::SettingsState,
    settings_requested: bool,

    runtime_starting: bool,
    /// When the Start button was pressed; used to re-enable it if the
    /// runtime stays `waiting` (a failed start) or the status API stalls.
    runtime_started_at: Option<Instant>,
    toasts: ToastStack,
    tray: Option<tray::Tray>,
    last_tray_update: Instant,
    logo: Option<egui::TextureHandle>,

    close_prompt: Option<CloseChoice>,
    allow_close: bool,
    first_frame: bool,
}

impl NativeApp {
    fn new(cc: &eframe::CreationContext<'_>, url: String, token: String) -> Self {
        if let Ok(mut ctx) = CONTEXT.lock() {
            *ctx = Some(cc.egui_ctx.clone());
        }
        theme::install_fonts(&cc.egui_ctx);
        let prefs = load_prefs();
        let lang = Lang::from_name(
            prefs
                .get("language")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("en"),
        );
        let theme = ThemePreset::from_name(
            prefs
                .get("theme")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("midnight"),
        );
        theme::apply(&cc.egui_ctx, theme);
        let log_follow = prefs
            .get("logFollow")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let mut settings = settings_view::SettingsState::default();
        settings.set_mode_name(
            prefs
                .get("settingsMode")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("normal"),
        );
        let tray = if crate::gui::should_close_gui_to_tray() {
            tray::install_handlers(cc.egui_ctx.clone());
            tray::Tray::create()
        } else {
            None
        };
        if tray.is_none() {
            // Never start hidden without a way back.
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::Visible(true));
            crate::gui_desktop::set_window_visible(true);
        }
        let repaint_ctx = cc.egui_ctx.clone();
        let api = ApiClient::new(url, token, move || repaint_ctx.request_repaint());
        api.send(Request::Status);
        api.send(Request::Logs { since: 0 });
        let logo = logo_texture(&cc.egui_ctx);
        Self {
            api,
            lang,
            theme,
            page: Page::Dashboard,
            global_search: String::new(),
            status: None,
            status_error: None,
            status_pending: true,
            last_status_poll: Instant::now(),
            auto_refresh: true,
            status_view: status_view::StatusState::default(),
            logs: Vec::new(),
            log_cursor: 0,
            log_error: None,
            logs_pending: true,
            last_logs_poll: Instant::now(),
            log_follow,
            settings,
            settings_requested: false,
            runtime_starting: false,
            runtime_started_at: None,
            toasts: ToastStack::default(),
            tray,
            last_tray_update: Instant::now(),
            logo,
            close_prompt: None,
            allow_close: false,
            first_frame: true,
        }
    }

    fn runtime_state(&self) -> String {
        self.status
            .as_ref()
            .map(|status| widgets::text(status, "/runtime/state"))
            .filter(|state| !state.is_empty())
            .unwrap_or_else(crate::gui::get_gui_runtime_state)
    }

    /// On the first frame, fit the window to the monitor like the old
    /// desktop window did (the viewport was created with the preferred
    /// size, which may be larger than a small or DPI-scaled display).
    fn fit_window(&mut self, ctx: &egui::Context) {
        if !self.first_frame {
            return;
        }
        let Some(monitor) = ctx.input(|input| input.viewport().monitor_size) else {
            return;
        };
        self.first_frame = false;
        let geometry = crate::gui_desktop::initial_window_geometry(
            0.0,
            0.0,
            monitor.x as f64,
            monitor.y as f64,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            geometry.inner_width as f32,
            geometry.inner_height as f32,
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
            geometry.min_inner_width as f32,
            geometry.min_inner_height as f32,
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
            geometry.position_x as f32,
            geometry.position_y as f32,
        )));
    }

    fn poll_api(&mut self, ctx: &egui::Context) {
        while let Some(event) = self.api.try_recv() {
            match event {
                Event::Status(Ok(status)) => {
                    let state = status
                        .get("runtime")
                        .and_then(|runtime| runtime.get("state"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.status_view.observe(&status);
                    self.status = Some(status);
                    self.status_error = None;
                    self.status_pending = false;
                    if state != "waiting" {
                        // The runtime moved on (starting/running/stopping):
                        // the Start transition is over.
                        self.runtime_starting = false;
                        self.runtime_started_at = None;
                    } else if self
                        .runtime_started_at
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
                    {
                        // Still waiting five seconds after Start: the start
                        // was rejected (invalid token, reload error) and the
                        // runtime is waiting again, so re-enable the button.
                        self.runtime_starting = false;
                        self.runtime_started_at = None;
                    }
                }
                Event::Status(Err(err)) => {
                    self.status_error = Some(err);
                    self.status_pending = false;
                    if self
                        .runtime_started_at
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
                    {
                        self.runtime_starting = false;
                        self.runtime_started_at = None;
                    }
                }
                Event::Logs(Ok(page)) => {
                    self.log_cursor = page.next;
                    self.log_error = None;
                    self.logs_pending = false;
                    if !page.entries.is_empty() {
                        self.logs.extend(page.entries);
                        let excess = self.logs.len().saturating_sub(1000);
                        if excess > 0 {
                            self.logs.drain(..excess);
                        }
                    }
                }
                Event::Logs(Err(err)) => {
                    self.log_error = Some(err);
                    self.logs_pending = false;
                }
                Event::Config(Ok(value)) => {
                    if !self.settings.on_config(value) {
                        self.toasts.push(
                            self.lang
                                .pick(
                                    "Unsaved settings kept; reload to discard them",
                                    "Perubahan pengaturan dipertahankan; muat ulang untuk membuangnya",
                                )
                                .to_string(),
                            false,
                        );
                    }
                }
                Event::Config(Err(err)) => {
                    self.settings.pending = false;
                    self.settings.on_config_error(err.clone());
                    self.toasts.push(err, true);
                }
                Event::ConfigSaved(Ok(value)) => {
                    self.settings.on_saved();
                    let backup = value
                        .get("backup")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    self.toasts.push(
                        if backup.is_empty() {
                            self.lang
                                .pick("Settings saved", "Pengaturan tersimpan")
                                .to_string()
                        } else {
                            format!(
                                "{} · {}",
                                self.lang.pick("Settings saved", "Pengaturan tersimpan"),
                                self.lang.pick("backup created", "backup dibuat")
                            )
                        },
                        false,
                    );
                    self.api.send(Request::Config);
                    self.api.send(Request::Status);
                }
                Event::ConfigSaved(Err(err)) => {
                    self.settings.pending = false;
                    self.toasts.push(err, true);
                }
                Event::RuntimeStarted(Ok(_)) => {
                    self.toasts.push(
                        self.lang
                            .pick("Runtime is starting", "Runtime sedang dimulai")
                            .to_string(),
                        false,
                    );
                    self.api.send(Request::Status);
                }
                Event::RuntimeStarted(Err(err)) => {
                    self.runtime_starting = false;
                    self.runtime_started_at = None;
                    self.toasts.push(err, true);
                    self.api.send(Request::Status);
                }
                Event::HistoryCancelled(Ok(_)) => {
                    self.toasts.push(
                        self.lang
                            .pick("Cancellation requested", "Permintaan pembatalan dikirim")
                            .to_string(),
                        false,
                    );
                    self.api.send(Request::Status);
                }
                Event::HistoryCancelled(Err(err)) => {
                    self.toasts.push(err, true);
                }
            }
        }
        if self.status_pending || self.logs_pending {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn maybe_poll(&mut self, ctx: &egui::Context) {
        let status_due = self.auto_refresh
            && !self.status_pending
            && self.last_status_poll.elapsed() >= Duration::from_secs(2);
        if status_due {
            self.api.send(Request::Status);
            self.status_pending = true;
            self.last_status_poll = Instant::now();
        }
        let logs_due = self.page == Page::Console
            && !self.logs_pending
            && self.last_logs_poll.elapsed() >= Duration::from_secs(1);
        if logs_due {
            self.api.send(Request::Logs {
                since: self.log_cursor,
            });
            self.logs_pending = true;
            self.last_logs_poll = Instant::now();
        }
        if self.page != Page::Settings {
            // Leaving the page re-arms the one-shot load so returning to it
            // retries after a failed load; a loaded document is not refetched.
            self.settings_requested = false;
        } else if !self.settings_requested {
            self.settings_requested = true;
            if !self.settings.is_loaded() {
                self.api.send(Request::Config);
            }
        }
        let needs_ticks = self.auto_refresh || self.page == Page::Console || self.tray.is_some();
        if needs_ticks && (crate::gui_desktop::window_visible() || self.tray.is_some()) {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn handle_shutdown(&mut self, ctx: &egui::Context) {
        if STOPPING.load(Ordering::SeqCst) {
            // Re-send every frame: a Close issued before the viewport (or its
            // event loop) exists would otherwise be lost and the window
            // would stay open during shutdown.
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn show_window(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        crate::gui_desktop::set_window_visible(true);
    }

    fn hide_window(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        crate::gui_desktop::set_window_visible(false);
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        let ids = self
            .tray
            .as_ref()
            .map(|tray| (tray.toggle_id().clone(), tray.exit_id().clone()));
        for event in tray::drain() {
            match event {
                tray::TrayEvent::Click => self.show_window(ctx),
                tray::TrayEvent::Menu(id) => {
                    let Some((toggle_id, exit_id)) = &ids else {
                        continue;
                    };
                    if id == *toggle_id {
                        if crate::gui_desktop::window_visible() {
                            self.hide_window(ctx);
                        } else {
                            self.show_window(ctx);
                        }
                    } else if id == *exit_id {
                        self.show_window(ctx);
                        self.close_prompt = Some(CloseChoice::Cancel);
                    }
                }
            }
        }
        if let Some(tray) = &self.tray
            && self.last_tray_update.elapsed() >= Duration::from_secs(1)
        {
            tray.update_labels(crate::gui_desktop::window_visible());
            self.last_tray_update = Instant::now();
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) || self.allow_close {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        self.close_prompt = Some(CloseChoice::Cancel);
    }

    fn resolve_close_prompt(&mut self, ctx: &egui::Context, choice: CloseChoice) {
        self.close_prompt = None;
        match choice {
            CloseChoice::Cancel => {}
            CloseChoice::Hide => {
                if self.tray.is_some() {
                    self.hide_window(ctx);
                } else {
                    self.toasts.push(
                        self.lang
                            .pick(
                                "Hide to tray is unavailable; window kept open",
                                "Sembunyi ke tray belum tersedia; jendela tetap dibuka",
                            )
                            .to_string(),
                        true,
                    );
                }
            }
            CloseChoice::Exit => {
                self.allow_close = true;
                request_exit();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// Global search: jumps to the page that owns the query and reuses its
    /// filter, exactly like the dashboard's `nxSearch` handler.
    fn apply_global_search(&mut self) {
        let query = self.global_search.trim().to_string();
        if query.is_empty() {
            return;
        }
        let lower = query.to_lowercase();
        let looks_like_id =
            (15..=22).contains(&query.len()) && query.bytes().all(|byte| byte.is_ascii_digit());
        let owns_activity = looks_like_id
            || ["job", "channel", "running", "failed", "completed"]
                .iter()
                .any(|needle| lower.contains(needle));
        let owns_console = ["log", "error", "warn"]
            .iter()
            .any(|needle| lower.contains(needle));
        if owns_activity {
            self.page = Page::Activity;
            self.status_view.set_search(&query);
        } else if owns_console {
            self.page = Page::Console;
        } else {
            self.page = Page::Settings;
            self.settings.set_search(&query);
        }
    }

    fn ready_pill(&self) -> (String, egui::Color32) {
        let p = theme::current_palette();
        let state = self.runtime_state();
        if state == "waiting" {
            (
                self.lang
                    .pick("Waiting for Start", "Menunggu Start")
                    .to_string(),
                p.muted,
            )
        } else if let Some(status) = &self.status {
            if widgets::flag(status, "/bot/ready") {
                (
                    format!(
                        "{} {}",
                        widgets::text(status, "/bot/username"),
                        self.lang.pick("online", "online")
                    ),
                    p.mint,
                )
            } else {
                (
                    self.lang
                        .pick("Discord not ready", "Discord belum siap")
                        .to_string(),
                    p.amber,
                )
            }
        } else {
            (
                self.lang.pick("Connecting", "Menghubungkan").to_string(),
                p.amber,
            )
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let p = theme::current_palette();
        egui::Frame::new()
            .fill(p.panel)
            .inner_margin(egui::Margin {
                left: 22,
                right: 22,
                top: 12,
                bottom: 12,
            })
            .show(ui, |ui| {
                ui.set_min_height(40.0);
                let width = ui.available_width();
                let compact = width < 1000.0;
                let show_theme = width >= 900.0;
                let show_ready = width >= 760.0;
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(if compact { 190.0 } else { 240.0 }, 44.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| brand(ui, p, self.logo.as_ref()),
                    );

                    let remaining = ui.available_width();
                    if !compact {
                        let actions_width = 430.0_f32.min(remaining * 0.55);
                        let search_total = (remaining - actions_width).clamp(200.0, 440.0);
                        let pad = ((remaining - search_total - actions_width) / 2.0).max(0.0);
                        ui.add_space(pad);
                        let response = widgets::search_field(
                            ui,
                            &mut self.global_search,
                            search_total - 56.0,
                            self.lang.pick(
                                "Search channels, logs, settings",
                                "Cari channel, log, pengaturan",
                            ),
                        );
                        if response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter))
                        {
                            self.apply_global_search();
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if show_theme {
                            ui.scope(|ui| {
                                let visuals = &mut ui.style_mut().visuals;
                                visuals.widgets.inactive.corner_radius =
                                    egui::CornerRadius::same(99);
                                visuals.widgets.hovered.corner_radius =
                                    egui::CornerRadius::same(99);
                                visuals.widgets.active.corner_radius = egui::CornerRadius::same(99);
                                let mut theme = self.theme;
                                egui::ComboBox::from_id_salt("theme-picker")
                                    .selected_text(theme.label())
                                    .width(96.0)
                                    .show_ui(ui, |ui| {
                                        for option in ThemePreset::ALL {
                                            ui.selectable_value(&mut theme, option, option.label());
                                        }
                                    });
                                if theme != self.theme {
                                    self.theme = theme;
                                    theme::apply(ui.ctx(), theme);
                                }
                            });
                        }
                        ui.scope(|ui| {
                            let visuals = &mut ui.style_mut().visuals;
                            visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(99);
                            visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(99);
                            visuals.widgets.active.corner_radius = egui::CornerRadius::same(99);
                            let mut lang = self.lang;
                            egui::ComboBox::from_id_salt("language-picker")
                                .selected_text(match lang {
                                    Lang::En => "EN",
                                    Lang::Id => "ID",
                                })
                                .width(44.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut lang, Lang::En, "EN");
                                    ui.selectable_value(&mut lang, Lang::Id, "ID");
                                });
                            self.lang = lang;
                        });
                        if show_ready {
                            let (text, color) = self.ready_pill();
                            widgets::status_pill(ui, &text, color);
                        }
                    });
                });
            });
    }

    /// Horizontal navigation used when the window is too narrow for the rail
    /// (the web dashboard's <=820px layout).
    fn compact_nav(&mut self, ui: &mut egui::Ui) {
        let p = theme::current_palette();
        egui::Frame::new()
            .fill(p.panel)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .id_salt("ddg-compact-nav-scroll")
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for page in Page::ALL {
                                if ui
                                    .selectable_label(self.page == page, page.label(self.lang))
                                    .clicked()
                                {
                                    self.page = page;
                                }
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let state = self.runtime_state();
                                    widgets::status_pill(ui, &state, widgets::state_color(&state));
                                    let can_start = state == "waiting" && !self.runtime_starting;
                                    if widgets::accent_button(
                                        ui,
                                        can_start,
                                        self.lang.pick("Start", "Start"),
                                    )
                                    .clicked()
                                    {
                                        self.runtime_starting = true;
                                        self.runtime_started_at = Some(Instant::now());
                                        self.api.send(Request::StartRuntime);
                                    }
                                },
                            );
                        });
                    });
            });
    }

    fn rail(&mut self, ui: &mut egui::Ui) {
        let p = theme::current_palette();
        egui::Frame::new()
            .fill(p.panel)
            .inner_margin(egui::Margin {
                left: 10,
                right: 10,
                top: 22,
                bottom: 22,
            })
            .show(ui, |ui| {
                ui.set_width(RAIL_WIDTH - 20.0);
                ui.label(egui::RichText::new("Archive").size(13.0).color(p.muted));
                ui.add_space(4.0);
                let job_count = self
                    .status
                    .as_ref()
                    .and_then(|status| status.pointer("/history/jobs"))
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                for page in Page::ALL {
                    let count = if page == Page::Activity {
                        Some(job_count)
                    } else {
                        None
                    };
                    if nav_link(ui, page, self.page == page, page.label(self.lang), count) {
                        self.page = page;
                    }
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    // The bottom-up layout only positions the block; the card
                    // itself must stack top-down.
                    ui.vertical(|ui| {
                        self.session_card(ui);
                    });
                });
            });
        let rect = ui.max_rect();
        ui.painter().vline(
            rect.right() - 0.5,
            rect.y_range(),
            egui::Stroke::new(1.0, p.line),
        );
    }

    fn session_card(&mut self, ui: &mut egui::Ui) {
        let p = theme::current_palette();
        egui::Frame::new()
            .fill(p.bg_deep())
            .corner_radius(12)
            .inner_margin(egui::Margin::same(14))
            .stroke(egui::Stroke::new(1.0, p.line))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(self.lang.pick("SESSION CONTROLS", "KONTROL SESI"))
                        .small()
                        .strong()
                        .color(p.muted),
                );
                ui.add_space(4.0);
                let state = self.runtime_state();
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(self.lang.pick("Runtime status", "Status runtime"))
                            .small()
                            .color(p.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(match state.as_str() {
                                "waiting" => self.lang.pick("Waiting", "Menunggu"),
                                "initializing" => self.lang.pick("Initializing", "Menyiapkan"),
                                "starting" => self.lang.pick("Starting", "Memulai"),
                                "running" => self.lang.pick("Running", "Berjalan"),
                                "stopping" => self.lang.pick("Stopping", "Berhenti"),
                                other => other,
                            })
                            .strong()
                            .color(widgets::state_color(&state)),
                        );
                    });
                });
                ui.add_space(4.0);
                let can_start = state == "waiting" && !self.runtime_starting;
                let start_label = if self.runtime_starting {
                    self.lang.pick("Starting...", "Memulai...")
                } else {
                    self.lang.pick("Start application", "Start aplikasi")
                };
                let start = ui
                    .add_enabled_ui(can_start, |ui| {
                        ui.add_sized(
                            [ui.available_width(), 30.0],
                            egui::Button::new(
                                egui::RichText::new(start_label).strong().color(p.on_accent()),
                            )
                            .fill(p.accent)
                            .corner_radius(egui::CornerRadius::same(8)),
                        )
                    })
                    .inner;
                if start.clicked() {
                    self.runtime_starting = true;
                    self.runtime_started_at = Some(Instant::now());
                    self.api.send(Request::StartRuntime);
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let live_label = if self.auto_refresh {
                        self.lang.pick("Live: on", "Live: aktif")
                    } else {
                        self.lang.pick("Live: paused", "Live: jeda")
                    };
                    if ui.selectable_label(self.auto_refresh, live_label).clicked() {
                        self.auto_refresh = !self.auto_refresh;
                    }
                    if ui
                        .button(self.lang.pick("Copy status", "Salin status"))
                        .clicked()
                    {
                        ui.ctx().copy_text(
                            serde_json::to_string_pretty(&self.status).unwrap_or_default(),
                        );
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let version = self
                        .status
                        .as_ref()
                        .map(|status| widgets::text(status, "/version"))
                        .unwrap_or_default();
                    ui.label(
                        egui::RichText::new(format!(
                            "Build v{}",
                            if version.is_empty() { "--" } else { &version }
                        ))
                        .small()
                        .color(p.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let uptime = self
                            .status
                            .as_ref()
                            .map(|status| widgets::number(status, "/uptimeSeconds"))
                            .unwrap_or(0);
                        ui.label(
                            egui::RichText::new(format!(
                                "Uptime {}",
                                widgets::duration_short(uptime, self.lang)
                            ))
                            .small()
                            .color(p.muted),
                        );
                    });
                });
            });
    }

    fn content(&mut self, ui: &mut egui::Ui) {
        paint_page_background(ui);
        if self.page == Page::Console {
            self.page_body(ui);
        } else {
            egui::ScrollArea::vertical()
                .id_salt(("ddg-page-scroll", self.page as usize))
                .auto_shrink([false, false])
                .show(ui, |ui| self.page_body(ui));
        }
    }

    fn page_body(&mut self, ui: &mut egui::Ui) {
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 30,
                right: 30,
                top: 26,
                bottom: 40,
            })
            .show(ui, |ui| {
                let p = theme::current_palette();
                ui.label(
                    egui::RichText::new(self.page.label(self.lang))
                        .size(20.0)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new(self.page.crumb(self.lang))
                        .size(13.0)
                        .color(p.muted),
                );
                ui.add_space(14.0);
                match self.page {
                    Page::Dashboard => status_view::dashboard(
                        ui,
                        self.lang,
                        &mut self.status_view,
                        &self.status,
                        &self.status_error,
                        &self.api,
                    ),
                    Page::Activity => status_view::activity(
                        ui,
                        self.lang,
                        &mut self.status_view,
                        &self.status,
                        &self.status_error,
                        &self.api,
                    ),
                    Page::Console => console_view::show(
                        ui,
                        self.lang,
                        &mut self.logs,
                        &self.log_error,
                        &mut self.log_follow,
                        &self.api,
                    ),
                    Page::Settings => settings_view::show(
                        ui,
                        self.lang,
                        &mut self.settings,
                        &self.api,
                        &mut self.toasts,
                    ),
                }
            });
    }

    fn close_modal(&mut self, ctx: &egui::Context) {
        if self.close_prompt.is_none() {
            return;
        }
        let snapshot = crate::gui_desktop::current_tray_snapshot();
        let mut picked = None;
        egui::Window::new(self.lang.pick("Close window", "Tutup jendela"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(crate::gui_desktop::exit_confirmation_message(&snapshot));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if self.tray.is_some()
                        && ui
                            .button(self.lang.pick("Hide to tray", "Sembunyikan ke tray"))
                            .clicked()
                    {
                        picked = Some(CloseChoice::Hide);
                    }
                    if widgets::accent_button(ui, true, self.lang.pick("Exit", "Keluar")).clicked()
                    {
                        picked = Some(CloseChoice::Exit);
                    }
                    if ui.button(self.lang.pick("Cancel", "Batal")).clicked() {
                        picked = Some(CloseChoice::Cancel);
                    }
                });
            });
        if let Some(choice) = picked {
            self.resolve_close_prompt(ctx, choice);
        } else if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.resolve_close_prompt(ctx, CloseChoice::Cancel);
        }
    }
}

impl eframe::App for NativeApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.fit_window(ctx);
        self.handle_shutdown(ctx);
        self.poll_tray(ctx);
        self.poll_api(ctx);
        self.maybe_poll(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_shutdown(&ctx);
        self.handle_close_request(&ctx);
        self.poll_api(&ctx);
        self.maybe_poll(&ctx);

        egui::Panel::top("ddg-top-bar").show(ui, |ui| {
            self.top_bar(ui);
        });
        let wide = ui.available_width() >= RAIL_BREAKPOINT;
        if wide {
            egui::Panel::left("ddg-rail")
                .resizable(false)
                .exact_size(RAIL_WIDTH)
                .show(ui, |ui| {
                    self.rail(ui);
                });
        } else {
            egui::Panel::top("ddg-compact-nav").show(ui, |ui| {
                self.compact_nav(ui);
            });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            self.content(ui);
        });
        self.close_modal(&ctx);
        self.toasts.draw(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let prefs = serde_json::json!({
            "language": self.lang.name(),
            "theme": self.theme.name(),
            "settingsMode": self.settings.mode_name(),
            "logFollow": self.log_follow,
        });
        let Some(path) = prefs_path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&prefs) {
            let _ = std::fs::write(path, bytes);
        }
    }
}

// ---------------------------------------------------------------------
// Shell widgets
// ---------------------------------------------------------------------

/// Brand lockup: accent mark, name and caption.
fn brand(ui: &mut egui::Ui, p: theme::Palette, logo: Option<&egui::TextureHandle>) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(11),
        egui::Stroke::new(1.0, p.border_accent()),
        egui::StrokeKind::Inside,
    );
    match logo {
        Some(logo) => {
            ui.painter().image(
                logo.id(),
                rect.shrink(2.0),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        None => {
            let center = rect.center();
            ui.painter().line_segment(
                [
                    center + egui::vec2(0.0, -8.0),
                    center + egui::vec2(0.0, 4.0),
                ],
                egui::Stroke::new(2.0, p.accent),
            );
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    center + egui::vec2(-5.5, 2.0),
                    center + egui::vec2(5.5, 2.0),
                    center + egui::vec2(0.0, 8.5),
                ],
                p.accent,
                egui::Stroke::NONE,
            ));
            ui.painter().line_segment(
                [
                    center + egui::vec2(-7.5, 11.5),
                    center + egui::vec2(7.5, 11.5),
                ],
                egui::Stroke::new(2.0, p.accent),
            );
        }
    }
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Archive").size(15.0).strong());
            ui.label(
                egui::RichText::new("Relay")
                    .size(15.0)
                    .strong()
                    .color(p.accent),
            );
        });
        ui.label(
            egui::RichText::new("DISCORD MEDIA OPERATIONS")
                .size(11.0)
                .monospace()
                .color(p.muted),
        );
    });
}

/// Full-width rail navigation entry with an icon and an optional count.
fn nav_link(
    ui: &mut egui::Ui,
    page: Page,
    selected: bool,
    label: &str,
    count: Option<usize>,
) -> bool {
    let p = theme::current_palette();
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let background = if selected {
            theme::mix(p.panel, p.accent, 0.16)
        } else if response.hovered() {
            p.bg_raise()
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(10), background);
        let color = if selected { p.accent } else { p.text_soft() };
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 26.0, rect.center().y),
            egui::vec2(20.0, 20.0),
        );
        nav_icon(ui.painter(), icon_rect, page, color);
        ui.painter().text(
            egui::pos2(icon_rect.right() + 13.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(14.0),
            color,
        );
        if let Some(count) = count {
            let badge = egui::Rect::from_center_size(
                egui::pos2(rect.right() - 22.0, rect.center().y),
                egui::vec2(24.0, 18.0),
            );
            ui.painter()
                .rect_filled(badge, egui::CornerRadius::same(99), p.bg_track());
            ui.painter().text(
                badge.center(),
                egui::Align2::CENTER_CENTER,
                count.to_string(),
                egui::FontId::monospace(11.0),
                p.muted,
            );
        }
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response.clicked()
}

/// Small hand-drawn icons for the rail (no icon font needed).
fn nav_icon(painter: &egui::Painter, rect: egui::Rect, page: Page, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.6, color);
    match page {
        Page::Dashboard => {
            let size = egui::vec2(7.0, 7.0);
            for offset in [
                egui::vec2(-5.0, -5.0),
                egui::vec2(5.0, -5.0),
                egui::vec2(-5.0, 5.0),
                egui::vec2(5.0, 5.0),
            ] {
                let cell = egui::Rect::from_center_size(rect.center() + offset, size);
                painter.rect_stroke(
                    cell,
                    egui::CornerRadius::same(2),
                    stroke,
                    egui::StrokeKind::Inside,
                );
            }
        }
        Page::Activity => {
            let points = [
                (-9.0, 1.0),
                (-5.0, 1.0),
                (-2.0, -7.0),
                (2.0, 8.0),
                (5.0, 1.0),
                (9.0, 1.0),
            ]
            .iter()
            .map(|(x, y)| rect.center() + egui::vec2(*x, *y))
            .collect();
            painter.add(egui::Shape::line(points, stroke));
        }
        Page::Console => {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(4),
                stroke,
                egui::StrokeKind::Inside,
            );
            let center = rect.center();
            painter.add(egui::Shape::line(
                vec![
                    center + egui::vec2(-5.0, -3.0),
                    center + egui::vec2(-2.0, 0.0),
                    center + egui::vec2(-5.0, 3.0),
                ],
                stroke,
            ));
            painter.line_segment(
                [center + egui::vec2(1.0, 3.0), center + egui::vec2(6.0, 3.0)],
                stroke,
            );
        }
        Page::Settings => {
            painter.circle_stroke(rect.center(), 3.0, stroke);
            for index in 0..8 {
                let angle = index as f32 * std::f32::consts::TAU / 8.0;
                let direction = egui::vec2(angle.cos(), angle.sin());
                painter.line_segment(
                    [
                        rect.center() + direction * 5.0,
                        rect.center() + direction * 8.5,
                    ],
                    stroke,
                );
            }
        }
    }
}

/// Vertical gradient plus a soft ambient glow behind the content, like the
/// dashboard's layered page background.
fn paint_page_background(ui: &egui::Ui) {
    let p = theme::current_palette();
    let rect = ui.max_rect();
    let top = theme::mix(p.page, p.accent, 0.035);
    let bottom = theme::mix(p.page, egui::Color32::BLACK, 0.18);
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 2, 3);
    ui.painter().add(egui::Shape::mesh(mesh));
    for step in 0..6 {
        ui.painter().circle_filled(
            rect.left_top() + egui::vec2(60.0, 0.0),
            70.0 + step as f32 * 55.0,
            theme::alpha(p.accent, 3),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_pick_returns_both_variants() {
        assert_eq!(Lang::En.pick("Save", "Simpan"), "Save");
        assert_eq!(Lang::Id.pick("Save", "Simpan"), "Simpan");
    }

    /// Interactive lifecycle check: opens a real window, then shuts it
    /// down. Ignored by default (the offline script skips it unless
    /// `-IncludeDesktopWindow` is passed).
    #[test]
    #[ignore = "opens a real desktop window"]
    #[cfg(windows)]
    fn desktop_gui_window_lifecycle() {
        assert!(launch("http://127.0.0.1:1"), "window did not open");
        std::thread::sleep(Duration::from_secs(2));
        shutdown();
        let deadline = Instant::now() + Duration::from_secs(15);
        while RUNNING.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !RUNNING.load(Ordering::SeqCst),
            "window thread did not stop"
        );
    }

    // ---- headless render audit -------------------------------------

    const SIZES: [(f32, f32); 3] = [(820.0, 560.0), (1200.0, 800.0), (1920.0, 1080.0)];

    fn sample_status() -> serde_json::Value {
        serde_json::json!({
            "version": crate::config::PROJECT_VERSION,
            "startupIssue": "settings saved; restart the application to apply every option",
            "uptimeSeconds": 3725,
            "runtime": {"state": "running"},
            "bot": {"ready": true, "guildCount": 6, "username": "ArchiveBot"},
            "downloads": {
                "total": 1234,
                "workers": 4,
                "queued": 2,
                "inFlight": 3,
                "queueStopped": false,
                "lastDownload": "2026-12-16T10:00:00Z",
                "lastMessage": "2026-12-16T10:01:00Z"
            },
            "history": {
                "waiting": 1,
                "running": 2,
                "completed": 7,
                "failed": 1,
                "jobs": [
                    {
                        "channelId": "123456789012345678",
                        "status": "Currently Downloading...",
                        "origin": "user#1",
                        "before": "",
                        "since": "",
                        "downloadCount": 10,
                        "downloadSize": 1048576,
                        "added": "2026-12-16T09:00:00Z",
                        "updated": "2026-12-16T10:00:00Z"
                    },
                    {
                        "channelId": "223456789012345678",
                        "status": "COMPLETE: No More Messages",
                        "origin": "user#2",
                        "downloadCount": 3,
                        "downloadSize": 2048,
                        "added": "",
                        "updated": ""
                    },
                    {
                        "channelId": "323456789012345678",
                        "status": "ERROR: Message Requests Failed",
                        "origin": "user#3",
                        "downloadCount": 0,
                        "downloadSize": 0,
                        "added": "",
                        "updated": ""
                    }
                ]
            },
            "config": {
                "file": "D:\\archive\\settings.json",
                "watchSettings": true,
                "downloadTimeout": 60,
                "downloadRetryMax": 3,
                "maxFileSize": 104857600,
                "historyMaxJobs": 2,
                "boundChannels": 4,
                "boundCategories": 1,
                "boundServers": 2,
                "boundUsers": 3
            }
        })
    }

    fn sample_config() -> serde_json::Value {
        serde_json::json!({
            "credentials": {
                "token": "",
                "email": "",
                "password": "",
                "twitterEnabled": false,
                "twitterUsername": "",
                "twitterPassword": "",
                "twitter2FA": "",
                "twitterAuthToken": "",
                "twitterCT0": "",
                "twitterProxy": "",
                "instagramEnabled": false,
                "instagramUsername": "",
                "instagramPassword": "",
                "instagramTOTP": "",
                "instagramProxy": "",
                "instagramProxyInsecure": false,
                "instagramProxyForceHTTP2": false,
                "flickrApiKey": ""
            },
            "admins": ["123456789012345678"],
            "adminChannels": [],
            "guiEnabled": true,
            "guiAddress": "127.0.0.1:7744",
            "guiOpenBrowser": true,
            "guiAutoStart": false,
            "guiCloseToTray": true,
            "guiStartMinimized": false,
            "watchSettings": true,
            "downloadWorkers": 4,
            "downloadQueueSize": 16,
            "downloadTimeout": 60,
            "downloadRetryMax": 3,
            "downloadMaxFileSize": 104857600,
            "discordTimeout": 60,
            "historyMaxJobs": 2,
            "historyRequestCount": 100,
            "historyRequestDelay": 1000,
            "save": true,
            "saveImages": true,
            "saveVideos": true,
            "saveAudioFiles": true,
            "saveTextFiles": true,
            "saveOtherFiles": true,
            "subfolders": ["{{fileType}}"],
            "filenameFormat": "{{date}}_{{file}}",
            "presenceEnabled": false,
            "presenceStatus": "online",
            "presenceType": 0,
            "presenceLabel": "",
            "logOutput": "",
            "all": {"destination": "D:\\archive", "enabled": true, "save": true},
            "users": [{"user": "123456789012345678", "destination": "D:\\archive\\users", "enabled": true, "save": true}],
            "servers": [{"server": "223456789012345678", "destination": "D:\\archive\\server", "subfolders": ["{{channelName}}", "{{fileType}}"], "enabled": true, "save": true}],
            "categories": [],
            "channels": [{"server": "223456789012345678", "channel": "323456789012345678", "destination": "D:\\archive\\server", "subfolders": ["{{channelName}}", "{{fileType}}"], "enabled": true, "save": true}],
            "filters": {"blockedExtensions": [], "allowedExtensions": []},
            "_constants": {}
        })
    }

    fn api() -> ApiClient {
        ApiClient::new("http://127.0.0.1:1".to_string(), "token".to_string(), || {})
    }

    /// Run one headless egui frame and return the number of painted shapes.
    /// Panics (with the size in the message) if the page paints nothing.
    fn render(width: f32, height: f32, mut add: impl FnMut(&mut egui::Ui)) -> usize {
        let ctx = egui::Context::default();
        theme::apply(&ctx, ThemePreset::Midnight);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| add(ui));
        // No painting backend in a headless test: acknowledge the texture
        // deltas so dropping them does not panic.
        output.textures_delta.clear();
        assert!(
            !output.shapes.is_empty(),
            "nothing painted at {width}x{height}"
        );
        output.shapes.len()
    }

    #[test]
    fn dashboard_renders_at_every_size_and_language() {
        for lang in [Lang::En, Lang::Id] {
            for (width, height) in SIZES {
                let api = api();
                let status = Some(sample_status());
                let mut state = status_view::StatusState::default();
                let shapes = render(width, height, |ui| {
                    status_view::dashboard(ui, lang, &mut state, &status, &None, &api);
                });
                assert!(shapes > 10, "dashboard too empty: {shapes} shapes");
            }
        }
    }

    #[test]
    fn activity_renders_at_every_size() {
        for (width, height) in SIZES {
            let api = api();
            let status = Some(sample_status());
            let mut state = status_view::StatusState::default();
            let shapes = render(width, height, |ui| {
                status_view::activity(ui, Lang::En, &mut state, &status, &None, &api);
            });
            assert!(shapes > 10, "activity too empty: {shapes} shapes");
        }
    }

    /// Hostile/malformed payloads must never panic a view: numeric extremes
    /// (i64::MIN/MAX), wrong JSON types, invalid timestamps and non-string
    /// job fields are all read defensively.
    #[test]
    fn views_survive_malformed_status_and_config_payloads() {
        let status = serde_json::json!({
            "version": null,
            "startupIssue": 42,
            "uptimeSeconds": -9,
            "runtime": {"state": 123},
            "bot": {"ready": "yes", "guildCount": i64::MIN, "username": null},
            "downloads": {
                "total": i64::MIN,
                "workers": -1,
                "queued": i64::MAX,
                "inFlight": i64::MAX,
                "queueStopped": "no",
                "lastDownload": "not-a-date",
                "lastMessage": ""
            },
            "history": {
                "waiting": -1,
                "running": i64::MIN,
                "completed": i64::MAX,
                "failed": 1,
                "jobs": [
                    null,
                    {},
                    {
                        "channelId": "チャンネル🎉",
                        "status": 5,
                        "origin": null,
                        "updated": "garbage",
                        "downloadCount": "x",
                        "downloadSize": -1
                    }
                ]
            },
            "config": {
                "file": null,
                "watchSettings": "on",
                "downloadTimeout": -1,
                "downloadRetryMax": -2,
                "maxFileSize": i64::MIN,
                "historyMaxJobs": i64::MAX,
                "boundChannels": -1,
                "boundCategories": 0,
                "boundServers": 0,
                "boundUsers": 0
            }
        });
        let api = api();
        for (width, height) in SIZES {
            let mut state = status_view::StatusState::default();
            state.observe(&status);
            render(width, height, |ui| {
                status_view::dashboard(
                    ui,
                    Lang::Id,
                    &mut state,
                    &Some(status.clone()),
                    &Some("boom".to_string()),
                    &api,
                );
            });
            let mut state = status_view::StatusState::default();
            state.observe(&status);
            render(width, height, |ui| {
                status_view::activity(
                    ui,
                    Lang::En,
                    &mut state,
                    &Some(status.clone()),
                    &None,
                    &api,
                );
            });

            let mut settings = settings_view::SettingsState::default();
            settings.on_config(serde_json::json!({
                "config": {
                    "credentials": 5,
                    "servers": "x",
                    "channels": null,
                    "downloadWorkers": "many",
                    "_constants": []
                },
                "templates": [],
                "secretFields": {"credentials.token": "yes"},
                "file": 7
            }));
            let mut toasts = ToastStack::default();
            render(width, height, |ui| {
                settings_view::show(ui, Lang::Id, &mut settings, &api, &mut toasts);
            });
        }
    }

    #[test]
    fn console_renders_a_thousand_lines() {
        let api = api();
        let mut lines: Vec<String> = (0..1000)
            .map(|index| {
                format!(
                    "2026/12/16 12:{:02}:00 discord:{}: [HTTP] download {} failed: retry",
                    index % 60,
                    index % 7,
                    index
                )
            })
            .collect();
        let mut follow = true;
        for (width, height) in SIZES {
            render(width, height, |ui| {
                console_view::show(ui, Lang::En, &mut lines, &None, &mut follow, &api);
            });
        }
    }

    /// Regression guard for the settings page: the category navigation must
    /// stay left of the editor title (a Frame inside a horizontal layout once
    /// made every nav entry overflow into the editor).
    #[test]
    fn settings_navigation_stays_left_of_the_editor() {
        let api = api();
        let mut state = settings_view::SettingsState::default();
        state.on_config(serde_json::json!({
            "config": sample_config(),
            "templates": sample_config(),
            "secretFields": {"credentials.token": true},
            "file": "settings.json"
        }));
        state.set_category("access");
        let mut toasts = ToastStack::default();
        let ctx = egui::Context::default();
        theme::apply(&ctx, ThemePreset::Midnight);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            settings_view::show(ui, Lang::En, &mut state, &api, &mut toasts);
        });
        output.textures_delta.clear();
        let mut nav = None;
        let mut title = None;
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let content = text.galley.text();
                if content.starts_with("01  Access") {
                    nav = Some(text.visual_bounding_rect());
                } else if content == "Access & accounts" {
                    title = Some(text.visual_bounding_rect());
                }
            }
        }
        let nav = nav.expect("navigation entry");
        let title = title.expect("editor title");
        assert!(
            nav.right() < title.left(),
            "navigation {nav:?} overlaps editor title {title:?}"
        );
    }

    /// Find the centre of the first painted text containing `needle`.
    fn find_text(output: &egui::FullOutput, needle: &str) -> Option<egui::Pos2> {
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape
                && text.galley.text().contains(needle)
            {
                return Some(text.visual_bounding_rect().center());
            }
        }
        None
    }

    /// Real interaction check: click the Settings mode switch and a category
    /// entry, then verify the state actually changed.
    #[test]
    fn settings_controls_react_to_clicks() {
        let api = api();
        let mut state = settings_view::SettingsState::default();
        state.on_config(serde_json::json!({
            "config": sample_config(),
            "templates": sample_config(),
            "secretFields": {"credentials.token": true},
            "file": "settings.json"
        }));
        state.set_category("access");
        let mut toasts = ToastStack::default();
        let ctx = egui::Context::default();
        theme::apply(&ctx, ThemePreset::Midnight);
        let size = egui::vec2(1200.0, 800.0);
        let run = |state: &mut settings_view::SettingsState,
                       toasts: &mut ToastStack,
                       events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                settings_view::show(ui, Lang::En, state, &api, toasts);
            });
            output.textures_delta.clear();
            output
        };

        let output = run(&mut state, &mut toasts, Vec::new());
        let pos = find_text(&output, "Advanced").expect("Advanced button");
        run(
            &mut state,
            &mut toasts,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ],
        );
        assert_eq!(state.mode_name(), "advanced", "mode switch did not react");

        let output = run(&mut state, &mut toasts, Vec::new());
        let pos = find_text(&output, "02  Application").expect("category entry");
        run(
            &mut state,
            &mut toasts,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ],
        );
        assert_eq!(state.category(), Some("program"), "nav did not react");
    }

    #[test]
    fn settings_renders_every_category_at_every_size() {
        for lang in [Lang::En, Lang::Id] {
            for (width, height) in SIZES {
                let api = api();
                let mut state = settings_view::SettingsState::default();
                state.on_config(serde_json::json!({
                    "config": sample_config(),
                    "templates": sample_config(),
                    "secretFields": {"credentials.token": true, "instagramPassword": true},
                    "file": "D:\\archive\\settings.json"
                }));
                let mut toasts = ToastStack::default();
                for mode in ["normal", "advanced"] {
                    state.set_mode_name(mode);
                    for category in [
                        "access",
                        "program",
                        "discord",
                        "downloads",
                        "storage",
                        "history",
                        "sources",
                        "media",
                        "forwarding",
                        "presence",
                        "logging",
                        "paths",
                        "advanced",
                    ] {
                        state.set_category(category);
                        render(width, height, |ui| {
                            settings_view::show(ui, lang, &mut state, &api, &mut toasts);
                        });
                    }
                }
            }
        }
    }
}
