//! Status views: the Dashboard overview and the Activity (history jobs)
//! page, split like the web dashboard's `data-page` sections.

use eframe::egui;
use serde_json::Value;

use super::Lang;
use super::api::{ApiClient, Request};
use super::theme::{self, Palette};
use super::widgets::{self, human_bytes, plain_card, relative_time};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum JobFilter {
    #[default]
    All,
    Active,
    Completed,
    Failed,
}

impl JobFilter {
    fn label(self, lang: Lang) -> &'static str {
        match self {
            JobFilter::All => lang.pick("All", "Semua"),
            JobFilter::Active => lang.pick("Active", "Aktif"),
            JobFilter::Completed => lang.pick("Completed", "Selesai"),
            JobFilter::Failed => lang.pick("Failed", "Gagal"),
        }
    }
}

/// UI state of the status pages that must survive between frames.
#[derive(Default)]
pub struct StatusState {
    filter: JobFilter,
    search: String,
    /// Rolling 30-minute download series (one slot per minute).
    series: Vec<i64>,
    last_total: Option<i64>,
    last_minute: Option<i64>,
    /// Rolling queue depth for the mini bar chart.
    bars: Vec<i64>,
}

impl StatusState {
    /// Route a global search query into the jobs filter.
    pub fn set_search(&mut self, query: &str) {
        self.search = query.to_string();
    }

    /// Update the rolling series from one status snapshot (mirrors the
    /// web dashboard's `track`, `queueBars` and `area` inputs). Called once
    /// per received status answer, never per rendered frame.
    pub(super) fn observe(&mut self, status: &Value) {
        let minute = chrono::Utc::now().timestamp() / 60;
        match self.last_minute {
            None => {
                self.last_minute = Some(minute);
                self.series = vec![0; 30];
            }
            Some(mut last) => {
                while last < minute {
                    self.series.push(0);
                    last += 1;
                }
                self.last_minute = Some(last);
            }
        }
        let total = widgets::number(status, "/downloads/total");
        if let Some(previous) = self.last_total
            && total > previous
            && let Some(slot) = self.series.last_mut()
        {
            // Saturating: malformed counters must not overflow the chart.
            *slot = slot.saturating_add(total.saturating_sub(previous));
        }
        self.last_total = Some(total);
        let excess = self.series.len().saturating_sub(30);
        if excess > 0 {
            self.series.drain(..excess);
        }
        let queue = widgets::number(status, "/downloads/inFlight")
            .saturating_add(widgets::number(status, "/downloads/queued"));
        self.bars.push(queue);
        if self.bars.len() > 7 {
            self.bars.remove(0);
        }
    }
}

fn group_digits(value: i64) -> String {
    let negative = value < 0;
    // `unsigned_abs` also handles i64::MIN, where `abs` overflows.
    let digits = value.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push('.');
        }
        grouped.push(ch);
    }
    if negative {
        format!("-{grouped}")
    } else {
        grouped
    }
}

fn job_kind(status: &str) -> JobFilter {
    // Same classification as the web dashboard's `jobKind` regexes
    // (`/ERROR/i`, `/Waiting|Downloading|Abort Requested/i`).
    let lower = status.to_ascii_lowercase();
    if lower.contains("error") {
        JobFilter::Failed
    } else if lower.contains("waiting")
        || lower.contains("downloading")
        || lower.contains("abort requested")
    {
        JobFilter::Active
    } else {
        JobFilter::Completed
    }
}

fn job_color(kind: JobFilter, p: Palette) -> egui::Color32 {
    match kind {
        JobFilter::Failed => p.coral,
        JobFilter::Active => p.amber,
        JobFilter::Completed => p.mint,
        JobFilter::All => p.text,
    }
}

