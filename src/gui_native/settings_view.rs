//! Configuration center: a native editor for the same document served by
//! `GET/POST /api/config`.
//!
//! The editor is template-driven like the web dashboard: the configuration
//! JSON is walked recursively, optional (`null`) values offer the template
//! default, secrets are write-only, categories and the normal/advanced mode
//! mirror `assets/index.html`, and saving goes through the exact same API
//! (and therefore the same validation and backup logic).

use std::collections::{HashMap, HashSet};

use eframe::egui;
use serde_json::{Value, json};

use super::api::{ApiClient, Request};
use super::theme;
use super::widgets;
use super::{Lang, ToastStack};

// ---------------------------------------------------------------------
// Categories, normal mode, ordering (ported from assets/index.html)
// ---------------------------------------------------------------------

struct Category {
    id: &'static str,
    en: &'static str,
    id_label: &'static str,
    desc_en: &'static str,
    desc_id: &'static str,
    keys: &'static [&'static str],
}

const CATEGORIES: &[Category] = &[
    Category {
        id: "access",
        en: "Access & accounts",
        id_label: "Akses & akun",
        desc_en: "Discord credentials, media service accounts, administrators, and control channels.",
        desc_id: "Token Discord, akun layanan media, administrator, dan channel kontrol.",
        keys: &["credentials", "admins", "adminChannels"],
    },
    Category {
        id: "program",
        en: "Application & GUI",
        id_label: "Aplikasi & GUI",
        desc_en: "Process behavior, local dashboard, connection checks, backups, and configuration updates.",
        desc_id: "Perilaku proses, dashboard lokal, pemeriksaan koneksi, backup, dan pembaruan konfigurasi.",
        keys: &[
            "processLimit",
            "githubUpdateChecking",
            "exitOnBadConnection",
            "watchSettings",
            "guiEnabled",
            "guiAddress",
            "guiOpenBrowser",
            "guiAutoStart",
            "guiCloseToTray",
            "guiStartMinimized",
            "backupDatabaseOnStart",
            "checkupRate",
            "connectionCheck",
            "connectionCheckRate",
            "historyManagerRate",
            "inflateDownloadCount",
            "europeanNumbers",
        ],
    },
    Category {
        id: "discord",
        en: "Discord behavior",
        id_label: "Perilaku Discord",
        desc_en: "Message scanning, bot commands, Discord timeouts, and error responses.",
        desc_id: "Pemindaian pesan, command bot, timeout Discord, dan respons error.",
        keys: &[
            "scanEdits",
            "ignoreBots",
            "scanOwnMessages",
            "allowCommands",
            "allowGeneralCommands",
            "commandPrefix",
            "commandTagging",
            "discordTimeout",
            "sendErrorMessages",
        ],
    },
    Category {
        id: "downloads",
        en: "Download engine",
        id_label: "Mesin unduhan",
        desc_en: "Parallel workers, queue capacity, retries, redirects, timeouts, and transfer size limits.",
        desc_id: "Worker paralel, antrean, retry, redirect, timeout, dan batas ukuran transfer.",
        keys: &[
            "downloadTimeout",
            "downloadRetryMax",
            "downloadWorkers",
            "historyDownloadWorkers",
            "downloadQueueSize",
            "downloadMaxFileSize",
            "downloadMaxRedirects",
        ],
    },
    Category {
        id: "storage",
        en: "Storage & filters",
        id_label: "Penyimpanan & filter",
        desc_en: "File types, folder structure, filenames, image deduplication, allow/block filters, and media logs.",
        desc_id: "Jenis file, struktur folder, nama file, deduplikasi gambar, filter izin/blokir, dan pencatatan media.",
        keys: &[
            "save",
            "subfolders",
            "subfoldersFallback",
            "filenameDateFormat",
            "filenameFormat",
            "filepathNormalizeText",
            "filepathStripSymbols",
            "saveImages",
            "saveVideos",
            "saveAudioFiles",
            "saveTextFiles",
            "saveOtherFiles",
            "savePossibleDuplicates",
            "delayHandling",
            "delayHandlingHistory",
            "filters",
            "duplo",
            "duploThreshold",
            "logLinks",
            "logMessages",
        ],
    },
    Category {
        id: "history",
        en: "Channel history",
        id_label: "Riwayat channel",
        desc_en: "History jobs, automatic ranges, batch size, request delay, status reporting, and automatic exit.",
        desc_id: "Job history, rentang otomatis, ukuran batch, jeda request, status, dan penghentian otomatis.",
        keys: &[
            "historyMaxJobs",
            "autoHistory",
            "autoHistoryExit",
            "autoHistoryBefore",
            "autoHistorySince",
            "sendAutoHistoryStatus",
            "sendHistoryStatus",
            "outputHistoryStatus",
            "outputHistoryErrors",
            "historyRequestCount",
            "historyRequestDelay",
        ],
    },
    Category {
        id: "sources",
        en: "Archive sources",
        id_label: "Sumber arsip",
        desc_en: "Global rules and specific targets by user, server, category, or channel.",
        desc_id: "Aturan global dan target khusus berdasarkan user, server, kategori, atau channel.",
        keys: &[
            "all",
            "allBlacklistUsers",
            "allBlacklistServers",
            "allBlacklistCategories",
            "allBlacklistChannels",
            "users",
            "servers",
            "categories",
            "channels",
        ],
    },
    Category {
        id: "media",
        en: "Emoji & stickers",
        id_label: "Emoji & stiker",
        desc_en: "Emoji/sticker capture, selected servers, filename formats, and dedicated destinations.",
        desc_id: "Pengambilan emoji/stiker, server pilihan, format nama, dan folder tujuan khusus.",
        keys: &[
            "ignoreEmojis",
            "ignoreStickers",
            "ignoreEmojisWEBP",
            "emojisServers",
            "emojisFilenameFormat",
            "emojisDestination",
            "stickersServers",
            "stickersFilenameFormat",
            "stickersDestination",
        ],
    },
    Category {
        id: "forwarding",
        en: "File forwarding",
        id_label: "Penerusan file",
        desc_en: "Re-send media to one or more Discord channels, directly or with a caption.",
        desc_id: "Kirim ulang media ke satu atau beberapa channel Discord, langsung atau dengan caption.",
        keys: &[
            "sendFileToChannel",
            "sendFileToChannels",
            "sendFileDirectly",
            "sendFileCaption",
        ],
    },
    Category {
        id: "presence",
        en: "Presence & appearance",
        id_label: "Presence & tampilan",
        desc_en: "Bot status, activity, download reactions, typing indicator, and embed color.",
        desc_id: "Status bot, aktivitas, reaksi unduhan, indikator typing, dan warna embed.",
        keys: &[
            "presenceEnabled",
            "presenceStatus",
            "presenceType",
            "presenceLabel",
            "presenceDetails",
            "presenceState",
            "presenceRefreshRate",
            "reactWhenDownloaded",
            "reactWhenDownloadedEmoji",
            "reactWhenDownloadedHistory",
            "overwriteDefaultReaction",
            "historyTyping",
            "embedColor",
        ],
    },
    Category {
        id: "logging",
        en: "Logs & diagnostics",
        id_label: "Log & diagnosis",
        desc_en: "Log detail, message output, debugging, indentation, and log files.",
        desc_id: "Tingkat detail log, output pesan, debugging, format indentasi, dan file log.",
        keys: &[
            "verbose",
            "debug",
            "debugExtra",
            "settingsOutput",
            "logOutput",
            "logIndent",
            "messageOutput",
            "messageOutputHistory",
            "discordLogLevel",
        ],
    },
    Category {
        id: "paths",
        en: "Internal paths",
        id_label: "Path internal",
        desc_en: "Custom locations for cache, history, database, backups, Duplo, and media integrations.",
        desc_id: "Lokasi khusus untuk cache, riwayat, database, backup, Duplo, dan integrasi media.",
        keys: &[
            "overwriteCachePath",
            "overwriteHistoryPath",
            "overwriteDuploPath",
            "overwriteTwitterPath",
            "overwriteInstagramPath",
            "overwriteConstantsPath",
            "overwriteDatabasePath",
            "overwriteDatabaseBackupsPath",
        ],
    },
    Category {
        id: "advanced",
        en: "Advanced",
        id_label: "Lanjutan",
        desc_en: "Constants and compatibility options outside the primary categories.",
        desc_id: "Konstanta dan opsi kompatibilitas yang tidak termasuk kategori utama.",
        keys: &["_constants"],
    },
];

const NORMAL_KEYS: &[&str] = &[
    "credentials",
    "watchSettings",
    "guiEnabled",
    "guiOpenBrowser",
    "guiAutoStart",
    "guiCloseToTray",
    "guiStartMinimized",
    "scanEdits",
    "ignoreBots",
    "allowCommands",
    "commandPrefix",
    "discordTimeout",
    "downloadTimeout",
    "downloadRetryMax",
    "downloadWorkers",
    "historyDownloadWorkers",
    "downloadQueueSize",
    "downloadMaxFileSize",
    "save",
    "subfolders",
    "filenameFormat",
    "saveImages",
    "saveVideos",
    "saveAudioFiles",
    "saveTextFiles",
    "saveOtherFiles",
    "historyMaxJobs",
    "historyRequestCount",
    "historyRequestDelay",
    "servers",
    "channels",
    "ignoreEmojis",
    "ignoreStickers",
    "presenceEnabled",
    "presenceStatus",
    "presenceType",
    "presenceLabel",
    "logOutput",
];

const CREDENTIAL_ORDER: &[&str] = &[
    "token",
    "email",
    "password",
    "twitterEnabled",
    "twitterUsername",
    "twitterPassword",
    "twitter2FA",
    "twitterAuthToken",
    "twitterCT0",
    "twitterProxy",
    "instagramEnabled",
    "instagramUsername",
    "instagramPassword",
    "instagramTOTP",
    "instagramProxy",
    "instagramProxyInsecure",
    "instagramProxyForceHTTP2",
    "flickrApiKey",
];

const SOURCE_ORDER: &[&str] = &[
    "user",
    "users",
    "server",
    "servers",
    "serverBlacklist",
    "category",
    "categories",
    "categoryBlacklist",
    "channel",
    "channels",
    "destination",
    "alias",
    "aliases",
    "enabled",
    "save",
    "allowCommands",
    "scanEdits",
    "ignoreBots",
    "commandPrefix",
    "ignoreEmojis",
    "ignoreStickers",
];

