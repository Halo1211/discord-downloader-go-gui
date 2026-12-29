# Architecture map

## Implementation status

The maintained implementation is Rust and lives at the repository root. The
archived Go version in `old/` is the behavioural reference; `old/Dockerfile`
builds the legacy Linux image and CI checks the Go tree non-blockingly. This
page describes the Rust code.

## Runtime flow

```text
src/main.rs
  +-- config.rs          load JSON/JSONC/YAML, apply defaults, watch changes
  +-- database.rs        SQLite download records, legacy tiedot import, backups
  +-- parse.rs           optional Twitter/Instagram/source resolvers
  +-- discord.rs         serenity client: gateway, intents, state, permissions
  +-- commands.rs        command router and history/download commands
  +-- handlers.rs        message create/update filtering and dispatch
  |     +-- downloads.rs
  |     |     +-- collect attachments, embeds, snapshots, URLs, emoji, stickers
  |     |     +-- resolve supported source URLs
  |     |     +-- apply domain/filename/extension/type/reaction filters
  |     |     +-- HTTP download -> bounded response -> atomic write -> database
  |     +-- download_manager.rs
  |           +-- bounded real-time queue; coalesces in-flight channel+URL keys
  |           +-- separate bounded worker pool for history batches
  +-- history.rs         paginate channel/thread messages in batches of up to 100
  +-- gui.rs             optional loopback dashboard endpoint and guarded API
        +-- gui_config.rs  configuration editor/validation
        +-- gui_logs.rs    bounded in-process log capture
        +-- gui_desktop.rs native desktop shell (egui window, system tray)
        +-- gui_native/    egui dashboard app talking to the same loopback API
              +-- api.rs         background HTTP client
              +-- theme.rs       seven dashboard palettes and typography
              +-- widgets.rs     cards, stats, badges, nav, tables
              +-- status_view.rs runtime, bot, transfer and history views
              +-- console_view.rs live application console
              +-- settings_view.rs configuration editor
              +-- tray.rs        system-tray icon and menu
```

## Main state boundaries

- `config` is the runtime configuration snapshot. Defaults are applied before
  startup; the file watcher reports later edits and a restart applies them
  without racing active Discord, download, history, or database work.
- The serenity client supplies gateway events and REST calls; history uses REST
  pagination while real-time operation uses gateway events.
- The database module stores normalized source URLs, destination metadata,
  channel IDs, and user IDs in SQLite at
  `<overwriteDatabasePath or database>/downloads.sqlite3`. A one-time import
  reads legacy tiedot documents when they are present. Lookup indexes make
  repeated checks cheap.
- `historyJobs` is the in-memory scheduler. Each channel has at most one active
  history job and can resume from its JSON cache under `cache/history/`.
- Real-time downloads use a bounded worker queue (`downloadWorkers`,
  `downloadQueueSize`). Duplicate URLs already queued for the same channel are
  coalesced. History batches use their own bounded workers, but promote
  checkpoints only after every selected message completes.
- The GUI control surface opens automatically and binds to `127.0.0.1:7744` by
  default. The downloader runtime waits for the dashboard's **Start** button
  before opening the database, workers, or external connections; `guiAutoStart`
  or `--gui-auto-start` restores unattended startup. On Windows the loopback
  API is rendered by a native egui window in the same process (the web page is
  still served for browser mode); the system browser is only a fallback. It
  exposes runtime status, a bounded live-log console, token-protected history
  actions, and a complete configuration editor. Settings saves are validated,
  backed up, and atomically promoted. Credential fields are redacted on reads
  and blank values preserve existing secrets. On Windows, closing the window
  hides it in the system tray by default. `--no-gui` keeps a CLI-only
  deployment available and starts the runtime immediately.
- The GUI API accepts only loopback bind addresses, requires the
  `X-DDG-GUI-Token` header for log, config, runtime-start, and history-cancel
  actions, and applies restrictive response headers and request limits.

## Discord requirements

Use a genuine Discord bot token. The bot must be invited to every server/channel
to archive and needs `VIEW_CHANNEL` and `READ_MESSAGE_HISTORY`; reactions,
status messages, and file forwarding need their respective extra permissions.
Enable the **Message Content Intent** in the Developer Portal. Without it,
Discord can return empty message content, embeds, and attachments. The Rust
client uses serenity 0.12 with the `client`, `gateway`, `native_tls_backend`
(the platform TLS stack, e.g. schannel on Windows), `model`, `cache`, and `http`
features.

Automated normal user accounts/self-bots are intentionally not a supported
deployment target. Discord prohibits them and may terminate the account.

## Persistence and recovery

Download URLs are normalized for Discord CDN signatures (`ex`, `is`, `hm`) before
database lookup/write. This makes a re-scan idempotent even when Discord returns
a refreshed signed URL. Interrupted history jobs record their last completed page
in `cache/history/<channel-id>.json` and resume from that checkpoint. Completed
unfiltered scans also store the newest fully covered message ID, allowing later
scans to stop without traversing older messages again. Cache files, database
backups, and downloaded files are written through temporary files and atomically
renamed after completion, preventing truncated artifacts after a crash.
ZIP database backups stream entries in fixed-size chunks so memory use does
not grow with the size of the largest database file.

## Archived Go implementation

`old/` contains the original Go sources (`main.go`, `config.go`, `database.go`,
`downloads.go`, `history.go`, `gui*.go`, and the tiedot-backed database), the Go
module files, its tests, and `old/Dockerfile`. It uses Go 1.24.1, DiscordGo, and
tiedot. The CI workflow keeps a non-blocking Go job that runs formatting, tests,
vet, and a CGO-disabled build. Documentation and new work should target the Rust
implementation unless a task explicitly asks about the archive.
