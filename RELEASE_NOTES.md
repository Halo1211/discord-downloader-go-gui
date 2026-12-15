# Release Notes

The v1.0.0 and v1.0.1 notes below describe releases of the Go implementation
that is now archived in [`old/`](old/). They are preserved as historical
records. The maintained implementation at the repository root is Rust; its
release workflow publishes one Windows amd64 asset named
`discord-downloader-<tag>-windows-amd64.exe`. Add a new section here for each
Rust release.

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