fn category_for(key: &str) -> &'static Category {
    CATEGORIES
        .iter()
        .find(|category| category.keys.contains(&key))
        .unwrap_or(&CATEGORIES[CATEGORIES.len() - 1])
}

/// Order a category's keys by the curated list in [`CATEGORIES`], keeping
/// unknown keys last (alphabetically, as they arrived).
fn order_category_keys(mut keys: Vec<String>, category: &Category) -> Vec<String> {
    keys.sort_by_key(|key| {
        category
            .keys
            .iter()
            .position(|candidate| candidate == key)
            .map(|index| (0usize, index))
            .unwrap_or((1, usize::MAX))
    });
    keys
}

fn category_name(category: &Category, lang: Lang) -> &'static str {
    match lang {
        Lang::En => category.en,
        Lang::Id => category.id_label,
    }
}

fn category_description(category: &Category, lang: Lang) -> &'static str {
    match lang {
        Lang::En => category.desc_en,
        Lang::Id => category.desc_id,
    }
}

// ---------------------------------------------------------------------
// State
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Normal,
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Discard,
    Reload,
}

struct JsonBuffer {
    text: String,
    error: Option<String>,
}

/// Everything the settings page keeps between frames.
pub struct SettingsState {
    model: Option<Value>,
    original: Option<Value>,
    templates: Value,
    secret_fields: HashSet<String>,
    file: String,
    mode: Mode,
    category: Option<String>,
    search: String,
    /// A load or save request is in flight.
    pub pending: bool,
    /// The next config answer is expected (after a save or explicit reload).
    expect_reload: bool,
    load_error: Option<String>,
    json_buffers: HashMap<String, JsonBuffer>,
    confirm: Option<Confirm>,
    import_open: bool,
    import_text: String,
    import_error: Option<String>,
    export_open: bool,
    export_text: String,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            model: None,
            original: None,
            templates: Value::Null,
            secret_fields: HashSet::new(),
            file: String::new(),
            mode: Mode::Normal,
            category: None,
            search: String::new(),
            pending: false,
            expect_reload: false,
            load_error: None,
            json_buffers: HashMap::new(),
            confirm: None,
            import_open: false,
            import_text: String::new(),
            import_error: None,
            export_open: false,
            export_text: String::new(),
        }
    }
}

