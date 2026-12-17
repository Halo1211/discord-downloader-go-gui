//! Design system for the native dashboard.
//!
//! The seven palettes are the web dashboard's device-local themes, copied
//! value-for-value from `assets/index.html` (`--lime`, `--mint`, `--amber`,
//! `--coral`, `--line`, `--line2`, `--page-*`, `--panel-*`, `--text`,
//! `--muted`). Everything visual in the native app goes through this module
//! so a theme switch restyles the whole window consistently.

use std::sync::Arc;
use std::sync::LazyLock;

use eframe::egui;
use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, TextStyle,
};
use parking_lot::RwLock;

/// Palette of the currently applied theme, readable from the views.
static CURRENT: LazyLock<RwLock<ThemePreset>> =
    LazyLock::new(|| RwLock::new(ThemePreset::Midnight));

/// The theme currently applied to the window.
pub fn current() -> ThemePreset {
    *CURRENT.read()
}

/// Palette of the theme currently applied to the window.
pub fn current_palette() -> Palette {
    current().palette()
}

/// One dashboard palette.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// Primary accent (web `--lime`).
    pub accent: Color32,
    /// Secondary accent (web `--mint`).
    pub mint: Color32,
    /// Warning accent (web `--amber`).
    pub amber: Color32,
    /// Error accent (web `--coral`).
    pub coral: Color32,
    pub line: Color32,
    pub line2: Color32,
    pub page: Color32,
    pub panel: Color32,
    pub text: Color32,
    pub muted: Color32,
}

/// The web dashboard's theme names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreset {
    #[default]
    Midnight,
    Forest,
    Ocean,
    Violet,
    Amber,
    Crimson,
    Mono,
}

