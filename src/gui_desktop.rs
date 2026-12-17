//! Desktop window shell.
//!
//! The window is a native egui application ([`crate::gui_native`]) instead
//! of a WebView2 view of the dashboard page. This module keeps the small
//! public surface the rest of the program uses ([`launch_desktop_gui`],
//! [`shutdown_desktop_gui`], [`set_desktop_exit_handler`]) plus the pure
//! helpers for window geometry, tray labels, and close-choice mapping that
//! the native app and the tests share.
//!
//! Behaviour mirrors the Go desktop window where it still applies:
//! * the window runs on its own thread and the launch call returns once it
//!   is ready, so the Tokio runtime keeps owning the main thread;
//! * closing the window asks for confirmation before exiting, since an
//!   exit stops active downloads;
//! * an exit requested from the window is delivered through the handler
//!   installed with [`set_desktop_exit_handler`].
//!
//! On non-Windows platforms there is no native window: launch returns
//! `false` and the caller keeps the loopback API and CLI running.

use std::sync::atomic::{AtomicBool, Ordering};

/// Win32 constants still used by the close-choice mapping and its tests.
#[cfg(windows)]
const MB_YESNOCANCEL: u32 = 0x3;
#[cfg(windows)]
const MB_YESNO: u32 = 0x4;
#[cfg(windows)]
const MB_ICONQUESTION: u32 = 0x20;
#[cfg(windows)]
const MB_TASKMODAL: u32 = 0x2000;
#[cfg(windows)]
const IDYES: i32 = 6;
#[cfg(windows)]
const IDNO: i32 = 7;

/// Preferred initial inner size.
const WINDOW_WIDTH: f64 = 1200.0;
const WINDOW_HEIGHT: f64 = 800.0;
/// Preferred minimum inner size; lowered proportionally on tiny screens.
const MIN_WIDTH: f64 = 820.0;
const MIN_HEIGHT: f64 = 560.0;
/// Gap between the window and the work-area edge.
const WINDOW_MARGIN_X: f64 = 24.0;
const WINDOW_MARGIN_Y: f64 = 24.0;
/// Estimated non-client frame around the egui window.
const FRAME_WIDTH_ALLOWANCE: f64 = 16.0;
const FRAME_HEIGHT_ALLOWANCE: f64 = 40.0;
/// On work areas too small for the preferred minimum, the minimum is
/// lowered to at most this fraction of the fitted size.
const SMALL_WORK_AREA_MIN_FRACTION: f64 = 0.85;

/// Whether the native window is currently visible (used by tray labels).
static WINDOW_VISIBLE: AtomicBool = AtomicBool::new(true);

/// Record the current window visibility for tray/status labels.
pub fn set_window_visible(visible: bool) {
    WINDOW_VISIBLE.store(visible, Ordering::SeqCst);
}

/// Whether the native window is currently visible.
pub fn window_visible() -> bool {
    WINDOW_VISIBLE.load(Ordering::SeqCst)
}

/// Install the callback invoked when the user exits the application from
/// the desktop window. The lead wires this to the main loop's shutdown
/// signal (Go's `loop <- os.Interrupt`).
pub fn set_desktop_exit_handler<F>(handler: F)
where
    F: Fn() + Send + Sync + 'static,
{
    crate::gui_native::set_exit_handler(handler);
}

/// Launch the native desktop window on a dedicated thread and block
/// until it is ready (or failed), mirroring Go `launchDesktopGUI`.
/// Returns `false` on non-Windows and when the window cannot be created,
/// so the caller can continue without a window.
pub fn launch_desktop_gui(url: &str) -> bool {
    #[cfg(not(windows))]
    {
        let _ = url;
        false
    }
    #[cfg(windows)]
    {
        crate::gui_native::launch(url)
    }
}

/// Destroys the desktop window, if any, mirroring Go
/// `shutdownDesktopGUI`. Safe to call when nothing is running.
pub fn shutdown_desktop_gui() {
    crate::gui_native::shutdown();
}

/// Whether the native window thread is still running. The shutdown path
/// waits on this so the window can persist its UI preferences in
/// `on_exit` before the process ends.
pub fn desktop_window_running() -> bool {
    crate::gui_native::is_running()
}

// ---------------------------------------------------------------------
// Close prompt
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseChoice {
    Cancel,
    Hide,
    Exit,
}