impl SettingsState {
    /// Apply a `GET /api/config` answer. Returns `false` when it would
    /// overwrite unsaved edits the user did not ask to reload.
    pub fn on_config(&mut self, value: Value) -> bool {
        let intentional = !self.dirty() || self.pending || self.expect_reload;
        if !intentional {
            // The answer still completes whatever request was in flight;
            // leaving `pending` set would keep the spinner and the disabled
            // Save button up forever.
            self.pending = false;
            return false;
        }
        self.model = value.get("config").cloned();
        self.original = self.model.clone();
        self.templates = value.get("templates").cloned().unwrap_or(Value::Null);
        self.secret_fields = value
            .get("secretFields")
            .and_then(Value::as_object)
            .map(|fields| {
                fields
                    .iter()
                    .filter(|(_, enabled)| enabled.as_bool().unwrap_or(false))
                    .map(|(path, _)| path.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.file = value
            .get("file")
            .and_then(Value::as_str)
            .unwrap_or("settings file")
            .to_string();
        self.pending = false;
        self.load_error = None;
        self.json_buffers.clear();
        self.expect_reload = false;
        if self.category.is_none() {
            self.category = Some(CATEGORIES[0].id.to_string());
        }
        true
    }

    /// A `GET /api/config` request failed.
    pub fn on_config_error(&mut self, error: String) {
        self.pending = false;
        self.load_error = Some(error);
    }

    /// A successful save: the caller follows up with a reload.
    pub fn on_saved(&mut self) {
        self.pending = false;
        self.expect_reload = true;
    }

    /// Whether a configuration document has been loaded.
    pub fn is_loaded(&self) -> bool {
        self.model.is_some()
    }

    /// Persisted UI preference: `"normal"` or `"advanced"`.
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Normal => "normal",
            Mode::Advanced => "advanced",
        }
    }

    /// Route a global search query into the settings filter.
    pub fn set_search(&mut self, query: &str) {
        self.search = query.to_string();
    }

    /// Select a settings category by id.
    pub fn set_category(&mut self, id: &str) {
        self.category = Some(id.to_string());
    }

    /// Currently selected settings category id.
    pub fn category(&self) -> Option<&str> {
        self.category.as_deref()
    }

    /// Restore the mode saved by a previous session.
    pub fn set_mode_name(&mut self, mode: &str) {
        self.mode = if mode == "advanced" {
            Mode::Advanced
        } else {
            Mode::Normal
        };
    }

    fn dirty(&self) -> bool {
        match (&self.model, &self.original) {
            (Some(model), Some(original)) => model != original,
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------
// Rendering context
// ---------------------------------------------------------------------

struct RenderCtx<'a> {
    lang: Lang,
    mode: Mode,
    secret_fields: HashSet<String>,
    json_buffers: &'a mut HashMap<String, JsonBuffer>,
    toasts: &'a mut ToastStack,
}

impl RenderCtx<'_> {
    fn toast(&mut self, message: impl Into<String>, error: bool) {
        self.toasts.push(message, error);
    }
}

fn path_text(path: &[String]) -> String {
    path.join(".")
}

fn is_source_override(path: &[String]) -> bool {
    path.first().is_some_and(|first| {
        matches!(
            first.as_str(),
            "all" | "users" | "servers" | "categories" | "channels"
        )
    }) && path.len() > 1
}

fn humanize(name: &str) -> String {
    let trimmed = name.trim_start_matches('_');
    let mut out = String::new();
    let mut previous_lower_or_digit = false;
    for ch in trimmed.chars() {
        if ch == '_' || ch == '-' {
            out.push(' ');
            previous_lower_or_digit = false;
            continue;
        }
        if ch.is_uppercase() && previous_lower_or_digit {
            out.push(' ');
        }
        out.push(ch);
        previous_lower_or_digit = ch.is_lowercase() || ch.is_ascii_digit();
    }
    let mut chars = out.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn friendly_label(name: &str, lang: Lang) -> String {
    if let Some(label) = super::settings_text::label(name, lang) {
        return label.to_string();
    }
    let pair = match name {
        "token" => Some(("Discord bot token", "Token bot Discord")),
        "destination" => Some(("Destination folder", "Folder tujuan")),
        "downloadWorkers" => Some(("Download workers", "Worker unduhan")),
        "downloadQueueSize" => Some(("Queue capacity", "Kapasitas antrean")),
        "downloadTimeout" => Some(("Download timeout", "Timeout unduhan")),
        "discordTimeout" => Some(("Discord timeout", "Timeout Discord")),
        "guiAddress" => Some(("Internal GUI address", "Alamat internal GUI")),
        "guiEnabled" => Some(("Enable GUI dashboard", "Aktifkan dashboard GUI")),
        "historyRequestCount" => Some(("Messages per request", "Pesan per request")),
        "historyRequestDelay" => Some(("Delay between requests", "Jeda antar-request")),
        "historyMaxJobs" => Some(("Concurrent history jobs", "Job history bersamaan")),
        "downloadMaxFileSize" => Some(("Maximum file size", "Ukuran file maksimum")),
        "presenceStatus" => Some(("Discord bot status", "Status Discord bot")),
        "presenceType" => Some(("Activity type", "Tipe aktivitas")),
        "servers" => Some(("Rules by server", "Aturan per server")),
        "channels" => Some(("Rules by channel", "Aturan per channel")),
        "users" => Some(("Rules by user", "Aturan per user")),
        "categories" => Some(("Rules by category", "Aturan per kategori")),
        "all" => Some(("Global rule", "Aturan global")),
        "server" => Some(("Server ID", "Server ID")),
        "channel" => Some(("Channel ID", "Channel ID")),
        "user" => Some(("User ID", "User ID")),
        "category" => Some(("Category ID", "Category ID")),
        "subfolders" => Some(("Subfolder structure", "Struktur subfolder")),
        "filenameFormat" => Some(("Filename format", "Format nama file")),
        "filters" => Some(("Content filters", "Filter konten")),
        "duplo" => Some(("Image similarity detection", "Deteksi kemiripan gambar")),
        "logOutput" => Some(("Log file", "File log")),
        "_constants" => Some(("Constants", "Konstanta")),
        _ => None,
    };
    match pair {
        Some((en, id)) => match lang {
            Lang::En => en.to_string(),
            Lang::Id => id.to_string(),
        },
        None => humanize(name),
    }
}

fn help_for(name: &str, lang: Lang) -> String {
    if let Some(help) = super::settings_text::help(name, lang) {
        return help.to_string();
    }
    if let Some(help) = pattern_help(name, lang) {
        return help.to_string();
    }
    match lang {
        Lang::En => "Stored in the settings file; some options apply after a restart.",
        Lang::Id => "Disimpan ke file pengaturan; sebagian opsi berlaku setelah restart.",
    }
    .to_string()
}

/// Help text inferred from the option name, mirroring the web dashboard's
/// `settingHelp` / `settingHelpEnglish` pattern fallbacks.
fn pattern_help(name: &str, lang: Lang) -> Option<&'static str> {
    let lower = name.to_lowercase();
    let (en, id) = if lower.starts_with("blocked") {
        (
            "Values rejected within this scope. Matching items are excluded from the archive.",
            "Daftar nilai yang ditolak untuk cakupan ini. Pencocokan digunakan untuk mencegah media yang tidak diinginkan.",
        )
    } else if lower.starts_with("allowed") {
        (
            "Allowed values for this scope. When populated, only matching items are accepted.",
            "Daftar nilai yang diizinkan. Jika diisi, hanya item yang cocok dengan daftar ini yang diterima.",
        )
    } else if lower.starts_with("save") {
        (
            "Choose whether this data type is saved within the selected scope.",
            "Tentukan apakah jenis data ini disimpan untuk cakupan yang dipilih.",
        )
    } else if lower.starts_with("ignore") {
        (
            "When enabled, this message or media type is skipped during scanning.",
            "Jika aktif, jenis pesan atau media ini dilewati saat pemindaian.",
        )
    } else if lower.contains("destination") {
        (
            "Custom output folder. Blank or null values inherit the parent destination.",
            "Folder output khusus. Kosong atau null akan mengikuti aturan tujuan induk.",
        )
    } else if lower.contains("filename") {
        (
            "Template controlling the output filename without altering the media contents.",
            "Template yang mengontrol nama file hasil tanpa mengubah isi media.",
        )
    } else if lower.contains("timeout") {
        (
            "Maximum time to wait before the operation is treated as failed.",
            "Waktu maksimum menunggu operasi sebelum dianggap gagal.",
        )
    } else if lower.contains("rate") || lower.contains("delay") {
        (
            "Operation interval used to maintain stability and respect rate limits.",
            "Interval pengendali frekuensi operasi untuk menjaga stabilitas dan rate limit.",
        )
    } else if lower.contains("channel")
        || lower.contains("server")
        || lower.contains("category")
        || lower.contains("user")
    {
        (
            "Discord ID used to select the target or scope of this rule.",
            "Discord ID untuk menentukan target atau cakupan aturan ini.",
        )
    } else if lower.contains("enabled") {
        (
            "Enable or disable this feature without deleting its configuration.",
            "Aktifkan atau nonaktifkan fitur ini tanpa menghapus konfigurasi terkait.",
        )
    } else if lower.contains("output")
        || lower.contains("log")
        || lower.contains("verbose")
        || lower.contains("debug")
    {
        (
            "Controls the diagnostic information the application writes. Higher detail produces larger logs.",
            "Mengontrol informasi diagnosis yang ditulis aplikasi. Detail tinggi dapat menghasilkan log lebih besar.",
        )
    } else if lower.contains("proxy") {
        (
            "Proxy address for this service connection. Use only trusted proxies.",
            "Alamat proxy untuk koneksi layanan ini. Gunakan hanya proxy yang dipercaya.",
        )
    } else {
        return None;
    };
    Some(match lang {
        Lang::En => en,
        Lang::Id => id,
    })
}

fn ordered_keys<'a>(
    keys: impl Iterator<Item = &'a String>,
    path: &[String],
    mode: Mode,
) -> Vec<String> {
    let order: &[&str] = match path.first().map(String::as_str) {
        Some("credentials") => CREDENTIAL_ORDER,
        _ => SOURCE_ORDER,
    };
    let mut keys: Vec<String> = keys
        .filter(|key| {
            mode != Mode::Normal
                || path.len() != 1
                || path[0] != "credentials"
                || key.as_str() == "token"
        })
        .cloned()
        .collect();
    keys.sort_by_key(|key| {
        order
            .iter()
            .position(|ordered| ordered == key)
            .map(|index| (0, index as i64, key.clone()))
            .unwrap_or((1, 0, key.clone()))
    });
    keys
}

// ---------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------

/// Render the settings page.
pub fn show(
    ui: &mut egui::Ui,
    lang: Lang,
    state: &mut SettingsState,
    api: &ApiClient,
    toasts: &mut ToastStack,
) {
    let p = theme::current_palette();
    if state.model.is_none() {
        settings_loading(ui, lang, state, api);
        return;
    }

    settings_overview(ui, lang, state, api, p);
    ui.add_space(8.0);
    if let Some(model) = state.model.as_ref() {
        readiness_card(ui, lang, model, &state.secret_fields);
        ui.add_space(6.0);
        validation_list(ui, lang, model, &state.secret_fields);
    }
    ui.add_space(8.0);

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(lang.pick("Search options", "Cari opsi")).strong());
        let width = ui.available_width().min(380.0);
        ui.add(
            egui::TextEdit::singleline(&mut state.search)
                .hint_text(lang.pick(
                    "Search features, options, or help",
                    "Cari fitur, opsi, atau penjelasan",
                ))
                .desired_width(width),
        );
        if !state.search.is_empty() && ui.small_button("x").clicked() {
            state.search.clear();
        }
    });
    ui.add_space(8.0);

    let searching = !state.search.trim().is_empty();
    let eligible = state
        .model
        .as_ref()
        .map(|model| eligible_keys(model, state.mode))
        .unwrap_or_default();
    let category_id = state
        .category
        .clone()
        .unwrap_or_else(|| CATEGORIES[0].id.to_string());

    // ---- navigation + editor ---------------------------------------
    let mut selected = category_id.clone();
    let stacked = ui.available_width() < 760.0;
    if stacked {
        egui::ScrollArea::horizontal()
            .id_salt("ddg-settings-nav-compact")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for category in CATEGORIES {
                        let count = eligible
                            .iter()
                            .filter(|key| category_for(key).id == category.id)
                            .count();
                        if count == 0 {
                            continue;
                        }
                        if ui
                            .selectable_label(
                                *category.id == category_id,
                                category_name(category, lang),
                            )
                            .clicked()
                        {
                            selected = category.id.to_string();
                        }
                    }
                });
            });
        ui.add_space(10.0);
        editor_area(ui, lang, state, toasts, searching, &eligible, &selected);
    } else {
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(250.0, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    egui::Frame::new()
                        .fill(p.bg_deep())
                        .corner_radius(10)
                        .inner_margin(egui::Margin::same(8))
                        .stroke(egui::Stroke::new(1.0, p.line))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if searching {
                                ui.label(
                                    egui::RichText::new(
                                        lang.pick("Search results", "Hasil pencarian"),
                                    )
                                    .strong()
                                    .color(p.accent),
                                );
                            } else {
                                for (index, category) in CATEGORIES.iter().enumerate() {
                                    let count = eligible
                                        .iter()
                                        .filter(|key| category_for(key).id == category.id)
                                        .count();
                                    if count == 0 {
                                        continue;
                                    }
                                    if widgets::nav_item(
                                        ui,
                                        *category.id == category_id,
                                        &format!(
                                            "{:02}  {}",
                                            index + 1,
                                            category_name(category, lang)
                                        ),
                                        count,
                                    ) {
                                        selected = category.id.to_string();
                                    }
                                }
                            }
                        });
                },
            );
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    editor_area(ui, lang, state, toasts, searching, &eligible, &selected);
                },
            );
        });
    }
    state.category = Some(selected.clone());

    // ---- dialogs ----------------------------------------------------
    let ctx = ui.ctx().clone();
    if let Some(confirm) = state.confirm {
        egui::Window::new(lang.pick("Confirm", "Konfirmasi"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(&ctx, |ui| {
                ui.label(match confirm {
                    Confirm::Discard => lang.pick(
                        "Discard all unsaved changes?",
                        "Batalkan semua perubahan yang belum disimpan?",
                    ),
                    Confirm::Reload => lang.pick(
                        "Discard unsaved changes and reload the file?",
                        "Buang perubahan yang belum disimpan dan muat ulang file?",
                    ),
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if widgets::accent_button(ui, true, lang.pick("Yes", "Ya")).clicked() {
                        match confirm {
                            Confirm::Discard => {
                                state.model = state.original.clone();
                                state.json_buffers.clear();
                            }
                            Confirm::Reload => {
                                state.pending = true;
                                api.send(Request::Config);
                            }
                        }
                        state.confirm = None;
                    }
                    if ui.button(lang.pick("Cancel", "Batal")).clicked() {
                        state.confirm = None;
                    }
                });
            });
    }

    if state.import_open {
        let mut open = true;
        egui::Window::new(lang.pick("Import draft", "Impor draft"))
            .open(&mut open)
            .resizable(true)
            .default_width(520.0)
            .show(&ctx, |ui| {
                ui.label(lang.pick(
                    "Paste configuration JSON. It is merged into the current draft.",
                    "Tempel JSON konfigurasi. Nilainya digabung ke draft saat ini.",
                ));
                ui.add(
                    egui::TextEdit::multiline(&mut state.import_text)
                        .code_editor()
                        .desired_rows(12)
                        .desired_width(f32::INFINITY),
                );
                if let Some(error) = &state.import_error {
                    ui.colored_label(p.coral, error);
                }
                ui.horizontal(|ui| {
                    if ui.button(lang.pick("Import", "Impor")).clicked() {
                        match serde_json::from_str::<Value>(&state.import_text) {
                            Ok(imported) if imported.is_object() => {
                                let current = state.model.clone().unwrap_or(Value::Null);
                                state.model = Some(merge_settings(&current, &imported));
                                // JSON editors must re-read the merged values.
                                state.json_buffers.clear();
                                state.import_open = false;
                                toasts.push(
                                    lang.pick(
                                        "Configuration draft imported",
                                        "Draft konfigurasi berhasil diimpor",
                                    )
                                    .to_string(),
                                    false,
                                );
                            }
                            Ok(_) => {
                                state.import_error = Some(
                                    lang.pick(
                                        "The JSON root must be an object.",
                                        "Root JSON harus berupa object.",
                                    )
                                    .to_string(),
                                );
                            }
                            Err(error) => {
                                state.import_error = Some(format!(
                                    "{}: {error}",
                                    lang.pick("Import failed", "Impor gagal")
                                ));
                            }
                        }
                    }
                    if ui
                        .button(lang.pick("Load file...", "Muat file..."))
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("JSON", &["json"])
                            .pick_file()
                    {
                        match std::fs::read_to_string(&path) {
                            Ok(text) => {
                                state.import_text = text;
                                state.import_error = None;
                            }
                            Err(error) => {
                                state.import_error = Some(error.to_string());
                            }
                        }
                    }
                });
            });
        if !open {
            state.import_open = false;
        }
    }

    if state.export_open {
        let mut open = true;
        egui::Window::new(lang.pick("Export draft", "Ekspor draft"))
            .open(&mut open)
            .resizable(true)
            .default_width(520.0)
            .show(&ctx, |ui| {
                ui.label(lang.pick(
                    "Draft configuration (stored secrets are not exposed).",
                    "Draft konfigurasi (rahasia tersimpan tidak dibuka).",
                ));
                let mut text = state.export_text.clone();
                let response = ui.add(
                    egui::TextEdit::multiline(&mut text)
                        .code_editor()
                        .desired_rows(12)
                        .desired_width(f32::INFINITY),
                );
                if response.changed() {
                    // Keep edits made inside the window: Copy/Save used to
                    // read the stale snapshot from when the window opened.
                    state.export_text = text;
                }
                ui.horizontal(|ui| {
                    if ui.button(lang.pick("Copy", "Salin")).clicked() {
                        ctx.copy_text(state.export_text.clone());
                    }
                    if ui
                        .button(lang.pick("Save to file...", "Simpan ke file..."))
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("JSON", &["json"])
                            .set_file_name("discord-downloader-settings-draft.json")
                            .save_file()
                    {
                        match std::fs::write(&path, state.export_text.as_bytes()) {
                            Ok(()) => toasts.push(
                                lang.pick("Draft exported", "Draft diekspor").to_string(),
                                false,
                            ),
                            Err(error) => toasts.push(error.to_string(), true),
                        }
                    }
                });
            });
        if !open {
            state.export_open = false;
        }
    }
}

/// Loading / failed-to-load state for the settings page.
fn settings_loading(ui: &mut egui::Ui, lang: Lang, state: &mut SettingsState, api: &ApiClient) {
    let p = theme::current_palette();
    ui.add_space(8.0);
    egui::Frame::new()
        .fill(theme::mix(p.panel, p.page, 0.25))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(16))
        .stroke(egui::Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            if let Some(error) = &state.load_error {
                ui.label(egui::RichText::new(error).color(p.coral));
                ui.add_space(6.0);
                if ui.button(lang.pick("Retry", "Coba lagi")).clicked() {
                    state.pending = true;
                    state.load_error = None;
                    api.send(Request::Config);
                }
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(lang.pick("Loading settings file...", "Memuat file pengaturan..."));
                });
            }
        });
}

