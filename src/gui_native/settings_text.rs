//! Settings labels and help text.
//!
//! Generated from `assets/index.html` (the web dashboard's
//! `settingLabels`, `settingLabelsEN`, `settingDescriptions` and
//! `settingDescriptionsEN` maps) so the native GUI shows exactly the same
//! wording as the page it replaces. Regenerate with
//! `python scripts/gen_settings_text.py` after changing the web text.

use super::Lang;

/// Localised label for a settings key, when the dashboard defines one.
pub fn label(name: &str, lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::En => label_en(name),
        Lang::Id => label_id(name),
    }
}

/// Localised help text for a settings key, when the dashboard defines one.
pub fn help(name: &str, lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::En => help_en(name),
        Lang::Id => help_id(name),
    }
}

/// English labels (`settingLabelsEN`).
fn label_en(name: &str) -> Option<&'static str> {
    Some(match name {
        "_constants" => "Template constants",
        "adminChannels" => "Administration channels",
        "admins" => "Bot administrators",
        "all" => "Global rule",
        "categories" => "Rules by category",
        "category" => "Category ID",
        "channel" => "Channel ID",
        "channels" => "Rules by channel",
        "commandPrefix" => "Command prefix",
        "destination" => "Destination folder",
        "discordLogLevel" => "Discord log level",
        "discordTimeout" => "Discord timeout",
        "downloadMaxFileSize" => "Maximum file size",
        "downloadMaxRedirects" => "Maximum redirects",
        "downloadQueueSize" => "Queue capacity",
        "downloadRetryMax" => "Maximum retries",
        "downloadTimeout" => "Download timeout",
        "downloadWorkers" => "Download workers",
        "duplo" => "Image similarity detection",
        "duploThreshold" => "Duplo similarity threshold",
        "email" => "Discord email (legacy login)",
        "embedColor" => "Embed color",
        "filenameDateFormat" => "Filename date format",
        "filenameFormat" => "Filename format",
        "filters" => "Content filters",
        "flickrApiKey" => "Flickr API key",
        "guiAddress" => "Internal GUI address",
        "guiAutoStart" => "Run automatically without Start button",
        "guiCloseToTray" => "Offer hide to tray when closing",
        "guiEnabled" => "Enable GUI dashboard",
        "guiOpenBrowser" => "Open application window on startup",
        "guiStartMinimized" => "Start hidden in the system tray",
        "historyDownloadWorkers" => "History download workers",
        "historyMaxJobs" => "Concurrent history jobs",
        "historyRequestCount" => "Messages per request",
        "historyRequestDelay" => "Delay between requests",
        "instagramEnabled" => "Enable Instagram authentication",
        "instagramPassword" => "Instagram password",
        "instagramProxy" => "Instagram proxy",
        "instagramProxyForceHTTP2" => "Force HTTP/2 for Instagram proxy",
        "instagramProxyInsecure" => "Allow insecure Instagram proxy TLS",
        "instagramTOTP" => "Instagram TOTP secret",
        "logOutput" => "Log output file",
        "password" => "Discord password (legacy login)",
        "presenceDetails" => "Activity details",
        "presenceLabel" => "Activity label",
        "presenceState" => "Activity state",
        "presenceStatus" => "Discord bot status",
        "presenceType" => "Activity type",
        "processLimit" => "Parallel process limit",
        "sendFileCaption" => "File caption",
        "sendFileDirectly" => "Send files directly",
        "sendFileToChannel" => "Primary destination channel",
        "sendFileToChannels" => "Additional destination channels",
        "server" => "Server ID",
        "servers" => "Rules by server",
        "subfolders" => "Subfolder structure",
        "subfoldersFallback" => "Fallback subfolders",
        "token" => "Discord bot token",
        "twitter2FA" => "Twitter 2FA code",
        "twitterAuthToken" => "Twitter auth token",
        "twitterCT0" => "Twitter CT0 cookie",
        "twitterEnabled" => "Enable Twitter authentication",
        "twitterPassword" => "Twitter password",
        "twitterProxy" => "Twitter proxy",
        "user" => "User ID",
        "users" => "Rules by user",
        _ => return None,
    })
}

