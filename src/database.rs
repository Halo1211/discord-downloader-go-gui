//! Download record persistence and the in-memory duplicate index.
//!
//! Port of `database.go`. tiedot is replaced by a single bundled-SQLite
//! database (`<database-base>/downloads.sqlite3`). The records, lookups and
//! semantics are kept:
//!
//! * one row per download with the normalized URL, timestamp, destination,
//!   filename, channel ID and user ID;
//! * indexed lookups by URL, channel ID and user ID;
//! * an in-memory `channel + NUL + normalized-URL` set so duplicate checks are
//!   O(1) and never touch SQLite;
//! * a one-time import of the legacy tiedot JSON documents (`dat_*` partition
//!   files inside `<database-base>/Downloads/`) when such a directory exists.
//!
//! The image-hash ("Duplo") catalog is also kept here because `database.go`
//! owns its lifetime: the catalog IDs seed the download-ID counter and a
//! database reset clears the catalog. Encoding is JSON rather than Go's gob.
//!
//! Configuration is read through [`crate::config::get`].

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Datelike, Local, NaiveDateTime, SecondsFormat, Timelike, Utc};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::download_manager;

/// File name of the SQLite database inside the configured database directory.
pub const SQLITE_FILE_NAME: &str = "downloads.sqlite3";
/// tiedot collection directory that holds the legacy documents.
const LEGACY_COLLECTION_DIR: &str = "Downloads";
/// Key used in the `meta` table to record that the legacy import has run.
const LEGACY_IMPORT_META_KEY: &str = "legacy_tiedot_import";
/// tiedot's per-document header: one validity byte plus a signed varint size.
const TIEDOT_DOC_HEADER: usize = 1 + 10;
/// tiedot's default maximum document size, used as its corruption guard.
const TIEDOT_DOC_MAX_ROOM: i64 = 2 * 1024 * 1024;

/// One persisted download record. Mirrors the fields of Go's `downloadItem`.
#[derive(Debug, Clone)]
pub struct DownloadItem {
    pub url: String,
    pub time: DateTime<Utc>,
    pub destination: String,
    pub filename: String,
    pub channel_id: String,
    pub user_id: String,
}

impl DownloadItem {
    /// Builds a record with the fields that callers commonly omit left empty.
    pub fn new(url: impl Into<String>, time: DateTime<Utc>, channel_id: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            time,
            destination: String::new(),
            filename: String::new(),
            channel_id: channel_id.into(),
            user_id: String::new(),
        }
    }
}

/// The open SQLite connection. `rusqlite::Connection` is `Send` but not `Sync`,
/// so all access is serialized through this mutex.
static DATABASE: LazyLock<Mutex<Option<Connection>>> = LazyLock::new(|| Mutex::new(None));

/// `channel_id + "\0" + normalized_url` for every persisted record.
static DOWNLOAD_INDEX: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Cached row count, exposed without touching SQLite (`dbCachedDownloadCount`).
static DOWNLOAD_COUNT: AtomicI64 = AtomicI64::new(0);

/// Mirrors `cachedDownloadID` from `downloads.go`. It lives here because
/// `database.go` initializes it from the row count and the Duplo catalog.
static CACHED_DOWNLOAD_ID: AtomicI64 = AtomicI64::new(0);

/// The optional perceptual-hash catalog. `None` means "not loaded because
/// Duplo is disabled". The catalog itself only stores IDs and opaque hashes;
/// hashing and matching belong to the download pipeline.
pub static DUPLO_CATALOG: LazyLock<Mutex<Option<DuploCatalog>>> =
    LazyLock::new(|| Mutex::new(None));

//#region Paths

fn config_string_path(value: &str, fallback: &str) -> PathBuf {
    if value.is_empty() {
        PathBuf::from(fallback)
    } else {
        PathBuf::from(value)
    }
}

/// Root directory that holds the SQLite file and (on upgrades) the legacy
/// tiedot collection directories. Mirrors `applyConfigurationPaths`.
pub fn database_base_dir() -> PathBuf {
    let config = crate::config::get();
    config_string_path(&config.overwrite_database_path, "database")
}

/// Directory used by [`backup_database`].
pub fn database_backups_dir() -> PathBuf {
    let config = crate::config::get();
    config_string_path(&config.overwrite_database_backups_path, "backups")
}

/// Cache directory (`pathCache`).
fn cache_dir() -> PathBuf {
    let config = crate::config::get();
    config_string_path(&config.overwrite_cache_path, "cache")
}

/// Path of the encoded Duplo catalog (`pathCacheDuplo`).
///
/// BUGFIX(review #22): Go stores the catalog as a gob stream in `.duplo`.
/// The Rust port uses a JSON format, so it uses its own file name instead
/// of silently failing to decode (and then overwriting) a Go-written
/// catalog. A user-configured path is honoured as-is.
pub fn duplo_catalog_path() -> PathBuf {
    let config = crate::config::get();
    if !config.overwrite_duplo_path.is_empty() {
        return PathBuf::from(&config.overwrite_duplo_path);
    }
    cache_dir().join(".duplo.json")
}

/// Absolute path of the SQLite file.
pub fn sqlite_database_path() -> PathBuf {
    database_base_dir().join(SQLITE_FILE_NAME)
}

//#endregion

//#region URL normalization and index

/// Normalizes a URL the way `normalizeDownloadURL` does.
///
/// Fragments are client-side only, so they are dropped. Scheme and host are
/// lowercased and default ports removed (done by the `url` crate). Discord CDN
/// attachment URLs keep only the `format` query parameter because `ex`/`is`/
/// `hm` signatures expire and would otherwise make the same attachment look
/// new on every message fetch.
pub fn normalize_download_url(input_url: &str) -> String {
    let mut parsed = match url::Url::parse(input_url) {
        Ok(parsed) => parsed,
        Err(_) => return input_url.to_string(),
    };
    parsed.set_fragment(None);

    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let is_discord_cdn = host == "cdn.discordapp.com"
        || host == "media.discordapp.net"
        || host.ends_with(".discordapp.com")
        || host.ends_with(".discordapp.net");
    if is_discord_cdn {
        let format = parsed
            .query_pairs()
            .find(|(key, _)| key == "format")
            .map(|(_, value)| value.into_owned());
        parsed.set_query(None);
        // BUGFIX(final #23): Go only rewrites the query when the format hint is
        // non-empty; an empty `?format=` used to normalize to `format=`
        // here, so the same attachment got two different index keys.
        if let Some(format) = format.filter(|value| !value.is_empty()) {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("format", &format)
                .finish();
            parsed.set_query(Some(&query));
        }
    }
    parsed.to_string()
}

/// Index key: downloads are deduplicated per channel.
pub fn download_index_key(input_url: &str, channel_id: &str) -> String {
    let mut key = String::with_capacity(channel_id.len() + 1 + input_url.len());
    key.push_str(channel_id);
    key.push('\0');
    key.push_str(&normalize_download_url(input_url));
    key
}

/// Rebuilds the in-memory duplicate index from SQLite and refreshes the cached
/// count. Returns the number of stored records.
pub fn rebuild_download_index() -> i64 {
    let guard = DATABASE.lock();
    let mut index = HashSet::new();
    let mut count: i64 = 0;
    if let Some(connection) = guard.as_ref() {
        match connection.prepare("SELECT url, channel_id FROM downloads") {
            Ok(mut statement) => {
                let rows = statement.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                });
                match rows {
                    Ok(rows) => {
                        for row in rows {
                            match row {
                                Ok((url, channel_id)) => {
                                    count += 1;
                                    if !url.is_empty() && !channel_id.is_empty() {
                                        index.insert(download_index_key(&url, &channel_id));
                                    }
                                }
                                Err(err) => {
                                    error!(
                                        "Failed to read database row while rebuilding index: {err}"
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => error!("Failed to query downloads while rebuilding index: {err}"),
                }
            }
            Err(err) => error!("Failed to prepare index rebuild query: {err}"),
        }
    }
    *DOWNLOAD_INDEX.lock() = index;
    DOWNLOAD_COUNT.store(count, Ordering::Release);
    count
}

/// O(1) duplicate check (`dbHasDownload`).
pub fn db_has_download(input_url: &str, channel_id: &str) -> bool {
    DOWNLOAD_INDEX
        .lock()
        .contains(&download_index_key(input_url, channel_id))
}

/// True when the database is open (`databaseReady`).
pub fn database_ready() -> bool {
    DATABASE.lock().is_some()
}

//#endregion

//#region Open, close, reset, backup

/// Opens (or creates) the SQLite database, imports legacy tiedot data once,
/// loads the Duplo catalog and rebuilds the duplicate index.
pub fn open_database() -> Result<()> {
    let started = Instant::now();
    info!("Opening database...\t(this can take a bit...)");
    match open_database_inner() {
        Ok(()) => Ok(()),
        Err(err) => {
            error!("Unable to open database: {err:#}");
            Err(err)
        }
    }
    .inspect(|_| {
        info!(
            "Database opened, contains {} entries...\t(took {:?})",
            db_cached_download_count(),
            started.elapsed()
        );
    })
}

fn open_database_inner() -> Result<()> {
    let path = sqlite_database_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create database directory {}", parent.display()))?;
    }
    let connection = Connection::open(&path)
        .with_context(|| format!("open download database {}", path.display()))?;
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )
        .context("configure download database")?;
    create_schema(&connection)?;
    import_legacy_once(&connection)?;

    {
        let mut guard = DATABASE.lock();
        if let Some(previous) = guard.take() {
            drop(previous);
        }
        *guard = Some(connection);
    }

    rebuild_download_index();

    if config_uses_duplo() {
        warn!("!!! Duplo is barely supported and may cause issues, use at your own risk...");
        load_duplo_catalog();
    }

    // Download attempts can consume IDs without creating database records. Use
    // the largest persisted row ID, the row count and the largest Duplo ID so a
    // visual-hash identifier is never reused after a restart.
    // BUGFIX(final #15): the Go version used only the row count and the Duplo IDs. After
    // deleting rows, SQLite's AUTOINCREMENT counter is higher than the count,
    // and seeding from the count alone would hand out IDs that were already
    // used (and are visible in sqlite_sequence). MAX(id) closes that gap.
    let highest_row_id = max_row_id();
    let highest_duplo = highest_duplo_download_id();
    set_cached_download_id(
        db_cached_download_count()
            .max(highest_row_id)
            .max(highest_duplo),
    );
    Ok(())
}

fn create_schema(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS downloads (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 url TEXT NOT NULL,
                 time TEXT NOT NULL,
                 destination TEXT NOT NULL DEFAULT '',
                 filename TEXT NOT NULL DEFAULT '',
                 channel_id TEXT NOT NULL DEFAULT '',
                 user_id TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_downloads_url ON downloads(url);
             CREATE INDEX IF NOT EXISTS idx_downloads_channel_id ON downloads(channel_id);
             CREATE INDEX IF NOT EXISTS idx_downloads_user_id ON downloads(user_id);
             CREATE INDEX IF NOT EXISTS idx_downloads_channel_url ON downloads(channel_id, url);",
        )
        .context("create download database schema")
}

fn max_row_id() -> i64 {
    let guard = DATABASE.lock();
    guard
        .as_ref()
        .and_then(|connection| {
            connection
                .query_row("SELECT COALESCE(MAX(id), 0) FROM downloads", [], |row| {
                    row.get::<_, i64>(0)
                })
                .ok()
        })
        .unwrap_or(0)
}

/// Closes the database handle (`closeDatabase`).
pub fn close_database() {
    let mut guard = DATABASE.lock();
    if let Some(connection) = guard.take() {
        drop(connection);
    }
}

/// Resolves `path` against the filesystem without creating anything.
///
/// The longest existing ancestor is canonicalized (resolving symlinks and
/// `.`/`..` in the existing part, exactly like the OS does); the missing
/// tail is then applied lexically, which is sound because components that
/// do not exist cannot be symlinks. A missing path therefore resolves
/// against its existing ancestor and stays missing.
fn resolved_path_without_creating(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .with_context(|| {
                format!(
                    "resolve relative path {} against the current directory",
                    path.display()
                )
            })?
            .join(path)
    };
    for ancestor in absolute.ancestors() {
        let Ok(canonical) = fs::canonicalize(ancestor) else {
            continue;
        };
        let Ok(remainder) = absolute.strip_prefix(ancestor) else {
            continue;
        };
        let mut resolved = canonical;
        for component in remainder.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::RootDir | Component::Prefix(_) => {}
                Component::Normal(name) => resolved.push(name),
            }
        }
        return Ok(resolved);
    }
    // Not even the root could be canonicalized; fall back to the lexical
    // absolute path so the comparison in the caller still works.
    Ok(absolute)
}