/// Small vector icons for the four filter tiles.
fn job_icon(painter: &egui::Painter, rect: egui::Rect, filter: JobFilter, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.7, color);
    let center = rect.center();
    match filter {
        JobFilter::All => {
            for offset in [-5.0, 0.0, 5.0] {
                painter.line_segment(
                    [
                        center + egui::vec2(-8.0, offset),
                        center + egui::vec2(8.0, offset),
                    ],
                    stroke,
                );
            }
        }
        JobFilter::Active => {
            painter.add(egui::Shape::line(
                vec![
                    center + egui::vec2(-9.0, 0.0),
                    center + egui::vec2(-4.0, 0.0),
                    center + egui::vec2(-1.0, -7.0),
                    center + egui::vec2(3.0, 7.0),
                    center + egui::vec2(6.0, 0.0),
                    center + egui::vec2(9.0, 0.0),
                ],
                stroke,
            ));
        }
        JobFilter::Completed => {
            painter.add(egui::Shape::line(
                vec![
                    center + egui::vec2(-7.0, 0.0),
                    center + egui::vec2(-2.0, 6.0),
                    center + egui::vec2(8.0, -7.0),
                ],
                stroke,
            ));
        }
        JobFilter::Failed => {
            painter.circle_stroke(center, 8.0, stroke);
            painter.line_segment(
                [
                    center + egui::vec2(0.0, -4.0),
                    center + egui::vec2(0.0, 2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [center + egui::vec2(0.0, 5.0), center + egui::vec2(0.0, 5.5)],
                stroke,
            );
        }
    }
}

fn error_banner(ui: &mut egui::Ui, lang: Lang, error: &Option<String>) {
    let Some(error) = error else { return };
    let p = theme::current_palette();
    egui::Frame::new()
        .fill(theme::alpha(p.coral, 30))
        .corner_radius(8)
        .inner_margin(egui::Margin::same(10))
        .stroke(egui::Stroke::new(1.0, p.coral))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{}: {error}",
                    lang.pick("Dashboard offline", "Dashboard offline")
                ))
                .small()
                .color(p.coral),
            );
        });
    ui.add_space(6.0);
}

fn loading(ui: &mut egui::Ui, lang: Lang) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label(lang.pick(
            "Waiting for dashboard data...",
            "Menunggu data dashboard...",
        ));
    });
}

/// Dashboard overview page (`.nx-page[data-page="dashboard"]`).
pub fn dashboard(
    ui: &mut egui::Ui,
    lang: Lang,
    state: &mut StatusState,
    status: &Option<Value>,
    error: &Option<String>,
    api: &ApiClient,
) {
    error_banner(ui, lang, error);
    let Some(status) = status else {
        loading(ui, lang);
        return;
    };
    let p = theme::current_palette();

    let width = ui.available_width();
    if width >= 900.0 {
        let usable = width - 44.0;
        let unit = usable / 3.25;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            ui.allocate_ui_with_layout(
                egui::vec2(unit, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    hero_card(ui, status, state, lang, p);
                    ui.add_space(22.0);
                    history_card(ui, status, lang, p);
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(unit, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    queue_card(ui, status, state, lang, p);
                    ui.add_space(22.0);
                    guild_card(ui, status, lang, p);
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(usable * 1.25 / 3.25, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    transfer_card(ui, status, state, lang, p);
                },
            );
        });
    } else {
        hero_card(ui, status, state, lang, p);
        ui.add_space(22.0);
        queue_card(ui, status, state, lang, p);
        ui.add_space(22.0);
        transfer_card(ui, status, state, lang, p);
        ui.add_space(22.0);
        history_card(ui, status, lang, p);
        ui.add_space(22.0);
        guild_card(ui, status, lang, p);
    }
    ui.add_space(22.0);
    notes_card(ui, status, lang);
    let _ = api;
}