/// Indonesian labels (`settingLabels`).
fn label_id(name: &str) -> Option<&'static str> {
    Some(match name {
        "_constants" => "Konstanta template",
        "adminChannels" => "Channel administrasi",
        "admins" => "Administrator bot",
        "all" => "Aturan global",
        "categories" => "Aturan per kategori",
        "category" => "Category ID",
        "channel" => "Channel ID",
        "channels" => "Aturan per channel",
        "commandPrefix" => "Awalan command",
        "destination" => "Folder tujuan",
        "discordLogLevel" => "Level log Discord",
        "discordTimeout" => "Timeout Discord",
        "downloadMaxFileSize" => "Ukuran file maksimum",
        "downloadMaxRedirects" => "Maksimum redirect",
        "downloadQueueSize" => "Kapasitas antrean",
        "downloadRetryMax" => "Maksimum percobaan ulang",
        "downloadTimeout" => "Timeout unduhan",
        "downloadWorkers" => "Worker unduhan",
        "duplo" => "Deteksi kemiripan gambar",
        "duploThreshold" => "Ambang kemiripan Duplo",
        "email" => "Email Discord (login lama)",
        "embedColor" => "Warna embed",
        "filenameDateFormat" => "Format tanggal file",
        "filenameFormat" => "Format nama file",
        "filters" => "Filter konten",
        "flickrApiKey" => "API key Flickr",
        "guiAddress" => "Alamat internal GUI",
        "guiAutoStart" => "Jalankan otomatis tanpa tombol Start",
        "guiCloseToTray" => "Tawarkan hide to tray saat ditutup",
        "guiEnabled" => "Aktifkan dashboard GUI",
        "guiOpenBrowser" => "Buka jendela aplikasi saat mulai",
        "guiStartMinimized" => "Mulai tersembunyi di system tray",
        "historyDownloadWorkers" => "Worker unduhan history",
        "historyMaxJobs" => "Job history bersamaan",
        "historyRequestCount" => "Pesan per request",
        "historyRequestDelay" => "Jeda antar-request",
        "instagramEnabled" => "Aktifkan autentikasi Instagram",
        "instagramPassword" => "Kata sandi Instagram",
        "instagramProxy" => "Proxy Instagram",
        "instagramProxyForceHTTP2" => "Paksa HTTP/2 pada proxy Instagram",
        "instagramProxyInsecure" => "Izinkan TLS proxy Instagram tidak aman",
        "instagramTOTP" => "Secret TOTP Instagram",
        "instagramUsername" => "Username Instagram",
        "logOutput" => "File output log",
        "password" => "Kata sandi Discord (login lama)",
        "presenceDetails" => "Detail aktivitas",
        "presenceLabel" => "Label aktivitas",
        "presenceState" => "State aktivitas",
        "presenceStatus" => "Status Discord bot",
        "presenceType" => "Tipe aktivitas",
        "processLimit" => "Batas proses paralel",
        "sendFileCaption" => "Caption file",
        "sendFileDirectly" => "Kirim file secara langsung",
        "sendFileToChannel" => "Channel tujuan utama",
        "sendFileToChannels" => "Channel tujuan tambahan",
        "server" => "Server ID",
        "servers" => "Aturan per server",
        "subfolders" => "Struktur subfolder",
        "subfoldersFallback" => "Subfolder cadangan",
        "token" => "Token bot Discord",
        "twitter2FA" => "Kode 2FA Twitter",
        "twitterAuthToken" => "Auth token Twitter",
        "twitterCT0" => "Cookie CT0 Twitter",
        "twitterEnabled" => "Aktifkan autentikasi Twitter",
        "twitterPassword" => "Kata sandi Twitter",
        "twitterProxy" => "Proxy Twitter",
        "twitterUsername" => "Username Twitter",
        "user" => "User ID",
        "users" => "Aturan per user",
        _ => return None,
    })
}