/// BUGFIX: reset recursively removes the whole database root, so a
/// configured backups directory that resolves to that root or inside it
/// would be destroyed together with the database. Refuse such a reset.
/// Resolution creates nothing, so a missing backups directory stays
/// missing whether the reset is refused or allowed to proceed.
fn validate_database_reset_backup_location(base: &Path, backups: &Path) -> Result<()> {
    let resolved_base = resolved_path_without_creating(base)?;
    let resolved_backups = resolved_path_without_creating(backups)?;
    if resolved_backups.starts_with(&resolved_base) {
        bail!(
            "refusing to reset the database: the configured backup directory {} resolves to {}, \
             which is the database directory {} or a directory inside it; reset removes the \
             database directory recursively and would destroy those backups; choose a backup \
             directory outside the database directory",
            backups.display(),
            resolved_backups.display(),
            resolved_base.display()
        );
    }
    Ok(())
}

/// Wipes all downloads and reopens an empty database (`resetDownloadDatabase`).
///
/// BUGFIX(review #11): Go refuses to reset while a history job is waiting,
/// running or abort-requested, and removes the files while holding the
/// database lock. The guard used to be left to callers (which never checked)
/// and the directory was deleted with the database closed but unlocked, so a
/// running history download could recreate files during the wipe.
// BUGFIX(final #13): Go refuses to reset the download database while a history
/// job is waiting/running/abort-requested. The Rust port checks history job
/// store status before resetting, now atomically with claiming (see below).
pub async fn reset_download_database() -> Result<()> {
    // BUGFIX: refuse before stopping any worker or touching disk when the
    // configured backups directory resolves to the database root or inside
    // it, because the recursive removal below would destroy those backups.
    // The paths are captured once here so the directory validated is the
    // directory removed, even if the configuration changes mid-reset.
    // Resolution creates nothing, so a missing (unrelated) backups path
    // stays missing and reset can still proceed.
    let base = database_base_dir();
    let backups = database_backups_dir();
    validate_database_reset_backup_location(&base, &backups)?;

    // BUGFIX: Go's `resetDownloadDatabase` (old/database.go) scans a history
    // snapshot and refuses while a job is waiting/running/abort-requested,
    // but the scan lock is released before the wipe, so the history manager
    // could claim a job queued after the scan and run it mid-reset (the
    // snapshot-based Rust check had the same window). The reset gate makes
    // the active-job check and subsequent claims atomic: the guard is held
    // until the reopen below finishes, so a newly claimed job is deferred
    // (stays `Waiting`, checkpoints untouched) instead of racing the wipe.
    // Preserved Go semantics: no active job at the gate => reset proceeds;
    // queued/terminal jobs and history checkpoints are not cleared.
    let _history_reset_guard = match crate::history::get_history_jobs_store() {
        Some(store) => Some(
            store
                .try_begin_database_reset()
                .map_err(|message| anyhow!(message))?,
        ),
        None => None,
    };

    let previous_manager = download_manager::current_download_manager();
    if let Some(manager) = previous_manager.as_ref() {
        manager.stop_and_wait().await;
    }

    // `base` is the directory validated above; do not re-read the config.
    // BUGFIX(final #2): the close + directory removal (and the catalog file
    // removal) are blocking filesystem work; run them on a blocking thread
    // instead of stalling a Tokio worker. The database lock is still held
    // across close + deletion so no insert or checkpoint can race the wipe.
    let remove_result: std::io::Result<()> = match tokio::task::spawn_blocking(move || {
        let result = {
            let mut guard = DATABASE.lock();
            if let Some(connection) = guard.take() {
                drop(connection);
            }
            match fs::remove_dir_all(&base) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        };
        // BUGFIX: only clear the Duplo catalog after the database directory
        // was actually removed. Clearing unconditionally discarded the
        // in-memory catalog (and deleted the persisted catalog file) even
        // when `remove_dir_all` failed and the database still existed.
        // This is not atomic deletion: `remove_dir_all` may partially
        // delete before failing, `clear_duplo_catalog` removes the
        // persisted catalog file separately (a failure there is only
        // logged), and a successful reopen with Duplo enabled reloads the
        // persisted catalog.
        if result.is_ok() {
            clear_duplo_catalog();
        }
        result
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(std::io::Error::other(format!(
            "database reset task failed: {err}"
        ))),
    };

    // Even after a failed deletion, try reopening the existing path so the
    // runtime is not left with a closed database.
    let reopen_error = match tokio::task::spawn_blocking(open_database).await {
        Ok(result) => result.err(),
        Err(err) => Some(anyhow!("database reopen task failed: {err}")),
    };
    if !database_ready() {
        return Err(match remove_result {
            Err(remove_error) => {
                anyhow!("delete database: {remove_error} (database reopen also failed)")
            }
            Ok(()) => reopen_error.unwrap_or_else(|| anyhow!("database reopen failed")),
        });
    }
    if previous_manager.is_some() {
        let config = crate::config::get();
        let workers = config.download_workers.max(1) as i64;
        let queue_size = config.download_queue_size as i64;
        if let Err(err) = download_manager::start_download_manager(
            workers.max(1) as usize,
            queue_size.max(workers) as usize,
        ) {
            error!("Unable to restart download manager after database reset: {err:#}");
        }
    }
    remove_result.map_err(|err| anyhow!("delete database: {err}"))
}

/// Writes a timestamped ZIP of the database directory to the backup folder.
///
/// Entries are stored uncompressed (method 0), which keeps the archive format
/// dependency-free while remaining readable by every ZIP implementation.
pub fn backup_database() -> Result<()> {
    let base = database_base_dir();
    if !base.is_dir() {
        bail!("database directory {} does not exist", base.display());
    }
    let backups = database_backups_dir();
    fs::create_dir_all(&backups)
        .with_context(|| format!("create backup directory {}", backups.display()))?;
    // BUGFIX: a backups directory nested inside the database directory was
    // walked like any other subdirectory, so each new ZIP embedded every
    // previous ZIP and backups grew recursively. Exclude that subtree
    // (compared canonically, so `..`/symlink aliases cannot bypass it); an
    // identical directory is rejected outright instead of being walked.
    let excluded_backups_dir = backup_output_exclusion(&base, &backups)?;

    // BUGFIX(final #14): hold the database lock for the whole checkpoint,
    // file walk *and* ZIP write. Previously the lock was dropped before the
    // archive was written, so a concurrent insert could grow/rewrite the WAL
    // while it was being read, producing a torn backup.
    let stamp = Utc::now().format("%Y-%m-%d_%H-%M-%S%.9f");
    let target = backups.join(format!("{stamp}.zip"));
    {
        let guard = DATABASE.lock();
        if let Some(connection) = guard.as_ref() {
            let _ = connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        let mut files = Vec::new();
        collect_files(&base, &base, &mut files, excluded_backups_dir.as_deref())?;

        let mut temporary = tempfile::NamedTempFile::new_in(&backups)
            .with_context(|| format!("create backup file in {}", backups.display()))?;
        write_zip(temporary.as_file_mut(), &files)?;
        temporary
            .as_file()
            .sync_all()
            .context("flush database backup")?;
        promote_backup_file(temporary, &target)?;
    }
    info!("Database backup written to {}", target.display());
    Ok(())
}

/// Promotes a finished backup temp file to its timestamped archive name.
///
/// BUGFIX: `persist` replaces the target, so two backups whose timestamps
/// collide would silently overwrite the earlier archive. `persist_noclobber`
/// fails instead, leaving any existing archive untouched.
fn promote_backup_file(temporary: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    temporary.persist_noclobber(target).map_err(|err| {
        anyhow!(
            "promote database backup {}: {}",
            target.display(),
            err.error
        )
    })?;
    Ok(())
}

/// Runs [`backup_database`] on a blocking thread.
///
/// BUGFIX(final #2): the checkpoint, directory walk and ZIP write are blocking
/// filesystem work. Keeping them in one blocking task preserves the "lock held
/// for the whole backup" atomicity invariant without stalling a Tokio worker.
pub async fn backup_database_async() -> Result<()> {
    tokio::task::spawn_blocking(backup_database)
        .await
        .map_err(|err| anyhow!("database backup task failed: {err}"))?
}

/// Resolves the backups directory against the database directory.
///
/// Returns the canonical backups directory when it is a proper descendant of
/// the canonical database directory, so the backup walk can prune it.
/// Returns `None` when the backups directory is outside the database
/// directory (the walk of the database directory cannot reach it).
///
/// BUGFIX: identical directories are rejected with a clear error. There is
/// no existing tested contract for that configuration (the Go walk in
/// `old/database.go` recursed the same way), and excluding everything would
/// silently produce an empty backup.
fn backup_output_exclusion(base: &Path, backups: &Path) -> Result<Option<PathBuf>> {
    let canonical_base = fs::canonicalize(base)
        .with_context(|| format!("resolve database directory {}", base.display()))?;
    let canonical_backups = fs::canonicalize(backups)
        .with_context(|| format!("resolve database backup directory {}", backups.display()))?;
    if canonical_base == canonical_backups {
        bail!(
            "database backup directory {} must not be the same as the database directory {}: \
             choose a different backup directory",
            backups.display(),
            base.display()
        );
    }
    if canonical_backups.starts_with(&canonical_base) {
        Ok(Some(canonical_backups))
    } else {
        Ok(None)
    }
}

/// True when `path` is the canonical excluded directory or inside it.
///
/// `excluded_dir` is canonical (see [`backup_output_exclusion`]); each
/// candidate is canonicalized too, so aliases through `.`/`..`/symlinks
/// cannot smuggle the backups subtree into the walk. If canonicalization
/// fails (the entry vanished mid-walk) fall back to the lexical comparison.
fn path_is_within_directory(path: &Path, excluded_dir: Option<&Path>) -> bool {
    let Some(excluded_dir) = excluded_dir else {
        return false;
    };
    match fs::canonicalize(path) {
        Ok(canonical) => canonical.starts_with(excluded_dir),
        Err(_) => path.starts_with(excluded_dir),
    }
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
    excluded_dir: Option<&Path>,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read directory {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            // Prune the configured backups subtree (BUGFIX above): previous
            // backup ZIPs inside the database directory must never be
            // embedded into the next backup.
            if path_is_within_directory(&path, excluded_dir) {
                continue;
            }
            collect_files(root, &path, out, excluded_dir)?;
        } else if file_type.is_file() {
            if path_is_within_directory(&path, excluded_dir) {
                continue;
            }
            let name = path.file_name().map(|name| name.to_string_lossy());
            // SQLite's shared-memory index is not part of the database and must
            // not be restored from a backup. A write-ahead log is only included
            // if the checkpoint before the walk could not empty it.
            if name.as_deref().is_some_and(|name| name.ends_with("-shm")) {
                continue;
            }
            if name.as_deref().is_some_and(|name| name.ends_with("-wal"))
                && entry.metadata()?.len() == 0
            {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("relative path for {}", path.display()))?;
            out.push((relative.to_string_lossy().replace('\\', "/"), path));
        }
    }
    Ok(())
}

//#endregion

//#region Legacy tiedot import

/// Imports the tiedot `Downloads` collection once, then records a marker.
fn import_legacy_once(connection: &Connection) -> Result<()> {
    let already_done: Option<String> = connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![LEGACY_IMPORT_META_KEY],
            |row| row.get(0),
        )
        .optional()
        .context("read legacy import marker")?;
    if already_done.is_some() {
        return Ok(());
    }

    let existing: i64 = connection
        .query_row("SELECT COUNT(*) FROM downloads", [], |row| row.get(0))
        .context("count existing download rows")?;
    let legacy_dir = database_base_dir().join(LEGACY_COLLECTION_DIR);
    if existing == 0 && legacy_dir.is_dir() {
        info!(
            "Importing legacy tiedot downloads from {}...",
            legacy_dir.display()
        );
        // The completion marker is written inside the import transaction
        // (see `import_legacy_partitions`), so a failed import neither
        // commits partial rows nor records completion; the next open
        // retries it. Only the no-import path below writes it separately,
        // where the single statement is atomic on its own.
        let imported = import_legacy_collection(connection, &legacy_dir)
            .with_context(|| format!("import legacy tiedot collection {}", legacy_dir.display()))?;
        if imported > 0 {
            info!("Imported {imported} legacy download record(s)");
        }
        return Ok(());
    }

    write_legacy_import_marker(connection)?;
    Ok(())
}