fn hero_card(ui: &mut egui::Ui, status: &Value, state: &StatusState, lang: Lang, p: Palette) {
    plain_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(group_digits(widgets::number(status, "/downloads/total")))
                    .size(30.0)
                    .strong(),
            );
            let rate = state.series.last().copied().unwrap_or(0);
            widgets::badge(ui, format!("+{rate}/min"), p.mint);
        });
        ui.label(
            egui::RichText::new(lang.pick("Total media archived", "Total media tersimpan"))
                .size(13.0)
                .color(p.muted),
        );
        ui.add_space(8.0);
        donut(ui, status, lang, p);
        ui.add_space(4.0);
        let last_download = widgets::text(status, "/downloads/lastDownload");
        ui.label(
            egui::RichText::new(if last_download.is_empty() {
                lang.pick("No recent download", "Belum ada unduhan terbaru")
                    .to_string()
            } else {
                format!(
                    "{} {}",
                    lang.pick("Last download", "Unduhan terakhir"),
                    relative_time(&last_download, lang)
                )
            })
            .size(12.0)
            .color(p.muted),
        );
    });
}

fn queue_card(ui: &mut egui::Ui, status: &Value, state: &StatusState, lang: Lang, p: Palette) {
    plain_card(ui, |ui| {
        ui.label(
            egui::RichText::new(format!(
                "{} {}",
                widgets::number(status, "/downloads/inFlight"),
                lang.pick("active", "aktif")
            ))
            .size(28.0)
            .strong(),
        );
        ui.label(
            egui::RichText::new(format!(
                "{} {} · {} {}",
                widgets::number(status, "/downloads/queued"),
                lang.pick("queued", "antre"),
                widgets::number(status, "/downloads/workers"),
                lang.pick("workers", "worker")
            ))
            .size(13.0)
            .color(p.muted),
        );
        ui.add_space(10.0);
        let workers = widgets::number(status, "/downloads/workers");
        queue_bars(ui, &state.bars, workers, p.accent, lang);
    });
}

fn transfer_card(ui: &mut egui::Ui, status: &Value, state: &StatusState, lang: Lang, p: Palette) {
    plain_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("Transfer").size(16.0).strong());
                ui.label(
                    egui::RichText::new(
                        lang.pick("Downloads per minute · live", "Unduhan per menit · live"),
                    )
                    .size(13.0)
                    .color(p.muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let peak = state.series.iter().copied().max().unwrap_or(0);
                widgets::badge(
                    ui,
                    format!("{} {}", lang.pick("peak", "puncak"), peak),
                    p.muted,
                );
            });
        });
        ui.add_space(8.0);
        let current = state.series.last().copied().unwrap_or(0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(current.to_string()).size(24.0).strong());
            widgets::badge(
                ui,
                format!("{current}/min"),
                if current > 0 { p.mint } else { p.muted },
            );
        });
        ui.label(
            egui::RichText::new(lang.pick("Last 30 minutes", "30 menit terakhir"))
                .size(13.0)
                .color(p.muted),
        );
        activity_chart(ui, &state.series, p.accent);
        ui.add_space(6.0);
        pulse(ui, status, p.mint);
    });
}

fn history_card(ui: &mut egui::Ui, status: &Value, lang: Lang, p: Palette) {
    plain_card(ui, |ui| {
        let running = widgets::number(status, "/history/running");
        let waiting = widgets::number(status, "/history/waiting");
        let failed = widgets::number(status, "/history/failed");
        let completed = widgets::number(status, "/history/completed");
        ui.label(
            egui::RichText::new(format!("{} {}", running, lang.pick("running", "jalan")))
                .size(28.0)
                .strong(),
        );
        ui.label(
            egui::RichText::new(format!(
                "{} {} · {} {}",
                waiting,
                lang.pick("waiting", "tunggu"),
                failed,
                lang.pick("failed", "gagal")
            ))
            .size(13.0)
            .color(p.muted),
        );
        ui.add_space(8.0);
        // i128 keeps the percentage safe for extreme/malformed counters
        // (i64::MAX would overflow `completed * 100` in debug builds).
        let total = (completed as i128 + running as i128 + waiting as i128 + failed as i128).max(0);
        let percent = if total > 0 {
            (completed as i128 * 100 / total).clamp(0, 100)
        } else {
            0
        };
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{completed} {}", lang.pick("completed", "selesai")))
                    .small()
                    .color(p.muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!("{percent}%"))
                        .small()
                        .color(p.muted),
                );
            });
        });
        widgets::progress(ui, percent as f32 / 100.0, p.mint);
    });
}

