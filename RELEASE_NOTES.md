# Release Notes

The v1.0.0 and v1.0.1 notes below describe releases of the Go implementation
that is now archived in [`old/`](old/). They are preserved as historical
records. The maintained implementation at the repository root is Rust; its
release workflow publishes one Windows amd64 asset named
`discord-downloader-<tag>-windows-amd64.exe`. Add a new section here for each
Rust release.

## v3.1.3

Maintenance release for the Rust implementation; no behaviour changes.

- All `cargo clippy` warnings are fixed (collapsible `if`s, redundant
  conversions and borrows, and similar cleanups). The two lints that only
  fire on test code — holding a serialisation lock across an await and
  building fixtures via `Default` + field assignment — are allowed under
  `cfg(test)` with a comment in `src/main.rs`; production code is linted
  without those allows.
- CI now runs clippy without `continue-on-error`, so a future clippy
  warning fails the build instead of passing silently.
- The release workflow uses `actions/upload-artifact@v7` and
  `actions/download-artifact@v8`, dropping the Node.js 20 deprecation
  warning from the release runs.

## v3.1.2

- History scans can advance past links excluded by link-content filters and
  posts from disabled integrations. Eligible posts that need missing
  credentials still leave the current page available for retry.
- Twitter/X resolution recognizes FXTwitter and VXTwitter links, including
  posts with `/photo/1` and `/video/1` suffixes.
- Database ZIP backups stream file contents in 64 KiB chunks to limit memory
  usage with large databases.
- The native dashboard refreshes after API responses while Live is paused.

## v3.1.1

Security and maintenance release for the Rust implementation.

### Security

- The Discord gateway now uses serenity's `native_tls_backend` (the platform
  TLS stack, schannel on Windows) instead of `rustls_backend`. This removes
  `rustls 0.22.4` and `rustls-webpki 0.102.8`, which `cargo audit` flagged with
  seven RUSTSEC advisories (certificate-verification weaknesses and a reachable
  panic in CRL parsing) through `serenity -> tokio-tungstenite 0.21`.
  `cargo audit` now reports no vulnerabilities.

### Fixes

- The native settings editor's "Maximum file size" field is edited in MB but
  was bounded by `i64::MAX` MB, so writing the value back could overflow `i64`
  (a panic in a debug build, a negative size in release). The editor range is
  now `i64::MAX / 1_048_576` MB and the conversion saturates, with a regression
  test.

### Maintenance

- Removed the unused `clap`, `humantime`, `json5`, `semver`, `sha2` and
  `tower-http` dependencies.
- Replaced the deprecated serenity cache lookups (`Cache::member`,
  `Cache::channel`) with `Guild::members` / `Guild::channels`.
- Updated the architecture notes and CI comments to describe the native egui
  window and the TLS backend.

## v3.1.0

The desktop dashboard is now a native egui application instead of a WebView2
view of the embedded page. It talks to the same loopback HTTP API, so browser
mode (`--gui-browser`), the token-protected endpoints, and the settings format
are unchanged. This release also folds in the fixes from a full Rust-vs-Go
audit of every module.

### Native dashboard

- Rebuilt the Windows window with egui/eframe: Dashboard, Scan activity,
  Application console, and Configuration center, showing the same data as the
  web page.
- Seven dashboard themes and an English/Indonesian language switch, persisted
  between sessions together with the settings mode and console auto-scroll.
- System tray with runtime/download status, show/hide, and a confirmed exit;
  closing the window offers hide-to-tray, exit, or cancel.
- The window fits the monitor work area on small and DPI-scaled displays and
  stays usable down to 820x560.
- Settings editor with the curated field order, Normal/Advanced modes,
  cross-language search, import/export, secret masking, and validation, saving
  through the same backup-and-atomic-replace API as the web page.

### Fixes

- Start is rejected for every `REPLACE_WITH_...` credential placeholder, so a
  token copied from `settings.example.json` can no longer trigger a Discord
  login; the message is shown in the toast and the setup banner.
- The Start button is re-enabled after a rejected start instead of staying on
  "Starting..." forever.
- A close request issued during shutdown is no longer lost, and UI preferences
  are written before the process exits. If the window event loop ends
  unexpectedly, the application shuts down cleanly instead of running headless.
- Fixed the fully transparent tray/window fallback icon, charts that updated
  every frame instead of per status poll, and overflow panics with extreme
  counters.
- The native API client rejects a non-JSON 200 response instead of treating it
  as an empty document, which could wipe the settings model.
- `{{fileSize}}` expands to the saved file's size, generic `dataKeys`
  placeholders are expanded in download templates, and the "gave up" notice
  includes the failed-attempt count.
- Go duration formatting matches `time.Duration.String()` below one second
  (`500ms`, `1.5µs`), Gfycat IDs strip only one `.html` suffix, and admin error
  notices are only sent when the failure carries an error.