/// Go `desktopCloseChoiceFromButton`: Yes/hide-button hides, No/
/// exit-button exits, everything else (including Cancel) cancels.
pub fn close_choice_from_button(button: i32) -> CloseChoice {
    // 100/101 are the task-dialog command-link ids; IDYES/IDNO (6/7) are
    // the MessageBox fallback ids and only exist on Windows. Keeping the
    // custom ids outside the cfg makes the mapping testable everywhere.
    match button {
        100 => CloseChoice::Hide,
        101 => CloseChoice::Exit,
        #[cfg(windows)]
        IDYES => CloseChoice::Hide,
        #[cfg(windows)]
        IDNO => CloseChoice::Exit,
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

// ---------------------------------------------------------------------
// Window geometry
// ---------------------------------------------------------------------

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
/// BUGFIX: the window previously always started at a fixed 1440x900 with
/// a 980x680 minimum, centred on the full monitor rectangle. On 1024x768
/// / 1280x720 displays (and at 125%/150% DPI, where the logical work area
/// is smaller still) that overflowed the screen and hid the taskbar area;
/// centring also ignored the taskbar and any non-(0,0) monitor origin.
/// The preferred size is now capped at the work area minus margins and a
/// frame allowance, the minimum is lowered proportionally when the
/// preferred minimum cannot fit, and the position is centred within the
/// work area itself.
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
    let max_inner_height = (work_height - 2.0 * WINDOW_MARGIN_Y - FRAME_HEIGHT_ALLOWANCE).max(1.0);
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

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from gui_desktop_windows_test.go: TestDesktopTaskDialogStructLayout.
    // The Go version had to validate the TASKDIALOGCONFIG/TASKDIALOG_BUTTON
    // struct layouts because it passed them to TaskDialogIndirect. The Rust
    // port calls MessageBoxW with scalar flags instead, so there is no FFI
    // struct to check; what must stay correct are the Win32 constants.
    #[test]
    #[cfg(windows)]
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
        assert_eq!(close_choice_from_button(0), CloseChoice::Cancel);
        assert_eq!(close_choice_from_button(2), CloseChoice::Cancel);
        #[cfg(windows)]
        {
            assert_eq!(close_choice_from_button(6), CloseChoice::Hide);
            assert_eq!(close_choice_from_button(7), CloseChoice::Exit);
        }
    }

    #[test]
    fn tray_labels_mirror_go() {
        assert_eq!(tray_toggle_label(true), "Hide window");
        assert_eq!(tray_toggle_label(false), "Show window");
        let empty = TraySnapshot::default();
        assert_eq!(tray_status_label(&empty), "Status: unknown");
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
        assert!(exit_confirmation_message(&running).contains("2 active and 3 queued"));
        assert!(exit_confirmation_message(&empty).contains("will be stopped safely"));
    }

    #[test]
    fn initial_geometry_keeps_preferred_size_on_large_work_area() {
        let g = initial_window_geometry(0.0, 0.0, 1920.0, 1040.0);
        assert_eq!(g.inner_width, WINDOW_WIDTH);
        assert_eq!(g.inner_height, WINDOW_HEIGHT);
        assert_eq!(g.min_inner_width, MIN_WIDTH);
        assert_eq!(g.min_inner_height, MIN_HEIGHT);
    }

    #[test]
    fn initial_geometry_fits_small_work_areas() {
        let g = initial_window_geometry(0.0, 0.0, 1024.0, 728.0);
        assert!(g.inner_width <= 1024.0);
        assert!(g.inner_height <= 728.0);
        assert!(g.min_inner_width <= g.inner_width);
        assert!(g.min_inner_height <= g.inner_height);
        assert!(g.position_x >= 0.0);
        assert!(g.position_y >= 0.0);
    }

    #[test]
    fn initial_geometry_handles_dpi_scaled_work_area() {
        let g = initial_window_geometry(0.0, 0.0, 1920.0 / 1.5, 1020.0 / 1.5);
        assert!(g.inner_width <= 1920.0 / 1.5);
        assert!(g.inner_height <= 1020.0 / 1.5);
        assert!(g.min_inner_width <= g.inner_width);
        assert!(g.min_inner_height <= g.inner_height);
    }

    #[test]
    fn initial_geometry_centres_within_offset_work_area() {
        let g = initial_window_geometry(-1280.0, 0.0, 1920.0, 1040.0);
        assert!(g.position_x >= -1280.0);
        assert!(g.position_y >= 0.0);
        assert!((g.position_x + g.inner_width / 2.0) > -1280.0);
    }

    #[test]
    fn initial_geometry_handles_degenerate_work_area() {
        let g = initial_window_geometry(0.0, 0.0, 0.0, 0.0);
        assert!(g.inner_width >= 1.0);
        assert!(g.inner_height >= 1.0);
        assert!(g.min_inner_width > 0.0);
        assert!(g.min_inner_height > 0.0);
        let g = initial_window_geometry(f64::NAN, f64::NAN, f64::NAN, f64::NAN);
        assert!(g.inner_width >= 1.0);
        assert!(g.inner_height >= 1.0);
        let _ = sanitize_scale(0.0);
        let _ = sanitize_scale(f64::NAN);
    }
}