fn guild_card(ui: &mut egui::Ui, status: &Value, lang: Lang, p: Palette) {
    plain_card(ui, |ui| {
        ui.label(
            egui::RichText::new(group_digits(widgets::number(status, "/bot/guildCount")))
                .size(28.0)
                .strong(),
        );
        ui.label(
            egui::RichText::new(lang.pick("Connected servers", "Server terhubung"))
                .size(13.0)
                .color(p.muted),
        );
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(lang.pick("Active scope", "Cakupan aktif"))
                .size(13.0)
                .strong(),
        );
        for (key, value) in [
            (
                lang.pick("Settings file", "File pengaturan"),
                widgets::text(status, "/config/file"),
            ),
            (
                lang.pick("Channels", "Channel"),
                group_digits(widgets::number(status, "/config/boundChannels")),
            ),
            (
                lang.pick("Categories", "Kategori"),
                group_digits(widgets::number(status, "/config/boundCategories")),
            ),
            (
                lang.pick("Servers", "Server"),
                group_digits(widgets::number(status, "/config/boundServers")),
            ),
            (
                lang.pick("Users", "Pengguna"),
                group_digits(widgets::number(status, "/config/boundUsers")),
            ),
            (
                lang.pick("Timeout", "Timeout"),
                format!("{}s", widgets::number(status, "/config/downloadTimeout")),
            ),
            (
                lang.pick("Retries", "Percobaan ulang"),
                group_digits(widgets::number(status, "/config/downloadRetryMax")),
            ),
            (
                lang.pick("File limit", "Batas file"),
                human_bytes(widgets::number(status, "/config/maxFileSize")),
            ),
            (
                lang.pick("History slots", "Slot riwayat"),
                group_digits(widgets::number(status, "/config/historyMaxJobs")),
            ),
            (
                lang.pick("Settings watch", "Pantau file"),
                if widgets::flag(status, "/config/watchSettings") {
                    lang.pick("On", "Aktif").to_string()
                } else {
                    lang.pick("Off", "Mati").to_string()
                },
            ),
        ] {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(key).small().color(p.muted));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(value).small().strong());
                });
            });
        }
    });
}

fn notes_card(ui: &mut egui::Ui, status: &Value, lang: Lang) {
    plain_card(ui, |ui| {
        ui.label(
            egui::RichText::new(lang.pick("System health", "Kesehatan sistem"))
                .size(16.0)
                .strong(),
        );
        ui.add_space(4.0);
        ui.label(health_notes(lang, status));
    });
}

