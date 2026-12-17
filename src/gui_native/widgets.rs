//! Reusable widgets for the native dashboard.
//!
//! These mirror the web dashboard's building blocks (cards, stat pairs,
//! badges, key/value grids, section headers, search pill, toggle switch,
//! progress bars, filter tiles) with the same CSS metrics, so every view
//! is composed from the same visual vocabulary instead of raw egui
//! defaults.

use eframe::egui;
use egui::{
    Align2, Color32, CornerRadius, FontId, Margin, Rect, Response, RichText, Sense, Stroke, Vec2,
    pos2, vec2,
};
use serde_json::Value;

use super::Lang;
use super::theme::{self, alpha, mix};

/// String at a JSON pointer (`/bot/username`), or an empty string.
pub fn text(value: &Value, pointer: &str) -> String {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Integer at a JSON pointer, or zero.
pub fn number(value: &Value, pointer: &str) -> i64 {
    value.pointer(pointer).and_then(Value::as_i64).unwrap_or(0)
}

/// Boolean at a JSON pointer, or false.
pub fn flag(value: &Value, pointer: &str) -> bool {
    value
        .pointer(pointer)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// "12s ago" style relative time for an RFC3339 timestamp.
pub fn relative_time(iso: &str, lang: Lang) -> String {
    if iso.is_empty() {
        return lang.pick("never", "tidak pernah").to_string();
    }
    let Ok(then) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return iso.to_string();
    };
    let seconds = (chrono::Utc::now() - then.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    if seconds < 60 {
        format!("{seconds}{}", lang.pick("s ago", " dtk lalu"))
    } else if seconds < 3600 {
        format!("{}{}", seconds / 60, lang.pick("m ago", " mnt lalu"))
    } else if seconds < 86_400 {
        format!("{}{}", seconds / 3600, lang.pick("h ago", " jam lalu"))
    } else {
        format!("{}{}", seconds / 86_400, lang.pick("d ago", " hari lalu"))
    }
}

/// "3h 12m" style uptime.
pub fn duration_short(seconds: i64, lang: Lang) -> String {
    let seconds = seconds.max(0);
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let hour_suffix = lang.pick("h", "j");
    if hours > 0 {
        format!("{hours}{hour_suffix} {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// Human readable byte size.
pub fn human_bytes(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", value as i64, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Border-only card matching `.nx-card` (radius 12, padding 22, min row
/// height 190).
pub fn plain_card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = theme::current_palette();
    egui::Frame::new()
        .fill(p.panel)
        .corner_radius(12)
        .inner_margin(Margin::same(22))
        .stroke(Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(146.0);
            add(ui)
        })
        .inner
}

/// Titled card with a coloured dot, used by the settings page.
pub fn card<R>(
    ui: &mut egui::Ui,
    title: &str,
    accent: Color32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let p = theme::current_palette();
    egui::Frame::new()
        .fill(p.panel)
        .corner_radius(12)
        .inner_margin(Margin::same(18))
        .stroke(Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            ui.set_min_width(214.0);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 3.5, accent);
                ui.label(
                    RichText::new(title.to_uppercase())
                        .small()
                        .strong()
                        .color(p.muted),
                );
            });
            ui.add_space(4.0);
            add(ui)
        })
        .inner
}

/// Big value + hint pair used inside cards (web `.nx-big` + `.nx-sub`).
pub fn stat(ui: &mut egui::Ui, value: impl Into<String>, hint: impl Into<String>) {
    let p = theme::current_palette();
    ui.label(
        RichText::new(value.into())
            .size(28.0)
            .strong()
            .color(p.text),
    );
    ui.label(RichText::new(hint.into()).size(13.0).color(p.muted));
}

/// Key/value row for grids (caller ends the row).
pub fn kv(ui: &mut egui::Ui, key: &str, value: impl Into<String>) {
    let p = theme::current_palette();
    ui.label(RichText::new(key).size(12.0).color(p.muted));
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.label(
            RichText::new(value.into())
                .size(12.0)
                .strong()
                .color(p.text),
        );
    });
    ui.end_row();
}