### Docs and tests

- Updated the README, architecture map, and development wiki for the native
  window (no WebView2 runtime requirement).
- 372 tests pass, including headless renders of every page at three window
  sizes, click-driven settings tests, a malformed-payload robustness test, and
  the real window lifecycle test.

## v3.0.1

Bug-fix release after a full Rust-vs-Go audit of every module. Behaviour now
matches the archived Go implementation more closely, plus the security and
reliability fixes below. `config::PROJECT_VERSION` is now kept in step with the
Cargo package version, so the dashboard and welcome log report the real release.

### Fixes

- Resolver requests follow redirects again (Reddit, Tistory, and other short or
  naked links), re-validating every hop against the public-address policy.
- History scans no longer report a page complete when a download failed to
  create its subfolder, so the checkpoint cannot skip an unrecovered file.
- Autorun history status is sent to the scanned channel instead of the literal
  `AUTORUN` target.
- Archived-thread indexing retries Discord rate limits (429/5xx, honouring
  `Retry-After`) instead of silently truncating the thread list.
- `stats` and `status` resolve category, thread, and parent sources;
  comma-separated `history` targets (`history 111,222`) work; history aliases
  expand server and category sources.
- The dashboard reports nested unset options as `null` and `_constants` as an
  empty map, matching the Go API, and the `Host` guard validates the port.
- SIGTERM/SIGQUIT trigger the same graceful shutdown as Ctrl+C on Unix.
- Logging never panics on a closed stdout; source log files are created `0600`
  without auto-creating missing directories.
- Settings accept an explicit `null` for scalar fields, and the setup wizard
  stops at stdin EOF instead of spinning.
- The resolver SSRF classifier rejects NAT64 and IPv4-compatible IPv6 ranges;
  JSON response bodies are size-capped.
- Smaller parity fixes across duration parsing, update-check version tags,
  `last_message` telemetry, thread category resolution, log subfolder fallback,
  filename templates, Tistory/Flickr/Instagram/Twitter parsing, database
  timestamps, and tiedot partition scanning.

### Docs and tests

- Added regression tests for `null` settings, lenient version ordering, and the
  resolver redirect policy.

## v3.0.0

The first release of the Rust implementation. The Go sources are archived in
`old/` as the behavioral specification. The GUI HTTP API, settings format, and
release asset name are unchanged.

### Changes

- Rewrite the downloader, Discord bot, history scanner, database, and desktop
  GUI in Rust.
- Embed the program logo and product name in the Windows executable.
- History commands now acknowledge queued jobs and post start, progress, and
  completion status in Discord.
- History targets and auto-history expand server, category, and `all` sources
  to their channels.

### Fixes

- Archived forum threads are fetched again during history scans (the request
  sent a malformed authorization header).
- Block more internal network targets: IPv6 6to4, Teredo, and site-local
  ranges, plus DNS-rebinding on resolver requests.
- The desktop window no longer opens when automatic GUI opening is disabled.
- Extension filters see `.jfif`/`.jpglarge` files as `.jpg`, as before.
- Malformed `before`/`since` history filters are rejected instead of scanning
  the whole channel.
- `stats` requires a source with commands enabled; admin-channel command
  prefixes apply only when no source matches.
- Source-log filenames resolve every message placeholder, and unresolved
  subfolders are kept when no fallback is configured.
- Discord login retries after transient failures; permission checks fall back
  to the API for uncached servers.
- `Retry-After` accepts every HTTP date format; subfolder creation failures
  are not retried.

## v1.0.1

This maintenance update improves download, history, configuration, and GUI
behavior. It also adds regression coverage for the bugs fixed since v1.0.0.

### Fixes

- Handle incomplete Discord events and temporary disconnects without stopping
  downloads, commands, or message logging.
- Apply source scope and blacklist rules consistently, and keep admin-only
  history status private.
- Coordinate pending downloads with duplicate checks and history scans so a
  file is not skipped before its database record is committed.
- Preserve history cancellation and checkpoints when a scan is interrupted or
  a channel lookup fails.
- Report settings read/write failures accurately and preserve existing secrets
  when saving through the GUI.
- Reject malformed GUI addresses and unsafe date inputs; keep resolver API keys
  out of HTTP error messages.

### Documentation and CI

- Keep the user guides in English and make executable names consistent across
  the README, getting-started guides, and release workflow.
- Remove obsolete tutorial media and duplicate documentation.
- Run CI on branch pushes as well as pull requests.

No configuration migration is required. Back up `settings.json` and `database/`
before upgrading, especially before a large history scan.

## v1.0.0

The first release of the maintained GUI fork added the Windows dashboard,
loopback API, resumable history jobs, bounded download queues, and a single
Windows amd64 executable. Earlier `v2.6.x` tags belong to the project's
previous version line; this fork restarted its version line at v1.0.0.