/// Header block: file, dirty state, mode switch and the file actions.
fn settings_overview(
    ui: &mut egui::Ui,
    lang: Lang,
    state: &mut SettingsState,
    api: &ApiClient,
    p: theme::Palette,
) {
    egui::Frame::new()
        .fill(theme::mix(p.panel, p.page, 0.25))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(16))
        .stroke(egui::Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(lang.pick("Configuration center", "Pusat konfigurasi"))
                        .size(20.0)
                        .strong(),
                );
                let dirty = state.dirty();
                widgets::badge(
                    ui,
                    if dirty {
                        lang.pick("Unsaved changes", "Ada perubahan")
                    } else {
                        lang.pick("No changes", "Tidak ada perubahan")
                    },
                    if dirty { p.amber } else { p.muted },
                );
                if state.pending {
                    ui.spinner();
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(&state.file)
                        .monospace()
                        .size(12.0)
                        .color(p.muted),
                );
                let runtime = crate::gui::get_gui_runtime_state();
                ui.label(
                    egui::RichText::new(if runtime == "waiting" {
                        lang.pick(
                            "runtime options load on Start; GUI launch options need a restart",
                            "opsi runtime dimuat saat Start; opsi peluncuran GUI perlu restart",
                        )
                    } else {
                        lang.pick(
                            "restart to apply all changes",
                            "perubahan penuh diterapkan setelah restart",
                        )
                    })
                    .small()
                    .color(p.muted),
                );
            });
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                egui::Frame::new()
                    .fill(p.bg_raise())
                    .corner_radius(8)
                    .inner_margin(egui::Margin::same(3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let before = state.mode;
                            let mode = &mut state.mode;
                            ui.selectable_value(mode, Mode::Normal, lang.pick("Normal", "Normal"));
                            ui.selectable_value(
                                mode,
                                Mode::Advanced,
                                lang.pick("Advanced", "Lanjutan"),
                            );
                            if state.mode != before {
                                // The web dashboard returns to the first
                                // category and clears the search on a mode
                                // switch (setSettingsMode).
                                state.category = Some(CATEGORIES[0].id.to_string());
                                state.search.clear();
                            }
                        });
                    });
                ui.add_space(6.0);
                if ui.button(lang.pick("Import", "Impor")).clicked() {
                    state.import_open = true;
                    state.import_text.clear();
                    state.import_error = None;
                }
                if ui.button(lang.pick("Export", "Ekspor")).clicked() {
                    state.export_text = state
                        .model
                        .as_ref()
                        .and_then(|model| serde_json::to_string_pretty(model).ok())
                        .unwrap_or_default();
                    state.export_open = true;
                }
                if ui.button(lang.pick("Reload", "Muat ulang")).clicked() {
                    if state.dirty() {
                        state.confirm = Some(Confirm::Reload);
                    } else {
                        state.pending = true;
                        api.send(Request::Config);
                    }
                }
                if ui
                    .add_enabled(
                        state.dirty(),
                        egui::Button::new(lang.pick("Discard", "Batalkan")),
                    )
                    .clicked()
                {
                    state.confirm = Some(Confirm::Discard);
                }
                let errors = state
                    .model
                    .as_ref()
                    .map(|model| {
                        validate(model, &state.secret_fields, lang)
                            .iter()
                            .any(|issue| issue.0)
                    })
                    .unwrap_or(false);
                let invalid_json = state
                    .json_buffers
                    .values()
                    .any(|buffer| buffer.error.is_some());
                let save = widgets::accent_button(
                    ui,
                    state.dirty() && !state.pending && !errors && !invalid_json,
                    lang.pick("Save changes", "Simpan perubahan"),
                );
                if save.clicked() {
                    state.pending = true;
                    if let Some(model) = state.model.clone() {
                        api.send(Request::SaveConfig(model));
                    }
                }
                if invalid_json {
                    save.on_hover_text(lang.pick(
                        "Fix the invalid JSON fields first.",
                        "Perbaiki dulu kolom JSON yang tidak valid.",
                    ));
                }
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(match state.mode {
                    Mode::Normal => lang.pick(
                        "Only essential everyday options are shown. Switch to Advanced to see the complete configuration.",
                        "Hanya opsi penting untuk penggunaan sehari-hari. Beralih ke Lanjutan untuk melihat seluruh konfigurasi.",
                    ),
                    Mode::Advanced => lang.pick(
                        "Every option and technical override is visible. Change only settings you understand.",
                        "Seluruh opsi dan override teknis ditampilkan. Ubah hanya pengaturan yang kamu pahami.",
                    ),
                })
                .small()
                .color(p.muted),
            );
            ui.label(
                egui::RichText::new(lang.pick(
                    "Sensitive values are never shown again; leave them blank to preserve stored values. Every save creates a backup.",
                    "Nilai sensitif tidak pernah ditampilkan kembali; biarkan kosong untuk mempertahankan nilai tersimpan. Setiap penyimpanan membuat backup.",
                ))
                .small()
                .color(p.muted),
            );
        });
}

/// The editor column: category heading, field grid and special source guide.
fn editor_area(
    ui: &mut egui::Ui,
    lang: Lang,
    state: &mut SettingsState,
    toasts: &mut ToastStack,
    searching: bool,
    eligible: &[String],
    category_id: &str,
) {
    let p = theme::current_palette();
    let category = CATEGORIES
        .iter()
        .find(|category| category.id == category_id)
        .unwrap_or(&CATEGORIES[0]);
    let (title, description) = if searching {
        (
            lang.pick("Search results", "Hasil pencarian"),
            lang.pick(
                "Matching options from every category.",
                "Semua opsi yang cocok dari seluruh kategori.",
            ),
        )
    } else {
        (
            category_name(category, lang),
            category_description(category, lang),
        )
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(title).size(18.0).strong());
    });
    ui.label(egui::RichText::new(description).size(13.0).color(p.muted));
    ui.add_space(8.0);

    let keys: Vec<String> = if searching {
        eligible
            .iter()
            .filter(|key| {
                matches_search(
                    state.model.as_ref().unwrap_or(&Value::Null),
                    &state.templates,
                    key,
                    &state.search,
                )
            })
            .cloned()
            .collect()
    } else {
        let keys: Vec<String> = eligible
            .iter()
            .filter(|key| category_for(key).id == category.id)
            .cloned()
            .collect();
        // The web dashboard orders a category's fields by the curated
        // `settingsCategories[].keys` list, not alphabetically.
        order_category_keys(keys, category)
    };
    if keys.is_empty() {
        ui.add_space(12.0);
        ui.label(
            egui::RichText::new(
                lang.pick("No matching settings.", "Tidak ada pengaturan yang cocok."),
            )
            .weak(),
        );
        return;
    }

    let mut model = state.model.take().unwrap_or(Value::Null);
    let templates = state.templates.clone();
    let mut buffers = std::mem::take(&mut state.json_buffers);
    {
        let mut ctx = RenderCtx {
            lang,
            mode: state.mode,
            secret_fields: state.secret_fields.clone(),
            json_buffers: &mut buffers,
            toasts: &mut *toasts,
        };
        if !searching && category.id == "sources" {
            source_builder(ui, &mut ctx, &mut model);
            ui.add_space(6.0);
        }
        render_key_grid(
            ui, &mut ctx, &mut model, &templates, &keys, searching, category,
        );
    }
    state.model = Some(model);
    state.json_buffers = buffers;
}

/// Whether a value should occupy the full editor width.
fn is_wide_value(value: &Value) -> bool {
    match value {
        Value::Object(map) => !map.is_empty(),
        Value::Array(_) => true,
        _ => false,
    }
}