/// Activity page (`.nx-page[data-page="activity"]`): the history jobs
/// table with filters, search, counts and cancellation.
pub fn activity(
    ui: &mut egui::Ui,
    lang: Lang,
    state: &mut StatusState,
    status: &Option<Value>,
    error: &Option<String>,
    api: &ApiClient,
) {
    error_banner(ui, lang, error);
    let Some(status) = status else {
        loading(ui, lang);
        return;
    };
    let p = theme::current_palette();
    let jobs = status
        .pointer("/history/jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    egui::Frame::new()
        .fill(p.panel)
        .corner_radius(12)
        .inner_margin(egui::Margin::same(18))
        .stroke(egui::Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(lang.pick("Scan activity", "Aktivitas pemindaian"))
                        .size(16.0)
                        .strong(),
                );
                widgets::badge(ui, jobs.len().to_string(), p.muted);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(lang.pick("Refresh", "Segarkan")).clicked() {
                        api.send(Request::Status);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut state.search)
                            .hint_text(
                                lang.pick("Search channel or status", "Cari channel atau status"),
                            )
                            .desired_width(ui.available_width().min(220.0)),
                    );
                });
            });
            ui.add_space(6.0);

            let count_kind = |kind: JobFilter| {
                jobs.iter()
                    .filter(|job| {
                        let status = job
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        job_kind(status) == kind
                    })
                    .count()
            };
            ui.columns(4, |columns| {
                for (index, filter) in [
                    JobFilter::All,
                    JobFilter::Active,
                    JobFilter::Completed,
                    JobFilter::Failed,
                ]
                .into_iter()
                .enumerate()
                {
                    let count = if filter == JobFilter::All {
                        jobs.len()
                    } else {
                        count_kind(filter)
                    };
                    let label = format!("{} ({count})", filter.label(lang));
                    if widgets::tile(
                        &mut columns[index],
                        state.filter == filter,
                        &label,
                        |painter, rect, color| job_icon(painter, rect, filter, color),
                    ) {
                        state.filter = filter;
                    }
                }
            });
            ui.add_space(6.0);

            let query = state.search.to_lowercase();
            let visible: Vec<&Value> = jobs
                .iter()
                .filter(|job| {
                    let status = job
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    state.filter == JobFilter::All || job_kind(status) == state.filter
                })
                .filter(|job| {
                    if query.is_empty() {
                        return true;
                    }
                    let channel = job
                        .get("channelId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let status = job
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let origin = job
                        .get("origin")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    format!("{channel} {status} {origin}")
                        .to_lowercase()
                        .contains(&query)
                })
                .collect();

            if visible.is_empty() {
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new(
                            lang.pick("No matching activity.", "Belum ada aktivitas yang cocok."),
                        )
                        .color(p.muted),
                    );
                });
                ui.add_space(10.0);
                return;
            }
            egui::ScrollArea::horizontal()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Grid::new("ddg-jobs")
                        .num_columns(5)
                        .striped(true)
                        .spacing([18.0, 6.0])
                        .show(ui, |ui| {
                            for header in [
                                "Channel",
                                lang.pick("Status", "Status"),
                                lang.pick("Source", "Sumber"),
                                lang.pick("Updated", "Diperbarui"),
                                lang.pick("Action", "Aksi"),
                            ] {
                                ui.label(
                                    egui::RichText::new(header)
                                        .size(13.0)
                                        .strong()
                                        .color(p.text_soft()),
                                );
                            }
                            ui.end_row();

                            for job in visible {
                                let channel = job
                                    .get("channelId")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let status_text = job
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let kind = job_kind(status_text);
                                ui.label(egui::RichText::new(channel).monospace())
                                    .on_hover_text(format!(
                                        "{} · {}",
                                        job.get("downloadCount")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(0),
                                        human_bytes(
                                            job.get("downloadSize")
                                                .and_then(Value::as_i64)
                                                .unwrap_or(0)
                                        )
                                    ));
                                widgets::status_chip(ui, status_text, job_color(kind, p));
                                ui.label(
                                    job.get("origin")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default(),
                                );
                                let updated = job
                                    .get("updated")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                ui.label(relative_time(updated, lang));
                                if kind == JobFilter::Active && !channel.is_empty() {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(
                                                    lang.pick("Cancel", "Batalkan"),
                                                )
                                                .small()
                                                .color(p.coral),
                                            )
                                            .fill(theme::alpha(p.coral, 26)),
                                        )
                                        .clicked()
                                    {
                                        api.send(Request::CancelHistory(channel.to_string()));
                                    }
                                } else {
                                    ui.label("");
                                }
                                ui.end_row();
                            }
                        });
                });
        });
}

// ---------------------------------------------------------------------
// Mini charts
// ---------------------------------------------------------------------