/// English help (`settingDescriptionsEN`).
fn help_en(name: &str) -> Option<&'static str> {
    Some(match name {
        "_constants" => "Reusable name/value pairs for configuration templates.",
        "adminChannels" => {
            "Channels used for administrator logs, status, and optionally unlocked commands."
        }
        "admins" => "Discord user IDs allowed to run administrative commands.",
        "all" => "Global source template applied before more specific target rules.",
        "categories" => "Archive rules for specific channel categories.",
        "category" => "Discord Category ID containing one or more channels.",
        "channel" => "Discord Channel ID copied from the channel context menu.",
        "channels" => {
            "Specific channel rules. A channel can be added directly without creating a server entry."
        }
        "destination" => {
            "Windows folder where media from this source is stored, for example D:\\Discord Archive\\My Server."
        }
        "downloadMaxFileSize" => {
            "Maximum HTTP response size per file. The editor shows MB while the configuration stores bytes."
        }
        "downloadMaxRedirects" => {
            "HTTP redirect limit that prevents loops and unexpected destinations."
        }
        "downloadQueueSize" => {
            "Number of requests allowed to wait; it cannot be smaller than the worker count."
        }
        "downloadRetryMax" => "Number of attempts made after a temporary transfer failure.",
        "downloadWorkers" => {
            "Number of real-time downloads processed in parallel. Increase gradually based on network and disk capacity."
        }
        "duplo" => "Detect visually similar images to reduce duplicate media.",
        "duploThreshold" => {
            "Duplo similarity threshold; change only when you understand the false-positive tradeoff."
        }
        "email" => {
            "Discord email for the legacy email login method only. Normal bots should use a bot token. Stored values are hidden."
        }
        "filenameDateFormat" => "Go time format used for the date placeholder in filenames.",
        "filenameFormat" => {
            "Output filename template; placeholders such as {{date}} and {{file}} are supported."
        }
        "filters" => {
            "Allow/block rules for phrases, users, roles, domains, extensions, filenames, link contents, and reactions."
        }
        "flickrApiKey" => "Official Flickr API key used to retrieve media from Flickr links.",
        "guiAddress" => {
            "Dashboard host:port. For security, it must remain on localhost or another loopback address."
        }
        "guiAutoStart" => {
            "When off, GUI mode opens only the dashboard and waits for Start. CLI mode still starts immediately."
        }
        "guiCloseToTray" => {
            "When the close button is pressed, show clear choices to hide without stopping downloads, exit safely, or cancel."
        }
        "historyMaxJobs" => "Number of channel history scans allowed to run concurrently.",
        "historyRequestCount" => "Number of Discord messages fetched per page, from 1 to 100.",
        "historyRequestDelay" => {
            "Additional delay between history pages to reduce rate-limit pressure."
        }
        "instagramPassword" => {
            "Password for the Instagram account; separate from the legacy Discord password."
        }
        "instagramProxy" => "Proxy used only for Instagram connections.",
        "instagramProxyForceHTTP2" => {
            "Force the Instagram proxy connection to use HTTP/2 when supported."
        }
        "instagramProxyInsecure" => {
            "Allow an Instagram proxy with invalid TLS certificates. Use only on a trusted network."
        }
        "instagramTOTP" => {
            "Instagram TOTP secret used to generate two-factor authentication codes."
        }
        "instagramUsername" => {
            "Instagram account name used by the media resolver; this is not a Discord ID."
        }
        "logOutput" => "Log file path. Leave blank to continue using console output.",
        "password" => {
            "Discord password paired with the legacy Discord email login; this is not the Instagram password. Leave blank to preserve it."
        }
        "presenceStatus" => "Discord presence: online, idle, dnd, or invisible.",
        "presenceType" => {
            "Discord activity type such as Playing, Streaming, Listening, or Watching."
        }
        "processLimit" => "General parallel task limit used to protect CPU and network resources.",
        "sendFileDirectly" => {
            "Forward files directly when enabled; otherwise use the configured alternative forwarding behavior."
        }
        "server" => "Discord Server ID copied from the server context menu.",
        "servers" => {
            "Rules for entire Discord servers. One Server ID covers every channel visible to the bot."
        }
        "subfolders" => "Ordered relative folder templates, for example {{fileType}}.",
        "token" => {
            "Bot token from the Discord Developer Portal. Stored values are hidden and remain unchanged when this field is blank."
        }
        "twitter2FA" => "Two-factor authentication code or secret for Twitter/X.",
        "twitterAuthToken" => "Twitter/X auth_token cookie for an authenticated session.",
        "twitterCT0" => "Twitter/X CSRF ct0 cookie paired with auth_token.",
        "twitterPassword" => {
            "Password for the Twitter/X account; separate from Discord and Instagram credentials."
        }
        "twitterUsername" => "Twitter/X account name used by the media resolver.",
        "user" => "Discord User ID used for sender-based rules.",
        "users" => "Archive rules for specific Discord users.",
        _ => return None,
    })
}