/// Two-column card grid for the fields, mirroring the web
/// `.settings-editor` (`repeat(2, minmax(0,1fr))` with wide objects
/// spanning both columns).
fn render_key_grid(
    ui: &mut egui::Ui,
    ctx: &mut RenderCtx<'_>,
    model: &mut Value,
    templates: &Value,
    keys: &[String],
    searching: bool,
    category: &Category,
) {
    let two_columns = ui.available_width() >= 620.0;
    let mut index = 0;
    while index < keys.len() {
        let key = &keys[index];
        if !searching && category.id == "sources" && (key == "servers" || key == "channels") {
            index += 1;
            continue;
        }
        let wide = model.get(key).map(is_wide_value).unwrap_or(false);
        if wide || !two_columns {
            field_card(ui, ctx, model, templates, key);
            index += 1;
            continue;
        }
        let pair = keys.get(index + 1).filter(|next| {
            !model.get(*next).map(is_wide_value).unwrap_or(false)
                && !(!searching
                    && category.id == "sources"
                    && (next.as_str() == "servers" || next.as_str() == "channels"))
        });
        ui.horizontal_top(|ui| {
            let width = ((ui.available_width() - 10.0) / 2.0).max(150.0);
            ui.allocate_ui_with_layout(
                egui::vec2(width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| field_card(ui, ctx, model, templates, key),
            );
            if let Some(next) = pair {
                ui.add_space(10.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| field_card(ui, ctx, model, templates, next),
                );
            }
        });
        index += if pair.is_some() { 2 } else { 1 };
    }
}

/// One bordered field card (web `.setting-field`).
fn field_card(
    ui: &mut egui::Ui,
    ctx: &mut RenderCtx<'_>,
    model: &mut Value,
    templates: &Value,
    key: &str,
) {
    let p = theme::current_palette();
    let template = templates.get(key).cloned().unwrap_or(Value::Null);
    let Some(value) = model.get_mut(key) else {
        return;
    };
    let mut path = vec![key.to_string()];
    egui::Frame::new()
        .fill(p.bg_field())
        .corner_radius(12)
        .inner_margin(egui::Margin::same(12))
        .stroke(egui::Stroke::new(1.0, p.line2))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            field_ui(ui, ctx, key, value, &template, &mut path);
        });
}

fn eligible_keys(model: &Value, mode: Mode) -> Vec<String> {
    let Some(map) = model.as_object() else {
        return Vec::new();
    };
    let mut keys: Vec<String> = map
        .keys()
        .filter(|key| mode == Mode::Advanced || NORMAL_KEYS.contains(&key.as_str()))
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn normalize_search(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect()
}

fn matches_search(model: &Value, templates: &Value, key: &str, query: &str) -> bool {
    let query = normalize_search(query);
    if query.is_empty() {
        return true;
    }
    // Search both languages (and the help text), like the web dashboard
    // searches the active label plus the option help.
    let haystack = format!(
        "{key} {} {} {} {} {} {}",
        friendly_label(key, Lang::En),
        friendly_label(key, Lang::Id),
        help_for(key, Lang::En),
        help_for(key, Lang::Id),
        model.get(key).map(Value::to_string).unwrap_or_default(),
        templates.get(key).map(Value::to_string).unwrap_or_default(),
    );
    normalize_search(&haystack).contains(&query)
}

// ---------------------------------------------------------------------
// Validation and readiness (ported from the dashboard's validateDraft)
// ---------------------------------------------------------------------

fn number_of(model: &Value, key: &str) -> f64 {
    model.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn string_of<'a>(model: &'a Value, key: &str) -> &'a str {
    model.get(key).and_then(Value::as_str).unwrap_or("")
}

fn bool_of(model: &Value, key: &str) -> bool {
    model.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn configured(value: &str) -> bool {
    widgets::configured(value)
}

fn source_entries(model: &Value) -> Vec<(String, &Value)> {
    let mut entries = Vec::new();
    for (key, id_key) in [
        ("users", "user"),
        ("servers", "server"),
        ("categories", "category"),
        ("channels", "channel"),
    ] {
        if let Some(items) = model.get(key).and_then(Value::as_array) {
            for item in items {
                let id = item.get(id_key).and_then(Value::as_str).unwrap_or("");
                let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let save = item.get("save").and_then(Value::as_bool).unwrap_or(true);
                if configured(id) && enabled && save {
                    entries.push((key.to_string(), item));
                }
            }
        }
    }
    entries
}

fn gui_address_valid(address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else {
        return false;
    };
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    host == "localhost"
        || host == "[::1]"
        || host.strip_prefix("127.").is_some_and(|rest| {
            let parts: Vec<&str> = rest.split('.').collect();
            parts.len() == 3
                && parts.iter().all(|part| {
                    !part.is_empty()
                        && part.bytes().all(|byte| byte.is_ascii_digit())
                        && part.parse::<u16>().map(|n| n <= 255).unwrap_or(false)
                })
        })
}

/// `(is_error, message)` issues for the current draft.
/// `(is_error, message)` issues for the current draft, in the UI language.
fn validate(model: &Value, secret_fields: &HashSet<String>, lang: Lang) -> Vec<(bool, String)> {
    let mut issues: Vec<(bool, String)> = Vec::new();
    let mut push = |is_error: bool, message: String| issues.push((is_error, message));

    if number_of(model, "downloadWorkers") < 1.0 {
        push(
            true,
            lang.pick(
                "Download workers must be at least 1.",
                "Worker unduhan minimal 1.",
            )
            .to_string(),
        );
    }
    if number_of(model, "downloadQueueSize") < number_of(model, "downloadWorkers") {
        push(
            true,
            lang.pick(
                "Queue capacity must be equal to or greater than the worker count.",
                "Kapasitas antrean harus sama atau lebih besar dari jumlah worker.",
            )
            .to_string(),
        );
    }
    if number_of(model, "downloadTimeout") < 10.0 || number_of(model, "discordTimeout") < 10.0 {
        push(
            true,
            lang.pick(
                "Discord and download timeouts must be at least 10 seconds.",
                "Timeout Discord dan unduhan minimal 10 detik.",
            )
            .to_string(),
        );
    }
    let history_count = number_of(model, "historyRequestCount");
    if !(1.0..=100.0).contains(&history_count) {
        push(
            true,
            lang.pick(
                "History messages per request must be between 1 and 100.",
                "Pesan per request history harus antara 1 dan 100.",
            )
            .to_string(),
        );
    }
    if !gui_address_valid(string_of(model, "guiAddress")) {
        push(
            true,
            lang.pick(
                "GUI address must be localhost/loopback in host:port format.",
                "Alamat GUI harus localhost/loopback dalam format host:port.",
            )
            .to_string(),
        );
    }
    let entries = source_entries(model);
    let global_destination = model
        .get("all")
        .and_then(|all| all.get("destination"))
        .and_then(Value::as_str)
        .is_some_and(configured);
    if entries.is_empty() && !global_destination {
        push(
            false,
            lang.pick(
                "No valid archive source is configured. REPLACE_WITH_... values are placeholders and do not count.",
                "Belum ada sumber arsip valid. Nilai REPLACE_WITH_... hanya contoh dan tidak dihitung.",
            )
            .to_string(),
        );
    }
    if entries.iter().any(|(_, item)| {
        !item
            .get("destination")
            .and_then(Value::as_str)
            .is_some_and(configured)
    }) {
        push(
            false,
            lang.pick(
                "One or more sources do not have a destination folder.",
                "Ada sumber yang belum memiliki folder tujuan.",
            )
            .to_string(),
        );
    }
    if bool_of(model, "save")
        && ![
            "saveImages",
            "saveVideos",
            "saveAudioFiles",
            "saveTextFiles",
            "saveOtherFiles",
        ]
        .iter()
        .any(|key| bool_of(model, key))
    {
        push(
            false,
            lang.pick(
                "Saving is enabled, but every file type is disabled.",
                "Penyimpanan aktif tetapi semua jenis file sedang dimatikan.",
            )
            .to_string(),
        );
    }
    let token_stored = secret_fields.contains("credentials.token");
    if !token_stored
        && !configured(string_of(
            model.get("credentials").unwrap_or(&Value::Null),
            "token",
        ))
    {
        push(
            false,
            lang.pick("Discord token is not set.", "Token Discord belum diisi.")
                .to_string(),
        );
    }
    issues
}

/// Validation issues as a styled list (errors in coral, warnings in amber).
fn validation_list(ui: &mut egui::Ui, lang: Lang, model: &Value, secrets: &HashSet<String>) {
    let issues = validate(model, secrets, lang);
    if issues.is_empty() {
        return;
    }
    let p = theme::current_palette();
    let errors = issues.iter().filter(|(error, _)| *error).count();
    let accent = if errors > 0 { p.coral } else { p.amber };
    egui::Frame::new()
        .fill(theme::alpha(accent, 18))
        .corner_radius(10)
        .inner_margin(egui::Margin::same(12))
        .stroke(egui::Stroke::new(1.0, accent))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(lang.pick("Configuration issues", "Masalah konfigurasi"))
                    .strong()
                    .color(accent),
            );
            ui.add_space(2.0);
            for (error, message) in issues.iter().take(8) {
                ui.horizontal(|ui| {
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot.center(),
                        3.5,
                        if *error { p.coral } else { p.amber },
                    );
                    ui.label(egui::RichText::new(message).size(12.5).color(p.text_soft()));
                });
            }
            if issues.len() > 8 {
                ui.label(
                    egui::RichText::new(format!(
                        "+{} {}",
                        issues.len() - 8,
                        lang.pick("more issue(s)", "masalah lainnya")
                    ))
                    .small()
                    .color(accent),
                );
            }
        });
}

/// Configuration readiness card with a progress ring and the four core
/// checks (web `updateReadiness` + `.readiness-card`).
fn readiness_card(ui: &mut egui::Ui, lang: Lang, model: &Value, secrets: &HashSet<String>) {
    let p = theme::current_palette();
    let has_token = secrets.contains("credentials.token")
        || configured(string_of(
            model.get("credentials").unwrap_or(&Value::Null),
            "token",
        ));
    let entries = source_entries(model);
    let global_destination = model
        .get("all")
        .and_then(|all| all.get("destination"))
        .and_then(Value::as_str)
        .is_some_and(configured);
    let has_source = !entries.is_empty() || global_destination;
    let has_destination = global_destination
        || entries.iter().any(|(_, item)| {
            item.get("destination")
                .and_then(Value::as_str)
                .is_some_and(configured)
        });
    let healthy = number_of(model, "downloadWorkers") > 0.0
        && number_of(model, "downloadQueueSize") >= number_of(model, "downloadWorkers");
    let checks = [
        (has_token, lang.pick("Discord token", "Token Discord")),
        (has_source, lang.pick("Archive sources", "Sumber arsip")),
        (
            has_destination,
            lang.pick("Destination folders", "Folder tujuan"),
        ),
        (healthy, lang.pick("Download engine", "Mesin unduhan")),
    ];
    let complete = checks.iter().filter(|(ready, _)| *ready).count();
    let percent = complete * 100 / checks.len();
    let color = if percent == 100 { p.mint } else { p.accent };

    egui::Frame::new()
        .fill(theme::mix(p.panel, p.page, 0.25))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(14))
        .stroke(egui::Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                readiness_ring(ui, percent as i64, 64.0, color);
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(
                            lang.pick("Configuration readiness", "Kesiapan konfigurasi"),
                        )
                        .size(15.0)
                        .strong(),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {} {} {}",
                            complete,
                            lang.pick("of", "dari"),
                            checks.len(),
                            lang.pick("core components ready", "komponen inti siap")
                        ))
                        .small()
                        .color(p.muted),
                    );
                    widgets::progress(ui, percent as f32 / 100.0, color);
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for (ready, label) in checks {
                            widgets::badge(
                                ui,
                                format!(
                                    "{label}: {}",
                                    if ready {
                                        lang.pick("ready", "siap")
                                    } else {
                                        lang.pick("missing", "belum")
                                    }
                                ),
                                if ready { p.mint } else { p.amber },
                            );
                        }
                    });
                });
            });
        });
}