impl ThemePreset {
    pub const ALL: [ThemePreset; 7] = [
        ThemePreset::Midnight,
        ThemePreset::Forest,
        ThemePreset::Ocean,
        ThemePreset::Violet,
        ThemePreset::Amber,
        ThemePreset::Crimson,
        ThemePreset::Mono,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ThemePreset::Midnight => "midnight",
            ThemePreset::Forest => "forest",
            ThemePreset::Ocean => "ocean",
            ThemePreset::Violet => "violet",
            ThemePreset::Amber => "amber",
            ThemePreset::Crimson => "crimson",
            ThemePreset::Mono => "mono",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemePreset::Midnight => "Midnight",
            ThemePreset::Forest => "Forest",
            ThemePreset::Ocean => "Ocean",
            ThemePreset::Violet => "Violet",
            ThemePreset::Amber => "Amber",
            ThemePreset::Crimson => "Crimson",
            ThemePreset::Mono => "Mono",
        }
    }

    pub fn from_name(name: &str) -> Self {
        ThemePreset::ALL
            .into_iter()
            .find(|preset| preset.name() == name)
            .unwrap_or_default()
    }

    pub fn palette(self) -> Palette {
        match self {
            ThemePreset::Midnight => Palette {
                accent: Color32::from_rgb(0x1b, 0x9c, 0xfc),
                mint: Color32::from_rgb(0x17, 0xc7, 0x84),
                amber: Color32::from_rgb(0xf6, 0xb1, 0x00),
                coral: Color32::from_rgb(0xf8, 0x28, 0x5a),
                line: Color32::from_rgb(0x26, 0x26, 0x2f),
                line2: Color32::from_rgb(0x33, 0x33, 0x3f),
                page: Color32::from_rgb(0x11, 0x11, 0x17),
                panel: Color32::from_rgb(0x1b, 0x1b, 0x23),
                text: Color32::from_rgb(0xec, 0xec, 0xf1),
                muted: Color32::from_rgb(0x8b, 0x8b, 0x9c),
            },
            ThemePreset::Forest => Palette {
                accent: Color32::from_rgb(0xb7, 0xf3, 0x6b),
                mint: Color32::from_rgb(0x49, 0xd7, 0xa4),
                amber: Color32::from_rgb(0xff, 0xbe, 0x64),
                coral: Color32::from_rgb(0xff, 0x72, 0x67),
                line: Color32::from_rgb(0x26, 0x33, 0x29),
                line2: Color32::from_rgb(0x34, 0x46, 0x3a),
                page: Color32::from_rgb(0x05, 0x08, 0x06),
                panel: Color32::from_rgb(0x0b, 0x10, 0x0d),
                text: Color32::from_rgb(0xf4, 0xf2, 0xe9),
                muted: Color32::from_rgb(0x8d, 0x9b, 0x91),
            },
            ThemePreset::Ocean => Palette {
                accent: Color32::from_rgb(0x67, 0xab, 0xff),
                mint: Color32::from_rgb(0x50, 0xd4, 0xe8),
                amber: Color32::from_rgb(0x83, 0xc7, 0xff),
                coral: Color32::from_rgb(0xff, 0x7f, 0x75),
                line: Color32::from_rgb(0x22, 0x34, 0x49),
                line2: Color32::from_rgb(0x34, 0x4e, 0x6c),
                page: Color32::from_rgb(0x05, 0x08, 0x0d),
                panel: Color32::from_rgb(0x0b, 0x15, 0x21),
                text: Color32::from_rgb(0xee, 0xf6, 0xff),
                muted: Color32::from_rgb(0x8d, 0xa5, 0xbe),
            },
            ThemePreset::Violet => Palette {
                accent: Color32::from_rgb(0xb6, 0x94, 0xff),
                mint: Color32::from_rgb(0xe0, 0x79, 0xdd),
                amber: Color32::from_rgb(0xd8, 0xae, 0xff),
                coral: Color32::from_rgb(0xff, 0x77, 0x99),
                line: Color32::from_rgb(0x39, 0x2b, 0x4d),
                line2: Color32::from_rgb(0x56, 0x3e, 0x72),
                page: Color32::from_rgb(0x09, 0x06, 0x0d),
                panel: Color32::from_rgb(0x18, 0x10, 0x20),
                text: Color32::from_rgb(0xf8, 0xf1, 0xff),
                muted: Color32::from_rgb(0xa7, 0x94, 0xbc),
            },
            ThemePreset::Amber => Palette {
                accent: Color32::from_rgb(0xff, 0xc6, 0x5c),
                mint: Color32::from_rgb(0xff, 0x9f, 0x5a),
                amber: Color32::from_rgb(0xff, 0xe1, 0x8c),
                coral: Color32::from_rgb(0xff, 0x75, 0x5e),
                line: Color32::from_rgb(0x47, 0x38, 0x21),
                line2: Color32::from_rgb(0x69, 0x50, 0x2b),
                page: Color32::from_rgb(0x0c, 0x09, 0x04),
                panel: Color32::from_rgb(0x1b, 0x14, 0x08),
                text: Color32::from_rgb(0xff, 0xf8, 0xe8),
                muted: Color32::from_rgb(0xb3, 0xa0, 0x7f),
            },
            ThemePreset::Crimson => Palette {
                accent: Color32::from_rgb(0xff, 0x77, 0x70),
                mint: Color32::from_rgb(0xff, 0x9b, 0x7f),
                amber: Color32::from_rgb(0xff, 0xc0, 0x7c),
                coral: Color32::from_rgb(0xff, 0x5c, 0x73),
                line: Color32::from_rgb(0x4a, 0x29, 0x2b),
                line2: Color32::from_rgb(0x6c, 0x3b, 0x3e),
                page: Color32::from_rgb(0x0c, 0x05, 0x06),
                panel: Color32::from_rgb(0x1c, 0x0e, 0x11),
                text: Color32::from_rgb(0xff, 0xf1, 0xef),
                muted: Color32::from_rgb(0xae, 0x8f, 0x8b),
            },
            ThemePreset::Mono => Palette {
                accent: Color32::from_rgb(0xf2, 0xf2, 0xed),
                mint: Color32::from_rgb(0xb7, 0xc0, 0xba),
                amber: Color32::from_rgb(0xd7, 0xd7, 0xd0),
                coral: Color32::from_rgb(0xee, 0xee, 0xea),
                line: Color32::from_rgb(0x34, 0x38, 0x36),
                line2: Color32::from_rgb(0x50, 0x55, 0x52),
                page: Color32::from_rgb(0x08, 0x09, 0x09),
                panel: Color32::from_rgb(0x15, 0x18, 0x17),
                text: Color32::from_rgb(0xf2, 0xf2, 0xed),
                muted: Color32::from_rgb(0x9a, 0xa0, 0x9c),
            },
        }
    }
}

impl Palette {
    /// `--bg-raise`: raised surfaces (search field, secondary buttons).
    pub fn bg_raise(&self) -> Color32 {
        mix(self.panel, self.line2, 0.42)
    }

    /// `--bg-deep`: the session card and console background.
    pub fn bg_deep(&self) -> Color32 {
        mix(self.panel, self.page, 0.22)
    }

    /// `--bg-input`: text inputs and search fields.
    pub fn bg_input(&self) -> Color32 {
        mix(self.page, self.panel, 0.38)
    }

    /// `--bg-track`: progress/bar tracks and neutral badges.
    pub fn bg_track(&self) -> Color32 {
        mix(self.line2, self.panel, 0.48)
    }

    /// `--bg-field`: setting field cards.
    pub fn bg_field(&self) -> Color32 {
        mix(self.panel, self.page, 0.2)
    }

    /// `--border-accent`: focus and active borders.
    pub fn border_accent(&self) -> Color32 {
        mix(self.accent, self.line2, 0.58)
    }

    /// `--text-soft`: secondary text.
    pub fn text_soft(&self) -> Color32 {
        mix(self.text, self.muted, 0.26)
    }

    pub fn ok_bg(&self) -> Color32 {
        mix(self.mint, self.panel, 0.85)
    }

    pub fn ok_line(&self) -> Color32 {
        mix(self.mint, self.line2, 0.52)
    }

    pub fn warn_bg(&self) -> Color32 {
        mix(self.amber, self.panel, 0.85)
    }

