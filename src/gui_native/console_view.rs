//! Application console view: the live log tail from `/api/logs`, with
//! auto-scroll, copy and clear controls.

use eframe::egui;
use egui::text::{LayoutJob, TextFormat};

use super::Lang;
use super::api::ApiClient;
use super::theme;
use super::widgets::badge;

fn line_color(line: &str) -> egui::Color32 {
    let p = theme::current_palette();
    let upper = line.to_ascii_uppercase();
    if upper.contains("FATAL")
        || upper.contains("PANIC")
        || upper.contains("ERROR")
        || upper.contains("FAILED")
        || upper.contains("FAILURE")
        || upper.contains("UNABLE TO")
        || upper.contains("CANNOT ")
        || upper.contains("GAGAL")
    {
        p.coral
    } else if upper.contains("WARN")
        || upper.contains("RETRY")
        || upper.contains("INVALID")
        || upper.contains("MISSING")
        || upper.contains("RATE LIMIT")
    {
        p.amber
    } else if upper.contains("DEBUG") || upper.contains("TRACE") {
        p.muted
    } else if upper.contains("READY")
        || upper.contains("ONLINE")
        || upper.contains("CONNECTED")
        || upper.contains("COMPLETED")
        || upper.contains("DOWNLOADED")
        || upper.contains("SUCCESS")
    {
        p.mint
    } else if upper.contains("DISCORD") {
        p.accent
    } else {
        p.text
    }
}

/// Split `2026/12/16 12:34:56 module:42: message` into its timestamp,
/// optional source tag and the remaining text (mirrors the dashboard's
/// console line parser).
fn split_line(line: &str) -> (Option<&str>, Option<&str>, &str) {
    let bytes = line.as_bytes();
    let timestamp = if bytes.len() >= 19
        && bytes[4] == b'/'
        && bytes[7] == b'/'
        && bytes[10] == b' '
        && bytes[13] == b':'
        && bytes[16] == b':'
    {
        // `get` instead of `&line[..19]`: a malformed line with a
        // multi-byte character at that offset must not panic.
        line.get(..19)
    } else {
        None
    };
    let Some(timestamp) = timestamp else {
        return (None, None, line);
    };
    let remainder = line.get(19..).unwrap_or(line).trim_start();
    if let Some(space) = remainder.find(' ') {
        let word = &remainder[..space];
        if word.ends_with(':') && word.contains(':') {
            return (Some(timestamp), Some(word), remainder[space..].trim_start());
        }
    }
    (Some(timestamp), None, remainder)
}

/// Append message text, highlighting `[tag]` segments like the web
/// console does.
fn append_message(
    job: &mut LayoutJob,
    rest: &str,
    base: egui::Color32,
    accent: egui::Color32,
    font: &egui::FontId,
) {
    let mut remaining = rest;
    while let Some(start) = remaining.find('[') {
        let Some(end_rel) = remaining[start..].find(']') else {
            break;
        };
        let end = start + end_rel;
        if start > 0 {
            job.append(
                &remaining[..start],
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color: base,
                    ..Default::default()
                },
            );
        }
        job.append(
            &remaining[start..=end],
            0.0,
            TextFormat {
                font_id: font.clone(),
                color: accent,
                ..Default::default()
            },
        );
        remaining = &remaining[end + 1..];
    }
    if !remaining.is_empty() {
        job.append(
            remaining,
            0.0,
            TextFormat {
                font_id: font.clone(),
                color: base,
                ..Default::default()
            },
        );
    }
}

/// Build a coloured layout for one console line: dim timestamp, accent
/// source tag, then the message coloured by severity.
fn line_job(line: &str) -> LayoutJob {
    let p = theme::current_palette();
    let mut job = LayoutJob::default();
    let font = egui::FontId::monospace(12.5);
    let (timestamp, source, rest) = split_line(line);
    if let Some(timestamp) = timestamp {
        job.append(
            timestamp,
            0.0,
            TextFormat {
                font_id: font.clone(),
                color: p.muted,
                ..Default::default()
            },
        );
        job.append(
            " ",
            0.0,
            TextFormat {
                font_id: font.clone(),
                ..Default::default()
            },
        );
    }
    if let Some(source) = source {
        job.append(
            source,
            0.0,
            TextFormat {
                font_id: font.clone(),
                color: p.accent,
                ..Default::default()
            },
        );
        job.append(
            " ",
            0.0,
            TextFormat {
                font_id: font.clone(),
                ..Default::default()
            },
        );
    }
    append_message(&mut job, rest, line_color(line), p.accent, &font);
    job
}

/// Render the console page.
pub fn show(
    ui: &mut egui::Ui,
    lang: Lang,
    lines: &mut Vec<String>,
    error: &Option<String>,
    follow: &mut bool,
    _api: &ApiClient,
) {
    let p = theme::current_palette();
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        match error {
            None => {
                badge(ui, lang.pick("LIVE LOG", "LOG LIVE"), p.mint);
            }
            Some(error) => {
                badge(ui, lang.pick("LOG OFFLINE", "LOG TERPUTUS"), p.coral).on_hover_text(error);
            }
        }
        ui.label(
            egui::RichText::new(format!("{} {}", lines.len(), lang.pick("lines", "baris")))
                .small()
                .color(p.muted),
        );
        ui.separator();
        let follow_label = if *follow {
            lang.pick("Auto-scroll: on", "Auto-scroll: aktif")
        } else {
            lang.pick("Auto-scroll: off", "Auto-scroll: mati")
        };
        if ui.selectable_label(*follow, follow_label).clicked() {
            *follow = !*follow;
        }
        if ui.button(lang.pick("Copy logs", "Salin log")).clicked() && !lines.is_empty() {
            ui.ctx().copy_text(lines.join("\n"));
        }
        if ui
            .button(lang.pick("Clear view", "Bersihkan tampilan"))
            .clicked()
        {
            lines.clear();
        }
    });
    ui.add_space(4.0);

    egui::Frame::new()
        .fill(egui::Color32::from_rgb(0x08, 0x08, 0x0c))
        .corner_radius(10)
        .inner_margin(egui::Margin::same(10))
        .stroke(egui::Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(*follow)
                .show(ui, |ui| {
                    if lines.is_empty() {
                        ui.label(
                            egui::RichText::new(lang.pick(
                                "Waiting for application output...",
                                "Menunggu output aplikasi...",
                            ))
                            .weak()
                            .monospace(),
                        );
                    }
                    for line in lines.iter() {
                        ui.label(line_job(line));
                    }
                });
        });
}