/// Circular progress ring used by the readiness card.
fn readiness_ring(ui: &mut egui::Ui, percent: i64, size: f32, color: egui::Color32) {
    let p = theme::current_palette();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let center = rect.center();
    let radius = size / 2.0 - 5.0;
    painter.circle_stroke(center, radius, egui::Stroke::new(5.0, p.bg_track()));
    let percent = percent.clamp(0, 100);
    let sweep = std::f32::consts::TAU * percent as f32 / 100.0;
    if sweep > 0.0 {
        let steps = ((sweep / std::f32::consts::TAU) * 64.0).ceil().max(2.0) as usize;
        let mut previous = center + egui::vec2(0.0, -radius);
        for step in 1..=steps {
            let angle = -std::f32::consts::FRAC_PI_2 + sweep * step as f32 / steps as f32;
            let point = center + egui::vec2(angle.cos(), angle.sin()) * radius;
            painter.line_segment([previous, point], egui::Stroke::new(5.0, color));
            previous = point;
        }
    }
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        format!("{percent}%"),
        egui::FontId::proportional(13.0),
        p.text,
    );
}

fn template_child(template: &Value, key: &str) -> Value {
    template.get(key).cloned().unwrap_or(Value::Null)
}

fn template_item(template: &Value) -> Value {
    template.get(0).cloned().unwrap_or_else(|| match template {
        Value::Array(_) => Value::Null,
        other => other.clone(),
    })
}

fn field_ui(
    ui: &mut egui::Ui,
    ctx: &mut RenderCtx<'_>,
    name: &str,
    value: &mut Value,
    template: &Value,
    path: &mut Vec<String>,
) {
    let path_string = path_text(path);
    match value {
        Value::Null => optional_field(ui, ctx, name, value, template, path),
        Value::Bool(flag) => {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(friendly_label(name, ctx.lang)).strong());
                widgets::toggle(ui, flag, "");
            });
            ui.label(
                egui::RichText::new(&path_string)
                    .small()
                    .color(theme::current_palette().muted),
            );
            help_label(ui, ctx, name, path);
        }
        Value::Number(number) => {
            if name == "presenceType" {
                leaf_heading(ui, ctx, name, &path_string, is_source_override(path));
                let labels = [
                    "Playing",
                    "Streaming",
                    "Listening",
                    "Watching",
                    "Custom",
                    "Competing",
                ];
                let current = number.as_i64().unwrap_or(0);
                let mut selected = current;
                egui::ComboBox::from_id_salt(("presence-type", &path_string))
                    .selected_text(
                        labels
                            .get(current.max(0) as usize)
                            .copied()
                            .unwrap_or("Custom"),
                    )
                    .show_ui(ui, |ui| {
                        for (index, label) in labels.iter().enumerate() {
                            ui.selectable_value(&mut selected, index as i64, *label);
                        }
                    });
                if selected != current {
                    *number = serde_json::Number::from(selected);
                }
                help_label(ui, ctx, name, path);
                return;
            }
            leaf_heading(ui, ctx, name, &path_string, is_source_override(path));
            let is_max_file_size = name == "downloadMaxFileSize";
            if let Some(integer) = number.as_i64() {
                let mut edited = if is_max_file_size {
                    max_file_size_mb(integer)
                } else {
                    integer
                };
                ui.horizontal(|ui| {
                    let mut drag = egui::DragValue::new(&mut edited).speed(1.0);
                    if let Some((min, max)) = numeric_rule(name) {
                        drag = drag.range(min..=max);
                    }
                    if ui.add(drag).changed() {
                        *number = serde_json::Number::from(if is_max_file_size {
                            max_file_size_bytes(edited)
                        } else {
                            edited
                        });
                    }
                    if is_max_file_size {
                        ui.label("MB");
                    }
                });
            } else {
                let mut edited = number.as_f64().unwrap_or(0.0);
                if ui
                    .add(egui::DragValue::new(&mut edited).speed(0.01))
                    .changed()
                    && let Some(parsed) = serde_json::Number::from_f64(edited)
                {
                    *number = parsed;
                }
            }
            help_label(ui, ctx, name, path);
        }
        Value::String(text) => {
            leaf_heading(ui, ctx, name, &path_string, is_source_override(path));
            if name == "presenceStatus" {
                egui::ComboBox::from_id_salt(("enum", &path_string))
                    .selected_text(text.clone())
                    .show_ui(ui, |ui| {
                        for option in ["online", "idle", "dnd", "invisible"] {
                            ui.selectable_value(text, option.to_string(), option);
                        }
                    });
            } else {
                let secret_path = ctx.secret_fields.contains(&path_string);
                let secret_name = looks_secret(name);
                let empty = text.is_empty();
                let mut edit =
                    egui::TextEdit::singleline(text).desired_width(ui.available_width().min(340.0));
                if secret_name || secret_path {
                    edit = edit.password(true);
                }
                if secret_path && empty {
                    edit = edit.hint_text(ctx.lang.pick(
                        "Stored - leave blank to preserve",
                        "Sudah tersimpan - kosongkan untuk mempertahankan",
                    ));
                }
                ui.add(edit);
            }
            help_label(ui, ctx, name, path);
        }
        Value::Object(map) => {
            if map.is_empty() {
                json_field(ui, ctx, name, value, &path_string);
                return;
            }
            let keys = ordered_keys(map.keys(), path, ctx.mode);
            let title = format!(
                "{}  ({} {})",
                friendly_label(name, ctx.lang),
                keys.len(),
                ctx.lang.pick("options", "opsi")
            );
            egui::CollapsingHeader::new(title)
                .id_salt(("object", &path_string))
                .default_open(path.len() == 1 && name == "credentials")
                .show(ui, |ui| {
                    for key in keys {
                        let child_template = template_child(template, &key);
                        if let Some(child) = map.get_mut(&key) {
                            path.push(key.clone());
                            field_ui(ui, ctx, &key, child, &child_template, path);
                            path.pop();
                        }
                    }
                });
        }
        Value::Array(items) => {
            let title = format!("{}  ({})", friendly_label(name, ctx.lang), items.len());
            egui::CollapsingHeader::new(title)
                .id_salt(("array", &path_string))
                .default_open(path.len() <= 1)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button(ctx.lang.pick("+ Add", "+ Tambah")).clicked() {
                            let entry = template_item(template);
                            items.push(if entry.is_null() {
                                Value::String(String::new())
                            } else {
                                entry
                            });
                        }
                        ui.label(
                            egui::RichText::new(help_for(name, ctx.lang))
                                .small()
                                .color(theme::current_palette().muted),
                        );
                    });
                    let mut remove = None;
                    for (index, item) in items.iter_mut().enumerate() {
                        let item_template = template_item(template);
                        path.push(index.to_string());
                        ui.horizontal(|ui| {
                            if ui.small_button(ctx.lang.pick("remove", "hapus")).clicked() {
                                remove = Some(index);
                            }
                            ui.vertical(|ui| {
                                field_ui(ui, ctx, &format!("#{index}"), item, &item_template, path);
                            });
                        });
                        path.pop();
                    }
                    if let Some(index) = remove {
                        items.remove(index);
                    }
                });
        }
    }
}

fn leaf_heading(
    ui: &mut egui::Ui,
    ctx: &RenderCtx<'_>,
    name: &str,
    path: &str,
    override_badge: bool,
) {
    let p = theme::current_palette();
    ui.horizontal(|ui| {
        if override_badge {
            widgets::badge(ui, "override", p.amber);
        }
        ui.label(egui::RichText::new(friendly_label(name, ctx.lang)).strong());
        ui.label(egui::RichText::new(path).small().color(p.muted));
    });
}

fn looks_secret(name: &str) -> bool {
    let lower = name.to_lowercase();
    [
        "token", "password", "totp", "api_key", "apikey", "ct0", "proxy",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Largest value the `downloadMaxFileSize` editor may hold in megabytes.
/// Converting it back to bytes (`* 1_048_576`) stays within `i64`.
const MAX_FILE_SIZE_MB: i64 = i64::MAX / 1_048_576;

/// Stored bytes -> editor megabytes for `downloadMaxFileSize`.
fn max_file_size_mb(bytes: i64) -> i64 {
    bytes / 1_048_576
}

/// Editor megabytes -> stored bytes for `downloadMaxFileSize`.
/// Saturating so a value beyond [`MAX_FILE_SIZE_MB`] can never overflow.
fn max_file_size_bytes(megabytes: i64) -> i64 {
    megabytes.saturating_mul(1_048_576)
}

fn numeric_rule(name: &str) -> Option<(i64, i64)> {
    match name {
        "downloadWorkers" | "downloadQueueSize" | "downloadRetryMax" | "historyMaxJobs" => {
            Some((1, i64::MAX))
        }
        "downloadTimeout" | "discordTimeout" => Some((10, i64::MAX)),
        "downloadMaxRedirects" => Some((0, i64::MAX)),
        "historyRequestCount" => Some((1, 100)),
        // The editor edits megabytes, so the byte-level limit must be
        // divided down: a larger MB value would overflow when converted.
        "downloadMaxFileSize" => Some((1, MAX_FILE_SIZE_MB)),
        _ => None,
    }
}

fn help_label(ui: &mut egui::Ui, ctx: &RenderCtx<'_>, name: &str, path: &[String]) {
    let mut help = help_for(name, ctx.lang).to_string();
    if is_source_override(path) {
        help.push_str(ctx.lang.pick(
            " This is a source-specific override, not a duplicate of the global setting.",
            " Opsi ini merupakan override khusus sumber, bukan duplikat pengaturan global.",
        ));
    }
    widgets::hint(ui, help);
}

fn optional_field(
    ui: &mut egui::Ui,
    ctx: &mut RenderCtx<'_>,
    name: &str,
    value: &mut Value,
    template: &Value,
    path: &[String],
) {
    let p = theme::current_palette();
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(friendly_label(name, ctx.lang)).strong());
        ui.label(egui::RichText::new(path_text(path)).small().color(p.muted));
        if !template.is_null() {
            if ui
                .button(ctx.lang.pick("Use custom value", "Gunakan nilai khusus"))
                .clicked()
            {
                *value = template.clone();
            }
        } else {
            ui.label(
                egui::RichText::new(ctx.lang.pick("inherits parent", "mengikuti induk"))
                    .small()
                    .weak(),
            );
        }
    });
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(ctx.lang.pick("Inherit", "Ikuti induk"))
                .small()
                .color(p.muted),
        );
        ui.label(
            egui::RichText::new(template_display(template))
                .small()
                .monospace()
                .color(p.muted),
        );
    });
    ui.add_space(2.0);
}