    pub fn warn_line(&self) -> Color32 {
        mix(self.amber, self.line2, 0.48)
    }

    pub fn bad_bg(&self) -> Color32 {
        mix(self.coral, self.panel, 0.85)
    }

    pub fn bad_line(&self) -> Color32 {
        mix(self.coral, self.line2, 0.52)
    }

    /// Text drawn on top of the accent colour (web `color-mix(acc 20%, #000)`).
    pub fn on_accent(&self) -> Color32 {
        mix(self.accent, Color32::BLACK, 0.8)
    }
}

/// Blend `a` towards `b` by `t` (0..=1), in sRGB space.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

/// Translucent version of a colour (used for pill backgrounds).
pub fn alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Install the Windows system fonts when available so the window matches
/// the rest of the desktop; egui's bundled fonts stay as fallback and for
/// glyph coverage.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    #[cfg(windows)]
    {
        if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
            fonts
                .font_data
                .insert("segoe-ui".to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "segoe-ui".to_owned());
        }
        if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
            fonts
                .font_data
                .insert("consolas".to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "consolas".to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

/// Apply one of the seven dashboard themes to the egui context.
pub fn apply(ctx: &egui::Context, preset: ThemePreset) {
    let p = preset.palette();
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();

    style.text_styles = [
        (TextStyle::Heading, FontId::proportional(20.0)),
        (TextStyle::Body, FontId::proportional(14.0)),
        (TextStyle::Monospace, FontId::monospace(13.0)),
        (TextStyle::Button, FontId::proportional(14.0)),
        (TextStyle::Small, FontId::proportional(11.5)),
        (
            TextStyle::Name("section".into()),
            FontId::proportional(16.0),
        ),
    ]
    .into();

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y = 26.0;
    style.spacing.indent = 18.0;
    style.spacing.slider_width = 160.0;
    style.spacing.combo_width = 220.0;
    style.spacing.menu_margin = Margin::same(6);
    style.spacing.window_margin = Margin::same(10);
    style.animation_time = 0.12;

    let v = &mut style.visuals;
    v.dark_mode = true;
    v.panel_fill = p.page;
    v.window_fill = p.panel;
    v.extreme_bg_color = p.bg_input();
    v.faint_bg_color = p.bg_field();
    v.override_text_color = Some(p.text);
    v.weak_text_color = Some(p.muted);
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.amber;
    v.error_fg_color = p.coral;
    v.window_stroke = Stroke::new(1.0, p.line2);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.selection.bg_fill = alpha(p.accent, 90);
    v.selection.stroke = Stroke::new(1.0, p.accent);

    let widgets = &mut v.widgets;
    widgets.noninteractive.bg_fill = p.panel;
    widgets.noninteractive.weak_bg_fill = p.panel;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.line);
    widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    widgets.noninteractive.corner_radius = CornerRadius::same(6);

    widgets.inactive.bg_fill = p.bg_raise();
    widgets.inactive.weak_bg_fill = p.bg_raise();
    widgets.inactive.bg_stroke = Stroke::new(1.0, p.line);
    widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    widgets.inactive.corner_radius = CornerRadius::same(8);

    widgets.hovered.bg_fill = mix(p.bg_raise(), p.accent, 0.15);
    widgets.hovered.weak_bg_fill = mix(p.bg_raise(), p.accent, 0.15);
    widgets.hovered.bg_stroke = Stroke::new(1.0, p.border_accent());
    widgets.hovered.fg_stroke = Stroke::new(1.5, p.text);
    widgets.hovered.corner_radius = CornerRadius::same(8);

    widgets.active.bg_fill = mix(p.bg_raise(), p.accent, 0.3);
    widgets.active.weak_bg_fill = mix(p.bg_raise(), p.accent, 0.3);
    widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    widgets.active.fg_stroke = Stroke::new(1.5, p.text);
    widgets.active.corner_radius = CornerRadius::same(8);

    widgets.open.bg_fill = p.bg_raise();
    widgets.open.weak_bg_fill = p.bg_raise();
    widgets.open.bg_stroke = Stroke::new(1.0, p.line);
    widgets.open.fg_stroke = Stroke::new(1.0, p.text);
    widgets.open.corner_radius = CornerRadius::same(8);

    ctx.set_style_of(egui::Theme::Dark, style);
    ctx.set_theme(egui::ThemePreference::Dark);
    *CURRENT.write() = preset;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_web_theme_has_a_palette_and_a_name() {
        for preset in ThemePreset::ALL {
            let palette = preset.palette();
            assert_ne!(palette.page, palette.text);
            assert_eq!(ThemePreset::from_name(preset.name()), preset);
        }
    }

    #[test]
    fn mixing_moves_between_the_two_colours() {
        let black = Color32::BLACK;
        let white = Color32::WHITE;
        assert_eq!(mix(black, white, 0.0), black);
        assert_eq!(mix(black, white, 1.0), white);
        assert_eq!(mix(black, white, 0.5), Color32::from_rgb(128, 128, 128));
    }
}
