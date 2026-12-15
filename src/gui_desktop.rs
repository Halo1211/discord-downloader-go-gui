//! Port of the Go desktop window (`gui_desktop_windows.go`): a native
//! tao window hosting a wry (WebView2) view of the dashboard, plus a
//! system-tray icon (`tray-icon`/`muda`) when closing to the tray is
//! enabled.
//!
//! Behaviour mirrors the Go version:
//! * [`launch_desktop_gui`] spins the window up on a dedicated thread
//!   (tao `with_any_thread`, like Go's `LockOSThread` goroutine), blocks
//!   until the window is ready, and returns whether it was created. The
//!   event loop keeps running on that thread.
//! * The window starts hidden when start-minimised is set and a tray icon
//!   is available; left-clicking (or double-clicking) the tray icon shows
//!   it, right-clicking opens a menu with the runtime/download status, a
//!   show/hide toggle, and an exit item guarded by a confirmation prompt.
//! * Closing the window while a tray icon exists prompts for
//!   hide-to-tray vs exit vs cancel; without a tray, closing destroys the
//!   window and asks the application to exit, like Go signalling its main
//!   loop. An exit requested from the window is delivered through the
//!   handler installed with [`set_desktop_exit_handler`], falling back to
//!   [`crate::gui::shutdown_gui`] on the captured tokio runtime.
//! * [`shutdown_desktop_gui`] asks the loop to destroy the window from any
//!   thread and returns immediately.
//!
//! On non-Windows platforms there is no native window: launch returns
//! `false` (the caller falls back to the system browser) and shutdown is
//! a no-op, matching `gui_desktop_other.go`. The tray balloon notice the
//! Go version shows on first hide has no tray-icon equivalent and is
//! omitted; the window/tray behaviour around it is unchanged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

/// Set by [`shutdown_desktop_gui`] (and by a UI-confirmed exit) so the
/// window thread does not signal the application twice. Mirrors Go
/// `desktopGUIStopping`.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Whether the window is currently shown. Used by the tray toggle label.
static WINDOW_VISIBLE: AtomicBool = AtomicBool::new(false);
/// Whether this process is already inside a launch.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Guards the one-shot application-exit signal per launch.
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

type ExitHandler = Arc<dyn Fn() + Send + Sync + 'static>;

static EXIT_HANDLER: LazyLock<parking_lot::RwLock<Option<ExitHandler>>> =
    LazyLock::new(|| parking_lot::RwLock::new(None));

/// Install the callback invoked when the user exits the application from
/// the desktop window (close prompt "Exit" or tray menu "Exit...").
/// The lead wires this to the main loop's shutdown signal (Go's
/// `loop <- os.Interrupt`); without a handler, exit falls back to
/// [`crate::gui::shutdown_gui`] on the runtime captured at launch.
pub fn set_desktop_exit_handler<F>(handler: F)
where
    F: Fn() + Send + Sync + 'static,
{
    *EXIT_HANDLER.write() = Some(Arc::new(handler));
}

/// Launches the native desktop window on a dedicated thread and blocks
/// until it is ready (or failed), mirroring Go `launchDesktopGUI`.
/// Returns `false` on non-Windows and when the window cannot be created,
/// so the caller falls back to the system browser.
pub fn launch_desktop_gui(url: &str) -> bool {
    #[cfg(not(windows))]
    {
        let _ = url;
        false
    }
    #[cfg(windows)]
    {
        platform::launch(url)
    }
}