fn template_display(template: &Value) -> String {
    match template {
        Value::Null => "null".to_string(),
        Value::String(text) if text.is_empty() => "\"\"".to_string(),
        other => {
            let mut text = other.to_string();
            if text.len() > 120 {
                // Truncate on a char boundary: values may contain
                // multi-byte characters (names, emoji, non-ASCII paths).
                let boundary = text
                    .char_indices()
                    .take_while(|(index, _)| *index <= 120)
                    .last()
                    .map(|(index, _)| index)
                    .unwrap_or(0);
                text.truncate(boundary);
                text.push_str("...");
            }
            text
        }
    }
}

fn json_field(
    ui: &mut egui::Ui,
    ctx: &mut RenderCtx<'_>,
    name: &str,
    value: &mut Value,
    path: &str,
) {
    let p = theme::current_palette();
    leaf_heading(ui, ctx, name, path, false);
    widgets::hint(
        ui,
        ctx.lang.pick(
            "Objects with dynamic keys use JSON format.",
            "Objek dengan key dinamis menggunakan format JSON.",
        ),
    );
    let buffer = ctx
        .json_buffers
        .entry(path.to_string())
        .or_insert_with(|| JsonBuffer {
            text: serde_json::to_string_pretty(value).unwrap_or_default(),
            error: None,
        });
    let response = ui.add(
        egui::TextEdit::multiline(&mut buffer.text)
            .code_editor()
            .desired_rows(6)
            .desired_width(f32::INFINITY),
    );
    if response.changed() {
        match serde_json::from_str::<Value>(&buffer.text) {
            Ok(parsed) => {
                *value = parsed;
                buffer.error = None;
            }
            Err(error) => buffer.error = Some(error.to_string()),
        }
    }
    if let Some(error) = &buffer.error {
        ui.label(egui::RichText::new(error).small().color(p.coral));
    }
}

// ---------------------------------------------------------------------
// Source builder (servers/channels)
// ---------------------------------------------------------------------

/// Whether any string inside a source entry is still a `REPLACE_WITH_...`
/// sample (the web guide warns about those).
fn has_placeholder(value: &Value) -> bool {
    match value {
        Value::String(text) => text.starts_with("REPLACE_WITH_"),
        Value::Array(items) => items.iter().any(has_placeholder),
        Value::Object(map) => map.values().any(has_placeholder),
        _ => false,
    }
}

/// Discord snowflakes are 15-22 digit IDs (web `validSnowflake`).
fn valid_snowflake(value: &str) -> bool {
    let value = value.trim();
    (15..=22).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn source_default(key: &str) -> Value {
    match key {
        "servers" => json!({
            "server": "",
            "destination": "",
            "subfolders": ["{{channelName}}", "{{fileType}}"],
            "enabled": false,
            "save": false
        }),
        "channels" => json!({
            "server": "",
            "channel": "",
            "destination": "",
            "subfolders": ["{{channelName}}", "{{fileType}}"],
            "enabled": true,
            "save": true
        }),
        "users" => json!({ "user": "", "destination": "", "enabled": true, "save": true }),
        "categories" => json!({ "category": "", "destination": "", "enabled": true, "save": true }),
        _ => Value::Null,
    }
}

fn text_field(ui: &mut egui::Ui, label: &str, map: &mut serde_json::Map<String, Value>, key: &str) {
    let p = theme::current_palette();
    ui.label(egui::RichText::new(label).small().strong());
    // Edit a local copy and write back only on a real edit: merely rendering
    // the page must not insert missing keys or coerce malformed values, or
    // opening Settings would mark the configuration dirty by itself.
    let mut text = map
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let response = ui
        .add(egui::TextEdit::singleline(&mut text).desired_width(ui.available_width().min(300.0)));
    if response.changed() {
        map.insert(key.to_string(), Value::String(text));
    } else if let Some(other) = map.get(key) {
        if !other.is_string() && !other.is_null() {
            ui.label(
                egui::RichText::new(format!("({other})"))
                    .small()
                    .color(p.amber),
            );
        }
    }
}

fn bool_field(ui: &mut egui::Ui, label: &str, map: &mut serde_json::Map<String, Value>, key: &str) {
    let mut flag = map.get(key).and_then(Value::as_bool).unwrap_or(false);
    if ui.checkbox(&mut flag, label).changed() {
        map.insert(key.to_string(), Value::Bool(flag));
    }
}

fn source_builder(ui: &mut egui::Ui, ctx: &mut RenderCtx<'_>, model: &mut Value) {
    let p = theme::current_palette();
    let Some(map) = model.as_object_mut() else {
        return;
    };
    // Never replace a malformed value (for example a hand-edited object)
    // with an empty list: only build when both fields are arrays or absent.
    let shape_ok = map
        .get("servers")
        .is_none_or(|value| value.is_null() || value.is_array())
        && map
            .get("channels")
            .is_none_or(|value| value.is_null() || value.is_array());
    if !shape_ok {
        return;
    }
    let mut servers = map
        .remove("servers")
        .and_then(|value| value.as_array().cloned().map(Value::Array))
        .unwrap_or_else(|| json!([]));
    let mut channels = map
        .remove("channels")
        .and_then(|value| value.as_array().cloned().map(Value::Array))
        .unwrap_or_else(|| json!([]));

    egui::Frame::new()
        .fill(theme::mix(p.panel, p.page, 0.35))
        .corner_radius(8)
        .inner_margin(egui::Margin::same(10))
        .stroke(egui::Stroke::new(1.0, p.line))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(ctx.lang.pick(
                        "Server -> channels -> storage",
                        "Server -> channel -> penyimpanan",
                    ))
                    .strong(),
                );
                if ui
                    .button(ctx.lang.pick("+ Add server", "+ Tambah server"))
                    .clicked()
                {
                    if let Some(items) = servers.as_array_mut() {
                        items.push(source_default("servers"));
                    }
                }
            });
            widgets::hint(
                ui,
                ctx.lang.pick(
                    "Create one card per server. Archive the whole server or add specific channels, with custom storage per server or channel.",
                    "Buat satu kartu untuk setiap server. Arsipkan seluruh server atau tambahkan channel tertentu, dengan folder custom per server maupun per channel.",
                ),
            );
            let has_placeholder = servers
                .as_array()
                .map(|items| items.iter().any(has_placeholder))
                .unwrap_or(false)
                || channels
                    .as_array()
                    .map(|items| items.iter().any(has_placeholder))
                    .unwrap_or(false);
            if has_placeholder {
                ui.label(
                    egui::RichText::new(ctx.lang.pick(
                        "A REPLACE_WITH_... sample remains. Remove it or replace it with a real ID and folder.",
                        "Masih ada entri contoh REPLACE_WITH_... Hapus atau ganti dengan ID dan folder asli.",
                    ))
                    .small()
                    .color(p.amber),
                );
            }

            let mut remove_server = None;
            let server_count = servers.as_array().map(Vec::len).unwrap_or(0);
            for index in 0..server_count {
                egui::Frame::new()
                    .fill(theme::mix(p.panel, p.page, 0.2))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::same(10))
                    .stroke(egui::Stroke::new(1.0, p.line2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} {}",
                                    ctx.lang.pick("Server", "Server"),
                                    index + 1
                                ))
                                .strong(),
                            );
                            let remove_id = egui::Id::unique(("remove-server", index));
                            let armed: bool = ui
                                .ctx()
                                .data(|data| data.get_temp(remove_id).unwrap_or(false));
                            let label = if armed {
                                ctx.lang.pick("Confirm remove", "Konfirmasi hapus")
                            } else {
                                ctx.lang.pick("Remove server", "Hapus server")
                            };
                            if ui.small_button(label).clicked() {
                                if armed {
                                    remove_server = Some(index);
                                    ui.ctx().data_mut(|data| data.remove::<bool>(remove_id));
                                } else {
                                    ui.ctx().data_mut(|data| data.insert_temp(remove_id, true));
                                }
                            }
                        });
                        let Some(server) = servers[index].as_object_mut() else { return };
                        let previous_server = server
                            .get("server")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let previous_destination = server
                            .get("destination")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        text_field(ui, "SERVER ID", server, "server");
                        text_field(
                            ui,
                            ctx.lang.pick("SERVER STORAGE FOLDER", "FOLDER PENYIMPANAN SERVER"),
                            server,
                            "destination",
                        );
                        let server_id = server
                            .get("server")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let destination = server
                            .get("destination")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        // Keep child channels attached when the server ID
                        // or storage folder changes (same as the web guide).
                        if server_id != previous_server
                            && !previous_server.is_empty()
                            && let Some(items) = channels.as_array_mut()
                        {
                            for item in items {
                                if item.get("server").and_then(Value::as_str)
                                    == Some(previous_server.as_str())
                                {
                                    item["server"] = json!(server_id);
                                }
                            }
                        }
                        if destination != previous_destination
                            && let Some(items) = channels.as_array_mut()
                        {
                            for item in items {
                                let belongs = item.get("server").and_then(Value::as_str)
                                    == Some(server_id.as_str());
                                let current = item
                                    .get("destination")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if belongs && (current.is_empty() || current == previous_destination)
                                {
                                    item["destination"] = json!(destination);
                                }
                            }
                        }
                        bool_field(
                            ui,
                            ctx.lang.pick(
                                "Archive every channel in this server",
                                "Arsip semua channel di server ini",
                            ),
                            server,
                            "enabled",
                        );
                        bool_field(ui, "save", server, "save");

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let child_count = channels
                                .as_array()
                                .map(|items| {
                                    items
                                        .iter()
                                        .filter(|item| {
                                            item.get("server").and_then(Value::as_str)
                                                == Some(server_id.as_str())
                                                && !server_id.is_empty()
                                        })
                                        .count()
                                })
                                .unwrap_or(0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} · {}",
                                    ctx.lang.pick(
                                        "Channels in this server",
                                        "Channel dalam server ini"
                                    ),
                                    child_count
                                ))
                                .small()
                                .strong(),
                            );
                            if ui
                                .small_button(
                                    ctx.lang.pick("+ Add channel", "+ Tambah channel"),
                                )
                                .clicked()
                            {
                                if !valid_snowflake(&server_id) {
                                    ctx.toast(
                                        ctx.lang
                                            .pick(
                                                "Enter a valid Server ID first.",
                                                "Isi Server ID yang valid terlebih dahulu.",
                                            )
                                            .to_string(),
                                        true,
                                    );
                                } else if !widgets::configured(&destination) {
                                    ctx.toast(
                                        ctx.lang
                                            .pick(
                                                "Enter the server storage folder first.",
                                                "Isi folder penyimpanan server terlebih dahulu.",
                                            )
                                            .to_string(),
                                        true,
                                    );
                                } else {
                                    let mut entry = source_default("channels");
                                    if let Some(entry) = entry.as_object_mut() {
                                        entry.insert("server".to_string(), json!(server_id));
                                        entry.insert(
                                            "destination".to_string(),
                                            json!(destination),
                                        );
                                    }
                                    if let Some(items) = channels.as_array_mut() {
                                        items.push(entry);
                                    }
                                }
                            }
                        });

                        let mut remove_channel = None;
                        let channel_count = channels.as_array().map(Vec::len).unwrap_or(0);
                        for channel_index in 0..channel_count {
                            let belongs = !server_id.is_empty()
                                && channels[channel_index]
                                    .get("server")
                                    .and_then(Value::as_str)
                                    == Some(server_id.as_str());
                            if !belongs {
                                continue;
                            }
                            ui.horizontal(|ui| {
                                if ui.small_button(ctx.lang.pick("remove", "hapus")).clicked() {
                                    remove_channel = Some(channel_index);
                                }
                                ui.vertical(|ui| {
                                    let Some(channel) = channels[channel_index].as_object_mut()
                                    else {
                                        return;
                                    };
                                    text_field(ui, "CHANNEL ID", channel, "channel");
                                    text_field(
                                        ui,
                                        ctx.lang.pick("CHANNEL FOLDER", "FOLDER CHANNEL"),
                                        channel,
                                        "destination",
                                    );
                                    let automatic = channel
                                        .get("subfolders")
                                        .and_then(Value::as_array)
                                        .map(|items| {
                                            items.iter().any(|item| {
                                                item.as_str() == Some("{{channelName}}")
                                            })
                                        })
                                        .unwrap_or(false);
                                    let toggle = if automatic {
                                        ctx.lang.pick(
                                            "AUTOMATIC · channel name appended",
                                            "AKTIF · ditambah nama channel",
                                        )
                                    } else {
                                        ctx.lang.pick(
                                            "CUSTOM · exact path used",
                                            "CUSTOM · alamat dipakai langsung",
                                        )
                                    };
                                    if ui.small_button(toggle).clicked() {
                                        if automatic {
                                            channel.remove("subfolders");
                                        } else {
                                            channel.insert(
                                                "destination".to_string(),
                                                json!(destination),
                                            );
                                            channel.insert(
                                                "subfolders".to_string(),
                                                json!(["{{channelName}}", "{{fileType}}"]),
                                            );
                                        }
                                    }
                                });
                            });
                        }
                        if let Some(channel_index) = remove_channel {
                            if let Some(items) = channels.as_array_mut() {
                                items.remove(channel_index);
                            }
                        }
                    });
            }
            if let Some(index) = remove_server {
                let server_id = servers[index]
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(items) = servers.as_array_mut() {
                    items.remove(index);
                }
                if !server_id.is_empty() {
                    if let Some(items) = channels.as_array_mut() {
                        items.retain(|item| {
                            item.get("server").and_then(Value::as_str)
                                != Some(server_id.as_str())
                        });
                    }
                }
            }

            ui.add_space(6.0);
            egui::CollapsingHeader::new(
                ctx.lang.pick("Ungrouped channels", "Channel tanpa grup server"),
            )
            .id_salt("standalone-channels")
            .show(ui, |ui| {
                let known: HashSet<String> = servers
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("server").and_then(Value::as_str))
                            .filter(|id| !id.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut remove = None;
                let count = channels.as_array().map(Vec::len).unwrap_or(0);
                for index in 0..count {
                    let server_of = channels[index]
                        .get("server")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if known.contains(&server_of) {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        if ui.small_button(ctx.lang.pick("remove", "hapus")).clicked() {
                            remove = Some(index);
                        }
                        ui.vertical(|ui| {
                            let Some(channel) = channels[index].as_object_mut() else {
                                return;
                            };
                            text_field(ui, "CHANNEL ID", channel, "channel");
                            text_field(
                                ui,
                                ctx.lang.pick("STORAGE FOLDER", "FOLDER PENYIMPANAN"),
                                channel,
                                "destination",
                            );
                        });
                    });
                }
                if let Some(index) = remove {
                    if let Some(items) = channels.as_array_mut() {
                        items.remove(index);
                    }
                }
            });
        });

    map.insert("servers".to_string(), servers);
    map.insert("channels".to_string(), channels);
}

