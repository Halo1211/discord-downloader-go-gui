# Development

## Local checks

The maintained implementation is Rust and lives at the repository root. Use a
current stable Rust toolchain; the crate uses the 2024 edition. On Windows, the
desktop shell also needs the MSVC build tools and the WebView2 runtime. From the
repository root run:

```powershell
cargo check --locked --all-targets
cargo test --locked --all-targets
cargo clippy --locked --all-targets
cargo build --release
```

The release binary is `target/release/discord-downloader.exe`. The GUI HTML and
logo are embedded from `assets/index.html` and `assets/logo.svg` during the
build.

CI runs on branch pushes and pull requests. It runs Clippy (non-blocking),
`cargo check`, tests, and a build. The tests use one thread and skip the
interactive `desktop_gui_window_lifecycle` test. The release workflow builds the
Windows amd64 binary and publishes
`discord-downloader-<tag>-windows-amd64.exe` when a `v*` tag is pushed.

## Archived Go implementation

The earlier Go sources, tests, module files, and Dockerfile are in `old/`. They
remain the behavioral reference for the port and require Go 1.24.1 or newer.
From `old/` run:

```powershell
go test ./...
go vet ./...
$env:CGO_ENABLED = "0"; go build ./...
```

The legacy Docker image can be built from the repository root with
`docker build -t discord-downloader-go-gui:legacy old`. CI keeps the Go job
non-blocking.

## Documentation changes

Keep user-facing guides in English, use placeholders for all credentials, and
update `RELEASE_NOTES.md` when behavior or packaging changes. The `wiki/`
folder mirrors the original wiki navigation so it can be reviewed, versioned,
and shipped with source releases even when GitHub Wiki is unavailable. Keep
`README.md`, `docs/`, the wiki, and `ARCHITECTURE.md` aligned when commands,
paths, or release assets change.

## Repository references

The maintained implementation began from
[`get-got/discord-downloader-go`](https://github.com/get-got/discord-downloader-go).
Its original wiki was used as a documentation reference, but legacy
self-bot/user-token instructions were deliberately removed. Discord's current
[bot quick start](https://docs.discord.com/developers/quick-start/getting-started),
[OAuth2 and permissions guide](https://docs.discord.com/developers/platform/oauth2-and-permissions),
and [Gateway reference](https://docs.discord.com/developers/events/gateway) are
the authoritative setup references.

When changing a configuration field, update `settings.example.json`, the
relevant wiki page, and the GUI's normal/advanced labels if the field is user
facing. Keep examples valid JSON and use obvious placeholders for IDs,
credentials, and filesystem paths.