/// Section heading with an optional explanation.
pub fn section(ui: &mut egui::Ui, title: &str, subtitle: Option<&str>) {
    let p = theme::current_palette();
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(16.0).strong());
        if let Some(subtitle) = subtitle {
            ui.label(RichText::new(subtitle).small().color(p.muted));
        }
    });
    ui.separator();
}

/// Badge matching `.nx-badge` (radius 6, padding 2x7, 12px bold), painted
/// manually so it keeps its exact size inside any parent layout.
pub fn badge(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> Response {
    let text: String = text.into();
    let galley = ui
        .painter()
        .layout_no_wrap(text, FontId::proportional(12.0), color);
    let padding = Vec2::new(7.0, 2.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + padding * 2.0, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(6), alpha(color, 30));
    ui.painter().galley(rect.min + padding, galley, color);
    response
}

/// Rounded chip matching the top bar `.pill` (radius 999, padding 7x12).
pub fn chip(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> Response {
    let text: String = text.into();
    let galley = ui
        .painter()
        .layout_no_wrap(text, FontId::proportional(13.0), color);
    let padding = Vec2::new(12.0, 6.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + padding * 2.0, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(99), alpha(color, 30));
    ui.painter().galley(rect.min + padding, galley, color);
    response
}

/// Status chip for table cells (radius 999 on a tinted background).
pub fn status_chip(ui: &mut egui::Ui, text: &str, color: Color32) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(12.0), color);
    let padding = Vec2::new(8.0, 4.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + padding * 2.0, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(99), alpha(color, 34));
    ui.painter().galley(rect.min + padding, galley, color);
    response
}

/// Status pill with a glowing dot (web top bar `.pill .dot`).
pub fn status_pill(ui: &mut egui::Ui, text: &str, color: Color32) -> Response {
    let p = theme::current_palette();
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_string(), FontId::proportional(13.0), p.text_soft());
    let padding = Vec2::new(12.0, 7.0);
    let dot = 8.0;
    let gap = 6.0;
    let size = Vec2::new(
        padding.x * 2.0 + dot + gap + galley.size().x,
        padding.y * 2.0 + galley.size().y.max(dot),
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(99), p.bg_raise());
    painter.rect_stroke(
        rect,
        CornerRadius::same(99),
        Stroke::new(1.0, p.line),
        egui::StrokeKind::Inside,
    );
    let dot_center = egui::pos2(rect.left() + padding.x + dot / 2.0, rect.center().y);
    painter.circle_filled(dot_center, 7.0, alpha(color, 30));
    painter.circle_filled(dot_center, 4.0, color);
    painter.galley(
        egui::pos2(
            dot_center.x + dot / 2.0 + gap,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        p.text_soft(),
    );
    response
}

/// Filled primary button in the current accent colour.
pub fn accent_button(ui: &mut egui::Ui, enabled: bool, text: &str) -> Response {
    let p = theme::current_palette();
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).strong().color(p.on_accent()))
            .fill(p.accent)
            .corner_radius(CornerRadius::same(10)),
    )
}

/// Muted small text.
pub fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    let p = theme::current_palette();
    ui.label(RichText::new(text.into()).small().color(p.muted));
}

/// Secondary text (`--text-soft`).
pub fn soft(ui: &mut egui::Ui, text: impl Into<String>) {
    let p = theme::current_palette();
    ui.label(RichText::new(text.into()).size(13.0).color(p.text_soft()));
}

/// Monospaced inline text (IDs, paths).
pub fn mono(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(RichText::new(text.into()).monospace().size(12.5));
}