// ---------------------------------------------------------------------
// Import merge (same shape as the dashboard's mergeSettings)
// ---------------------------------------------------------------------

fn merge_settings(base: &Value, incoming: &Value) -> Value {
    match (base, incoming) {
        (Value::Object(base_map), Value::Object(incoming_map)) => {
            let mut merged = base_map.clone();
            for (key, value) in incoming_map {
                let current = merged.get(key).cloned().unwrap_or(Value::Null);
                merged.insert(key.clone(), merge_settings(&current, value));
            }
            Value::Object(merged)
        }
        (_, other) => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn humanize_splits_camel_case_and_underscores() {
        assert_eq!(humanize("downloadMaxFileSize"), "Download Max File Size");
        assert_eq!(humanize("_constants"), "Constants");
        assert_eq!(humanize("gui_address"), "Gui address");
    }

    #[test]
    fn gui_address_validation_matches_dashboard_rule() {
        assert!(gui_address_valid("localhost:8765"));
        assert!(gui_address_valid("127.0.0.1:8765"));
        assert!(gui_address_valid("[::1]:8765"));
        assert!(!gui_address_valid("0.0.0.0:8765"));
        assert!(!gui_address_valid("192.168.1.4:8765"));
        assert!(!gui_address_valid("localhost"));
        assert!(!gui_address_valid("localhost:"));
        assert!(!gui_address_valid("localhost:abc"));
    }

    // Regression: the MB editor used to be bounded by `i64::MAX`, so a large
    // MB value overflowed `i64` when converted back to bytes (panic in debug,
    // wraparound in release).
    #[test]
    fn max_file_size_editor_conversion_cannot_overflow() {
        assert_eq!(max_file_size_mb(100 * 1_048_576), 100);
        assert_eq!(max_file_size_bytes(100), 100 * 1_048_576);
        let (min, max) = numeric_rule("downloadMaxFileSize").expect("rule");
        assert_eq!(min, 1);
        assert_eq!(max, MAX_FILE_SIZE_MB);
        assert!(max_file_size_bytes(max) > 0);
        assert_eq!(max_file_size_bytes(i64::MAX), i64::MAX);
        assert_eq!(max_file_size_bytes(max), max * 1_048_576);
    }

    #[test]
    fn merge_settings_is_recursive() {
        let base = json!({"a": {"b": 1, "c": 2}});
        let incoming = json!({"a": {"b": 9}});
        assert_eq!(
            merge_settings(&base, &incoming),
            json!({"a": {"b": 9, "c": 2}})
        );
    }

    #[test]
    fn categories_cover_every_category_once() {
        let ids: HashSet<&str> = CATEGORIES.iter().map(|category| category.id).collect();
        assert_eq!(ids.len(), CATEGORIES.len());
    }

    #[test]
    fn category_order_follows_the_curated_list() {
        let category = CATEGORIES
            .iter()
            .find(|category| category.id == "downloads")
            .expect("downloads category");
        let keys = order_category_keys(
            vec![
                "downloadMaxFileSize".to_string(),
                "downloadWorkers".to_string(),
                "downloadTimeout".to_string(),
            ],
            category,
        );
        assert_eq!(
            keys,
            vec![
                "downloadTimeout".to_string(),
                "downloadWorkers".to_string(),
                "downloadMaxFileSize".to_string()
            ]
        );
    }

    /// Regression guard: rendering the server/channel builder used to insert
    /// missing keys and coerce malformed values, which marked the whole
    /// configuration dirty just by opening Settings.
    #[test]
    fn rendering_source_fields_does_not_mutate_the_model() {
        let ctx = egui::Context::default();
        theme::apply(&ctx, theme::ThemePreset::Midnight);
        let mut map = serde_json::Map::new();
        map.insert("server".to_string(), json!(1234));
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            text_field(ui, "SERVER ID", &mut map, "server");
            text_field(ui, "CHANNEL ID", &mut map, "missingText");
            bool_field(ui, "save", &mut map, "missingBool");
        });
        output.textures_delta.clear();
        assert_eq!(map.get("server"), Some(&json!(1234)));
        assert!(!map.contains_key("missingText"));
        assert!(!map.contains_key("missingBool"));
    }
}