/// Animated activity pulse (web `updatePulse`): 28 bars whose height
/// follows a sine wave scaled by the current queue load.
fn pulse(ui: &mut egui::Ui, status: &Value, color: egui::Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let count = 28usize;
    let gap = 4.0;
    let bar_width = ((rect.width() - gap * (count - 1) as f32) / count as f32).max(1.0);
    let workers = widgets::number(status, "/downloads/workers").max(1) as f32;
    let load = ((widgets::number(status, "/downloads/inFlight")
        .saturating_add(widgets::number(status, "/downloads/queued"))) as f32
        / (workers * 3.0))
        .min(1.0);
    let phase = (widgets::number(status, "/downloads/total") % 11) as f32;
    for index in 0..count {
        let wave = ((index as f32 * 0.72 + phase).sin() + 1.0) / 2.0;
        let height = rect.height() * (0.18 + wave * (0.32 + load * 0.5));
        let x = rect.left() + index as f32 * (bar_width + gap);
        let bar = egui::Rect::from_min_size(
            egui::pos2(x, rect.bottom() - height),
            egui::vec2(bar_width, height),
        );
        painter.rect_filled(
            bar,
            egui::CornerRadius::same(2),
            theme::mix(p_placeholder(color), color, wave),
        );
    }
}

/// Helper so the pulse can blend from the line colour to the accent.
fn p_placeholder(color: egui::Color32) -> egui::Color32 {
    let p = theme::current_palette();
    theme::mix(p.line2, color, 0.2)
}

/// Rolling queue-depth bars (web `queueBars`).
fn queue_bars(ui: &mut egui::Ui, bars: &[i64], workers: i64, color: egui::Color32, lang: Lang) {
    let p = theme::current_palette();
    if bars.is_empty() || bars.iter().all(|value| *value == 0) {
        ui.label(
            egui::RichText::new(lang.pick("No transfers yet", "Belum ada transfer"))
                .small()
                .color(p.muted),
        );
        return;
    }
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(170.0), 90.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    // The web chart scales against max(queue history, worker capacity) so a
    // full queue still reads as full when the history maximum is lower.
    let max = (bars.iter().copied().max().unwrap_or(1).max(1)).max(workers.max(1)) as f32;
    let count = bars.len();
    let gap = 14.0;
    let width = ((rect.width() - gap * (count as f32 - 1.0)) / count as f32).clamp(2.0, 12.0);
    for (index, value) in bars.iter().enumerate() {
        let height = rect.height() * (*value as f32 / max).max(0.06);
        let bar = egui::Rect::from_min_size(
            egui::pos2(
                rect.left() + index as f32 * (width + gap),
                rect.bottom() - height,
            ),
            egui::vec2(width, height),
        );
        painter.rect_filled(bar, egui::CornerRadius::same(6), color);
    }
}

/// History donut + legend (web `donut`).
fn donut(ui: &mut egui::Ui, status: &Value, lang: Lang, p: Palette) {
    let running = widgets::number(status, "/history/running") as f32;
    let waiting = widgets::number(status, "/history/waiting") as f32;
    let failed = widgets::number(status, "/history/failed") as f32;
    let total = running + waiting + failed;

    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(76.0, 76.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let center = rect.center();
        let radius = 28.0;
        painter.circle_stroke(center, radius, egui::Stroke::new(8.0, p.line2));
        if total > 0.0 {
            let mut offset = -std::f32::consts::FRAC_PI_2;
            for (value, color) in [(running, p.accent), (waiting, p.amber), (failed, p.coral)] {
                if value <= 0.0 {
                    continue;
                }
                let sweep = value / total * std::f32::consts::TAU;
                let steps = ((sweep / std::f32::consts::TAU) * 64.0).ceil().max(2.0) as usize;
                let mut previous = center + egui::vec2(offset.cos(), offset.sin()) * radius;
                for step in 1..=steps {
                    let angle = offset + sweep * step as f32 / steps as f32;
                    let point = center + egui::vec2(angle.cos(), angle.sin()) * radius;
                    painter.line_segment([previous, point], egui::Stroke::new(8.0, color));
                    previous = point;
                }
                offset += sweep;
            }
        }
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for (label, value, color) in [
                (lang.pick("Running", "Jalan"), running as i64, p.accent),
                (lang.pick("Waiting", "Tunggu"), waiting as i64, p.amber),
                (lang.pick("Failed", "Gagal"), failed as i64, p.coral),
            ] {
                ui.horizontal(|ui| {
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot.center(), 3.5, color);
                    ui.label(egui::RichText::new(label).size(13.0).color(p.muted));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(value.to_string())
                                .size(13.0)
                                .strong()
                                .color(p.text),
                        );
                    });
                });
            }
        });
    });
}

