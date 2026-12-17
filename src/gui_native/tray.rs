//! System-tray shell for the native window.
//!
//! Mirrors the Go tray behaviour: the tray exists when "close to tray" is
//! enabled, its menu shows the runtime/download status, a show/hide
//! toggle, and an exit item that asks for confirmation. Events from
//! tray-icon/muda arrive on their own threads, so handlers push them into
//! a queue and wake the egui context.

use std::sync::LazyLock;

use eframe::egui;
use parking_lot::Mutex;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// One tray interaction forwarded from the native handlers.
#[derive(Debug, Clone)]
pub enum TrayEvent {
    /// A menu item was activated.
    Menu(MenuId),
    /// The tray icon itself was clicked.
    Click,
}

static QUEUE: LazyLock<Mutex<Vec<TrayEvent>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Route tray/menu events into [`QUEUE`] and wake the window. Safe to
/// call more than once; the last handlers win.
pub fn install_handlers(ctx: egui::Context) {
    let wake_menu = ctx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        QUEUE.lock().push(TrayEvent::Menu(event.id));
        wake_menu.request_repaint();
    })));
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        let show = matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        );
        if show {
            QUEUE.lock().push(TrayEvent::Click);
            ctx.request_repaint();
        }
    }));
}

/// Drain queued tray interactions.
pub fn drain() -> Vec<TrayEvent> {
    std::mem::take(&mut *QUEUE.lock())
}

/// The live tray icon and the menu items whose labels change.
pub struct Tray {
    _icon: TrayIcon,
    status_item: MenuItem,
    toggle_item: MenuItem,
    exit_item: MenuItem,
}

impl Tray {
    /// Create the tray icon, or `None` when the platform refuses it.
    pub fn create() -> Option<Self> {
        let menu = Menu::new();
        let status_item = MenuItem::new("Status: unknown", false, None);
        let toggle_item = MenuItem::new("Show window", true, None);
        let exit_item = MenuItem::new("Exit...", true, None);
        menu.append_items(&[
            &status_item,
            &PredefinedMenuItem::separator(),
            &toggle_item,
            &exit_item,
        ])
        .ok()?;
        let icon = tray_icon::Icon::from_rgba(icon_rgba(), 32, 32).ok()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Discord Downloader Go")
            .with_icon(icon)
            .build()
            .ok()?;
        Some(Self {
            _icon: tray,
            status_item,
            toggle_item,
            exit_item,
        })
    }

    /// Menu ids this module reacts to.
    pub fn toggle_id(&self) -> &MenuId {
        self.toggle_item.id()
    }

    pub fn exit_id(&self) -> &MenuId {
        self.exit_item.id()
    }

    /// Refresh the dynamic labels from the current state.
    pub fn update_labels(&self, visible: bool) {
        let snapshot = crate::gui_desktop::current_tray_snapshot();
        self.status_item
            .set_text(crate::gui_desktop::tray_status_label(&snapshot));
        self.toggle_item
            .set_text(crate::gui_desktop::tray_toggle_label(visible));
    }
}

/// The dashboard logo from `assets/logo.ico`, resized to a square of
/// `size` pixels (RGBA). `None` when the icon cannot be decoded.
pub fn logo_rgba(size: u32) -> Option<(Vec<u8>, [usize; 2])> {
    let bytes = include_bytes!("../../assets/logo.ico");
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    let resized =
        image::imageops::resize(&image, size, size, image::imageops::FilterType::Lanczos3);
    Some((resized.into_raw(), [size as usize, size as usize]))
}

/// A small 32x32 RGBA icon for the tray/window: the real dashboard logo,
/// or a drawn fallback when the ICO cannot be decoded.
pub fn icon_rgba() -> Vec<u8> {
    logo_rgba(32)
        .map(|(rgba, _)| rgba)
        .unwrap_or_else(synthetic_icon_rgba)
}

/// Fallback icon (blurple tile with a download arrow), used only when the
/// shipped logo cannot be decoded.
fn synthetic_icon_rgba() -> Vec<u8> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let index = (y * SIZE + x) * 4;
            let in_tile = (3..29).contains(&x) && (3..29).contains(&y);
            if in_tile {
                rgba[index] = 0x58;
                rgba[index + 1] = 0x65;
                rgba[index + 2] = 0xf2;
                rgba[index + 3] = 0xff;
            }
            // Download arrow: shaft then head.
            let shaft = (14..18).contains(&x) && (8..19).contains(&y);
            let dy = y.saturating_sub(19);
            let head = (19..26).contains(&y) && x >= 9 + dy && x <= 23 - dy;
            if shaft || head {
                rgba[index] = 0xff;
                rgba[index + 1] = 0xff;
                rgba[index + 2] = 0xff;
                rgba[index + 3] = 0xff;
            }
            // Baseline under the arrow.
            if (25..27).contains(&y) && (8..24).contains(&x) {
                rgba[index] = 0xff;
                rgba[index + 1] = 0xff;
                rgba[index + 2] = 0xff;
                rgba[index + 3] = 0xff;
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    /// Regression guard: the fallback icon once returned a fresh all-zero
    /// buffer (the drawn pixels were shadowed), i.e. a fully transparent
    /// tray/window icon whenever the shipped ICO could not be decoded.
    #[test]
    fn synthetic_fallback_icon_has_visible_pixels() {
        let rgba = super::synthetic_icon_rgba();
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(
            rgba.chunks(4).any(|pixel| pixel[3] > 0),
            "fallback icon must not be fully transparent"
        );
    }

    #[test]
    fn shipped_logo_decodes_from_the_ico() {
        let (rgba, [width, height]) = super::logo_rgba(32).expect("assets/logo.ico should decode");
        assert_eq!((width, height), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(
            rgba.chunks(4).any(|pixel| pixel[3] > 0),
            "decoded logo should not be fully transparent"
        );
    }
}