/// Destroys the desktop window, if any, mirroring Go
/// `shutdownDesktopGUI`. Safe to call when nothing is running.
pub fn shutdown_desktop_gui() {
    if STOPPING.swap(true, Ordering::AcqRel) {
        return;
    }
    #[cfg(windows)]
    platform::send_shutdown();
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock, OnceLock};

    use parking_lot::Mutex;
    use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
    use tao::platform::run_return::EventLoopExtRunReturn;
    use tao::platform::windows::{
        EventLoopBuilderExtWindows, MonitorHandleExtWindows, WindowExtWindows,
    };
    use tao::window::{Window, WindowBuilder};
    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
    use wry::WebViewBuilder;

    use super::{EXIT_HANDLER, EXIT_REQUESTED, RUNNING, STOPPING, WINDOW_VISIBLE};

    const WINDOW_TITLE: &str = "Discord Downloader Go";
    /// Preferred initial inner size; shrunk to fit the work area (below)
    /// on smaller displays instead of always being used verbatim.
    const WINDOW_WIDTH: f64 = 1440.0;
    const WINDOW_HEIGHT: f64 = 900.0;
    /// Preferred minimum inner size. On very small work areas the
    /// effective minimum is lowered proportionally (see
    /// [`initial_window_geometry`]) so it can never force the window
    /// larger than the screen it starts on.
    const MIN_WIDTH: f64 = 980.0;
    const MIN_HEIGHT: f64 = 680.0;
    /// Gap in logical pixels between the work-area edge and the outer
    /// window edge on each side.
    const WINDOW_MARGIN_X: f64 = 16.0;
    const WINDOW_MARGIN_Y: f64 = 12.0;
    /// Allowance for the non-client frame (side borders / resize grips,
    /// caption bar) in logical pixels. `with_inner_size` sizes the client
    /// area, so the frame must be reserved on top of the inner size for
    /// the outer window to stay inside the work area.
    const FRAME_WIDTH_ALLOWANCE: f64 = 16.0;
    const FRAME_HEIGHT_ALLOWANCE: f64 = 48.0;
    /// When the work area cannot hold the preferred minimum size, the
    /// effective minimum is this fraction of the (already fitted)
    /// initial inner size, so the window stays resizable downwards.
    const SMALL_WORK_AREA_MIN_FRACTION: f64 = 0.85;
    const TRAY_TOOLTIP: &str = "Discord Downloader Go - click to open, right-click for menu";
    const MENU_TOGGLE_ID: &str = "ddg-menu-toggle";
    const MENU_EXIT_ID: &str = "ddg-menu-exit";
    /// `IDI_APPLICATION`, the stock icon the Go version loads.
    const IDI_APPLICATION: usize = 32512;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut c_void,
            text: *const u16,
            caption: *const u16,
            u_type: u32,
        ) -> i32;
        fn LoadIconW(hinstance: *mut c_void, icon_name: *const u16) -> *mut c_void;
        fn GetMonitorInfoW(hmonitor: *mut c_void, info: *mut MonitorInfoW) -> i32;
    }

    /// Win32 `RECT` in physical pixels.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    /// Win32 `MONITORINFO` (the part of `MONITORINFOEXW` we need).
    /// `work` is the work area: the monitor rectangle minus the taskbar
    /// and any appbars, unlike `monitor` which spans the full display.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct MonitorInfoW {
        cb_size: u32,
        monitor: WinRect,
        work: WinRect,
        flags: u32,
    }

    const MB_YESNOCANCEL: u32 = 0x3;
    const MB_YESNO: u32 = 0x4;
    const MB_ICONQUESTION: u32 = 0x20;
    const MB_TASKMODAL: u32 = 0x2000;
    const IDYES: i32 = 6;
    const IDNO: i32 = 7;

    /// User events routed into the tao event loop from the tray/menu
    /// handlers and from [`super::shutdown_desktop_gui`].
    #[derive(Debug)]
    enum DesktopEvent {
        Tray(TrayIconEvent),
        Menu(MenuEvent),
        Shutdown,
    }

    static PROXY: LazyLock<Mutex<Option<EventLoopProxy<DesktopEvent>>>> =
        LazyLock::new(|| Mutex::new(None));
    static TOKIO_HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();
    static HANDLERS_INSTALLED: AtomicBool = AtomicBool::new(false);
    static TRAY_PRESENT: AtomicBool = AtomicBool::new(false);

    pub fn send_shutdown() {
        forward(DesktopEvent::Shutdown);
    }

    fn forward(event: DesktopEvent) {
        if let Some(proxy) = PROXY.lock().clone() {
            let _ = proxy.send_event(event);
        }
    }

    /// Tray/menu events arrive on arbitrary threads; both single-handler
    /// registrations forward into the loop through the current proxy, so
    /// a later launch (new proxy) keeps working without re-registering.
    fn install_event_handlers() {
        if HANDLERS_INSTALLED.swap(true, Ordering::AcqRel) {
            return;
        }
        TrayIconEvent::set_event_handler(Some(|event| forward(DesktopEvent::Tray(event))));
        MenuEvent::set_event_handler(Some(Arc::new(|event| {
            forward(DesktopEvent::Menu(event));
        })));
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum CloseChoice {
        Cancel,
        Hide,
        Exit,
    }

    /// Go `desktopCloseChoiceFromButton`: Yes/hide-button hides, No/
    /// exit-button exits, everything else (including Cancel) cancels.
    pub fn close_choice_from_button(button: i32) -> CloseChoice {
        match button {
            100 | IDYES => CloseChoice::Hide,
            101 | IDNO => CloseChoice::Exit,
            _ => CloseChoice::Cancel,
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct TraySnapshot {
        pub runtime: String,
        pub active: i64,
        pub queued: i64,
        pub visible: bool,
    }

    pub fn current_tray_snapshot() -> TraySnapshot {
        let mut snapshot = TraySnapshot {
            runtime: crate::gui::get_gui_runtime_state(),
            visible: WINDOW_VISIBLE.load(Ordering::SeqCst),
            ..TraySnapshot::default()
        };
        if let Some(manager) = crate::download_manager::current_download_manager() {
            let stats = manager.stats();
            snapshot.queued = stats.queued as i64;
            snapshot.active = (stats.in_flight as i64 - stats.queued as i64).max(0);
        }
        snapshot
    }

    /// Go `desktopTrayStatusLabel` wording, verbatim.
    pub fn tray_status_label(snapshot: &TraySnapshot) -> String {
        match snapshot.runtime.as_str() {
            "waiting" => "Status: waiting for Start".to_string(),
            "initializing" | "starting" => "Status: starting".to_string(),
            "stopping" => "Status: stopping".to_string(),
            "running" => {
                if snapshot.active > 0 || snapshot.queued > 0 {
                    format!(
                        "Status: running - {} active, {} queued",
                        snapshot.active, snapshot.queued
                    )
                } else {
                    "Status: running - no transfers".to_string()
                }
            }
            other => {
                if other.is_empty() {
                    "Status: unknown".to_string()
                } else {
                    format!("Status: {other}")
                }
            }
        }
    }

    /// Go `desktopTrayToggleLabel` wording, verbatim.
    pub fn tray_toggle_label(visible: bool) -> &'static str {
        if visible {
            "Hide window"
        } else {
            "Show window"
        }
    }

    /// Go `desktopExitConfirmationMessage` wording, verbatim.
    pub fn exit_confirmation_message(snapshot: &TraySnapshot) -> String {
        if snapshot.active > 0 || snapshot.queued > 0 {
            format!(
                "There are still {} active and {} queued downloads. Exiting will safely stop the application and those transfers.",
                snapshot.active, snapshot.queued
            )
        } else {
            "The application, Discord connection, and download processes will be stopped safely."
                .to_string()
        }
    }

    /// Initial window geometry in logical pixels, derived from one
    /// monitor's work area (physical rect already divided by the
    /// monitor scale factor by the caller).
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct InitialWindowGeometry {
        pub inner_width: f64,
        pub inner_height: f64,
        pub min_inner_width: f64,
        pub min_inner_height: f64,
        pub position_x: f64,
        pub position_y: f64,
    }

    fn sanitize_scale(scale: f64) -> f64 {
        if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        }
    }

    /// Computes the initial inner size, minimum inner size, and outer
    /// position for a window centred in the given logical work area.
    ///
    /// BUGFIX: the window previously always started at a fixed
    /// 1440x900 with a 980x680 minimum, centred on the full monitor
    /// rectangle. On 1024x768 / 1280x720 displays (and at 125%/150%
    /// DPI, where the logical work area is smaller still) that
    /// overflowed the screen and hid the taskbar area; centring also
    /// ignored the taskbar and any non-(0,0) monitor origin. The
    /// preferred size is now capped at the work area minus margins
    /// and a frame allowance, the minimum is lowered proportionally
    /// when the preferred minimum cannot fit, and the position is
    /// centred within the work area itself.
    pub fn initial_window_geometry(
        work_left: f64,
        work_top: f64,
        work_width: f64,
        work_height: f64,
    ) -> InitialWindowGeometry {
        let work_left = if work_left.is_finite() {
            work_left
        } else {
            0.0
        };
        let work_top = if work_top.is_finite() { work_top } else { 0.0 };
        let work_width = if work_width.is_finite() && work_width > 0.0 {
            work_width
        } else {
            0.0
        };
        let work_height = if work_height.is_finite() && work_height > 0.0 {
            work_height
        } else {
            0.0
        };

        let max_inner_width = (work_width - 2.0 * WINDOW_MARGIN_X - FRAME_WIDTH_ALLOWANCE).max(1.0);
        let max_inner_height =
            (work_height - 2.0 * WINDOW_MARGIN_Y - FRAME_HEIGHT_ALLOWANCE).max(1.0);
        let inner_width = WINDOW_WIDTH.min(max_inner_width);
        let inner_height = WINDOW_HEIGHT.min(max_inner_height);

        let min_inner_width = MIN_WIDTH.min(inner_width * SMALL_WORK_AREA_MIN_FRACTION);
        let min_inner_height = MIN_HEIGHT.min(inner_height * SMALL_WORK_AREA_MIN_FRACTION);

        let outer_width = inner_width + FRAME_WIDTH_ALLOWANCE;
        let outer_height = inner_height + FRAME_HEIGHT_ALLOWANCE;
        InitialWindowGeometry {
            inner_width,
            inner_height,
            min_inner_width,
            min_inner_height,
            position_x: work_left + ((work_width - outer_width) / 2.0).max(0.0),
            position_y: work_top + ((work_height - outer_height) / 2.0).max(0.0),
        }
    }

    /// Physical work-area rect `(left, top, width, height)` for a
    /// monitor via `GetMonitorInfoW`/`rcWork`, or `None` when Win32
    /// cannot report it (the caller then falls back to the full
    /// monitor rectangle from tao).
    fn work_area_physical(monitor: &tao::monitor::MonitorHandle) -> Option<(i32, i32, u32, u32)> {
        let mut info = MonitorInfoW {
            cb_size: std::mem::size_of::<MonitorInfoW>() as u32,
            ..MonitorInfoW::default()
        };
        let ok = unsafe {
            GetMonitorInfoW(
                monitor.hmonitor() as *mut c_void,
                &mut info as *mut MonitorInfoW,
            )
        };
        if ok == 0 {
            return None;
        }
        let work = info.work;
        let width = work.right.checked_sub(work.left)?;
        let height = work.bottom.checked_sub(work.top)?;
        if width <= 0 || height <= 0 {
            return None;
        }
        Some((work.left, work.top, width as u32, height as u32))
    }

    /// Safety net after the window exists: shrinks the inner size by
    /// any amount the real frame pushes the outer window past the
    /// work area, then centres the outer rect in the work area using
    /// the measured (physical) sizes, so DPI/frame estimation errors
    /// in [`initial_window_geometry`] cannot clip the window.
    fn fit_window_to_work_area(window: &Window, work: (i32, i32, u32, u32)) {
        let (work_left, work_top, work_width, work_height) = work;
        let outer = window.outer_size();
        if outer.width > work_width || outer.height > work_height {
            let inner = window.inner_size();
            let new_width = inner
                .width
                .saturating_sub(outer.width.saturating_sub(work_width))
                .max(1);
            let new_height = inner
                .height
                .saturating_sub(outer.height.saturating_sub(work_height))
                .max(1);
            window.set_inner_size(PhysicalSize::new(new_width, new_height));
        }
        let outer = window.outer_size();
        let x = work_left + ((work_width.saturating_sub(outer.width) / 2) as i32);
        let y = work_top + ((work_height.saturating_sub(outer.height) / 2) as i32);
        window.set_outer_position(PhysicalPosition::new(x, y));
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn message_box(owner: Option<isize>, text: &str, caption: &str, flags: u32) -> i32 {
        let text = wide(text);
        let caption = wide(caption);
        unsafe {
            MessageBoxW(
                owner
                    .map(|hwnd| hwnd as *mut c_void)
                    .unwrap_or(std::ptr::null_mut()),
                text.as_ptr(),
                caption.as_ptr(),
                flags,
            )
        }
    }

    /// Modal hide/exit/cancel prompt shown when the window close button
    /// is pressed with a tray icon present (Go `promptDesktopCloseChoice`;
    /// the TaskDialog command links have no wry/tao equivalent, so the
    /// MessageBox fallback wording and button mapping are used directly,
    /// with the Yes/No mapping spelled out in the text).
    fn prompt_close_choice(window: &Window) -> CloseChoice {
        let result = message_box(
            Some(window.hwnd()),
            "Hiding keeps downloads and the Discord connection running. Exit stops the application safely.\n\nYes = Hide to tray\nNo = Exit the application\nCancel = return to the application.",
            "Tutup Discord Downloader Go?",
            MB_YESNOCANCEL | MB_ICONQUESTION | MB_TASKMODAL,
        );
        close_choice_from_button(result)
    }

    /// Go `promptDesktopExitConfirmation`: Yes confirms the exit.
    fn prompt_exit_confirmation(window: &Window, snapshot: &TraySnapshot) -> bool {
        let result = message_box(
            Some(window.hwnd()),
            &exit_confirmation_message(snapshot),
            "Exit Discord Downloader Go?",
            MB_YESNO | MB_ICONQUESTION | MB_TASKMODAL,
        );
        result == IDYES
    }

    fn stock_icon() -> Option<tray_icon::Icon> {
        let handle = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16) };
        if handle.is_null() {
            None
        } else {
            Some(tray_icon::Icon::from_handle(handle as isize))
        }
    }

    struct TrayMenuItems {
        status: MenuItem,
        toggle: MenuItem,
    }

    impl TrayMenuItems {
        fn refresh(&self) {
            let snapshot = current_tray_snapshot();
            self.status.set_text(tray_status_label(&snapshot));
            self.toggle.set_text(tray_toggle_label(snapshot.visible));
        }
    }

    /// Builds the tray icon together with its menu handles. The pair
    /// stays on the window thread (both types are `!Send`) and is owned
    /// by the event-loop closure; dropping it removes the icon.
    fn create_tray() -> Option<(TrayIcon, TrayMenuItems)> {
        let snapshot = current_tray_snapshot();
        let status = MenuItem::new(tray_status_label(&snapshot), false, None);
        let toggle = MenuItem::with_id(
            MENU_TOGGLE_ID,
            tray_toggle_label(snapshot.visible),
            true,
            None,
        );
        let exit = MenuItem::with_id(MENU_EXIT_ID, "Exit the application...", true, None);
        let menu = Menu::new();
        let _ = menu.append(&status);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&toggle);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&exit);

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(TRAY_TOOLTIP)
            // The menu is shown manually after refreshing its labels,
            // mirroring Go rebuilding the popup menu on right-click.
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false);
        if let Some(icon) = stock_icon() {
            builder = builder.with_icon(icon);
        }
        match builder.build() {
            Ok(icon) => {
                TRAY_PRESENT.store(true, Ordering::SeqCst);
                Some((icon, TrayMenuItems { status, toggle }))
            }
            Err(err) => {
                tracing::warn!("Unable to create the tray icon: {err}");
                None
            }
        }
    }

    fn trigger_app_exit() {
        if EXIT_REQUESTED.swap(true, Ordering::AcqRel) {
            return;
        }
        // Clone out of the lock before invoking: a handler that re-enters
        // set_desktop_exit_handler would otherwise deadlock.
        let handler = EXIT_HANDLER.read().clone();
        if let Some(handler) = handler {
            handler();
            return;
        }
        if let Some(handle) = TOKIO_HANDLE.get() {
            handle.spawn(async {
                crate::gui::shutdown_gui().await;
            });
        }
    }

    fn request_exit(control_flow: &mut ControlFlow) {
        STOPPING.store(true, Ordering::SeqCst);
        trigger_app_exit();
        *control_flow = ControlFlow::Exit;
    }

    fn show_window(window: &Window) {
        window.set_visible(true);
        window.set_focus();
        WINDOW_VISIBLE.store(true, Ordering::SeqCst);
    }

    fn hide_window(window: &Window) {
        window.set_visible(false);
        WINDOW_VISIBLE.store(false, Ordering::SeqCst);
    }

    fn handle_tray_event(
        event: TrayIconEvent,
        window: &Window,
        tray: Option<&(TrayIcon, TrayMenuItems)>,
    ) {
        match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => show_window(window),
            TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            } => {
                if let Some((icon, items)) = tray {
                    items.refresh();
                    icon.show_menu();
                }
            }
            _ => {}
        }
    }

    /// Runs on the dedicated window thread. `ready` is signalled once the
    /// window (and tray, when enabled) exist, then the tao loop runs
    /// until shutdown or a UI exit path destroys the window.
    fn run_desktop(url: String, ready: std::sync::mpsc::SyncSender<bool>) {
        let close_to_tray = crate::gui::should_close_gui_to_tray();
        let start_hidden = crate::gui::should_start_gui_minimized() && close_to_tray;

        let mut builder = EventLoopBuilder::<DesktopEvent>::with_user_event();
        builder.with_any_thread(true);
        let mut event_loop = builder.build();
        let proxy = event_loop.create_proxy();
        *PROXY.lock() = Some(proxy.clone());
        install_event_handlers();

        // Size and centre the window inside the primary monitor's work
        // area (taskbar/appbars excluded, physical pixels converted to
        // logical pixels with the monitor DPI), so the initial window
        // fits smaller displays and scaled-DPI desktops. Falls back to
        // the full monitor rectangle, then to the preferred size.
        let monitor = event_loop.primary_monitor();
        let scale = monitor
            .as_ref()
            .map(|m| sanitize_scale(m.scale_factor()))
            .unwrap_or(1.0);
        let work_physical = monitor.as_ref().and_then(work_area_physical).or_else(|| {
            monitor.as_ref().map(|m| {
                let position = m.position();
                let size = m.size();
                (position.x, position.y, size.width, size.height)
            })
        });
        let geometry = work_physical.map(|(left, top, width, height)| {
            initial_window_geometry(
                left as f64 / scale,
                top as f64 / scale,
                width as f64 / scale,
                height as f64 / scale,
            )
        });
        let (inner_width, inner_height, min_width, min_height) = match geometry {
            Some(g) => (
                g.inner_width,
                g.inner_height,
                g.min_inner_width,
                g.min_inner_height,
            ),
            None => (WINDOW_WIDTH, WINDOW_HEIGHT, MIN_WIDTH, MIN_HEIGHT),
        };
        let mut window_builder = WindowBuilder::new()
            .with_title(WINDOW_TITLE)
            .with_inner_size(LogicalSize::new(inner_width, inner_height))
            .with_min_inner_size(LogicalSize::new(min_width, min_height))
            .with_visible(!start_hidden);
        if let Some(g) = geometry {
            window_builder =
                window_builder.with_position(LogicalPosition::new(g.position_x, g.position_y));
        }
        let window = match window_builder.build(&event_loop) {
            Ok(window) => window,
            Err(err) => {
                tracing::error!("Unable to create the desktop window: {err}");
                let _ = ready.send(false);
                return;
            }
        };
        if let Some(work) = work_physical {
            fit_window_to_work_area(&window, work);
        }
        let _webview = match WebViewBuilder::new().with_url(url).build(&window) {
            Ok(webview) => webview,
            Err(err) => {
                tracing::error!("Unable to create the desktop webview: {err}");
                let _ = ready.send(false);
                return;
            }
        };

        let tray_pack = if close_to_tray { create_tray() } else { None };
        let tray_created = tray_pack.is_some();
        if close_to_tray && !tray_created {
            crate::common::log_line(&crate::common::lg(
                "GUI",
                "Tray",
                crate::common::yellow,
                "Unable to create the Windows tray icon; closing the window will exit",
            ));
        }
        if start_hidden && !tray_created {
            window.set_visible(true);
        }
        WINDOW_VISIBLE.store(window.is_visible(), Ordering::SeqCst);
        let _ = ready.send(true);

        if STOPPING.load(Ordering::SeqCst) {
            // BUGFIX: a shutdown requested while the window was still
            // being created found no event-loop proxy registered yet, so
            // its event was silently dropped and the window stayed up.
            // Honour the already-set stopping flag once the loop exists.
            let _ = proxy.send_event(DesktopEvent::Shutdown);
        }

        let window_id = window.id();
        event_loop.run_return(move |event, _target, control_flow| {
            *control_flow = ControlFlow::Wait;
            match event {
                Event::UserEvent(DesktopEvent::Shutdown) => {
                    *control_flow = ControlFlow::Exit;
                }
                Event::UserEvent(DesktopEvent::Tray(tray_event)) => {
                    handle_tray_event(tray_event, &window, tray_pack.as_ref());
                }
                Event::UserEvent(DesktopEvent::Menu(menu_event)) => {
                    if menu_event.id == MenuId::new(MENU_TOGGLE_ID) {
                        if window.is_visible() {
                            hide_window(&window);
                        } else {
                            show_window(&window);
                        }
                    } else if menu_event.id == MenuId::new(MENU_EXIT_ID)
                        && prompt_exit_confirmation(&window, &current_tray_snapshot())
                    {
                        request_exit(control_flow);
                    }
                }
                Event::WindowEvent {
                    window_id: event_window_id,
                    event: WindowEvent::CloseRequested,
                    ..
                } if event_window_id == window_id => {
                    if close_to_tray
                        && TRAY_PRESENT.load(Ordering::SeqCst)
                        && !STOPPING.load(Ordering::SeqCst)
                    {
                        match prompt_close_choice(&window) {
                            CloseChoice::Hide => hide_window(&window),
                            CloseChoice::Exit => request_exit(control_flow),
                            CloseChoice::Cancel => {}
                        }
                    } else {
                        request_exit(control_flow);
                    }
                }
                Event::WindowEvent {
                    window_id: event_window_id,
                    event: WindowEvent::Destroyed,
                    ..
                } if event_window_id == window_id => {
                    *control_flow = ControlFlow::Exit;
                }
                _ => {}
            }
        });

        *PROXY.lock() = None;
        WINDOW_VISIBLE.store(false, Ordering::SeqCst);
        if !STOPPING.load(Ordering::SeqCst) {
            // The window went away without shutdownDesktopGUI (tray-less
            // close): ask the application to stop, like Go signalling
            // its main loop after `window.Run()` returns.
            trigger_app_exit();
        }
    }

    fn capture_tokio_handle() {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = TOKIO_HANDLE.set(handle);
        }
    }

    pub fn launch(url: &str) -> bool {
        if RUNNING.swap(true, Ordering::AcqRel) {
            // A window is already up (or going away); reuse it instead of
            // spawning a second one over the same slots.
            return true;
        }
        STOPPING.store(false, Ordering::SeqCst);
        EXIT_REQUESTED.store(false, Ordering::SeqCst);
        WINDOW_VISIBLE.store(false, Ordering::SeqCst);
        capture_tokio_handle();

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let url = url.to_string();
        let spawned = std::thread::Builder::new()
            .name("ddg-desktop-gui".to_string())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_desktop(url, ready_tx);
                }));
                TRAY_PRESENT.store(false, Ordering::SeqCst);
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
        match ready_rx.recv() {
            Ok(true) => true,
            _ => {
                RUNNING.store(false, Ordering::SeqCst);
                false
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // Ported from gui_desktop_windows_test.go: TestDesktopTaskDialogStructLayout.
        // The Go version had to validate the TASKDIALOGCONFIG/TASKDIALOG_BUTTON
        // struct layouts because it passed them to TaskDialogIndirect. The Rust
        // port calls MessageBoxW with scalar flags instead, so there is no FFI
        // struct to check; what must stay correct are the Win32 constants.
        #[test]
        fn win32_dialog_constants_match_windows_headers() {
            assert_eq!(MB_YESNOCANCEL, 0x3);
            assert_eq!(MB_YESNO, 0x4);
            assert_eq!(MB_ICONQUESTION, 0x20);
            assert_eq!(MB_TASKMODAL, 0x2000);
            assert_eq!(IDYES, 6);
            assert_eq!(IDNO, 7);
        }

        #[test]
        fn close_choice_mapping_mirrors_go() {
            assert_eq!(close_choice_from_button(100), CloseChoice::Hide);
            assert_eq!(close_choice_from_button(101), CloseChoice::Exit);
            assert_eq!(close_choice_from_button(6), CloseChoice::Hide);
            assert_eq!(close_choice_from_button(7), CloseChoice::Exit);
            assert_eq!(close_choice_from_button(0), CloseChoice::Cancel);
            assert_eq!(close_choice_from_button(2), CloseChoice::Cancel);
        }

        #[test]
        fn tray_labels_mirror_go() {
            assert_eq!(tray_toggle_label(true), "Hide window");
            assert_eq!(tray_toggle_label(false), "Show window");

            let idle = TraySnapshot::default();
            assert_eq!(
                exit_confirmation_message(&idle),
                "The application, Discord connection, and download processes will be stopped safely."
            );
            assert_eq!(tray_status_label(&idle), "Status: unknown");

            let running = TraySnapshot {
                runtime: "running".to_string(),
                active: 2,
                queued: 3,
                visible: true,
            };
            assert_eq!(
                tray_status_label(&running),
                "Status: running - 2 active, 3 queued"
            );
            assert_eq!(
                exit_confirmation_message(&running),
                "There are still 2 active and 3 queued downloads. Exiting will safely stop the application and those transfers."
            );
        }

        #[test]
        fn tray_status_label_mirrors_go_cases() {
            let snapshot = |runtime: &str, active: i64, queued: i64| TraySnapshot {
                runtime: runtime.to_string(),
                active,
                queued,
                visible: true,
            };
            assert_eq!(
                tray_status_label(&snapshot("waiting", 0, 0)),
                "Status: waiting for Start"
            );
            assert_eq!(
                tray_status_label(&snapshot("starting", 0, 0)),
                "Status: starting"
            );
            assert_eq!(
                tray_status_label(&snapshot("running", 0, 0)),
                "Status: running - no transfers"
            );
            assert_eq!(
                tray_status_label(&snapshot("running", 2, 3)),
                "Status: running - 2 active, 3 queued"
            );
            assert_eq!(
                tray_status_label(&snapshot("stopping", 0, 0)),
                "Status: stopping"
            );
        }

        fn assert_outer_fits(geometry: &InitialWindowGeometry, work_width: f64, work_height: f64) {
            assert!(
                geometry.inner_width + FRAME_WIDTH_ALLOWANCE + 2.0 * WINDOW_MARGIN_X
                    <= work_width + 0.001,
                "outer width overflows work area: {geometry:?}"
            );
            assert!(
                geometry.inner_height + FRAME_HEIGHT_ALLOWANCE + 2.0 * WINDOW_MARGIN_Y
                    <= work_height + 0.001,
                "outer height overflows work area: {geometry:?}"
            );
            assert!(geometry.min_inner_width <= geometry.inner_width);
            assert!(geometry.min_inner_height <= geometry.inner_height);
        }

        #[test]
        fn initial_geometry_keeps_preferred_size_on_large_work_area() {
            // 1920x1080 @100% with a 40px taskbar: work area 1920x1040.
            let g = initial_window_geometry(0.0, 0.0, 1920.0, 1040.0);
            assert_eq!(g.inner_width, 1440.0);
            assert_eq!(g.inner_height, 900.0);
            assert_eq!(g.min_inner_width, 980.0);
            assert_eq!(g.min_inner_height, 680.0);
            assert_eq!(g.position_x, 232.0);
            assert_eq!(g.position_y, 46.0);
            assert_outer_fits(&g, 1920.0, 1040.0);
        }

        #[test]
        fn initial_geometry_fits_small_work_areas() {
            // 1024x768 @100%: work area 1024x728.
            let g = initial_window_geometry(0.0, 0.0, 1024.0, 728.0);
            assert_eq!(g.inner_width, 976.0);
            assert_eq!(g.inner_height, 656.0);
            assert!((g.min_inner_width - 829.6).abs() < 0.001);
            assert!((g.min_inner_height - 557.6).abs() < 0.001);
            assert_eq!(g.position_x, WINDOW_MARGIN_X);
            assert_eq!(g.position_y, WINDOW_MARGIN_Y);
            assert_outer_fits(&g, 1024.0, 728.0);

            // 1280x720 @100%: work area 1280x680.
            let g = initial_window_geometry(0.0, 0.0, 1280.0, 680.0);
            assert_eq!(g.inner_width, 1232.0);
            assert_eq!(g.inner_height, 608.0);
            assert_eq!(g.min_inner_width, 980.0);
            assert!((g.min_inner_height - 516.8).abs() < 0.001);
            assert_outer_fits(&g, 1280.0, 680.0);
        }

        #[test]
        fn initial_geometry_uses_logical_size_at_high_dpi() {
            // 1920x1080 @150%: physical work area 1920x1020 converts to
            // logical 1280x680, which must fit exactly like the @100%
            // 1280x720 case above. Scale sanitising guards the divisor.
            assert_eq!(sanitize_scale(1.5), 1.5);
            assert_eq!(sanitize_scale(0.0), 1.0);
            assert_eq!(sanitize_scale(f64::NAN), 1.0);
            let g = initial_window_geometry(0.0, 0.0, 1920.0 / 1.5, 1020.0 / 1.5);
            assert_eq!(g.inner_width, 1232.0);
            assert_eq!(g.inner_height, 608.0);
            assert_outer_fits(&g, 1280.0, 680.0);
        }

        #[test]
        fn initial_geometry_centres_within_offset_work_area() {
            // Secondary monitor left of the primary: work origin is
            // (-1280, 0) in logical pixels and centring must follow it.
            let g = initial_window_geometry(-1280.0, 0.0, 1920.0, 1040.0);
            assert_eq!(g.position_x, -1048.0);
            assert_eq!(g.position_y, 46.0);
        }

        #[test]
        fn initial_geometry_handles_degenerate_work_area() {
            let g = initial_window_geometry(0.0, 0.0, 0.0, 0.0);
            assert!(g.inner_width >= 1.0 && g.inner_height >= 1.0);
            assert_eq!(g.position_x, 0.0);
            assert_eq!(g.position_y, 0.0);

            let g = initial_window_geometry(0.0, 0.0, 320.0, 240.0);
            assert_eq!(g.inner_width, 272.0);
            assert_eq!(g.inner_height, 168.0);
            assert_outer_fits(&g, 320.0, 240.0);
        }

        #[test]
        fn desktop_gui_window_lifecycle() {
            use std::io::{Read, Write};
            use std::time::Duration;

            // Serialise against the GUI server tests, whose shutdown path
            // also signals the desktop window through shared globals.
            let _guard = crate::common::test_support::lock_global_state();

            // Minimal loopback HTTP server for the WebView to load.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let address = listener.local_addr().expect("test server address");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server_stop = std::sync::Arc::clone(&stop);
            let server = std::thread::spawn(move || {
                let body = "<!doctype html><title>desktop check</title><p>ready</p>";
                while !server_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));
                            let mut buffer = [0u8; 1024];
                            let _ = socket.read(&mut buffer);
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = socket.write_all(response.as_bytes());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            assert!(
                launch(&format!("http://{address}/")),
                "WebView2 desktop window could not be created"
            );
            super::super::shutdown_desktop_gui();

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if !super::RUNNING.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                    let _ = server.join();
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            stop.store(true, Ordering::SeqCst);
            let _ = server.join();
            panic!("WebView2 desktop window did not close");
        }
    }
}