/// Rolling per-minute download area chart (web `area`). A flat line is
/// drawn even while every value is zero, so the graph is always visible.
fn activity_chart(ui: &mut egui::Ui, series: &[i64], color: egui::Color32) {
    let p = theme::current_palette();
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 170.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    for fraction in [0.0, 0.25, 0.5, 0.75, 1.0] {
        let y = rect.bottom() - fraction * rect.height();
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            egui::Stroke::new(1.0, theme::alpha(p.line2, 150)),
        );
    }
    if series.is_empty() {
        return;
    }
    let max = series.iter().copied().max().unwrap_or(0).max(4) as f32;
    let step = if series.len() > 1 {
        rect.width() / (series.len() - 1) as f32
    } else {
        rect.width()
    };
    let points: Vec<egui::Pos2> = series
        .iter()
        .enumerate()
        .map(|(index, value)| {
            egui::pos2(
                rect.left() + index as f32 * step,
                // Keep the zero line a few pixels above the border so it
                // stays visible when there is no activity yet.
                rect.bottom() - 4.0 - (*value as f32 / max) * (rect.height() - 8.0),
            )
        })
        .collect();
    if points.len() < 2 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    for point in &points {
        mesh.colored_vertex(*point, theme::alpha(color, 50));
        mesh.colored_vertex(egui::pos2(point.x, rect.bottom()), theme::alpha(color, 0));
    }
    for index in 1..points.len() {
        let base = ((index - 1) * 2) as u32;
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base + 1, base + 2, base + 3);
    }
    painter.add(egui::Shape::mesh(mesh));
    for pair in points.windows(2) {
        painter.line_segment([pair[0], pair[1]], egui::Stroke::new(2.0, color));
    }
}

/// One-line health summary, ported from the dashboard's `render` notes.
fn health_notes(lang: Lang, status: &Value) -> String {
    let runtime = widgets::text(status, "/runtime/state");
    let mut notes: Vec<String> = Vec::new();
    if runtime == "waiting" {
        notes.push(
            lang.pick(
                "Review Settings, then press Start when ready. Discord and workers are not running yet.",
                "Periksa Settings, lalu tekan Start saat siap. Belum ada koneksi Discord atau worker yang berjalan.",
            )
            .to_string(),
        );
    } else if runtime == "starting" || runtime == "initializing" {
        notes.push(
            lang.pick(
                "The runtime is opening the database and connecting to Discord.",
                "Runtime sedang membuka database dan menghubungkan Discord.",
            )
            .to_string(),
        );
    } else {
        if !widgets::flag(status, "/bot/ready") {
            notes.push(
                lang.pick(
                    "Discord connection is not ready.",
                    "Koneksi Discord belum siap.",
                )
                .to_string(),
            );
        }
        let queued = widgets::number(status, "/downloads/queued");
        let workers = widgets::number(status, "/downloads/workers");
        if widgets::flag(status, "/downloads/queueStopped") {
            notes.push(
                lang.pick(
                    "The transfer queue is stopped.",
                    "Antrean transfer sedang berhenti.",
                )
                .to_string(),
            );
        } else if queued > workers.saturating_mul(4) {
            notes.push(
                lang.pick(
                    "The transfer queue is under heavy load.",
                    "Beban antrean transfer sedang tinggi.",
                )
                .to_string(),
            );
        }
        let failed = widgets::number(status, "/history/failed");
        if failed > 0 {
            notes.push(match lang {
                Lang::En => format!("{failed} history job(s) need attention."),
                Lang::Id => format!("{failed} job riwayat perlu diperiksa."),
            });
        }
    }
    if notes.is_empty() {
        notes.push(
            lang.pick(
                "All monitored systems are healthy.",
                "Semua sistem yang dipantau dalam kondisi baik.",
            )
            .to_string(),
        );
    }
    notes.join(" ")
}