/// Indonesian help (`settingDescriptions`).
fn help_id(name: &str) -> Option<&'static str> {
    Some(match name {
        "_constants" => {
            "Pasangan nama dan nilai yang dapat digunakan kembali dalam template konfigurasi."
        }
        "adminChannels" => {
            "Channel tempat log/status admin dikirim dan command dapat dibuka secara khusus."
        }
        "admins" => "Daftar Discord User ID yang diizinkan menjalankan command administratif.",
        "all" => "Template sumber global yang berlaku sebelum aturan target yang lebih spesifik.",
        "categories" => "Daftar aturan arsip khusus kategori channel.",
        "category" => "ID kategori Discord yang menaungi beberapa channel.",
        "channel" => "ID channel Discord yang disalin dari menu klik kanan channel.",
        "channels" => {
            "Daftar channel tertentu. Channel dapat ditambahkan langsung tanpa membuat entri server."
        }
        "destination" => {
            "Folder Windows tempat media sumber ini disimpan, misalnya D:\\Discord Archive\\Server Saya."
        }
        "downloadMaxFileSize" => {
            "Batas respons HTTP per file. Editor menampilkan nilai dalam MB tetapi menyimpan byte."
        }
        "downloadMaxRedirects" => {
            "Batas redirect HTTP untuk mencegah loop dan tujuan tidak terduga."
        }
        "downloadQueueSize" => {
            "Jumlah request yang dapat menunggu; nilainya tidak boleh lebih kecil dari jumlah worker."
        }
        "downloadRetryMax" => "Total percobaan ketika transfer gagal sementara.",
        "downloadWorkers" => {
            "Jumlah unduhan real-time yang dapat diproses paralel. Naikkan bertahap sesuai bandwidth dan disk."
        }
        "duplo" => "Aktifkan pencarian gambar yang sangat mirip untuk menekan duplikasi visual.",
        "duploThreshold" => {
            "Tingkat kemiripan Duplo; ubah hanya jika memahami trade-off false positive."
        }
        "email" => {
            "Email Discord hanya untuk metode login email lama. Untuk bot normal gunakan token bot. Nilai tersimpan disembunyikan."
        }
        "filenameDateFormat" => {
            "Format waktu Go yang dipakai untuk placeholder tanggal pada nama file."
        }
        "filenameFormat" => {
            "Template nama output; dapat memakai placeholder seperti {{date}} dan {{file}}."
        }
        "filters" => {
            "Aturan allowed/blocked untuk frase, user, role, domain, ekstensi, nama file, isi link, dan reaksi."
        }
        "flickrApiKey" => {
            "API key resmi Flickr yang digunakan untuk mengambil media dari tautan Flickr."
        }
        "guiAddress" => {
            "Alamat host:port untuk dashboard. Demi keamanan harus localhost atau alamat loopback."
        }
        "guiAutoStart" => {
            "Jika mati, mode GUI hanya membuka dashboard lalu menunggu tombol Start. Mode CLI tetap langsung berjalan."
        }
        "guiCloseToTray" => {
            "Saat tombol tutup ditekan, tampilkan pilihan jelas untuk menyembunyikan aplikasi tanpa menghentikan unduhan, keluar dengan aman, atau batal."
        }
        "historyMaxJobs" => "Jumlah channel history yang boleh dipindai secara bersamaan.",
        "historyRequestCount" => "Jumlah pesan Discord per halaman, antara 1 dan 100.",
        "historyRequestDelay" => {
            "Jeda tambahan antar-halaman history untuk mengurangi tekanan rate limit."
        }
        "instagramPassword" => {
            "Kata sandi khusus akun Instagram; terpisah dari kata sandi Discord lama."
        }
        "instagramProxy" => "Proxy yang hanya digunakan untuk koneksi Instagram.",
        "instagramProxyForceHTTP2" => {
            "Paksa koneksi proxy Instagram memakai HTTP/2 bila proxy mendukungnya."
        }
        "instagramProxyInsecure" => {
            "Izinkan sertifikat TLS proxy Instagram yang tidak valid. Aktifkan hanya pada jaringan tepercaya."
        }
        "instagramTOTP" => {
            "Secret TOTP khusus Instagram untuk menghasilkan kode autentikasi dua faktor."
        }
        "instagramUsername" => {
            "Nama akun Instagram yang digunakan resolver media; bukan Discord ID."
        }
        "logOutput" => "Path file log. Kosong berarti output tetap mengikuti console.",
        "password" => {
            "Kata sandi Discord yang berpasangan dengan Email Discord pada metode login lama; ini bukan kata sandi Instagram. Kosongkan untuk mempertahankan nilai tersimpan."
        }
        "presenceStatus" => "Status yang terlihat di Discord: online, idle, dnd, atau invisible.",
        "presenceType" => {
            "Jenis aktivitas Discord seperti Playing, Streaming, Listening, atau Watching."
        }
        "processLimit" => "Batas umum pekerjaan paralel agar CPU dan koneksi tidak kewalahan.",
        "sendFileDirectly" => {
            "Jika aktif, file diteruskan langsung; jika mati aplikasi dapat memakai perilaku forwarding alternatif."
        }
        "server" => "ID server Discord yang disalin dari menu klik kanan server.",
        "servers" => {
            "Daftar aturan untuk seluruh server. Satu Server ID sudah mencakup semua channel yang dapat dilihat bot."
        }
        "subfolders" => "Urutan template folder relatif, misalnya {{fileType}}.",
        "token" => {
            "Token bot dari Discord Developer Portal. Nilai tersimpan disembunyikan dan tidak akan terhapus bila kolom dibiarkan kosong."
        }
        "twitter2FA" => "Kode atau secret 2FA untuk autentikasi akun Twitter/X.",
        "twitterAuthToken" => "Cookie auth_token Twitter/X untuk sesi yang sudah terautentikasi.",
        "twitterCT0" => "Cookie CSRF ct0 Twitter/X yang berpasangan dengan auth_token.",
        "twitterPassword" => {
            "Kata sandi khusus akun Twitter/X; terpisah dari kredensial Discord dan Instagram."
        }
        "twitterUsername" => "Nama akun Twitter/X yang digunakan resolver media.",
        "user" => "ID pengguna Discord untuk aturan berbasis pengirim.",
        "users" => "Daftar aturan arsip khusus Discord User ID.",
        _ => return None,
    })
}