fn write_legacy_import_marker(connection: &Connection) -> Result<()> {
    connection
        .execute(
            "INSERT INTO meta (key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![LEGACY_IMPORT_META_KEY],
        )
        .context("write legacy import marker")?;
    Ok(())
}

fn import_legacy_collection(connection: &Connection, directory: &Path) -> Result<usize> {
    let mut partitions: Vec<(u64, PathBuf)> = Vec::new();
    for entry in fs::read_dir(directory)
        .with_context(|| format!("read legacy collection {}", directory.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name.strip_prefix("dat_") else {
            continue;
        };
        let Ok(index) = suffix.parse::<u64>() else {
            continue;
        };
        partitions.push((index, entry.path()));
    }
    partitions.sort_by_key(|(index, _)| *index);
    let paths: Vec<PathBuf> = partitions.into_iter().map(|(_, path)| path).collect();
    import_legacy_partitions(connection, &paths, |path| {
        fs::read(path).with_context(|| format!("read legacy partition {}", path.display()))
    })
}

/// Imports every partition plus the completion marker in one transaction.
///
/// BUGFIX: partition read errors and SQL insert errors used to be logged
/// and skipped, so a partial import committed and the marker (written in a
/// separate statement afterwards) suppressed any retry. Both are now
/// genuine failures: the transaction is dropped without committing
/// (rolling back every row inserted so far) and no marker is written, so
/// the next open re-attempts the whole import. Invalid/deleted tiedot
/// records are *not* failures and keep being skipped by the scanner,
/// `parse_legacy_document`, and the empty-URL check below.
fn import_legacy_partitions<F>(
    connection: &Connection,
    partitions: &[PathBuf],
    read_partition: F,
) -> Result<usize>
where
    F: Fn(&Path) -> Result<Vec<u8>>,
{
    let transaction = connection
        .unchecked_transaction()
        .context("start legacy import transaction")?;
    let mut imported = 0usize;
    let mut failure: Option<anyhow::Error> = None;
    {
        let mut statement = transaction
            .prepare(
                "INSERT INTO downloads (url, time, destination, filename, channel_id, user_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .context("prepare legacy import insert")?;
        for path in partitions {
            if failure.is_some() {
                break;
            }
            let bytes = match read_partition(path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };
            for_each_tiedot_document(&bytes, |document| {
                if failure.is_some() {
                    return;
                }
                let Some(fields) = parse_legacy_document(document) else {
                    return;
                };
                if fields.url.is_empty() {
                    return;
                }
                // Records written by this application were already normalized;
                // normalizing again keeps lookups working for older rows that
                // still carry expiring Discord CDN signatures.
                let url = normalize_download_url(&fields.url);
                if let Err(err) = statement.execute(params![
                    url,
                    fields.time,
                    fields.destination,
                    fields.filename,
                    fields.channel_id,
                    fields.user_id,
                ]) {
                    failure =
                        Some(anyhow::Error::new(err).context("insert legacy download record"));
                    return;
                }
                imported += 1;
            });
        }
    }
    if let Some(err) = failure {
        // Roll back every row inserted so far and write no marker.
        drop(transaction);
        return Err(err);
    }
    write_legacy_import_marker(&transaction)?;
    transaction.commit().context("commit legacy import")?;
    Ok(imported)
}

struct LegacyDocument {
    url: String,
    time: String,
    destination: String,
    filename: String,
    channel_id: String,
    user_id: String,
}

fn parse_legacy_document(document: &[u8]) -> Option<LegacyDocument> {
    // Documents were stored as JSON padded with spaces up to the reserved room.
    let parsed: serde_json::Value = serde_json::from_slice(document).ok()?;
    let object = parsed.as_object()?;
    let field = |name: &str| -> String {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Some(LegacyDocument {
        url: field("URL"),
        time: field("Time"),
        destination: field("Destination"),
        filename: field("Filename"),
        channel_id: field("ChannelID"),
        user_id: field("UserID"),
    })
}

/// Walks a tiedot collection partition file.
///
/// Each record is `[validity: u8][room: signed varint][document: room bytes]`
/// where the document is JSON followed by space padding. Deleted records keep
/// their header but have a zero validity byte. The scan mirrors tiedot's
/// `ForEachDoc`: invalid headers advance a single byte.
fn for_each_tiedot_document(bytes: &[u8], mut visit: impl FnMut(&[u8])) {
    let mut position = 0usize;
    while position + TIEDOT_DOC_HEADER <= bytes.len() {
        let probe_end = (position + 1024).min(bytes.len());
        if bytes[position..probe_end].iter().all(|&byte| byte == 0) {
            // Pre-allocated but unused tail of the partition file.
            break;
        }
        let validity = bytes[position];
        let Some((room, _varint_len)) = decode_signed_varint(&bytes[position + 1..]) else {
            position += 1;
            continue;
        };
        if room < 0 || room > TIEDOT_DOC_MAX_ROOM {
            position += 1;
            continue;
        }
        let document_start = position + TIEDOT_DOC_HEADER;
        let Some(document_end) = document_start.checked_add(room as usize) else {
            position += 1;
            continue;
        };
        if document_end > bytes.len() {
            // Corrupt/truncated record: mirror tiedot and advance one byte so a
            // later valid record in the same file is still reachable.
            position += 1;
            continue;
        }
        match validity {
            1 => visit(&bytes[document_start..document_end]),
            0 => {}
            _ => {
                // Corrupt validity byte: mirror tiedot and advance one byte so
                // a later valid record in the same partition stays reachable.
                position += 1;
                continue;
            }
        }
        position = document_end;
    }
}

/// Decodes Go's `binary.Varint` (zig-zag encoded unsigned varint).
fn decode_signed_varint(bytes: &[u8]) -> Option<(i64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    for (index, &byte) in bytes.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            let magnitude = (value >> 1) as i64;
            let decoded = if value & 1 == 0 {
                magnitude
            } else {
                !magnitude
            };
            return Some((decoded, index + 1));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

//#endregion

//#region Records

/// Inserts a record and updates the in-memory index. Returns the new row ID.
pub fn db_insert_download(download: &DownloadItem) -> Result<i64> {
    let normalized = normalize_download_url(&download.url);
    let time = download.time.to_rfc3339_opts(SecondsFormat::Nanos, true);
    let guard = DATABASE.lock();
    let connection = guard
        .as_ref()
        .ok_or_else(|| anyhow!("downloads database is not open"))?;
    connection
        .execute(
            "INSERT INTO downloads (url, time, destination, filename, channel_id, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                normalized,
                time,
                download.destination,
                download.filename,
                download.channel_id,
                download.user_id,
            ],
        )
        .context("insert download record")?;
    let id = connection.last_insert_rowid();
    // BUGFIX: Go's dbInsertDownload indexed every record while
    // rebuildDownloadIndex skipped records without a URL or channel ID, so a
    // restart could change the dedupe result for empty-channel records. Only
    // index what a rebuild would index, keeping the two paths identical.
    if !normalized.is_empty() && !download.channel_id.is_empty() {
        DOWNLOAD_INDEX
            .lock()
            .insert(download_index_key(&normalized, &download.channel_id));
    }
    DOWNLOAD_COUNT.fetch_add(1, Ordering::AcqRel);
    Ok(id)
}

fn row_to_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadItem> {
    let time: String = row.get("time")?;
    Ok(DownloadItem {
        url: row.get("url")?,
        time: parse_record_time(&time),
        destination: row.get("destination")?,
        filename: row.get("filename")?,
        channel_id: row.get("channel_id")?,
        user_id: row.get("user_id")?,
    })
}

/// Looks a record up by row ID (`dbFindDownloadByID`).
pub fn db_find_download_by_id(id: i64) -> Option<DownloadItem> {
    let guard = DATABASE.lock();
    let connection = guard.as_ref()?;
    connection
        .query_row(
            "SELECT id, url, time, destination, filename, channel_id, user_id
             FROM downloads WHERE id = ?1",
            params![id],
            row_to_download,
        )
        .optional()
        .unwrap_or_else(|err| {
            error!("Failed to read database:\t{err}");
            None
        })
}

/// Looks up every record whose normalized URL matches (`dbFindDownloadByURL`).
pub fn db_find_download_by_url(input_url: &str) -> Vec<DownloadItem> {
    let normalized = normalize_download_url(input_url);
    let guard = DATABASE.lock();
    let Some(connection) = guard.as_ref() else {
        return Vec::new();
    };
    let result = connection
        .prepare(
            "SELECT id, url, time, destination, filename, channel_id, user_id
             FROM downloads WHERE url = ?1 ORDER BY id",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![normalized], row_to_download)?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
    match result {
        Ok(items) => items,
        Err(err) => {
            error!("Failed to query database:\t{err}");
            Vec::new()
        }
    }
}

/// Deletes every record of a channel (`dbDeleteByChannelID`).
pub fn db_delete_by_channel_id(channel_id: &str) {
    let mut index_changed_duplo = false;
    {
        let guard = DATABASE.lock();
        let Some(connection) = guard.as_ref() else {
            return;
        };
        match connection.execute(
            "DELETE FROM downloads WHERE channel_id = ?1",
            params![channel_id],
        ) {
            Ok(deleted) => index_changed_duplo = deleted > 0,
            Err(err) => {
                error!("Failed to delete database entries for channel {channel_id}:\t{err}")
            }
        }
    }
    if index_changed_duplo {
        // Duplo IDs are not tied to database document IDs, so selectively
        // removing only this channel is not reliable. Clearing the catalog is
        // safer than retaining hashes for records the user explicitly deleted.
        clear_duplo_catalog();
    }
    // Rebuild from the database so failed/partial deletes cannot desynchronise
    // the in-memory URL index or cached count.
    rebuild_download_index();
}

/// Total number of records (`dbDownloadCount`).
pub fn db_download_count() -> i64 {
    let guard = DATABASE.lock();
    guard
        .as_ref()
        .and_then(|connection| {
            connection
                .query_row("SELECT COUNT(*) FROM downloads", [], |row| row.get(0))
                .ok()
        })
        .unwrap_or(0)
}

/// Number of records for one channel (`dbDownloadCountByChannel`).
pub fn db_download_count_by_channel(channel_id: &str) -> i64 {
    let guard = DATABASE.lock();
    guard
        .as_ref()
        .and_then(|connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM downloads WHERE channel_id = ?1",
                    params![channel_id],
                    |row| row.get(0),
                )
                .ok()
        })
        .unwrap_or(0)
}

/// Cached count used by the status/GUI paths (`dbCachedDownloadCount`).
pub fn db_cached_download_count() -> i64 {
    DOWNLOAD_COUNT.load(Ordering::Acquire)
}

/// Current download-ID counter. Corresponds to `cachedDownloadID` in
/// `downloads.go`; the counter is initialized by [`open_database`] where the
/// database and Duplo IDs are known.
pub fn cached_download_id() -> i64 {
    CACHED_DOWNLOAD_ID.load(Ordering::Acquire)
}

/// Reserves the next download ID (`nextCachedDownloadID`).
pub fn next_cached_download_id() -> i64 {
    CACHED_DOWNLOAD_ID.fetch_add(1, Ordering::AcqRel) + 1
}

/// Seeds the download-ID counter (`setCachedDownloadID`).
pub fn set_cached_download_id(value: i64) {
    CACHED_DOWNLOAD_ID.store(value, Ordering::Release);
}

fn parse_record_time(value: &str) -> DateTime<Utc> {
    // Older records may include a process-local monotonic clock suffix.
    let wall = value.split(" m=").next().unwrap_or(value).trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(wall) {
        return parsed.with_timezone(&Utc);
    }
    if let Ok(parsed) = DateTime::parse_from_str(wall, "%Y-%m-%d %H:%M:%S%.f %z") {
        return parsed.with_timezone(&Utc);
    }
    // Go's time.Time.String() renders "2006-01-02 15:04:05.999999999 -0700 MST".
    if let Some((rest, _zone_name)) = wall.rsplit_once(' ') {
        if let Ok(parsed) = DateTime::parse_from_str(rest, "%Y-%m-%d %H:%M:%S%.f %z") {
            return parsed.with_timezone(&Utc);
        }
        if let Ok(naive) = NaiveDateTime::parse_from_str(rest, "%Y-%m-%d %H:%M:%S%.f") {
            return naive.and_utc();
        }
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(wall, "%Y-%m-%d %H:%M:%S%.f") {
        return naive.and_utc();
    }
    warn!("Unable to parse stored download timestamp {value:?}");
    // Go leaves time.Time at its zero value (year 1), not the Unix epoch.
    chrono::NaiveDate::from_ymd_opt(1, 1, 1)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc())
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

//#endregion

//#region Duplo catalog

/// ID → perceptual hash. The hash payload is opaque to the database layer.
#[derive(Debug, Default, Clone)]
pub struct DuploCatalog {
    entries: BTreeMap<i64, Vec<u8>>,
}

impl DuploCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn add(&mut self, id: i64, hash: Vec<u8>) {
        self.entries.insert(id, hash);
    }

    pub fn delete(&mut self, id: i64) {
        self.entries.remove(&id);
    }

    pub fn get(&self, id: i64) -> Option<&[u8]> {
        self.entries.get(&id).map(Vec::as_slice)
    }

    pub fn ids(&self) -> Vec<i64> {
        self.entries.keys().copied().collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (i64, &[u8])> {
        self.entries.iter().map(|(id, hash)| (*id, hash.as_slice()))
    }
}

#[derive(Serialize, Deserialize, Default)]
struct DuploStore {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: Vec<DuploStoreEntry>,
}

#[derive(Serialize, Deserialize)]
struct DuploStoreEntry {
    id: i64,
    hash: String,
}

/// Runs a closure with the catalog slot, creating the catalog lazily.
pub fn with_duplo_catalog<R>(apply: impl FnOnce(&mut Option<DuploCatalog>) -> R) -> R {
    let mut guard = DUPLO_CATALOG.lock();
    apply(&mut guard)
}

/// Empties the catalog and deletes the encoded file (`clearDuploCatalog`).
pub fn clear_duplo_catalog() {
    *DUPLO_CATALOG.lock() = Some(DuploCatalog::new());
    let path = duplo_catalog_path();
    if let Err(err) = fs::remove_file(&path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            error!("Unable to remove stale catalog: {err}");
        }
    }
}

/// Largest ID currently stored in the catalog (`highestDuploDownloadID`).
pub fn highest_duplo_download_id() -> i64 {
    DUPLO_CATALOG
        .lock()
        .as_ref()
        .and_then(|catalog| catalog.entries.keys().next_back().copied())
        .unwrap_or(0)
}

/// Persists the catalog as JSON (`saveDuploCatalog`).
pub fn save_duplo_catalog() -> Result<()> {
    // BUGFIX(review3 #20): Go holds `duploMu` through encode + atomic write;
    // releasing it after the snapshot let a concurrent clear/delete/save
    // resurrect stale entries or let an older save win.
    let guard = DUPLO_CATALOG.lock();
    let Some(catalog) = guard.as_ref() else {
        return Ok(());
    };
    let store = DuploStore {
        version: 1,
        entries: catalog
            .entries
            .iter()
            .map(|(id, hash)| DuploStoreEntry {
                id: *id,
                hash: BASE64.encode(hash),
            })
            .collect(),
    };
    let data = serde_json::to_vec(&store).context("encode duplo catalog")?;
    let path = duplo_catalog_path();
    write_file_atomic(&path, &data).context("write duplo catalog")
}

fn load_duplo_catalog() {
    let path = duplo_catalog_path();
    let mut catalog = DuploCatalog::new();
    if !path.exists() {
        // BUGFIX(final #12): a Go-written gob catalog cannot be decoded by
        // the JSON format, so never pretend it was empty silently.
        let legacy = path.with_file_name(".duplo");
        if legacy.exists() {
            warn!(
                "Found legacy Go duplo catalog {:?}; its gob format cannot be imported, starting a new JSON catalog (the old file is left untouched)",
                legacy
            );
        }
        *DUPLO_CATALOG.lock() = Some(catalog);
        return;
    }
    let started = Instant::now();
    info!("Opening duplo image catalog...");
    match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<DuploStore>(&bytes) {
            Ok(store) => {
                for entry in store.entries {
                    match BASE64.decode(entry.hash.as_bytes()) {
                        Ok(hash) => catalog.add(entry.id, hash),
                        Err(err) => error!("Skipping malformed duplo catalog entry: {err}"),
                    }
                }
            }
            Err(err) => {
                // Keep the unreadable data instead of silently starting empty
                // and overwriting it on the next save.
                let backup = path.with_extension(format!(
                    "unreadable-{}",
                    chrono::Utc::now().format("%Y%m%d%H%M%S")
                ));
                match fs::rename(&path, &backup) {
                    Ok(()) => error!(
                        "Error decoding duplo catalog:\t{err} (moved to {:?}; a new catalog will be created)",
                        backup
                    ),
                    Err(rename_err) => error!(
                        "Error decoding duplo catalog:\t{err} (could not move it aside: {rename_err})"
                    ),
                }
            }
        },
        Err(err) => error!("Error opening duplo catalog:\t{err}"),
    }
    info!(
        "Duplo catalog opened ({})\t(took {:?})",
        catalog.len(),
        started.elapsed()
    );
    *DUPLO_CATALOG.lock() = Some(catalog);
}

fn write_file_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("path {} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create directory {}", parent.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create temporary file in {}", parent.display()))?;
    temporary.write_all(data).context("write temporary file")?;
    temporary
        .as_file()
        .sync_all()
        .context("flush temporary file")?;
    temporary
        .persist(path)
        .map_err(|err| anyhow!("replace {}: {}", path.display(), err.error))?;
    Ok(())
}

//#endregion

//#region Config helpers

/// Mirrors `configUsesDuplo`: the global switch or any per-source override.
fn config_uses_duplo() -> bool {
    let config = crate::config::get();
    if config.duplo {
        return true;
    }
    let sources = config
        .users
        .iter()
        .chain(config.servers.iter())
        .chain(config.categories.iter())
        .chain(config.channels.iter());
    if sources
        .into_iter()
        .any(|source| source.duplo.unwrap_or(false))
    {
        return true;
    }
    config
        .all
        .as_ref()
        .map(|source| source.duplo.unwrap_or(false))
        .unwrap_or(false)
}

//#endregion

//#region ZIP writer

/// Converts a ZIP32 `u32` field (a file size or an archive offset).
///
/// BUGFIX: in classic ZIP, `0xFFFF_FFFF` in a size or offset field is the
/// ZIP64 sentinel meaning "real value is in the ZIP64 extra field", not a
/// literal `u32::MAX`. This writer never emits ZIP64 extra fields, so a
/// value at or above the sentinel must be rejected rather than written
/// literally (at the sentinel) or truncated with `as u32` (above it). The
/// caller writes to the still-unpublished temporary backup file, so
/// returning an error here prevents a corrupt archive from being promoted.
fn zip32_u32(value: u64, field: &str) -> Result<u32> {
    if value >= u64::from(u32::MAX) {
        bail!("{field} ({value}) requires ZIP64: exceeds the ZIP32 limit");
    }
    u32::try_from(value).context("ZIP32 value out of range")
}

/// Converts the backup entry count for the EOCD record.
///
/// BUGFIX: `0xFFFF` in the EOCD entry-count fields is likewise the ZIP64
/// sentinel, so `u16::MAX` entries already require ZIP64 (which this writer
/// does not emit) even though the count fits in a `u16`.
fn zip32_entry_count(count: usize) -> Result<u16> {
    if count >= usize::from(u16::MAX) {
        bail!("entry count ({count}) requires ZIP64: exceeds the ZIP32 limit");
    }
    u16::try_from(count).context("ZIP32 entry count out of range")
}

/// Validates an entry-name length. Unlike sizes, offsets and the entry
/// count, `u16::MAX` is a literal encodable name length (there is no ZIP64
/// sentinel for it), so only longer names are rejected.
fn zip_name_len(len: usize, path: &Path) -> Result<u16> {
    if len > usize::from(u16::MAX) {
        bail!("cannot back up {}: path is too long", path.display());
    }
    u16::try_from(len).context("ZIP entry name length out of range")
}

fn write_zip<W: Write + Seek>(file: &mut W, files: &[(String, PathBuf)]) -> Result<()> {
    // Reject a ZIP64-requiring entry count before writing anything.
    let entry_count = zip32_entry_count(files.len())?;
    let mut writer = BufWriter::new(file);
    // (name, name length, CRC, size, local-header offset, DOS time, DOS date)
    let mut central: Vec<(String, u16, u32, u32, u32, u16, u16)> = Vec::new();
    let mut buffer = [0; 64 * 1024];

    for (name, path) in files {
        let name_bytes = name.as_bytes();
        let name_len = zip_name_len(name_bytes.len(), path)?;
        let mut source =
            fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let metadata = source
            .metadata()
            .with_context(|| format!("read metadata for {}", path.display()))?;
        let size_field = format!("file size for {}", path.display());
        zip32_u32(metadata.len(), &size_field)?;
        let (dos_time, dos_date) = dos_timestamp(metadata.modified().ok());
        let offset = writer.stream_position().context("measure backup offset")?;
        let offset = zip32_u32(
            offset,
            &format!("local header offset for {}", path.display()),
        )?;

        write_u32(&mut writer, 0x0403_4b50)?;
        write_u16(&mut writer, 20)?;
        write_u16(&mut writer, 0x0800)?;
        write_u16(&mut writer, 0)?;
        write_u16(&mut writer, dos_time)?;
        write_u16(&mut writer, dos_date)?;
        let header_fields = writer.stream_position().context("measure ZIP CRC offset")?;
        write_u32(&mut writer, 0)?;
        write_u32(&mut writer, 0)?;
        write_u32(&mut writer, 0)?;
        write_u16(&mut writer, name_len)?;
        write_u16(&mut writer, 0)?;
        writer.write_all(name_bytes)?;
        // BUGFIX: reading the whole entry at once could exhaust RAM on a
        // large database. Patch the local header from the bytes written.
        let mut size = 0u32;
        let mut crc = u32::MAX;
        loop {
            let length = source
                .read(&mut buffer)
                .with_context(|| format!("read {}", path.display()))?;
            if length == 0 {
                break;
            }
            size = zip32_u32(u64::from(size) + length as u64, &size_field)?;
            let chunk = &buffer[..length];
            crc = update_crc32(crc, chunk);
            writer.write_all(chunk)?;
        }
        let crc = !crc;
        let end = writer.stream_position().context("measure ZIP entry end")?;
        writer.seek(SeekFrom::Start(header_fields))?;
        write_u32(&mut writer, crc)?;
        write_u32(&mut writer, size)?;
        write_u32(&mut writer, size)?;
        writer.seek(SeekFrom::Start(end))?;

        central.push((
            name.clone(),
            name_len,
            crc,
            size,
            offset,
            dos_time,
            dos_date,
        ));
    }

    let central_offset = writer
        .stream_position()
        .context("measure central directory")?;
    // Validate before writing the central directory or the EOCD: a central
    // directory starting at or past the sentinel cannot be represented in
    // ZIP32, and truncating it would silently corrupt the archive.
    let central_offset = zip32_u32(central_offset, "central directory offset")?;
    for (name, name_len, crc, size, offset, dos_time, dos_date) in &central {
        let name_bytes = name.as_bytes();
        write_u32(&mut writer, 0x0201_4b50)?;
        write_u16(&mut writer, 20)?;
        write_u16(&mut writer, 20)?;
        write_u16(&mut writer, 0x0800)?;
        write_u16(&mut writer, 0)?;
        write_u16(&mut writer, *dos_time)?;
        write_u16(&mut writer, *dos_date)?;
        write_u32(&mut writer, *crc)?;
        write_u32(&mut writer, *size)?;
        write_u32(&mut writer, *size)?;
        write_u16(&mut writer, *name_len)?;
        write_u16(&mut writer, 0)?;
        write_u16(&mut writer, 0)?;
        write_u16(&mut writer, 0)?;
        write_u16(&mut writer, 0)?;
        write_u32(&mut writer, 0)?;
        write_u32(&mut writer, *offset)?;
        writer.write_all(name_bytes)?;
    }
    let central_end = writer
        .stream_position()
        .context("measure central directory end")?;
    let central_size = central_end
        .checked_sub(u64::from(central_offset))
        .ok_or_else(|| anyhow!("central directory end measured before its start"))?;
    let central_size = zip32_u32(central_size, "central directory size")?;

    write_u32(&mut writer, 0x0605_4b50)?;
    write_u16(&mut writer, 0)?;
    write_u16(&mut writer, 0)?;
    write_u16(&mut writer, entry_count)?;
    write_u16(&mut writer, entry_count)?;
    write_u32(&mut writer, central_size)?;
    write_u32(&mut writer, central_offset)?;
    write_u16(&mut writer, 0)?;
    writer.flush().context("flush database backup")?;
    Ok(())
}

fn write_u16(writer: &mut impl Write, value: u16) -> std::io::Result<()> {
    writer.write_all(&value.to_le_bytes())
}

fn write_u32(writer: &mut impl Write, value: u32) -> std::io::Result<()> {
    writer.write_all(&value.to_le_bytes())
}

fn dos_timestamp(modified: Option<SystemTime>) -> (u16, u16) {
    let moment = modified
        .map(DateTime::<Local>::from)
        .unwrap_or_else(Local::now);
    let year = moment.year().clamp(1980, 2107);
    let date = (((year - 1980) as u16) << 9) | ((moment.month() as u16) << 5) | moment.day() as u16;
    let time = ((moment.hour() as u16) << 11)
        | ((moment.minute() as u16) << 5)
        | ((moment.second() as u16) / 2);
    (time, date)
}

fn update_crc32(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc
}

//#endregion

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_signature_is_ignored_but_format_is_kept() {
        let first = normalize_download_url(
            "https://cdn.discordapp.com/attachments/1/2/file.png?ex=a&is=b&hm=c&format=webp",
        );
        let second = normalize_download_url(
            "https://cdn.discordapp.com/attachments/1/2/file.png?ex=d&is=e&hm=f&format=webp",
        );
        assert_eq!(first, second);
        assert!(first.contains("format=webp"));
        assert!(!first.contains("ex="));
        // An empty format hint is dropped entirely, like Go.
        assert_eq!(
            normalize_download_url(
                "https://cdn.discordapp.com/attachments/1/2/file.png?ex=a&format="
            ),
            "https://cdn.discordapp.com/attachments/1/2/file.png"
        );
    }

    #[test]
    fn fragments_and_default_ports_are_dropped() {
        assert_eq!(
            normalize_download_url("HTTPS://Example.COM:443/a.png#fragment"),
            "https://example.com/a.png"
        );
    }

    #[test]
    fn normalize_url_ignores_fragments_and_canonicalizes_authority() {
        // Ported from common_str_test.go (TestNormalizeDownloadURL*).
        assert_eq!(
            normalize_download_url("https://example.test/files/image.png?size=large#preview"),
            "https://example.test/files/image.png?size=large"
        );
        assert_eq!(
            normalize_download_url("HTTPS://EXAMPLE.TEST:443/files/Image.PNG"),
            "https://example.test/files/Image.PNG"
        );
        assert_eq!(
            normalize_download_url("http://EXAMPLE.TEST:80/file.png"),
            "http://example.test/file.png"
        );
        assert_eq!(
            normalize_download_url("http://EXAMPLE.TEST:8080/file.png"),
            "http://example.test:8080/file.png"
        );
    }

    #[test]
    fn closed_database_helpers_fail_gracefully() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = DATABASE.lock().take();

        assert!(
            db_insert_download(&DownloadItem::new(
                "https://example.com/file",
                Utc::now(),
                "c"
            ))
            .is_err()
        );
        assert!(db_find_download_by_id(1).is_none());
        assert!(db_find_download_by_url("https://example.com/file").is_empty());
        assert_eq!(db_download_count(), 0);
        assert_eq!(db_download_count_by_channel("channel"), 0);
        db_delete_by_channel_id("channel");

        *DATABASE.lock() = previous;
    }

    #[test]
    fn download_index_normalizes_signed_discord_url() {
        // Ported from download_manager_test.go:
        // TestDownloadIndexNormalizesSignedDiscordURL.
        let _guard = crate::common::test_support::lock_global_state();
        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        *DATABASE.lock() = Some(connection);
        rebuild_download_index();

        db_insert_download(&DownloadItem::new(
            "https://cdn.discordapp.com/attachments/1/2/file.png?ex=aaa&is=bbb&hm=ccc",
            Utc::now(),
            "channel",
        ))
        .expect("insert signed URL");

        let refreshed = "https://cdn.discordapp.com/attachments/1/2/file.png?ex=ddd&is=eee&hm=fff";
        assert!(
            db_has_download(refreshed, "channel"),
            "refreshed Discord attachment signature should hit the download index"
        );
        assert!(
            !db_has_download(refreshed, "other-channel"),
            "download index must remain scoped to the channel"
        );

        *DATABASE.lock() = None;
        rebuild_download_index();
    }

    #[test]
    fn write_file_atomic_writes_complete_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("nested").join("file.bin");
        write_file_atomic(&path, b"complete").expect("atomic write");
        assert_eq!(std::fs::read(&path).expect("read back"), b"complete");
    }

    #[test]
    fn tiedot_varint_matches_go_encoding() {
        // Zig-zag encoded values used by tiedot's binary.PutVarint.
        assert_eq!(decode_signed_varint(&[0]), Some((0, 1)));
        assert_eq!(decode_signed_varint(&[2]), Some((1, 1)));
        assert_eq!(decode_signed_varint(&[1]), Some((-1, 1)));
        assert_eq!(decode_signed_varint(&[0x80, 0x02]), Some((128, 2)));
    }

    #[test]
    fn legacy_documents_are_padded_with_spaces() {
        let document = br#"{"URL":"https://example.com/a","ChannelID":"c"}"#;
        let partition = tiedot_record(document, false, true);

        let mut seen = 0;
        for_each_tiedot_document(&partition, |raw| {
            seen += 1;
            let parsed = parse_legacy_document(raw).expect("document");
            assert_eq!(parsed.url, "https://example.com/a");
            assert_eq!(parsed.channel_id, "c");
        });
        assert_eq!(seen, 1);
    }

    fn tiedot_record(document: &[u8], deleted: bool, append_empty_tail: bool) -> Vec<u8> {
        let room = (document.len() * 2) as i64;
        // Encode room as a signed varint.
        let mut value = ((room << 1) ^ (room >> 63)) as u64;
        let mut partition = vec![u8::from(!deleted)];
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                partition.push(byte);
                break;
            }
            partition.push(byte | 0x80);
        }
        // tiedot reserves a fixed 1 + 10 byte document header; the varint does
        // not necessarily fill the ten trailing header bytes.
        partition.resize(TIEDOT_DOC_HEADER, 0);
        partition.extend_from_slice(document);
        partition.resize(TIEDOT_DOC_HEADER + room as usize, b' ');
        if append_empty_tail {
            partition.extend_from_slice(&[0u8; 1024]);
        }
        partition
    }

    #[test]
    fn legacy_collection_imports_documents_once() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut partition = tiedot_record(
            br#"{"URL":"https://cdn.discordapp.com/attachments/1/2/a.png?ex=x","Time":"2024-01-02T03:04:05Z","Destination":"out","Filename":"a.png","ChannelID":"channel-a","UserID":"user-a"}"#,
            false,
            false,
        );
        partition.extend_from_slice(&tiedot_record(
            br#"{"URL":"https://example.com/b","ChannelID":"channel-b"}"#,
            false,
            false,
        ));
        partition.extend_from_slice(&tiedot_record(
            br#"{"URL":"https://example.com/deleted","ChannelID":"channel-b"}"#,
            true,
            true,
        ));
        std::fs::write(directory.path().join("dat_0"), partition).expect("write partition");

        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        let imported = import_legacy_collection(&connection, directory.path()).expect("import");
        assert_eq!(imported, 2);
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM downloads", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 2);

        let url: String = connection
            .query_row(
                "SELECT url FROM downloads WHERE channel_id = 'channel-a'",
                [],
                |row| row.get(0),
            )
            .expect("row");
        assert!(url.starts_with("https://cdn.discordapp.com/attachments/1/2/a.png"));
        // Marker and rows commit together (deleted record above was skipped).
        let marker: Option<String> = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![LEGACY_IMPORT_META_KEY],
                |row| row.get(0),
            )
            .optional()
            .expect("read marker");
        assert_eq!(marker.as_deref(), Some("1"));
    }

    #[test]
    fn legacy_import_rolls_back_on_partition_read_failure() {
        let directory = tempfile::tempdir().expect("temp dir");
        let first = tiedot_record(
            br#"{"URL":"https://example.com/a","ChannelID":"channel-a"}"#,
            false,
            false,
        );
        std::fs::write(directory.path().join("dat_0"), &first).expect("write dat_0");
        std::fs::write(directory.path().join("dat_1"), &first).expect("write dat_1");

        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        let partitions = vec![
            directory.path().join("dat_0"),
            directory.path().join("dat_1"),
        ];
        let result = import_legacy_partitions(&connection, &partitions, |path| {
            if path.ends_with("dat_1") {
                Err(anyhow!("simulated partition read failure"))
            } else {
                fs::read(path).map_err(anyhow::Error::from)
            }
        });
        let err = result.expect_err("read failure must abort the import");
        assert!(
            err.to_string().contains("simulated partition read failure"),
            "unexpected import error: {err:#}"
        );
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM downloads", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0, "rows from dat_0 must be rolled back");
        let marker: Option<String> = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![LEGACY_IMPORT_META_KEY],
                |row| row.get(0),
            )
            .optional()
            .expect("read marker");
        assert_eq!(marker, None, "failed import must not write the marker");
    }

    #[test]
    fn legacy_import_rolls_back_on_sql_insert_failure() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut partition = tiedot_record(
            br#"{"URL":"https://example.com/a","ChannelID":"channel-a"}"#,
            false,
            false,
        );
        partition.extend_from_slice(&tiedot_record(
            br#"{"URL":"https://example.com/bad","ChannelID":"channel-bad"}"#,
            false,
            false,
        ));
        partition.extend_from_slice(&tiedot_record(
            br#"{"URL":"https://example.com/c","ChannelID":"channel-c"}"#,
            false,
            false,
        ));
        std::fs::write(directory.path().join("dat_0"), partition).expect("write partition");

        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        connection
            .execute_batch(
                "CREATE TRIGGER fail_bad_legacy_insert
                 BEFORE INSERT ON downloads
                 WHEN NEW.channel_id = 'channel-bad'
                 BEGIN SELECT RAISE(ABORT, 'simulated insert failure'); END;",
            )
            .expect("install trigger");
        let result = import_legacy_collection(&connection, directory.path());
        assert!(result.is_err(), "insert failure must abort the import");
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM downloads", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0, "rows inserted before the failure must roll back");
        let marker: Option<String> = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![LEGACY_IMPORT_META_KEY],
                |row| row.get(0),
            )
            .optional()
            .expect("read marker");
        assert_eq!(marker, None, "failed import must not write the marker");
    }

    #[test]
    fn legacy_import_and_reopen_is_idempotent() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let legacy_dir = db_dir.join(LEGACY_COLLECTION_DIR);
        std::fs::create_dir_all(&legacy_dir).expect("create legacy dir");
        let mut partition = tiedot_record(
            br#"{"URL":"https://cdn.discordapp.com/attachments/1/2/a.png?ex=x&is=y&hm=z","Time":"2024-01-02T03:04:05Z","Destination":"out","Filename":"a.png","ChannelID":"channel-a","UserID":"user-a"}"#,
            false,
            false,
        );
        partition.extend_from_slice(&tiedot_record(
            br#"{"URL":"https://example.com/b","ChannelID":"channel-b"}"#,
            false,
            false,
        ));
        partition.extend_from_slice(&tiedot_record(
            br#"{"URL":"https://example.com/deleted","ChannelID":"channel-b"}"#,
            true,
            true,
        ));
        std::fs::write(legacy_dir.join("dat_0"), partition).expect("write partition");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("first open imports legacy");
        let first_count = db_download_count();
        let first_cached = db_cached_download_count();
        close_database();

        open_database().expect("second open reopens database");
        let second_count = db_download_count();
        let second_cached = db_cached_download_count();
        // Non-empty `downloads` alone would suppress reimport via the
        // `existing == 0` guard in `import_legacy_once`, so the count
        // check below cannot prove idempotence. Assert the marker that
        // actually gates reimport was persisted (as TEXT '1', matching
        // the INSERT in `import_legacy_once`) and survived the reopen.
        let legacy_import_marker: Option<(String, String)> = {
            let guard = DATABASE.lock();
            let connection = guard.as_ref().expect("reopened database");
            connection
                .query_row(
                    "SELECT value, typeof(value) FROM meta WHERE key = ?1",
                    params![LEGACY_IMPORT_META_KEY],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .expect("read legacy import marker")
        };
        let refreshed = "https://cdn.discordapp.com/attachments/1/2/a.png?ex=refreshed";
        let has_imported = db_has_download(refreshed, "channel-a");
        let has_deleted = db_has_download("https://example.com/deleted", "channel-b");
        let found = db_find_download_by_url(refreshed);
        close_database();

        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert_eq!(
            first_count, 2,
            "legacy import should import the 2 valid records"
        );
        assert_eq!(first_cached, 2);
        assert_eq!(
            second_count, first_count,
            "reopen must not re-import legacy records"
        );
        assert_eq!(second_cached, first_count);
        assert_eq!(
            legacy_import_marker,
            Some(("1".to_string(), "text".to_string())),
            "legacy import marker must persist after reopen as TEXT '1'"
        );
        assert!(
            has_imported,
            "imported record should be indexed after reopen"
        );
        assert!(!has_deleted, "deleted tiedot record must not be imported");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].channel_id, "channel-a");
        assert_eq!(found[0].user_id, "user-a");
        assert_eq!(found[0].filename, "a.png");
    }

    #[test]
    fn crc32_matches_reference_vector() {
        let crc = update_crc32(u32::MAX, b"1234");
        assert_eq!(!update_crc32(crc, b"56789"), 0xcbf4_3926);
    }

    #[test]
    fn zip_streaming_records_crc_and_size_across_chunks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("database");
        let data = vec![b'a'; 70_000];
        fs::write(&path, &data)?;
        let mut archive = std::io::Cursor::new(Vec::new());
        write_zip(&mut archive, &[("db".to_string(), path)])?;
        let bytes = archive.into_inner();
        let crc = 0x1229_e204u32.to_le_bytes();
        let size = 70_000u32.to_le_bytes();
        assert_eq!(&bytes[14..18], &crc);
        assert_eq!(&bytes[18..22], &size);
        assert_eq!(&bytes[22..26], &size);
        assert_eq!(&bytes[32..32 + data.len()], &data);
        let central = &bytes[32 + data.len()..];
        assert_eq!(&central[..4], b"PK\x01\x02");
        assert_eq!(&central[16..20], &crc);
        assert_eq!(&central[20..24], &size);
        assert_eq!(&central[24..28], &size);
        Ok(())
    }

    /// Discarding seekable writer whose logical position can start near the
    /// ZIP32 limit, so boundary tests never write gigabytes.
    struct OffsetSeekWriter {
        position: u64,
        captured: Vec<u8>,
    }

    impl std::io::Write for OffsetSeekWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.captured.extend_from_slice(buf);
            self.position = self
                .position
                .checked_add(u64::try_from(buf.len()).unwrap_or(u64::MAX))
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "position overflow")
                })?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Seek for OffsetSeekWriter {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            let next = match pos {
                std::io::SeekFrom::Start(offset) => i128::from(offset),
                std::io::SeekFrom::Current(delta) => {
                    i128::try_from(self.position).unwrap_or(i128::MAX) + i128::from(delta)
                }
                std::io::SeekFrom::End(delta) => {
                    i128::try_from(self.captured.len()).unwrap_or(i128::MAX) + i128::from(delta)
                }
            };
            self.position = u64::try_from(next).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "negative position")
            })?;
            Ok(self.position)
        }
    }

    #[test]
    fn write_zip_rejects_central_offset_beyond_zip32_without_writing_eocd() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("downloads.sqlite3");
        std::fs::write(&source, b"tiny").expect("write source");

        // The tiny local entry pushes the central directory start past
        // 0xFFFF_FFFF, the ZIP64 sentinel. Truncating it into the EOCD
        // would silently publish a corrupt archive.
        let mut writer = OffsetSeekWriter {
            position: u64::from(u32::MAX) - 5,
            captured: Vec::new(),
        };
        let result = write_zip(&mut writer, &[("downloads.sqlite3".to_string(), source)]);
        let err = result.expect_err("archive past the ZIP32 limit must be rejected");
        assert!(
            err.to_string().contains("ZIP64"),
            "error must name the ZIP64 requirement: {err:#}"
        );
        assert!(
            !writer
                .captured
                .windows(4)
                .any(|window| window == [0x50, 0x4b, 0x05, 0x06]),
            "rejected archive must not contain an end-of-central-directory record"
        );
    }

    #[test]
    fn write_zip_rejects_local_header_offset_at_zip32_sentinel() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("downloads.sqlite3");
        std::fs::write(&source, b"tiny").expect("write source");

        // 0xFFFF_FFFF as a local-header offset is the ZIP64 sentinel, not a
        // literal offset, so even a tiny entry starting exactly there must
        // be rejected before anything is written for it.
        let mut writer = OffsetSeekWriter {
            position: u64::from(u32::MAX),
            captured: Vec::new(),
        };
        let result = write_zip(&mut writer, &[("downloads.sqlite3".to_string(), source)]);
        let err = result.expect_err("local header at the ZIP32 sentinel must be rejected");
        assert!(
            format!("{err:#}").contains("ZIP64"),
            "error must name the ZIP64 requirement: {err:#}"
        );
        assert!(
            writer.captured.is_empty(),
            "no bytes must be written for an entry at the ZIP32 sentinel"
        );
    }

    #[test]
    fn zip32_helpers_reject_sentinel_and_above_values() {
        // Values below the sentinel are literal and must round-trip exactly.
        assert_eq!(zip32_u32(0, "file size").expect("zero size"), 0);
        assert_eq!(
            zip32_u32(u64::from(u32::MAX) - 1, "file size").expect("largest literal size"),
            u32::MAX - 1
        );
        assert_eq!(
            zip32_entry_count(usize::from(u16::MAX) - 1).expect("largest literal count"),
            u16::MAX - 1
        );

        // 0xFFFF_FFFF / 0xFFFF are ZIP64 sentinels, and anything above them
        // would truncate to a small `as u32`/`as u16` value. The same guard
        // covers file sizes and both central-directory fields in the EOCD.
        for field in [
            "file size",
            "local header offset",
            "central directory offset",
            "central directory size",
        ] {
            for value in [u64::from(u32::MAX), u64::from(u32::MAX) + 1, u64::MAX] {
                let err = zip32_u32(value, field)
                    .expect_err("sentinel-or-above ZIP32 value must be rejected");
                assert!(
                    format!("{err:#}").contains("ZIP64"),
                    "{field}={value} must be rejected as requiring ZIP64: {err:#}"
                );
            }
        }
        for count in [usize::from(u16::MAX), usize::from(u16::MAX) + 1] {
            let err = zip32_entry_count(count)
                .expect_err("sentinel-or-above entry count must be rejected");
            assert!(
                format!("{err:#}").contains("ZIP64"),
                "entry count {count} must be rejected as requiring ZIP64: {err:#}"
            );
        }

        // A name length of exactly u16::MAX is a literal encodable length,
        // not a sentinel; only longer names are rejected.
        assert_eq!(
            zip_name_len(usize::from(u16::MAX), Path::new("name")).expect("max name length"),
            u16::MAX
        );
        assert!(
            zip_name_len(usize::from(u16::MAX) + 1, Path::new("name")).is_err(),
            "name length above u16::MAX must be rejected"
        );
    }

    #[test]
    fn insert_lookup_and_delete_roundtrip() {
        let _guard = crate::common::test_support::lock_global_state();
        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        *DATABASE.lock() = Some(connection);
        rebuild_download_index();

        let signed = "https://cdn.discordapp.com/attachments/1/2/f.png?ex=aaa&is=bbb&hm=ccc";
        let first = DownloadItem::new(signed, Utc::now(), "a");
        let first_id = db_insert_download(&first).expect("insert first");
        db_insert_download(&DownloadItem::new(
            "https://example.com/other",
            Utc::now(),
            "b",
        ))
        .expect("insert second");

        let refreshed = "https://cdn.discordapp.com/attachments/1/2/f.png?ex=ddd&is=eee&hm=fff";
        assert!(db_has_download(refreshed, "a"));
        assert!(!db_has_download(refreshed, "b"));
        assert!(!db_has_download("https://example.com/other", "a"));
        assert_eq!(db_cached_download_count(), 2);
        assert_eq!(db_download_count(), 2);

        let found = db_find_download_by_url(refreshed);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].channel_id, "a");
        let by_id = db_find_download_by_id(first_id).expect("record by id");
        assert_eq!(by_id.url, normalize_download_url(signed));
        assert!(db_find_download_by_id(first_id + 1000).is_none());

        db_delete_by_channel_id("a");
        assert!(!db_has_download(refreshed, "a"));
        assert_eq!(db_download_count(), 1);
        assert_eq!(db_cached_download_count(), 1);
        assert_eq!(db_download_count_by_channel("b"), 1);
        assert_eq!(db_download_count_by_channel("a"), 0);

        *DATABASE.lock() = None;
        assert!(!database_ready());
        assert_eq!(db_download_count(), 0);
        // Like Go, closing the database does not clear the cached count.
        assert_eq!(db_cached_download_count(), 1);
    }

    // Ported from audit_regression_test.go:
    // TestAuditLegacyMonotonicTimestampIsReadable.
    #[test]
    fn legacy_monotonic_timestamp_is_readable() {
        let _guard = crate::common::test_support::lock_global_state();
        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        *DATABASE.lock() = Some(connection);
        let now = Utc::now();
        let legacy = format!(
            "{} m=+0.123456789",
            now.format("%Y-%m-%d %H:%M:%S%.9f +0000 UTC")
        );
        let id = {
            let guard = DATABASE.lock();
            let connection = guard.as_ref().expect("database");
            connection
                .execute(
                    "INSERT INTO downloads (url, time, destination, filename, channel_id, user_id)
                     VALUES (?1, ?2, '', '', '', '')",
                    params!["legacy", legacy],
                )
                .expect("insert legacy timestamp");
            connection.last_insert_rowid()
        };
        let got = db_find_download_by_id(id).expect("legacy record");
        *DATABASE.lock() = None;
        assert!(
            (got.time - now).num_seconds().abs() <= 1,
            "legacy timestamp lost: {:?}",
            got.time
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditDatabaseTimestampRoundTrip.
    // Regression for review #7: the backup is written while the database lock
    // is held, so the archive contains the checkpointed database file.
    // BUGFIX(final #2): the blocking backup now runs through the async wrapper,
    // which offloads the checkpoint/walk/ZIP work to a blocking thread.
    #[tokio::test]
    async fn database_backup_contains_consistent_database_snapshot() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let backups = root.path().join("backups");
        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = backups.to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/backup.png",
            Utc::now(),
            "backup-channel",
        ))
        .expect("insert download");
        backup_database_async().await.expect("backup database");

        let archive = std::fs::read_dir(&backups)
            .expect("backups dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|extension| extension == "zip"))
            .expect("backup archive");
        let bytes = std::fs::read(&archive).expect("read archive");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains(SQLITE_FILE_NAME),
            "backup archive does not contain {SQLITE_FILE_NAME}"
        );

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;
    }

    // BUGFIX: when the backups directory is nested inside the database
    // directory, the walk must exclude that subtree. Otherwise every new
    // backup embeds all previous ZIPs and grows recursively.
    #[test]
    fn backup_database_excludes_nested_backups_directory_from_archive() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let backups = db_dir.join("backups");
        std::fs::create_dir_all(backups.join("nested")).expect("create nested backups dir");
        std::fs::write(backups.join("previous.zip"), b"PREVIOUS-BACKUP-MARKER")
            .expect("write previous backup");
        std::fs::write(
            backups.join("nested").join("deep.zip"),
            b"DEEP-BACKUP-MARKER",
        )
        .expect("write deep backup");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = backups.to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        backup_database().expect("first nested backup");
        backup_database().expect("second nested backup");

        let mut archives: Vec<PathBuf> = std::fs::read_dir(&backups)
            .expect("read backups dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|extension| extension == "zip")
                    && path.file_name().is_some_and(|name| name != "previous.zip")
            })
            .collect();
        archives.sort();
        assert_eq!(archives.len(), 2, "expected two new backup archives");
        let first_backup_name = archives[0]
            .file_name()
            .expect("first backup name")
            .to_string_lossy()
            .into_owned();
        let first_bytes = std::fs::read(&archives[0]).expect("read first archive");
        let second_bytes = std::fs::read(&archives[1]).expect("read second archive");
        let previous_bytes =
            std::fs::read(backups.join("previous.zip")).expect("read previous backup");

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        let first_text = String::from_utf8_lossy(&first_bytes);
        let second_text = String::from_utf8_lossy(&second_bytes);
        assert!(
            first_text.contains(SQLITE_FILE_NAME),
            "nested backup must still contain {SQLITE_FILE_NAME}: {first_text:?}"
        );
        assert!(
            !first_text.contains("backups/previous.zip"),
            "nested backup must not embed the previous backup ZIP"
        );
        assert!(
            !first_text.contains("PREVIOUS-BACKUP-MARKER"),
            "nested backup must not embed previous backup contents"
        );
        assert!(
            !first_text.contains("DEEP-BACKUP-MARKER"),
            "nested backup must exclude the whole backups subtree"
        );
        assert!(
            !second_text.contains(&first_backup_name),
            "second backup must not embed the first backup ({first_backup_name})"
        );
        assert!(
            !second_text.contains("PREVIOUS-BACKUP-MARKER"),
            "second backup must not embed previous backup contents"
        );
        assert_eq!(
            previous_bytes, b"PREVIOUS-BACKUP-MARKER",
            "previous backup must be left untouched"
        );
    }

    // BUGFIX: a backups directory identical to the database directory would
    // make the walk include previous backups (and the in-flight archive).
    // Reject that configuration instead of silently growing backups.
    #[test]
    fn backup_database_rejects_backups_directory_equal_to_database_directory() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = db_dir.to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        let error_message = match backup_database() {
            Ok(()) => None,
            Err(err) => Some(format!("{err:#}")),
        };
        let zip_count = std::fs::read_dir(&db_dir)
            .expect("read database dir")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "zip"))
            .count();

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        let error_message = error_message.expect(
            "backup with backups directory equal to the database directory must be rejected",
        );
        assert!(
            error_message.contains("must not be the same as the database directory"),
            "error must clearly reject the equal directories: {error_message}"
        );
        assert_eq!(
            zip_count, 0,
            "rejected backup must not create a ZIP archive"
        );
    }

    #[test]
    fn backup_promotion_refuses_to_clobber_existing_archive() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("2026-01-01_00-00-00.000000000.zip");
        let previous = b"previous backup bytes";
        std::fs::write(&target, previous).expect("write existing archive");

        let mut temporary =
            tempfile::NamedTempFile::new_in(dir.path()).expect("create temp backup");
        temporary
            .write_all(b"new backup bytes")
            .expect("write temp backup");
        temporary.as_file().sync_all().expect("flush temp backup");

        let err = promote_backup_file(temporary, &target)
            .expect_err("promotion onto an existing archive must fail");
        assert!(
            format!("{err:#}").contains("promote database backup"),
            "error must name the failed promotion: {err:#}"
        );
        assert_eq!(
            std::fs::read(&target).expect("read existing archive"),
            previous,
            "existing archive must stay unchanged on timestamp collision"
        );
    }

    #[test]
    fn collect_files_excludes_canonical_backup_subtree() {
        let root = tempfile::tempdir().expect("temp root");
        let base = root.path().join("db");
        let backups = base.join("backups");
        std::fs::create_dir_all(backups.join("nested")).expect("create nested backups dir");
        std::fs::create_dir_all(base.join("sub")).expect("create data subdir");
        std::fs::write(base.join("downloads.sqlite3"), b"database").expect("write database file");
        std::fs::write(base.join("sub").join("keep.txt"), b"keep").expect("write kept file");
        std::fs::write(backups.join("previous.zip"), b"PREVIOUS-BACKUP-MARKER")
            .expect("write previous backup");
        std::fs::write(
            backups.join("nested").join("deep.zip"),
            b"DEEP-BACKUP-MARKER",
        )
        .expect("write deep backup");

        let excluded =
            backup_output_exclusion(&base, &backups).expect("resolve nested backups directory");
        let expected = std::fs::canonicalize(&backups).expect("canonical backups dir");
        assert_eq!(excluded.as_deref(), Some(expected.as_path()));

        let mut files = Vec::new();
        collect_files(&base, &base, &mut files, excluded.as_deref())
            .expect("collect database files");
        let mut names: Vec<String> = files.into_iter().map(|(name, _)| name).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["downloads.sqlite3".to_string(), "sub/keep.txt".to_string()],
            "configured backups subtree must be excluded from the walk"
        );

        let outside = root.path().join("elsewhere");
        std::fs::create_dir_all(&outside).expect("create outside dir");
        assert!(
            backup_output_exclusion(&base, &outside)
                .expect("resolve outside backups directory")
                .is_none(),
            "backups outside the database directory need no exclusion"
        );

        let err = backup_output_exclusion(&base, &base)
            .expect_err("identical database and backups directories must be rejected");
        assert!(
            format!("{err:#}").contains("must not be the same as the database directory"),
            "error must clearly reject the equal directories: {err:#}"
        );
    }

    // Regression for review #11: an active history job must block a database
    // reset instead of allowing a mixed database mid-crawl.
    #[tokio::test]
    async fn database_reset_refuses_active_history_job() {
        let _guard = crate::common::test_support::lock_global_state();
        crate::history::init_history_jobs();
        let store = crate::history::get_history_jobs_store().expect("history store");
        store.set(
            "reset-guard-channel".to_string(),
            crate::history::HistoryJob {
                status: crate::history::HistoryStatus::Running,
                ..Default::default()
            },
        );
        let result = reset_download_database().await;
        store.set_status(
            "reset-guard-channel",
            crate::history::HistoryStatus::AbortCompleted,
        );
        assert!(result.is_err(), "reset ran while a history job was active");
    }

    // BUGFIX(final #2): reset performs its close/delete/reopen work on a
    // blocking thread now; it must still wipe the database and leave it usable.
    #[tokio::test]
    async fn database_reset_wipes_and_reopens_after_blocking_work() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/reset.png",
            Utc::now(),
            "reset-channel",
        ))
        .expect("insert download");
        assert_eq!(db_download_count(), 1);

        reset_download_database().await.expect("reset database");

        assert!(database_ready(), "database was not reopened after reset");
        assert_eq!(db_download_count(), 0, "reset did not wipe downloads");
        assert!(!db_has_download(
            "https://example.com/reset.png",
            "reset-channel"
        ));

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;
    }

    // Regression: reset recursively removes the database root, so a
    // configured backups directory at (or inside) that root would be
    // destroyed along with it. Reset must refuse before stopping workers
    // or touching disk, leaving the database and the backups untouched.
    #[tokio::test]
    async fn database_reset_refuses_backups_nested_in_database_root() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let backups = db_dir.join("backups");
        std::fs::create_dir_all(&backups).expect("create nested backups dir");
        std::fs::write(backups.join("previous.zip"), b"KEEP-ME").expect("write backup marker");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = backups.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/keep.png",
            Utc::now(),
            "keep-channel",
        ))
        .expect("insert download");

        let result = reset_download_database().await;
        let reset_refused = result.is_err();
        let error_message = result.err().map(|err| format!("{err:#}"));
        let count = db_download_count();
        let ready = database_ready();
        let marker = std::fs::read(backups.join("previous.zip")).ok();
        let sqlite_exists = db_dir.join(SQLITE_FILE_NAME).is_file();

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert!(
            reset_refused,
            "reset must refuse a backups directory nested in the database root"
        );
        let error_message = error_message.expect("refused reset must explain itself");
        assert!(
            error_message.contains("backup"),
            "error must name the backups directory: {error_message}"
        );
        assert_eq!(count, 1, "refused reset must not wipe the database");
        assert!(ready, "refused reset must not close the database");
        assert_eq!(
            marker,
            Some(b"KEEP-ME".to_vec()),
            "refused reset must not delete nested backups"
        );
        assert!(
            sqlite_exists,
            "refused reset must not remove the database file"
        );
    }

    #[tokio::test]
    async fn database_reset_refuses_backups_equal_to_database_root() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        std::fs::create_dir_all(&db_dir).expect("create database dir");
        std::fs::write(db_dir.join("keep.txt"), b"KEEP-ME").expect("write marker");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/keep.png",
            Utc::now(),
            "keep-channel",
        ))
        .expect("insert download");

        let result = reset_download_database().await;
        let reset_refused = result.is_err();
        let count = db_download_count();
        let marker = std::fs::read(db_dir.join("keep.txt")).ok();

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert!(
            reset_refused,
            "reset must refuse a backups directory equal to the database root"
        );
        assert_eq!(count, 1, "refused reset must not wipe the database");
        assert_eq!(
            marker,
            Some(b"KEEP-ME".to_vec()),
            "refused reset must not delete the database root contents"
        );
    }

    // The nested backups path need not exist yet: the guard must resolve
    // the missing path against its existing ancestor (without creating
    // it) and still refuse.
    #[tokio::test]
    async fn database_reset_refuses_missing_nested_backups_without_creating_it() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let backups = db_dir.join("backups");
        assert!(!backups.exists(), "fixture backups dir must start missing");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = backups.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/keep.png",
            Utc::now(),
            "keep-channel",
        ))
        .expect("insert download");

        let result = reset_download_database().await;
        let reset_refused = result.is_err();
        let count = db_download_count();
        let backups_created = backups.exists();
        let sqlite_exists = db_dir.join(SQLITE_FILE_NAME).is_file();

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert!(
            reset_refused,
            "reset must refuse a missing backups directory nested in the database root"
        );
        assert_eq!(count, 1, "refused reset must not wipe the database");
        assert!(
            !backups_created,
            "refusing reset must not create the missing backups directory"
        );
        assert!(
            sqlite_exists,
            "refused reset must not remove the database file"
        );
    }

    // A `..` alias of a nested backups directory resolves to the same
    // place and must not bypass the guard.
    #[tokio::test]
    async fn database_reset_refuses_backups_alias_resolving_into_database_root() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let backups = db_dir.join("backups");
        std::fs::create_dir_all(&backups).expect("create nested backups dir");
        std::fs::create_dir_all(db_dir.join("alias")).expect("create alias dir");
        std::fs::write(backups.join("previous.zip"), b"KEEP-ME").expect("write backup marker");
        let aliased_backups = db_dir.join("alias").join("..").join("backups");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = aliased_backups.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/keep.png",
            Utc::now(),
            "keep-channel",
        ))
        .expect("insert download");

        let result = reset_download_database().await;
        let reset_refused = result.is_err();
        let count = db_download_count();
        let marker = std::fs::read(backups.join("previous.zip")).ok();

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert!(
            reset_refused,
            "reset must refuse a backups path that resolves into the database root"
        );
        assert_eq!(count, 1, "refused reset must not wipe the database");
        assert_eq!(
            marker,
            Some(b"KEEP-ME".to_vec()),
            "refused reset must not delete nested backups"
        );
    }

    // An unrelated backups path that does not exist yet must not block
    // reset, and the guard must not create it as a side effect.
    #[tokio::test]
    async fn database_reset_succeeds_with_unrelated_missing_backups_without_creating_it() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let db_dir = root.path().join("db");
        let backups = root.path().join("outside-backups");
        assert!(!backups.exists(), "fixture backups dir must start missing");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = db_dir.to_string_lossy().into_owned();
        candidate.overwrite_database_backups_path = backups.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        open_database().expect("open database");
        db_insert_download(&DownloadItem::new(
            "https://example.com/reset.png",
            Utc::now(),
            "reset-channel",
        ))
        .expect("insert download");
        assert_eq!(db_download_count(), 1);

        let result = reset_download_database().await;
        let reset_ok = result.is_ok();
        let count = db_download_count();
        let ready = database_ready();
        let backups_created = backups.exists();
        let sqlite_exists = db_dir.join(SQLITE_FILE_NAME).is_file();

        close_database();
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert!(
            reset_ok,
            "reset must succeed with an unrelated missing backups path"
        );
        assert!(ready, "database was not reopened after reset");
        assert_eq!(count, 0, "reset did not wipe downloads");
        assert!(
            !backups_created,
            "reset must not create the unrelated missing backups directory"
        );
        assert!(sqlite_exists, "reopened database file must exist");
    }

    // The guard resolves missing paths against their existing ancestor
    // without creating anything: missing nested/equal/aliased paths are
    // refused, unrelated missing paths (including a sibling whose name
    // merely shares a string prefix) are allowed and stay missing.
    #[test]
    fn reset_backup_guard_resolves_missing_paths_without_creating_them() {
        let root = tempfile::tempdir().expect("temp root");
        let base = root.path().join("db");
        assert!(!base.exists(), "fixture database dir must start missing");

        let missing_nested = base.join("backups").join("nested");
        let err = validate_database_reset_backup_location(&base, &missing_nested)
            .expect_err("missing nested backups must be refused");
        assert!(
            format!("{err:#}").contains("backup"),
            "error must name the backups directory: {err:#}"
        );
        assert!(
            !missing_nested.exists(),
            "guard must not create the missing backups directory"
        );

        let missing_dotdot = base.join("missing").join("..").join("backups");
        assert!(
            validate_database_reset_backup_location(&base, &missing_dotdot).is_err(),
            "a missing `..` segment must still resolve into the database root"
        );
        assert!(
            validate_database_reset_backup_location(&base, &base).is_err(),
            "identical missing directories must be refused"
        );
        assert!(
            !base.exists(),
            "guard must not create the missing database directory"
        );

        let sibling = root.path().join("db-backups");
        validate_database_reset_backup_location(&base, &sibling)
            .expect("a string-prefix sibling is not a descendant and must be allowed");
        assert!(
            !sibling.exists(),
            "guard must not create the sibling directory"
        );

        let elsewhere = root.path().join("elsewhere").join("backups");
        validate_database_reset_backup_location(&base, &elsewhere)
            .expect("an unrelated missing backups path must be allowed");
        assert!(
            !elsewhere.exists(),
            "guard must not create the unrelated backups directory"
        );

        // Relative (default-style) paths resolve against the current
        // directory and never touch the filesystem.
        assert!(
            validate_database_reset_backup_location(
                Path::new("database"),
                Path::new("database/backups")
            )
            .is_err(),
            "relative nested backups must be refused"
        );
        validate_database_reset_backup_location(Path::new("database"), Path::new("backups"))
            .expect("relative unrelated backups must be allowed");
        validate_database_reset_backup_location(
            Path::new("database"),
            Path::new("database-backups"),
        )
        .expect("relative string-prefix sibling must be allowed");
    }

    // Regression: a failed database-directory deletion must not clear the
    // Duplo catalog. The database base is a regular file inside a tempdir,
    // so `remove_dir_all` deterministically fails without touching user
    // files. This does not make reset atomic: `remove_dir_all` may have
    // partially deleted contents before failing, the persisted catalog is a
    // separate file, and a successful reopen with Duplo enabled reloads the
    // persisted catalog. The guarantee is only that a reported deletion
    // failure does not itself clear the in-memory catalog or delete the
    // persisted catalog file.
    #[tokio::test]
    async fn database_reset_preserves_duplo_catalog_when_directory_removal_fails() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let base_file = root.path().join("database-base");
        std::fs::write(&base_file, b"not a directory").expect("write base file");

        let previous_database = DATABASE.lock().take();
        let previous_config = crate::config::get();
        let previous_catalog = DUPLO_CATALOG.lock().take();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_database_path = base_file.to_string_lossy().into_owned();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);
        *DUPLO_CATALOG.lock() = Some(DuploCatalog::new());
        with_duplo_catalog(|catalog| {
            catalog.as_mut().expect("catalog").add(7, vec![1, 2, 3]);
        });
        save_duplo_catalog().expect("save catalog fixture");
        let catalog_path = duplo_catalog_path();
        assert!(catalog_path.exists(), "catalog fixture must be persisted");

        let result = reset_download_database().await;

        let preserved_hash = with_duplo_catalog(|catalog| {
            catalog
                .as_ref()
                .and_then(|catalog| catalog.get(7))
                .map(<[u8]>::to_vec)
        });
        let persisted_exists = catalog_path.exists();
        let base_still_file = base_file.is_file();

        *DUPLO_CATALOG.lock() = previous_catalog;
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        *DATABASE.lock() = previous_database;

        assert!(result.is_err(), "reset must report the deletion failure");
        assert!(base_still_file, "non-directory fixture must remain");
        assert_eq!(
            preserved_hash,
            Some(vec![1, 2, 3]),
            "failed deletion cleared the in-memory Duplo catalog"
        );
        assert!(
            persisted_exists,
            "failed deletion removed the persisted Duplo catalog"
        );
    }

    // Regression for review #22: the JSON catalog uses its own file name and
    // an unreadable (e.g. Go gob) catalog is preserved, never silently
    // treated as empty and overwritten.
    #[test]
    fn duplo_catalog_uses_own_format_and_preserves_unreadable_file() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let previous_config = crate::config::get();
        let previous_catalog = DUPLO_CATALOG.lock().take();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);

        let path = duplo_catalog_path();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some(".duplo.json"),
            "the Rust catalog must not reuse Go's gob file name"
        );
        std::fs::create_dir_all(path.parent().expect("cache dir")).expect("create cache dir");
        std::fs::write(&path, b"\x0b\x0c\x0d gob-ish data").expect("write unreadable catalog");

        load_duplo_catalog();
        assert!(!path.exists(), "unreadable catalog was left in place");
        let preserved = std::fs::read_dir(path.parent().expect("cache dir"))
            .expect("read cache dir")
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().contains("unreadable-"));
        assert!(
            preserved,
            "unreadable catalog was not preserved under a backup name"
        );

        with_duplo_catalog(|catalog| {
            catalog.as_mut().expect("catalog").add(7, vec![1, 2, 3]);
        });
        save_duplo_catalog().expect("save catalog");
        *DUPLO_CATALOG.lock() = None;
        load_duplo_catalog();
        let hash = with_duplo_catalog(|catalog| {
            catalog
                .as_ref()
                .and_then(|catalog| catalog.get(7))
                .map(<[u8]>::to_vec)
        });
        assert_eq!(hash, Some(vec![1, 2, 3]), "catalog did not round-trip");

        *DUPLO_CATALOG.lock() = previous_catalog;
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
    }

    // Regression for review3 #20: save holds the catalog lock while writing,
    // so a concurrent clear cannot leave a resurrected or torn catalog.
    #[test]
    fn duplo_save_is_serialized_with_clear() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let previous_config = crate::config::get();
        let previous_catalog = DUPLO_CATALOG.lock().take();
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_cache_path = root.path().join("cache").to_string_lossy().into_owned();
        crate::config::set(candidate.clone());
        crate::config::apply_configuration_paths(&candidate);
        *DUPLO_CATALOG.lock() = Some(DuploCatalog::new());
        with_duplo_catalog(|catalog| {
            catalog.as_mut().expect("catalog").add(1, vec![1, 2, 3]);
        });

        let saver = std::thread::spawn(save_duplo_catalog);
        let clearer = std::thread::spawn(clear_duplo_catalog);
        let saved = saver.join().expect("save thread");
        clearer.join().expect("clear thread");

        let path = duplo_catalog_path();
        if path.exists() {
            let bytes = std::fs::read(&path).expect("read catalog");
            serde_json::from_slice::<DuploStore>(&bytes).expect("catalog stays valid JSON");
        }

        *DUPLO_CATALOG.lock() = previous_catalog;
        crate::config::set((*previous_config).clone());
        crate::config::apply_configuration_paths(&previous_config);
        saved.expect("save succeeds");
    }

    #[test]
    fn database_timestamp_round_trip() {
        let _guard = crate::common::test_support::lock_global_state();
        let connection = Connection::open_in_memory().expect("in-memory database");
        create_schema(&connection).expect("schema");
        *DATABASE.lock() = Some(connection);
        let now = Utc::now();
        db_insert_download(&DownloadItem::new(
            "https://example.com/photo.png",
            now,
            "channel",
        ))
        .expect("insert download");
        let items = db_find_download_by_url("https://example.com/photo.png");
        *DATABASE.lock() = None;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].time, now, "timestamp did not round trip");
    }
}