/// Search pill matching `.nx-search` (height 40, radius 999, padding 16).
pub fn search_field(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    placeholder: &str,
) -> Response {
    let p = theme::current_palette();
    egui::Frame::new()
        .fill(p.bg_raise())
        .corner_radius(CornerRadius::same(99))
        .inner_margin(Margin::symmetric(16, 9))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                let painter = ui.painter();
                let center = rect.center() + vec2(-1.0, -1.0);
                painter.circle_stroke(center, 5.0, Stroke::new(1.6, p.muted));
                painter.line_segment(
                    [center + vec2(3.5, 3.5), center + vec2(7.0, 7.0)],
                    Stroke::new(1.6, p.muted),
                );
                ui.add(
                    egui::TextEdit::singleline(text)
                        .hint_text(placeholder)
                        .desired_width(width)
                        .frame(egui::Frame::NONE)
                        .text_color(p.text),
                )
            })
            .inner
        })
        .inner
}

/// Custom toggle switch (web `.toggle-control`). Returns the response and
/// flips `value` when clicked.
pub fn toggle(ui: &mut egui::Ui, value: &mut bool, label: &str) -> Response {
    let p = theme::current_palette();
    let (rect, mut response) = ui.allocate_exact_size(vec2(38.0, 20.0), Sense::click());
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let track = if *value { p.accent } else { p.bg_track() };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(99), track);
        let knob_x = if *value {
            rect.right() - 10.0
        } else {
            rect.left() + 10.0
        };
        ui.painter().circle_filled(
            pos2(knob_x, rect.center().y),
            7.0,
            if *value { p.on_accent() } else { p.muted },
        );
    }
    if !label.is_empty() {
        ui.label(label);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, true, *value, label)
    });
    response
}

/// 7px progress bar (web `.nx-progress`).
pub fn progress(ui: &mut egui::Ui, fraction: f32, color: Color32) {
    let p = theme::current_palette();
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 7.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), p.bg_track());
    let fraction = fraction.clamp(0.0, 1.0);
    if fraction > 0.0 {
        let fill = Rect::from_min_size(rect.min, vec2(rect.width() * fraction, rect.height()));
        painter.rect_filled(fill, CornerRadius::same(6), color);
    }
}

/// Full-width side navigation entry with a right-aligned count (web
/// `.settings-nav button`).
pub fn nav_item(ui: &mut egui::Ui, selected: bool, title: &str, count: usize) -> bool {
    let p = theme::current_palette();
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let background = if selected {
            alpha(p.accent, 38)
        } else if response.hovered() {
            mix(p.panel, p.text, 0.07)
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), background);
        if selected {
            let stripe = Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
            ui.painter()
                .rect_filled(stripe, CornerRadius::same(2), p.accent);
        }
        ui.painter().text(
            rect.left_center() + vec2(12.0, 0.0),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(13.5),
            if selected { p.text } else { p.muted },
        );
        ui.painter().text(
            rect.right_center() - vec2(10.0, 0.0),
            Align2::RIGHT_CENTER,
            count.to_string(),
            FontId::monospace(11.0),
            p.muted,
        );
    }
    response.clicked()
}

/// Filter tile (web `.nx-tiles button`): icon on top, label below.
pub fn tile(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    icon: impl FnOnce(&egui::Painter, Rect, Color32),
) -> bool {
    let p = theme::current_palette();
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 64.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let border = if selected { p.accent } else { p.line };
        let fill = if selected {
            alpha(p.accent, 20)
        } else if response.hovered() {
            mix(egui::Color32::TRANSPARENT, p.text, 0.05)
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(10),
            fill,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        let color = if selected { p.accent } else { p.muted };
        let icon_rect =
            Rect::from_center_size(pos2(rect.center().x, rect.top() + 20.0), Vec2::splat(20.0));
        icon(ui.painter(), icon_rect, color);
        ui.painter().text(
            pos2(rect.center().x, rect.bottom() - 16.0),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            color,
        );
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response.clicked()
}

/// Colour used for runtime states.
pub fn state_color(state: &str) -> Color32 {
    let p = theme::current_palette();
    match state {
        "running" => p.mint,
        "starting" | "initializing" => p.amber,
        "stopping" => p.coral,
        _ => p.muted,
    }
}

/// Check if a string looks like a configured (non-placeholder) value.
pub fn configured(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && !value.starts_with("REPLACE_WITH_")
}
