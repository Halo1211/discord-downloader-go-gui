//! Port of the Go `history.go`: per-channel history job scheduler, resumable
//! checkpoints, and status helpers used by the GUI.
//!
//! Mirrors behavior from `history.go`. Some runtime integrations (Discord,
//! downloads pipeline, message handling, full history crawl orchestration)
//! may be completed by other modules in parallel; TODOs mark those seams.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};

use crate::common;
use serde::{Deserialize, Serialize};
use serenity::builder::{CreateAttachment, CreateMessage, EditMessage};
use serenity::http::{Http, MessagePagination};
use serenity::model::Permissions;
use serenity::model::channel::{ChannelType, Message};
use serenity::model::id::{ChannelId, GuildId, MessageId};
use tokio::sync::watch;

// NOTE: Other agents may define `crate::config::get()`. This module calls into it
// where needed (history worker settings). If the API differs, adjust accordingly.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum HistoryStatus {
    Waiting = 0,
    Running = 1,
    AbortRequested = 2,
    AbortCompleted = 3,
    ErrorReadMessageHistoryPerms = 4,
    ErrorRequesting = 5,
    ErrorDownloading = 6,
    CompletedNoMoreMessages = 7,
    CompletedToBeforeFilter = 8,
    CompletedToSinceFilter = 9,
}

impl Default for HistoryStatus {
    fn default() -> Self {
        HistoryStatus::Waiting
    }
}

pub fn history_status_label(status: HistoryStatus) -> &'static str {
    match status {
        HistoryStatus::Waiting => "Waiting...",
        HistoryStatus::Running => "Currently Downloading...",
        HistoryStatus::AbortRequested => "Abort Requested...",
        HistoryStatus::AbortCompleted => "Aborted...",
        HistoryStatus::ErrorReadMessageHistoryPerms => "ERROR: Cannot Read Message History",
        HistoryStatus::ErrorRequesting => "ERROR: Message Requests Failed",
        HistoryStatus::ErrorDownloading => "ERROR: Downloads Could Not Be Completed",
        HistoryStatus::CompletedNoMoreMessages => "COMPLETE: No More Messages",
        HistoryStatus::CompletedToBeforeFilter => "COMPLETE: Exceeded Before Date Filter",
        HistoryStatus::CompletedToSinceFilter => "COMPLETE: Exceeded Since Date Filter",
    }
}

fn sanitize_history_path_component(value: &str) -> String {
    // Kept for cache-file compatibility with the Go safePathComponent rules;
    // history_cache_file_path now uses the shared implementation.
    crate::common::safe_path_component(value)
}

pub fn history_cache_file_path(channel_id: &str) -> PathBuf {
    // BUGFIX: the Go version joins the *configured* history cache directory
    // (`pathCacheHistory`); a hardcoded relative path ignored overrides and
    // could escape the configured cache directory.
    let base = crate::config::paths().cache_history;
    base.join(format!(
        "{}.json",
        crate::common::safe_path_component(channel_id)
    ))
}

/// Drop nil entries from a message page (Go `compactHistoryMessages`).
pub fn compact_history_messages<T>(messages: Vec<Option<T>>) -> Vec<T> {
    messages.into_iter().flatten().collect()
}

/// One page of archived threads, mirroring the fields of
/// `discordgo.ThreadsList` used by `collectArchivedThreads`.
pub struct ArchivedThreadsPage<T> {
    pub threads: Vec<T>,
    pub has_more: bool,
}

/// A thread channel that can supply its archive timestamp.
pub trait ArchivedThread {
    fn archive_timestamp(&self) -> Option<chrono::DateTime<chrono::Utc>>;
}

/// Walk every archived-thread page, guarding against a missing or
/// non-advancing pagination cursor (Go `collectArchivedThreads`).
pub fn collect_archived_threads<T, F>(mut fetch: F) -> Result<Vec<T>>
where
    T: ArchivedThread,
    F: FnMut(Option<chrono::DateTime<chrono::Utc>>) -> Result<ArchivedThreadsPage<T>>,
{
    let mut result = Vec::new();
    let mut before: Option<chrono::DateTime<chrono::Utc>> = None;
    loop {
        let page = fetch(before)?;
        result.extend(page.threads);
        if !page.has_more {
            return Ok(result);
        }
        let Some(last) = result.last() else {
            return Err(anyhow::anyhow!(
                "Discord reported more archived threads without a pagination cursor"
            ));
        };
        let Some(next) = last.archive_timestamp() else {
            return Err(anyhow::anyhow!(
                "Discord archived-thread page is missing its pagination timestamp"
            ));
        };
        if let Some(previous) = before {
            if next >= previous {
                return Err(anyhow::anyhow!(
                    "Discord archived-thread pagination cursor did not advance"
                ));
            }
        }
        before = Some(next);
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct HistoryCache {
    // BUGFIX(review #9): Go's historyCache has no JSON tags, so it persists
    // PascalCase keys. Serde silently ignored them and reset a resumed scan.
    // Deserialization is hand-written below to match Go's encoding/json field
    // matching (case-insensitive, null-tolerant) for legacy cache files.
    #[serde(rename = "Updated")]
    pub updated: Option<String>,
    #[serde(rename = "Running")]
    pub running: bool,
    /// message ID for the next resume request
    #[serde(rename = "RunningBefore")]
    pub running_before: String,
    /// legacy field retained for old cache-file compatibility
    #[serde(rename = "CompletedSince")]
    pub completed_since: String,
    /// newest message ID fully covered by a completed unfiltered scan
    #[serde(rename = "LatestArchived")]
    pub latest_archived: String,
    /// candidate high-water mark while a scan is still running
    #[serde(rename = "PendingLatest")]
    pub pending_latest: String,
}

// BUGFIX: Go decodes the checkpoint with encoding/json, which matches struct
// field names case-insensitively, ignores unknown keys, treats JSON null as
// "not present", and keeps the last duplicate. A derived serde decoder did
// none of that: a legacy file such as {"running": true, "runningBefore": "1"}
// silently lost its resume cursor. Earlier Rust builds also wrote snake_case
// keys, so underscores are ignored too.
impl<'de> Deserialize<'de> for HistoryCache {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct HistoryCacheVisitor;

        impl<'de> serde::de::Visitor<'de> for HistoryCacheVisitor {
            type Value = HistoryCache;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a history checkpoint object")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<HistoryCache, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut cache = HistoryCache::default();
                while let Some(key) = map.next_key::<String>()? {
                    let normalized: String = key
                        .chars()
                        .filter(|character| *character != '_')
                        .flat_map(char::to_lowercase)
                        .collect();
                    match normalized.as_str() {
                        "updated" => {
                            if let Some(value) = map.next_value::<Option<String>>()? {
                                cache.updated = Some(value);
                            }
                        }
                        "running" => {
                            if let Some(value) = map.next_value::<Option<bool>>()? {
                                cache.running = value;
                            }
                        }
                        "runningbefore" => {
                            if let Some(value) = map.next_value::<Option<String>>()? {
                                cache.running_before = value;
                            }
                        }
                        "completedsince" => {
                            if let Some(value) = map.next_value::<Option<String>>()? {
                                cache.completed_since = value;
                            }
                        }
                        "latestarchived" => {
                            if let Some(value) = map.next_value::<Option<String>>()? {
                                cache.latest_archived = value;
                            }
                        }
                        "pendinglatest" => {
                            if let Some(value) = map.next_value::<Option<String>>()? {
                                cache.pending_latest = value;
                            }
                        }
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(cache)
            }
        }

        deserializer.deserialize_map(HistoryCacheVisitor)
    }
}

#[derive(Debug, Clone)]
pub struct HistoryJob {
    pub status: HistoryStatus,
    pub origin_user: String,
    pub origin_channel: String,
    pub target_commanding_message_id: Option<String>,
    pub target_channel_id: String,
    pub target_before: String,
    pub target_since: String,
    pub download_count: i64,
    pub download_size: i64,
    pub updated: SystemTime,
    pub added: SystemTime,
}

impl Default for HistoryJob {
    fn default() -> Self {
        Self {
            status: HistoryStatus::Waiting,
            origin_user: String::new(),
            origin_channel: String::new(),
            target_commanding_message_id: None,
            target_channel_id: String::new(),
            target_before: String::new(),
            target_since: String::new(),
            download_count: 0,
            download_size: 0,
            updated: SystemTime::now(),
            added: SystemTime::now(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HistoryJobPair {
    pub key: String,
    pub value: HistoryJob,
}

pub struct HistoryJobStore {
    inner: Mutex<HistoryJobStoreInner>,
}

struct HistoryJobStoreInner {
    order: Vec<String>,
    jobs: HashMap<String, HistoryJob>,
    /// Set by [`HistoryJobStore::try_begin_database_reset`] for the whole
    /// close/delete/reopen window of a database reset. Guarded by the same
    /// lock as job statuses, so "no active job" and claiming a job are
    /// atomic with respect to each other.
    database_reset_in_progress: bool,
}

/// RAII token for an in-progress database reset (see
/// [`HistoryJobStore::try_begin_database_reset`]). Dropping it re-enables
/// claiming; the reset path holds it until the reopen has finished.
pub struct DatabaseResetGuard {
    store: Arc<HistoryJobStore>,
}

impl Drop for DatabaseResetGuard {
    fn drop(&mut self) {
        self.store.end_database_reset();
    }
}

/// Outcome of the single-lock claimed-running check at `handle_history`
/// entry. `ClaimedRunning` means the job is `Running` (the state the
/// history manager's [`HistoryJobStore::start_waiting`] claim leaves it in)
/// and no database reset holds the gate, observed under one lock acquisition
/// so status and gate cannot race the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryClaimCheck {
    ClaimedRunning,
    Waiting,
    AbortRequested,
    ResetInProgress,
    Other(HistoryStatus),
    Missing,
}

impl HistoryJobStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HistoryJobStoreInner {
                order: Vec::new(),
                jobs: HashMap::new(),
                database_reset_in_progress: false,
            }),
        }
    }

    pub fn get(&self, key: &str) -> Option<HistoryJob> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.jobs.get(key).cloned()
    }

    pub fn set(&self, key: String, job: HistoryJob) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.jobs.contains_key(&key) {
            guard.order.push(key.clone());
        }
        guard.jobs.insert(key, job);
    }

    pub fn queue(&self, key: String, mut job: HistoryJob) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = guard.jobs.get(&key) {
            match current.status {
                HistoryStatus::Waiting | HistoryStatus::Running | HistoryStatus::AbortRequested => {
                    return false;
                }
                _ => {}
            }
        } else {
            guard.order.push(key.clone());
        }
        job.download_count = 0;
        job.download_size = 0;
        job.updated = SystemTime::now();
        guard.jobs.insert(key, job);
        true
    }

    /// Atomically refuses (preserving the Go reset semantics of
    /// `old/database.go: resetDownloadDatabase`: refuse while any job is
    /// waiting/running/abort-requested) and, on success, blocks new claims
    /// until the returned guard is dropped.
    ///
    /// BUGFIX: the check used to be a `snapshot()` scan whose lock was
    /// released before the reset wiped the database, so the history manager
    /// could claim a job queued after the scan and run it against the
    /// closed/deleted database. The active-job check and the
    /// `database_reset_in_progress` flag are now set under the same lock
    /// that [`Self::start_waiting`] claims under: a claim either lands
    /// first (the job is `Running` and the reset is refused) or is deferred
    /// (the job stays `Waiting`). Jobs queued during a reset are likewise
    /// deferred rather than cancelled, and checkpoints and the store are
    /// left untouched, matching Go's reset, which also does not clear them.
    pub fn try_begin_database_reset(self: &Arc<Self>) -> Result<DatabaseResetGuard, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.database_reset_in_progress {
            return Err(
                "cannot reset the download database while another reset is already in progress"
                    .to_string(),
            );
        }
        for key in &guard.order {
            if let Some(job) = guard.jobs.get(key) {
                if matches!(
                    job.status,
                    HistoryStatus::Waiting | HistoryStatus::Running | HistoryStatus::AbortRequested
                ) {
                    return Err(format!(
                        "cannot reset the download database while history job {key} is active ({:?})",
                        job.status
                    ));
                }
            }
        }
        guard.database_reset_in_progress = true;
        drop(guard);
        Ok(DatabaseResetGuard {
            store: Arc::clone(self),
        })
    }

    fn end_database_reset(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.database_reset_in_progress = false;
    }

    pub fn database_reset_in_progress(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .database_reset_in_progress
    }

    /// Atomically checks the claimed-running lifecycle for `key`: one lock
    /// acquisition covering both the job status and the database-reset gate.
    /// A claim, a cancellation, or a reset therefore linearizes with this
    /// check instead of slipping between separate `get` and
    /// `database_reset_in_progress` reads. Never mutates the job, so a
    /// deferred `Waiting` job stays claimable by the manager afterwards.
    fn check_claimed_running(&self, key: &str) -> HistoryClaimCheck {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.database_reset_in_progress {
            return HistoryClaimCheck::ResetInProgress;
        }
        match guard.jobs.get(key) {
            Some(job) if job.status == HistoryStatus::Running => HistoryClaimCheck::ClaimedRunning,
            Some(job) if job.status == HistoryStatus::Waiting => HistoryClaimCheck::Waiting,
            Some(job) if job.status == HistoryStatus::AbortRequested => {
                HistoryClaimCheck::AbortRequested
            }
            Some(job) => HistoryClaimCheck::Other(job.status),
            None => HistoryClaimCheck::Missing,
        }
    }

    pub fn start_waiting(&self, key: &str) -> Option<HistoryJob> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Deferred while a database reset holds the gate: the job stays
        // `Waiting` and can be claimed once the reset has reopened the
        // database. See `try_begin_database_reset`.
        if guard.database_reset_in_progress {
            return None;
        }
        let job = guard.jobs.get_mut(key)?;
        if job.status != HistoryStatus::Waiting {
            return None;
        }
        job.status = HistoryStatus::Running;
        job.updated = SystemTime::now();
        Some(job.clone())
    }

    pub fn request_cancel(&self, key: &str) -> (bool, bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let job = match guard.jobs.get_mut(key) {
            Some(j) => j,
            None => return (false, false),
        };
        match job.status {
            HistoryStatus::Waiting => {
                job.status = HistoryStatus::AbortCompleted;
            }
            HistoryStatus::Running => {
                job.status = HistoryStatus::AbortRequested;
            }
            _ => return (true, false),
        }
        job.updated = SystemTime::now();
        (true, true)
    }

    /// Atomically requests cancellation of every active job under one lock:
    /// `Running -> AbortRequested` (visible to the worker until it exits and
    /// reports a terminal status) and `Waiting -> AbortCompleted`. All other
    /// fields and statuses are preserved as of the lock acquisition.
    ///
    /// BUGFIX: shutdown used to snapshot each job and `set` the whole copy
    /// back with a new status. Any update landing between the snapshot and
    /// the `set` (progress, a worker's terminal status, a manager claim, a
    /// GUI cancellation) was overwritten with stale fields/status — e.g. a
    /// stale `Waiting` snapshot could turn a just-claimed `Running` worker's
    /// job `AbortCompleted`, and a stale `Running` snapshot could resurrect
    /// `Running` over a completed job. Returns how many jobs changed.
    pub fn request_cancel_all_active(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = SystemTime::now();
        let mut changed = 0;
        for job in guard.jobs.values_mut() {
            match job.status {
                HistoryStatus::Running => {
                    job.status = HistoryStatus::AbortRequested;
                    job.updated = now;
                    changed += 1;
                }
                HistoryStatus::Waiting => {
                    job.status = HistoryStatus::AbortCompleted;
                    job.updated = now;
                    changed += 1;
                }
                _ => {}
            }
        }
        changed
    }

    pub fn set_status(&self, key: &str, status: HistoryStatus) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let job = match guard.jobs.get_mut(key) {
            Some(j) => j,
            None => return false,
        };
        if job.status == HistoryStatus::AbortCompleted {
            return true;
        }
        let mut new_status = status;
        if job.status == HistoryStatus::AbortRequested {
            if matches!(new_status, HistoryStatus::Running | HistoryStatus::Waiting) {
                return true;
            }
            new_status = HistoryStatus::AbortCompleted;
        }
        job.status = new_status;
        job.updated = SystemTime::now();
        true
    }

    pub fn set_progress(&self, key: &str, downloads: i64, size: i64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let job = match guard.jobs.get_mut(key) {
            Some(j) => j,
            None => return false,
        };
        job.download_count = downloads;
        job.download_size = size;
        job.updated = SystemTime::now();
        true
    }

    pub fn len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.jobs.len()
    }

    pub fn snapshot(&self) -> Vec<HistoryJobPair> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut result = Vec::with_capacity(guard.order.len());
        for k in &guard.order {
            if let Some(job) = guard.jobs.get(k) {
                result.push(HistoryJobPair {
                    key: k.clone(),
                    value: job.clone(),
                });
            }
        }
        result
    }
}

static HISTORY_JOBS: RwLock<Option<Arc<HistoryJobStore>>> = RwLock::new(None);

pub fn init_history_jobs() {
    let mut guard = HISTORY_JOBS.write().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(Arc::new(HistoryJobStore::new()));
    }
}

pub fn get_history_jobs_store() -> Option<Arc<HistoryJobStore>> {
    HISTORY_JOBS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn set_history_job_status(channel_id: &str, status: HistoryStatus) -> bool {
    if let Some(store) = get_history_jobs_store() {
        store.set_status(channel_id, status)
    } else {
        false
    }
}

pub fn merge_history_terminal_status(
    current: HistoryStatus,
    candidate: HistoryStatus,
) -> HistoryStatus {
    fn priority(s: HistoryStatus) -> i32 {
        match s {
            HistoryStatus::AbortCompleted => 6,
            HistoryStatus::ErrorReadMessageHistoryPerms => 5,
            HistoryStatus::ErrorRequesting => 4,
            HistoryStatus::ErrorDownloading => 4,
            HistoryStatus::CompletedToSinceFilter => 3,
            HistoryStatus::CompletedToBeforeFilter => 2,
            HistoryStatus::CompletedNoMoreMessages => 1,
            _ => 0,
        }
    }
    if priority(candidate) > priority(current) {
        candidate
    } else {
        current
    }
}

static RUNTIME_STOPPING: AtomicBool = AtomicBool::new(false);

pub fn set_runtime_stopping(v: bool) {
    RUNTIME_STOPPING.store(v, Ordering::SeqCst);
}

pub fn runtime_is_stopping() -> bool {
    RUNTIME_STOPPING.load(Ordering::SeqCst)
}

/// BUGFIX(review #19): async delay so a history crawl never blocks a Tokio
/// worker, and shutdown/abort is observed during each short step.
pub async fn wait_for_history_request_delay(channel_id: &str, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if history_abort_requested(channel_id) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let step = std::cmp::min(remaining, Duration::from_millis(250));
        tokio::time::sleep(step).await;
        if runtime_is_stopping() {
            return true;
        }
    }
}

pub fn history_abort_requested(channel_id: &str) -> bool {
    if runtime_is_stopping() {
        return true;
    }
    if let Some(store) = get_history_jobs_store() {
        if let Some(job) = store.get(channel_id) {
            // BUGFIX: abort must remain visible to a worker until it exits.
            // A terminal `set_status` (e.g. a channel-lookup error) converts
            // `AbortRequested -> AbortCompleted` while the worker is still
            // winding down; counting only `AbortRequested` made the abort
            // vanish at that point and let the worker resume. Both states
            // therefore read as "abort" here. `set_status` itself keeps the
            // Go lifecycle conversion (worker `set_status(Running)` never
            // erases `AbortRequested`, and terminal reports land on
            // `AbortCompleted`).
            return matches!(
                job.status,
                HistoryStatus::AbortRequested | HistoryStatus::AbortCompleted
            );
        }
    }
    false
}

fn open_history_cache(channel_id: &str) -> HistoryCache {
    let path = history_cache_file_path(channel_id);
    if let Ok(bytes) = fs::read(&path) {
        match serde_json::from_slice::<HistoryCache>(&bytes) {
            Ok(c) => c,
            Err(error) => {
                // BUGFIX(review-2026-12): report malformed checkpoint data,
                // matching Go's debug log instead of silently starting fresh.
                common::log_line(&common::lg(
                    "Debug",
                    "History",
                    common::hi_red,
                    format!("Failed to unmarshal history cache for channel {channel_id}:\t{error}"),
                ));
                HistoryCache::default()
            }
        }
    } else {
        HistoryCache::default()
    }
}

fn write_history_cache(channel_id: &str, cache: &HistoryCache) -> Result<()> {
    // BUGFIX(review #17b): Go's writeFileAtomic uses os.CreateTemp + write +
    // rename for atomic replacement; the port previously used fs::write directly
    // which can partial-write on failure. Now we follow the same pattern:
    // write to a temp file then atomically rename into place.
    let path = history_cache_file_path(channel_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(cache)?;
    // Unique temp file in the same directory, fsynced before the atomic
    // rename so a crash cannot leave a stale/partial checkpoint.
    let mut tmp_file =
        tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| std::path::Path::new(".")))
            .with_context(|| format!("create temp history cache for {:?}", path))?;
    use std::io::Write;
    tmp_file
        .write_all(&json)
        .with_context(|| format!("write temp history cache for {:?}", path))?;
    tmp_file
        .as_file()
        .sync_all()
        .with_context(|| format!("flush temp history cache for {:?}", path))?;
    tmp_file
        .persist(&path)
        .map_err(|err| err.error)
        .with_context(|| format!("rename history cache to {:?}", path))?;
    Ok(())
}

/// BUGFIX: `handle_history` used to discard every `write_history_cache`
/// result, so a job could report `Completed*` although the completion
/// cursor was never saved (and the per-page checkpoint could fail yet the
/// crawl kept requesting messages anyway). Map a persistence failure onto
/// the existing compatible error status instead of inventing a new one:
/// `ErrorDownloading` is already counted as errored by the GUI/commands
/// contract. A cancelled job keeps `AbortCompleted` semantics.
fn history_checkpoint_failure_status(subject_channel_id: &str) -> HistoryStatus {
    if history_abort_requested(subject_channel_id) {
        HistoryStatus::AbortCompleted
    } else {
        HistoryStatus::ErrorDownloading
    }
}

pub fn effective_history_download_workers() -> usize {
    // BUGFIX: hardcoded fallback values (4/32/3) ignored the loaded
    // configuration, so the processLimit/historyMaxJobs cap was never
    // honoured. Read the live configuration snapshot like Go does.
    let cfg = crate::config::get();
    let mut workers = if cfg.history_download_workers < 1 {
        1
    } else {
        cfg.history_download_workers as usize
    };
    if cfg.process_limit > 0 {
        let active_jobs = if cfg.history_max_jobs < 1 {
            1
        } else {
            cfg.history_max_jobs as usize
        };
        let per_job_limit = ((cfg.process_limit as usize) / active_jobs).max(1);
        if workers > per_job_limit {
            workers = per_job_limit;
        }
    }
    workers
}

/// Go's incremental-checkpoint decision: only when both raw range arguments
/// are empty (before any conversion).
fn uses_incremental_checkpoint(before: &str, since: &str) -> bool {
    // Go compares the raw strings (old/history.go:641).
    before.is_empty() && since.is_empty()
}

fn history_status_logging_enabled(
    source: &crate::config::Source,
    cfg: &crate::config::Config,
) -> bool {
    source
        .output_history_status
        .unwrap_or(cfg.output_history_status)
}

fn history_progress_log_line(
    before_time: Option<chrono::DateTime<chrono::Utc>>,
    total_downloads: i64,
    total_filesize: i64,
    total_messages: usize,
) -> Option<String> {
    let before_time = before_time?;
    let local_before_time = before_time.with_timezone(&chrono::Local);
    Some(format!(
        "Requesting more, \t{} downloaded ({}), \t{} processed, \tsearching before {} ago ({})",
        common::format_number(total_downloads),
        humansize::format_size(total_filesize.max(0) as u64, humansize::DECIMAL),
        common::format_number(total_messages as i64),
        common::time_since_short(before_time),
        local_before_time.format("%Y-%m-%d"),
    ))
}

/// Convert a history range argument (snowflake, `YYYY-MM-DD`, or duration such
/// as `1h`) to a snowflake, mirroring Go's `handleHistory` range conversion.
pub fn history_range_to_snowflake(value: &str) -> String {
    // Go does not lowercase: the grammar is case-sensitive.
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    if common::is_numeric(value) {
        return value.to_string();
    }
    let datetime = if common::is_date(value) {
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .and_then(|naive| {
                use chrono::TimeZone;
                chrono::Local.from_local_datetime(&naive).earliest()
            })
    } else if let Some(duration) = crate::commands::parse_go_duration(value) {
        // Go's time.ParseDuration grammar (humantime accepts more forms).
        Some(chrono::Local::now() - duration)
    } else {
        None
    };
    let Some(datetime) = datetime else {
        return String::new();
    };
    const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;
    let millis = datetime
        .timestamp_millis()
        .saturating_sub(DISCORD_EPOCH_MS);
    // Go's discordTimestampToSnowflake rejects out-of-range timestamps
    // instead of wrapping the shift.
    if millis < 0 || millis > (i64::MAX >> 22) {
        return String::new();
    }
    (millis as u64)
        .checked_shl(22)
        .map(|snowflake| snowflake.to_string())
        .unwrap_or_default()
}

fn history_range_is_valid(value: &str) -> bool {
    value.trim().is_empty() || !history_range_to_snowflake(value).is_empty()
}

async fn emit_history_status(
    http: &Http,
    channel_id: &str,
    commanding_message: Option<&Message>,
    response_message: &mut Option<Message>,
    description: &str,
) -> Result<()> {
    // BUGFIX(review-2026-12): retain one Discord response for the complete
    // history job, replying to the original command when possible and editing
    // that same response for page progress and the terminal result.
    if let Some(response) = response_message.as_ref() {
        let response_channel = response.channel_id;
        let embed = crate::discord::build_embed(
            &response_channel.to_string(),
            "Command — History",
            description,
        )
        .await;
        match http
            .edit_message(
                response_channel,
                response.id,
                &EditMessage::new().embed(embed),
                Vec::<CreateAttachment>::new(),
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(edit_error) => {
                let replacement_embed = crate::discord::build_embed(
                    &response_channel.to_string(),
                    "Command — History",
                    description,
                )
                .await;
                let replacement = http
                    .send_message(
                        response_channel,
                        Vec::<CreateAttachment>::new(),
                        &CreateMessage::new().embed(replacement_embed),
                    )
                    .await
                    .map_err(|send_error| {
                        anyhow::anyhow!(
                            "edit history status failed ({edit_error}); replacement failed ({send_error})"
                        )
                    })?;
                *response_message = Some(replacement);
                return Ok(());
            }
        }
    }

    if let Some(command) = commanding_message {
        if let Some(response) =
            crate::discord::reply_embed(command, "Command — History", description).await?
        {
            *response_message = Some(response);
            return Ok(());
        }
    }

    let channel_id = channel_id
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("invalid history status channel ID {channel_id}"))?;
    if !crate::discord::has_perms(&channel_id.to_string(), Permissions::SEND_MESSAGES).await {
        return Ok(());
    }
    let embed =
        crate::discord::build_embed(&channel_id.to_string(), "Command — History", description)
            .await;
    let response = http
        .send_message(
            ChannelId::new(channel_id),
            Vec::<CreateAttachment>::new(),
            &CreateMessage::new().embed(embed),
        )
        .await?;
    *response_message = Some(response);
    Ok(())
}

/// What an incremental checkpoint contributes to a resumed scan, mirroring
/// Go's `historyCache` load in `handleHistory`: `LatestArchived` becomes the
/// `since` boundary and an interrupted run (`Running` + `RunningBefore`)
/// resumes from the saved cursor. The legacy `CompletedSince` field is
/// intentionally ignored, exactly like Go.
#[derive(Debug, Default, PartialEq, Eq)]
struct CheckpointResume {
    since: Option<String>,
    before: Option<String>,
}

fn checkpoint_resume(cache: &HistoryCache) -> CheckpointResume {
    CheckpointResume {
        since: (!cache.latest_archived.is_empty()).then(|| cache.latest_archived.clone()),
        before: (cache.running && !cache.running_before.is_empty())
            .then(|| cache.running_before.clone()),
    }
}

/// True when `candidate` is a numerically newer snowflake than `current`.
fn snowflake_is_newer(candidate: &str, current: &str) -> bool {
    match (candidate.parse::<u64>(), current.parse::<u64>()) {
        (Ok(candidate), Ok(current)) => candidate > current,
        (Ok(_), Err(_)) => true,
        _ => false,
    }
}

fn complete_incremental_cache(cache: &HistoryCache) -> HistoryCache {
    // BUGFIX(review3 #3): PendingLatest is a high-water mark; a page whose
    // first message is older than LatestArchived must not move it backwards.
    let latest = if snowflake_is_newer(&cache.pending_latest, &cache.latest_archived) {
        cache.pending_latest.clone()
    } else {
        cache.latest_archived.clone()
    };
    HistoryCache {
        updated: Some(chrono::Utc::now().to_rfc3339()),
        latest_archived: latest,
        ..HistoryCache::default()
    }
}

async fn process_history_message_batch(
    messages: Vec<Message>,
    workers: usize,
    http: &Http,
) -> (i64, i64, Duration, bool) {
    if messages.is_empty() {
        return (0, 0, Duration::ZERO, true);
    }
    let workers = workers.clamp(1, messages.len());
    let started = Instant::now();
    let results: Vec<(Vec<crate::handlers::DownloadedItem>, bool)> =
        stream::iter(messages.into_iter().map(|message| async move {
            crate::handlers::handle_message_result(&message, None, false, true, Some(http)).await
        }))
        .buffer_unordered(workers)
        .collect()
        .await;

    let mut downloads = 0i64;
    let mut bytes = 0i64;
    let mut complete = true;
    for (items, item_complete) in results {
        complete = complete && item_complete;
        downloads += items.len() as i64;
        for item in items {
            bytes += item.filesize;
        }
    }
    let duration = if downloads == 0 {
        Duration::ZERO
    } else {
        started.elapsed()
    };
    (downloads, bytes, duration, complete)
}

#[derive(Clone, Copy)]
enum ArchivedThreadKind {
    Public,
    Private,
    Joined,
}

/// The `before` query value Discord expects for archived-thread pagination:
/// an RFC3339 archive timestamp, not a snowflake.
fn archived_threads_before_param(before: chrono::DateTime<chrono::Utc>) -> String {
    before.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Test-only API origin override for the archived-thread requests, which use
/// a raw reqwest client instead of the injected serenity client. Production
/// builds always use the Discord origin, so the network policy is unchanged.
#[cfg(test)]
static ARCHIVED_THREADS_API_BASE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_archived_threads_api_base(base: Option<String>) {
    *ARCHIVED_THREADS_API_BASE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = base;
}

fn archived_threads_api_base() -> String {
    #[cfg(test)]
    {
        if let Some(base) = ARCHIVED_THREADS_API_BASE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return base;
        }
    }
    "https://discord.com".to_string()
}

/// Fetch archived thread IDs with the ISO8601 `before` cursor Discord
/// expects. BUGFIX(review3 #8): serenity's helpers take a `u64` and send it
/// verbatim, but Discord requires an RFC3339 archive timestamp, so every page
/// after the first was silently lost (and errors truncated the result).
async fn archived_thread_ids(
    http: &Http,
    channel_id: ChannelId,
    kind: ArchivedThreadKind,
) -> Vec<u64> {
    let api_base = archived_threads_api_base();
    let endpoint = match kind {
        ArchivedThreadKind::Public => {
            format!("{api_base}/api/v10/channels/{channel_id}/threads/archived/public")
        }
        ArchivedThreadKind::Private => {
            format!("{api_base}/api/v10/channels/{channel_id}/threads/archived/private")
        }
        ArchivedThreadKind::Joined => {
            format!("{api_base}/api/v10/channels/{channel_id}/users/@me/threads/archived/private")
        }
    };
    // BUGFIX: the archived-thread endpoint bypasses Serenity's Http client,
    // so configure the same discordTimeout explicitly for this raw REST path.
    let timeout = common::safe_configured_duration(
        crate::config::get().discord_timeout,
        Duration::from_secs(1),
    );
    let mut client_builder = reqwest12::Client::builder();
    if !timeout.is_zero() {
        client_builder = client_builder.timeout(timeout);
    }
    let client = match client_builder.build() {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!("Could not configure archived-thread client: {err}");
            return Vec::new();
        }
    };
    let token = http.token().to_string();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut before: Option<chrono::DateTime<chrono::Utc>> = None;
    loop {
        // Discord rate-limits this endpoint heavily; retry 429/5xx with the
        // server-provided Retry-After instead of silently truncating the list.
        let response = 'request: {
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                let mut request = client
                    .get(&endpoint)
                    // BUGFIX(review-2026-12): serenity's `Http::token()` already
                    // includes the `Bot ` prefix; adding it again produced an invalid
                    // `Authorization: Bot Bot ...` header.
                    .header(reqwest12::header::AUTHORIZATION, token.as_str())
                    .header(reqwest12::header::USER_AGENT, crate::parse::SNEAKY_USER_AGENT)
                    .query(&[("limit", "100")]);
                if let Some(before) = before {
                    request = request.query(&[("before", archived_threads_before_param(before))]);
                }
                match request.send().await {
                    Ok(response)
                        if (response.status().as_u16() == 429
                            || response.status().is_server_error())
                            && attempt <= 5 =>
                    {
                        let delay = response
                            .headers()
                            .get(reqwest12::header::RETRY_AFTER)
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.parse::<f64>().ok())
                            .unwrap_or(1.0)
                            .clamp(0.1, 30.0);
                        tracing::warn!(
                            "Archived-thread request got HTTP {}; retrying in {delay:.1}s",
                            response.status()
                        );
                        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                    }
                    Ok(response) => break 'request Some(response),
                    Err(err) => {
                        tracing::warn!("Could not fully index archived threads: {err}");
                        break 'request None;
                    }
                }
            }
        };
        let Some(response) = response else {
            break;
        };
        if !response.status().is_success() {
            tracing::warn!(
                "Could not fully index archived threads: HTTP {}",
                response.status()
            );
            break;
        }
        let page: serde_json::Value = match response.json().await {
            Ok(page) => page,
            Err(err) => {
                tracing::warn!("Invalid archived-thread response: {err}");
                break;
            }
        };
        let threads = page["threads"].as_array().cloned().unwrap_or_default();
        if threads.is_empty() && page["has_more"].as_bool().unwrap_or(false) {
            tracing::warn!("Discord reported more archived threads without a pagination cursor");
            break;
        }
        for thread in &threads {
            if let Some(id) = thread["id"].as_str().and_then(|id| id.parse::<u64>().ok()) {
                if seen.insert(id) {
                    ids.push(id);
                }
            }
        }
        if !page["has_more"].as_bool().unwrap_or(false) {
            break;
        }
        let Some(next) = threads
            .last()
            .and_then(|thread| thread["thread_metadata"]["archive_timestamp"].as_str())
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
            .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
        else {
            tracing::warn!("Discord archived-thread page is missing its pagination timestamp");
            break;
        };
        if before.is_some_and(|previous| next >= previous) {
            tracing::warn!("Discord archived-thread pagination cursor did not advance");
            break;
        }
        before = Some(next);
    }
    ids
}

async fn history_subject_channels(http: &Http, base: &crate::discord::ChannelInfo) -> Vec<String> {
    let mut channels = Vec::new();
    let mut seen = HashSet::new();
    let base_id: Option<u64> = base.id.parse().ok();
    let base_is_forum = matches!(
        base.kind,
        ChannelType::Category | ChannelType::Forum | ChannelType::Stage | ChannelType::Voice
    );
    if !base_is_forum && seen.insert(base.id.clone()) {
        channels.push(base.id.clone());
    }
    if let (Ok(guild_id), Some(base_id)) = (base.guild_id.parse::<u64>(), base_id) {
        if let Ok(threads) = http.get_guild_active_threads(GuildId::new(guild_id)).await {
            for thread in threads.threads {
                let belongs = thread
                    .parent_id
                    .is_some_and(|parent| parent.get() == base_id)
                    || thread.id.get() == base_id;
                if belongs && seen.insert(thread.id.get().to_string()) {
                    channels.push(thread.id.get().to_string());
                }
            }
        }
    }
    if let Some(channel_id) = base_id.map(ChannelId::new) {
        for kind in [
            ArchivedThreadKind::Public,
            ArchivedThreadKind::Private,
            ArchivedThreadKind::Joined,
        ] {
            for id in archived_thread_ids(http, channel_id, kind).await {
                if seen.insert(id.to_string()) {
                    channels.push(id.to_string());
                }
            }
        }
    }
    channels
}

/// Port of Go `handleHistory`: crawl a channel (and its threads) page by page,
/// processing each message through the download pipeline, honouring
/// before/since filters and resumable incremental checkpoints.
pub async fn handle_history(
    commanding_message_id: Option<String>,
    subject_channel_id: &str,
    before: &str,
    since: &str,
) -> i64 {
    let history_start = Instant::now();
    let history_started_at = chrono::Utc::now();
    let commander = if commanding_message_id.is_some() {
        "COMMAND"
    } else {
        "AUTORUN"
    };
    let log_prefix = format!("{subject_channel_id}/{commander}: ");
    let log = |message: String| {
        crate::common::log_line(&crate::common::lg(
            "History",
            "",
            crate::common::hi_cyan,
            format!("{log_prefix}{message}"),
        ));
    };

    // BUGFIX: only an atomically claimed `Running` job may run. The history
    // manager is the sole production caller: it claims a job via
    // `start_waiting` (Waiting -> Running under the store lock, gated by a
    // database reset) and spawns one worker per successful claim, so this
    // gate preserves the production flow. A direct `Waiting` invocation is
    // deferred to that claim instead of running unclaimed: previously a
    // Waiting-cancel (-> AbortCompleted) landing between the snapshot check
    // and the crawl was invisible to the worker (`history_abort_requested`
    // only saw AbortRequested), and a missing job fell through and crawled
    // with no lifecycle at all — including against a database a reset was
    // wiping. The check is a single lock acquisition covering status and
    // the reset gate, and rejection never mutates the job, so a deferred
    // `Waiting` job stays claimable once a reset finishes. Checkpoint
    // behavior below is unchanged: only a claimed worker reaches it.
    match get_history_jobs_store().map(|store| store.check_claimed_running(subject_channel_id)) {
        Some(HistoryClaimCheck::ClaimedRunning) => {}
        Some(HistoryClaimCheck::ResetInProgress) => {
            log("History job deferred while the download database is being reset".to_string());
            return -1;
        }
        Some(HistoryClaimCheck::Waiting) => {
            log("History job deferred until claimed by the history manager".to_string());
            return -1;
        }
        Some(HistoryClaimCheck::AbortRequested) => {
            log(format!(
                "History job skipped, Status: {}",
                history_status_label(HistoryStatus::AbortRequested)
            ));
            return -1;
        }
        Some(HistoryClaimCheck::Other(status)) => {
            log(format!(
                "History job skipped, Status: {}",
                history_status_label(status)
            ));
            return -1;
        }
        Some(HistoryClaimCheck::Missing) | None => {
            log("History job skipped: no claimed running job".to_string());
            return -1;
        }
    }

    let Some(http) = crate::discord::session_http_client() else {
        set_history_job_status(subject_channel_id, HistoryStatus::ErrorRequesting);
        log("Discord session is not available".to_string());
        return -1;
    };
    let history_job = get_history_jobs_store().and_then(|store| store.get(subject_channel_id));
    let origin_channel_id = history_job
        .as_ref()
        .map(|job| job.origin_channel.as_str())
        .filter(|channel| !channel.is_empty())
        .unwrap_or(subject_channel_id)
        .to_string();
    let commanding_message = history_job
        .as_ref()
        .and_then(|job| job.target_commanding_message_id.as_deref())
        .and_then(|message_id| message_id.parse::<u64>().ok())
        .filter(|message_id| *message_id != 0)
        .and_then(|message_id| {
            origin_channel_id
                .parse::<u64>()
                .ok()
                .map(|c| (c, message_id))
        })
        .and_then(|(channel_id, message_id)| {
            Some((ChannelId::new(channel_id), MessageId::new(message_id)))
        });
    let commanding_message = if let Some((channel_id, message_id)) = commanding_message {
        http.get_message(channel_id, message_id).await.ok()
    } else {
        None
    };
    // Go: statusChannelID = subjectChannelID unless the commanding message
    // exists (old/history.go:504-508). Autorun jobs have origin "AUTORUN".
    let status_channel_id = if commanding_message.is_some() {
        origin_channel_id
    } else {
        subject_channel_id.to_string()
    };
    let mut response_message = None;

    // BUGFIX(review-2026-12): malformed explicit bounds must not become an
    // empty boundary (which silently turns the request into an unbounded
    // download). Reject and log the job before fetching any history pages.
    if !history_range_is_valid(before) || !history_range_is_valid(since) {
        let invalid = if !history_range_is_valid(before) {
            format!("before={before:?}")
        } else {
            format!("since={since:?}")
        };
        let message = format!(
            "Invalid history range filter {invalid}; use a snowflake, YYYY-MM-DD date, or duration such as 1h."
        );
        set_history_job_status(subject_channel_id, HistoryStatus::ErrorRequesting);
        log(message.clone());
        if let Err(error) = emit_history_status(
            &http,
            &status_channel_id,
            commanding_message.as_ref(),
            &mut response_message,
            &message,
        )
        .await
        {
            log(format!("Failed to send history error status: {error}"));
        }
        return -1;
    }

    let base_channel = match crate::discord::get_channel(subject_channel_id).await {
        Ok(channel) => channel,
        Err(error) => {
            set_history_job_status(subject_channel_id, HistoryStatus::ErrorRequesting);
            let description = format!("Error fetching channel data from Discord:\n{error}");
            log(description.clone());
            let enabled = if history_job
                .as_ref()
                .is_some_and(|job| job.target_commanding_message_id.is_some())
            {
                crate::config::get().send_history_status
            } else {
                crate::config::get().send_auto_history_status
            };
            if enabled {
                if let Err(send_error) = emit_history_status(
                    &http,
                    &status_channel_id,
                    commanding_message.as_ref(),
                    &mut response_message,
                    &description,
                )
                .await
                {
                    log(format!("Failed to send history error status: {send_error}"));
                }
            }
            return -1;
        }
    };

    let mut source_message = Message::default();
    if let Ok(id) = base_channel.id.parse::<u64>() {
        if id != 0 {
            source_message.channel_id = ChannelId::new(id);
        }
    }
    source_message.guild_id = base_channel.guild_id.parse::<u64>().ok().map(GuildId::new);
    let cfg = crate::config::get();
    // BUGFIX(review #12): resolve the source with the channel's parent and
    // category (thread parent's parent), like Go's chinfo-based getSource.
    let parent_id = (!base_channel.parent_id.is_empty()).then(|| base_channel.parent_id.clone());
    let mut category_id = parent_id.clone();
    if matches!(
        base_channel.kind,
        ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
    ) {
        if let Some(parent) = parent_id.as_deref() {
            if let Ok(parent_info) = crate::discord::get_channel(parent).await {
                if !parent_info.parent_id.is_empty() {
                    category_id = Some(parent_info.parent_id);
                }
            }
        }
    }
    let channel_info = crate::downloads::SourceChannelInfo {
        parent_id,
        category_id,
        guild_id: (!base_channel.guild_id.is_empty()).then(|| base_channel.guild_id.clone()),
    };
    let resolved_source = crate::downloads::resolve_source_for_message_with_channel_info(
        &source_message,
        &channel_info,
        &cfg,
    );
    if resolved_source.blocked || !resolved_source.matched {
        set_history_job_status(subject_channel_id, HistoryStatus::ErrorRequesting);
        let description = format!("Invalid source: {subject_channel_id}");
        log(description.clone());
        let enabled = if history_job
            .as_ref()
            .is_some_and(|job| job.target_commanding_message_id.is_some())
        {
            cfg.send_history_status
        } else {
            cfg.send_auto_history_status
        };
        if enabled {
            if let Err(error) = emit_history_status(
                &http,
                &status_channel_id,
                commanding_message.as_ref(),
                &mut response_message,
                &description,
            )
            .await
            {
                log(format!("Failed to send history error status: {error}"));
            }
        }
        return -1;
    }
    // BUGFIX: Go resolves the source-level override (falling back to the
    // global setting) before deciding whether history progress belongs in
    // console logs. This gate intentionally does not affect Discord status
    // messages or the persisted HistoryJob lifecycle.
    let log_history_status = history_status_logging_enabled(&resolved_source.source, &cfg);
    let is_command_job = history_job
        .as_ref()
        .is_some_and(|job| job.target_commanding_message_id.is_some());
    let send_status = if is_command_job {
        cfg.send_history_status && resolved_source.source.send_history_status != Some(false)
    } else {
        cfg.send_auto_history_status
            && resolved_source.source.send_auto_history_status != Some(false)
    };

    let subject_channels = history_subject_channels(&http, &base_channel).await;
    let request_count = cfg.history_request_count.clamp(1, 100) as u8;
    let workers = effective_history_download_workers();
    let mut final_status = HistoryStatus::CompletedNoMoreMessages;
    let mut stop_all_channels = false;
    let mut total_downloads = 0i64;
    let mut total_filesize = 0i64;
    let mut total_messages = 0usize;
    let mut total_duration = Duration::ZERO;

    for channel in subject_channels {
        if stop_all_channels {
            break;
        }
        let Ok(channel_id) = channel.parse::<u64>() else {
            continue;
        };
        let channel_id = ChannelId::new(channel_id);
        if !crate::discord::has_perms(&channel, Permissions::READ_MESSAGE_HISTORY).await {
            final_status = merge_history_terminal_status(
                final_status,
                HistoryStatus::ErrorReadMessageHistoryPerms,
            );
            log("BOT DOES NOT HAVE PERMISSION TO READ MESSAGE HISTORY!!!".to_string());
            continue;
        }

        let mut channel_status = HistoryStatus::CompletedNoMoreMessages;
        // BUGFIX(review3 #2): Go decides incremental mode from the raw
        // arguments before converting them; an unparseable explicit filter
        // must not silently enable checkpoint resume/promotion.
        let use_incremental_checkpoint = uses_incremental_checkpoint(before, since);
        let channel_before = history_range_to_snowflake(before);
        let mut channel_since = history_range_to_snowflake(since);
        let mut channel_cache = HistoryCache::default();
        let mut before_id = channel_before.clone();
        let mut before_time = None;
        if use_incremental_checkpoint {
            channel_cache = open_history_cache(&channel);
            let resume = checkpoint_resume(&channel_cache);
            if let Some(since) = resume.since {
                channel_since = since;
            }
            if let Some(before) = resume.before {
                before_id = before;
            }
        }
        let before_boundary = channel_before.parse::<u64>().unwrap_or(0);
        let since_boundary = channel_since.parse::<u64>().unwrap_or(0);

        set_history_job_status(subject_channel_id, HistoryStatus::Running);
        if let Some(store) = get_history_jobs_store() {
            store.set_progress(subject_channel_id, 0, 0);
        }
        log(format!("Began checking history for \"{channel}\"..."));
        if send_status && response_message.is_none() {
            let server_name = if base_channel.guild_id.is_empty() {
                "DM".to_string()
            } else {
                crate::discord::get_server_label(&base_channel.guild_id).await
            };
            let channel_name = crate::discord::get_channel_label(&channel, None).await;
            let description = format!(
                "`Server:` **{server_name}**\n`Channel:` #{channel_name}\n\nStarting history scan..."
            );
            if let Err(error) = emit_history_status(
                &http,
                &status_channel_id,
                commanding_message.as_ref(),
                &mut response_message,
                &description,
            )
            .await
            {
                log(format!("Failed to send history status: {error}"));
            }
        }

        loop {
            if history_abort_requested(subject_channel_id) {
                channel_status = HistoryStatus::AbortCompleted;
                stop_all_channels = true;
                break;
            }
            let page_before = before_id.clone();
            if use_incremental_checkpoint {
                channel_cache.updated = Some(chrono::Utc::now().to_rfc3339());
                channel_cache.running = true;
                channel_cache.running_before = page_before.clone();
                // BUGFIX: if the pre-request checkpoint cannot persist, stop
                // before HTTP instead of downloading a page that cannot be
                // resumed from the saved cursor.
                if let Err(error) = write_history_cache(&channel, &channel_cache) {
                    log(format!(
                        "Error persisting history checkpoint for \"{channel}\" before requesting messages:\t{error:#}"
                    ));
                    channel_status = history_checkpoint_failure_status(subject_channel_id);
                    if channel_status == HistoryStatus::AbortCompleted {
                        stop_all_channels = true;
                    }
                    break;
                }
            }
            // BUGFIX: Go reports page progress whenever another page is
            // requested; this is independent of historyRequestDelay.
            if log_history_status {
                if let Some(progress) = history_progress_log_line(
                    before_time,
                    total_downloads,
                    total_filesize,
                    total_messages,
                ) {
                    log(progress);
                }
            }
            if cfg.history_request_delay > 0 {
                if log_history_status {
                    log(format!(
                        "Delaying next batch request for {} seconds...",
                        cfg.history_request_delay
                    ));
                }
                if wait_for_history_request_delay(
                    subject_channel_id,
                    common::safe_configured_duration(
                        cfg.history_request_delay,
                        Duration::from_secs(1),
                    ),
                )
                .await
                {
                    channel_status = HistoryStatus::AbortCompleted;
                    stop_all_channels = true;
                    break;
                }
            }
            // BUGFIX(review3 #1): MessageId::new(0) panics in serenity; a
            // numeric zero range means "no boundary", like Go's zero beforeID.
            let target = before_id
                .parse::<u64>()
                .ok()
                .filter(|id| *id != 0)
                .map(|id| MessagePagination::Before(MessageId::new(id)));
            let messages = match http
                .get_messages(channel_id, target, Some(request_count))
                .await
            {
                Ok(messages) => messages,
                Err(error) => {
                    // Go sends an error embed to the status channel when
                    // status reporting is enabled (old/history.go:884-897).
                    if send_status {
                        if let Err(send_error) = emit_history_status(
                            &http,
                            &status_channel_id,
                            commanding_message.as_ref(),
                            &mut response_message,
                            &format!(
                                "Encountered an error requesting messages for {channel}: {error}"
                            ),
                        )
                        .await
                        {
                            log(format!("Failed to send error message:\t{send_error}"));
                        }
                    }
                    log(format!("Error requesting messages:\t{error}"));
                    channel_status = HistoryStatus::ErrorRequesting;
                    break;
                }
            };
            if messages.is_empty() {
                channel_status = HistoryStatus::CompletedNoMoreMessages;
                if use_incremental_checkpoint {
                    let completed = complete_incremental_cache(&channel_cache);
                    // BUGFIX: never report Completed if the completion
                    // checkpoint could not be committed.
                    if let Err(error) = write_history_cache(&channel, &completed) {
                        log(format!(
                            "Error persisting completed history checkpoint for \"{channel}\":\t{error:#}"
                        ));
                        channel_status = history_checkpoint_failure_status(subject_channel_id);
                        if channel_status == HistoryStatus::AbortCompleted {
                            stop_all_channels = true;
                        }
                    }
                }
                break;
            }
            let page_len = messages.len();
            // BUGFIX(review3 #3): PendingLatest is a high-water mark, so only
            // take a first message that is actually newer than the checkpoint.
            if use_incremental_checkpoint
                && channel_cache.pending_latest.is_empty()
                && messages[0].id.get() > since_boundary
            {
                channel_cache.pending_latest = messages[0].id.to_string();
            }
            if let Some(last) = messages.last() {
                before_id = last.id.to_string();
                before_time = chrono::DateTime::parse_from_rfc3339(&last.timestamp.to_string())
                    .ok()
                    .map(|timestamp| timestamp.with_timezone(&chrono::Utc));
            }

            let mut messages_to_process = Vec::new();
            let mut reached_since_boundary = false;
            let mut aborted = false;
            for message in messages {
                if history_abort_requested(subject_channel_id) {
                    aborted = true;
                    break;
                }
                let message_id = message.id.get();
                if before_boundary != 0 && message_id > before_boundary {
                    continue;
                }
                if since_boundary != 0 && message_id <= since_boundary {
                    channel_status = HistoryStatus::CompletedToSinceFilter;
                    reached_since_boundary = true;
                    break;
                }
                messages_to_process.push(message);
            }
            if aborted {
                channel_status = HistoryStatus::AbortCompleted;
                stop_all_channels = true;
                if use_incremental_checkpoint {
                    channel_cache.running_before = page_before;
                    // BUGFIX: log a failed checkpoint rewrite, but preserve
                    // AbortCompleted semantics on the cancelled job instead
                    // of replacing it with an error status.
                    if let Err(error) = write_history_cache(&channel, &channel_cache) {
                        log(format!(
                            "Error persisting history checkpoint for aborted page in \"{channel}\":\t{error:#}"
                        ));
                    }
                }
                break;
            }

            if is_command_job
                && resolved_source
                    .source
                    .history_typing
                    .unwrap_or(cfg.history_typing)
                && crate::discord::has_perms(&status_channel_id, Permissions::SEND_MESSAGES).await
            {
                if let Ok(status_channel) = status_channel_id.parse::<u64>() {
                    if let Err(error) = http.broadcast_typing(ChannelId::new(status_channel)).await
                    {
                        log(format!(
                            "Failed to broadcast history typing indicator: {error}"
                        ));
                    }
                }
            }

            total_messages += messages_to_process.len();
            let (downloads, size, duration, batch_complete) =
                process_history_message_batch(messages_to_process, workers, &http).await;
            total_downloads += downloads;
            total_filesize += size;
            total_duration += duration;
            if let Some(store) = get_history_jobs_store() {
                store.set_progress(subject_channel_id, total_downloads, total_filesize);
            }
            if send_status && response_message.is_some() {
                let description = format!(
                    "**{} files downloaded so far**\n{} bytes downloaded\n{} messages processed\n\n`Channel:` <#{}>\n\n_Processing more messages, please wait..._",
                    common::format_number(total_downloads),
                    common::format_number(total_filesize),
                    common::format_number(total_messages as i64),
                    channel,
                );
                if let Err(error) = emit_history_status(
                    &http,
                    &status_channel_id,
                    commanding_message.as_ref(),
                    &mut response_message,
                    &description,
                )
                .await
                {
                    log(format!("Failed to edit history status: {error}"));
                }
            }
            if !batch_complete || history_abort_requested(subject_channel_id) {
                channel_status = HistoryStatus::ErrorDownloading;
                if history_abort_requested(subject_channel_id) {
                    channel_status = HistoryStatus::AbortCompleted;
                    stop_all_channels = true;
                }
                if use_incremental_checkpoint {
                    channel_cache.running_before = page_before;
                    // BUGFIX: log a failed checkpoint rewrite but preserve
                    // the existing status (AbortCompleted for a cancelled
                    // job, ErrorDownloading for an incomplete download).
                    if let Err(error) = write_history_cache(&channel, &channel_cache) {
                        log(format!(
                            "Error persisting history checkpoint for incomplete page in \"{channel}\":\t{error:#}"
                        ));
                    }
                }
                break;
            }
            if reached_since_boundary || page_len < request_count as usize {
                let mut checkpoint_failed = false;
                if use_incremental_checkpoint {
                    let completed = complete_incremental_cache(&channel_cache);
                    // BUGFIX: never report Completed* if the completion
                    // checkpoint could not be committed.
                    if let Err(error) = write_history_cache(&channel, &completed) {
                        log(format!(
                            "Error persisting completed history checkpoint for \"{channel}\":\t{error:#}"
                        ));
                        checkpoint_failed = true;
                    }
                }
                if checkpoint_failed {
                    channel_status = history_checkpoint_failure_status(subject_channel_id);
                    if channel_status == HistoryStatus::AbortCompleted {
                        stop_all_channels = true;
                    }
                } else if !reached_since_boundary {
                    channel_status = HistoryStatus::CompletedNoMoreMessages;
                }
                break;
            }
        }

        final_status = merge_history_terminal_status(final_status, channel_status);
        if stop_all_channels {
            break;
        }
    }

    set_history_job_status(subject_channel_id, final_status);
    let completion = format!(
        "Finished history after {:?}: {} files, {} bytes",
        history_start.elapsed(),
        common::format_number(total_downloads),
        common::format_number(total_filesize),
    );
    log(completion.clone());
    if send_status {
        let description = format!(
            "**DONE!** — {}\n\n{} files downloaded, {} bytes total\n{} messages processed\nDuration: {}",
            history_status_label(final_status),
            common::format_number(total_downloads),
            common::format_number(total_filesize),
            common::format_number(total_messages as i64),
            common::time_since_short(history_started_at),
        );
        if let Err(error) = emit_history_status(
            &http,
            &status_channel_id,
            commanding_message.as_ref(),
            &mut response_message,
            &description,
        )
        .await
        {
            log(format!("Failed to send final history status: {error}"));
        }
    }
    let _ = total_duration;
    total_downloads
}

/// Claim waiting jobs for the manager, respecting `historyMaxJobs` (Go's
/// manager loop). Returns the jobs that were atomically moved to running.
pub fn start_waiting_history_jobs(store: &HistoryJobStore) -> Vec<(String, HistoryJob)> {
    let cfg = crate::config::get();
    let snapshot = store.snapshot();
    let running = snapshot
        .iter()
        .filter(|pair| pair.value.status == HistoryStatus::Running)
        .count() as i64;
    let max_jobs = cfg.history_max_jobs;
    if max_jobs > 0 && running >= max_jobs {
        return Vec::new();
    }
    let open_slots = if max_jobs < 1 {
        1
    } else {
        (max_jobs - running).max(1)
    } as usize;
    let mut started = Vec::new();
    for pair in snapshot {
        if started.len() >= open_slots {
            break;
        }
        if pair.value.status != HistoryStatus::Waiting {
            continue;
        }
        if let Some(job) = store.start_waiting(&pair.key) {
            started.push((pair.key, job));
        }
    }
    started
}

/// Go's history manager loop: claim waiting jobs, execute them, repeat at
/// `historyManagerRate`, and stop with the runtime.
///
/// BUGFIX(review2 #1): workers are tracked in a `JoinSet` and awaited before
/// the manager returns, so shutdown cannot close the database or save the
/// catalog while a history crawl is still running (Go's `historyWorkersWG`).
pub async fn run_history_manager(mut stop: watch::Receiver<bool>) {
    let mut workers = tokio::task::JoinSet::new();
    loop {
        while workers.try_join_next().is_some() {}
        if *stop.borrow() {
            break;
        }
        if let Some(store) = get_history_jobs_store() {
            for (_key, job) in start_waiting_history_jobs(&store) {
                workers.spawn(async move {
                    let _ = handle_history(
                        job.target_commanding_message_id,
                        &job.target_channel_id,
                        &job.target_before,
                        &job.target_since,
                    )
                    .await;
                });
            }
        }
        let rate = crate::config::get().history_manager_rate.max(1) as u64;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(rate)) => {}
            _ = stop.changed() => break,
        }
    }
    // Drain every running worker: they observe the runtime-stopping flag and
    // abort at the next request/page boundary.
    while workers.join_next().await.is_some() {}
}
#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeDelta, Utc};

    fn install_store(store: &Arc<HistoryJobStore>) -> Option<Arc<HistoryJobStore>> {
        let previous = get_history_jobs_store();
        *HISTORY_JOBS.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(store));
        previous
    }

    #[test]
    fn history_status_logging_uses_source_override_then_global_default() {
        let cfg = crate::config::Config {
            output_history_status: false,
            ..Default::default()
        };
        assert!(
            !history_status_logging_enabled(&crate::config::Source::default(), &cfg),
            "global outputHistoryStatus=false was ignored"
        );
        assert!(
            history_status_logging_enabled(
                &crate::config::Source {
                    output_history_status: Some(true),
                    ..Default::default()
                },
                &cfg
            ),
            "source outputHistoryStatus=true did not override the global setting"
        );
        assert!(
            !history_status_logging_enabled(
                &crate::config::Source {
                    output_history_status: Some(false),
                    ..Default::default()
                },
                &crate::config::Config {
                    output_history_status: true,
                    ..Default::default()
                }
            ),
            "source outputHistoryStatus=false did not override the global setting"
        );
    }

    #[test]
    fn history_page_progress_is_available_without_a_configured_delay() {
        let before_time = chrono::Utc::now() - chrono::Duration::minutes(5);
        let progress = history_progress_log_line(Some(before_time), 2, 1024, 12)
            .expect("a completed page should report progress before the next request");
        assert!(progress.contains("2 downloaded"));
        assert!(progress.contains("12 processed"));
        assert!(progress.contains("searching before"));
        assert!(
            history_progress_log_line(None, 0, 0, 0).is_none(),
            "the first request should not report nonexistent prior-page progress"
        );
    }

    fn restore_store(previous: Option<Arc<HistoryJobStore>>) {
        *HISTORY_JOBS.write().unwrap_or_else(|e| e.into_inner()) = previous;
    }

    /// RAII restore for globals installed by the offline history tests
    /// below: the previous history store, download manager, and runtime
    /// stopping flag are put back even when an assertion or timeout
    /// panics, so a failed shutdown regression cannot leave the halt
    /// latch set for the next serialized test. The archived-threads
    /// test base is cleared on both install and drop.
    struct OfflineHistoryGlobals {
        previous_stopping: bool,
        previous_manager: Option<Arc<crate::download_manager::DownloadManager>>,
        previous_store: Option<Arc<HistoryJobStore>>,
    }

    impl OfflineHistoryGlobals {
        fn install(store: &Arc<HistoryJobStore>) -> Self {
            let globals = Self {
                previous_stopping: runtime_is_stopping(),
                previous_manager: crate::download_manager::current_download_manager(),
                previous_store: install_store(store),
            };
            set_archived_threads_api_base(None);
            crate::download_manager::set_download_manager(None);
            set_runtime_stopping(false);
            globals
        }
    }

    impl Drop for OfflineHistoryGlobals {
        fn drop(&mut self) {
            set_archived_threads_api_base(None);
            restore_store(self.previous_store.take());
            crate::download_manager::set_download_manager(self.previous_manager.take());
            set_runtime_stopping(self.previous_stopping);
        }
    }

    // Ported from bugfix_test.go: TestHistoryJobStoreCancellationCannotBeLostByStart.
    #[test]
    fn history_job_store_cancellation_cannot_be_lost_by_start() {
        let store = HistoryJobStore::new();
        store.set(
            "channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "channel".to_string(),
                ..Default::default()
            },
        );
        let (found, changed) = store.request_cancel("channel");
        assert!(found && changed, "waiting history job was not cancelled");
        assert!(
            store.start_waiting("channel").is_none(),
            "cancelled waiting job was started from a stale manager snapshot"
        );
        assert_eq!(
            store.get("channel").expect("job").status,
            HistoryStatus::AbortCompleted
        );
    }

    // Ported from bugfix_test.go: TestHistoryJobStoreQueueResetsProgressAndRejectsActiveReplacement.
    #[test]
    fn history_job_store_queue_resets_progress_and_rejects_active_replacement() {
        let store = HistoryJobStore::new();
        let first = HistoryJob {
            status: HistoryStatus::Waiting,
            target_channel_id: "channel".to_string(),
            download_count: 99,
            download_size: 99,
            ..Default::default()
        };
        assert!(store.queue("channel".to_string(), first));
        let job = store.get("channel").expect("job");
        assert_eq!((job.download_count, job.download_size), (0, 0));
        assert!(
            !store.queue(
                "channel".to_string(),
                HistoryJob {
                    status: HistoryStatus::Waiting,
                    target_channel_id: "replacement".to_string(),
                    ..Default::default()
                }
            ),
            "active waiting job was replaced"
        );
        assert!(store.set_progress("channel", 4, 1024));
        let job = store.get("channel").expect("job");
        assert_eq!((job.download_count, job.download_size), (4, 1024));
    }

    // Ported from bugfix_test.go: TestHistoryHelpersIgnoreNilMessagesAndAbortDelay.
    #[tokio::test]
    async fn history_helpers_ignore_nil_messages_and_abort_delay() {
        let messages = compact_history_messages(vec![
            None,
            Some("1".to_string()),
            None,
            Some("2".to_string()),
        ]);
        assert_eq!(messages, vec!["1".to_string(), "2".to_string()]);

        let _guard = crate::common::test_support::lock_global_state();
        set_runtime_stopping(false);
        let store = Arc::new(HistoryJobStore::new());
        store.set(
            "channel".to_string(),
            HistoryJob {
                status: HistoryStatus::AbortRequested,
                ..Default::default()
            },
        );
        let previous = install_store(&store);
        let started = Instant::now();
        assert!(wait_for_history_request_delay("channel", Duration::from_secs(60)).await);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "abort took too long: {:?}",
            started.elapsed()
        );
        restore_store(previous);
    }

    // Regression for review #3: range arguments are converted like Go and a
    // completed incremental scan promotes PendingLatest to LatestArchived.
    #[test]
    fn history_range_conversion_and_checkpoint_promotion() {
        assert_eq!(history_range_to_snowflake("123456789"), "123456789");
        assert_eq!(history_range_to_snowflake(""), "");
        let date = history_range_to_snowflake("2024-01-02");
        assert!(!date.is_empty(), "date range was not converted");
        assert!(date.parse::<u64>().is_ok());
        let duration = history_range_to_snowflake("1h");
        assert!(!duration.is_empty(), "duration range was not converted");
        assert!(duration.parse::<u64>().is_ok());

        let cache = HistoryCache {
            latest_archived: "100".to_string(),
            pending_latest: "200".to_string(),
            running: true,
            running_before: "150".to_string(),
            ..HistoryCache::default()
        };
        let completed = complete_incremental_cache(&cache);
        assert_eq!(completed.latest_archived, "200");
        assert!(!completed.running);
        assert!(completed.running_before.is_empty());
        assert!(completed.updated.is_some());

        let unchanged = complete_incremental_cache(&HistoryCache {
            latest_archived: "100".to_string(),
            ..HistoryCache::default()
        });
        assert_eq!(unchanged.latest_archived, "100");
    }

    // Regression for review3 #1: numeric zero ranges must never reach
    // MessageId::new(0), which panics in serenity.
    #[test]
    fn history_range_zero_does_not_produce_message_id_zero() {
        for value in ["0", "000", "00", " 0 "] {
            let converted = history_range_to_snowflake(value);
            assert_eq!(
                converted.parse::<u64>().ok().filter(|id| *id != 0),
                None,
                "{value:?} produced MessageId(0)"
            );
        }
        assert!(
            history_range_to_snowflake("123")
                .parse::<u64>()
                .ok()
                .filter(|id| *id != 0)
                .is_some()
        );
    }

    // Regression for review3 #2: an unparseable explicit filter must not
    // silently enable incremental checkpoint resume/promotion.
    #[test]
    fn invalid_explicit_range_does_not_enable_incremental_checkpoint() {
        for (before, since) in [
            ("not-a-date", ""),
            ("", "not-a-date"),
            ("not-a-date", "also-bad"),
            ("0", ""),
        ] {
            assert!(!uses_incremental_checkpoint(before, since));
            assert!(
                !before.trim().is_empty() || !since.trim().is_empty(),
                "test case must have a filter"
            );
        }
        assert!(uses_incremental_checkpoint("", ""));
        // Go compares the raw strings, so whitespace still counts as a filter.
        assert!(!uses_incremental_checkpoint("  ", " "));
    }

    #[test]
    fn malformed_history_range_is_rejected_instead_of_becoming_unbounded() {
        for value in ["not-a-date", "2024-02-31", "one-hour"] {
            assert!(
                !history_range_is_valid(value),
                "malformed filter {value:?} was accepted"
            );
        }
        for value in ["", "  ", "123456789", "2024-02-29", "1h"] {
            assert!(
                history_range_is_valid(value),
                "valid filter {value:?} was rejected"
            );
        }
    }

    // Regression for review3 #3: PendingLatest only advances the
    // LatestArchived high-water mark.
    #[test]
    fn pending_latest_never_moves_checkpoint_backwards() {
        let backwards = complete_incremental_cache(&HistoryCache {
            latest_archived: "100".to_string(),
            pending_latest: "99".to_string(),
            ..HistoryCache::default()
        });
        assert_eq!(backwards.latest_archived, "100");
        let forwards = complete_incremental_cache(&HistoryCache {
            latest_archived: "100".to_string(),
            pending_latest: "105".to_string(),
            ..HistoryCache::default()
        });
        assert_eq!(forwards.latest_archived, "105");
    }

    // Regression for review3 #8: archived-thread pagination sends an RFC3339
    // archive timestamp, not a snowflake.
    #[test]
    fn archived_thread_before_parameter_is_rfc3339() {
        use chrono::TimeZone;
        let timestamp = chrono::Utc
            .with_ymd_and_hms(2024, 1, 2, 3, 4, 5)
            .single()
            .expect("timestamp");
        assert_eq!(
            archived_threads_before_param(timestamp),
            "2024-01-02T03:04:05Z"
        );
    }

    // Regression for review #3: the manager loop claims waiting jobs and
    // never starts more than historyMaxJobs.
    #[test]
    fn history_manager_claims_waiting_jobs_within_limit() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_cfg = crate::config::get();
        let mut cfg = (*previous_cfg).clone();
        cfg.history_max_jobs = 1;
        crate::config::set(cfg);
        let store = HistoryJobStore::new();
        store.set(
            "manager-a".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "manager-a".to_string(),
                ..Default::default()
            },
        );
        store.set(
            "manager-b".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "manager-b".to_string(),
                ..Default::default()
            },
        );
        let started = start_waiting_history_jobs(&store);
        let statuses: Vec<HistoryStatus> = started.iter().map(|(_, job)| job.status).collect();
        assert_eq!(started.len(), 1, "manager started more jobs than the limit");
        assert_eq!(statuses, vec![HistoryStatus::Running]);
        store.set_status("manager-a", HistoryStatus::AbortCompleted);
        store.set_status("manager-b", HistoryStatus::AbortCompleted);
        crate::config::set((*previous_cfg).clone());
    }

    // Regression: a database reset must not race a newly claimed job. The
    // reset gate is taken under the same lock as claiming, so a job queued
    // after the reset's active-job check cannot be claimed (and run against
    // the wiped database) until the reset finishes; it stays `Waiting`.
    #[test]
    fn database_reset_gate_defers_newly_claimed_history_job() {
        let store = Arc::new(HistoryJobStore::new());
        let reset_guard = store
            .try_begin_database_reset()
            .expect("reset gate acquired with no active jobs");
        assert!(store.database_reset_in_progress());
        // A second concurrent reset is refused while the gate is held.
        assert!(store.try_begin_database_reset().is_err());

        assert!(store.queue(
            "channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "channel".to_string(),
                ..Default::default()
            },
        ));
        assert!(
            store.start_waiting("channel").is_none(),
            "job was claimed while a database reset was in progress"
        );
        assert_eq!(
            store.get("channel").expect("job").status,
            HistoryStatus::Waiting,
            "deferred job must stay waiting, not be cancelled"
        );

        drop(reset_guard);
        assert!(!store.database_reset_in_progress());
        let claimed = store
            .start_waiting("channel")
            .expect("job claimable after reset finished");
        assert_eq!(claimed.status, HistoryStatus::Running);
        // The mirror race: claimed first, the reset gate is now refused.
        assert!(store.try_begin_database_reset().is_err());
        store.set_status("channel", HistoryStatus::AbortCompleted);
    }

    // Regression for review2 #1: the manager owns its workers and drains
    // them before returning on stop, so shutdown may close the DB afterwards.
    #[tokio::test]
    async fn history_manager_drains_workers_on_stop() {
        let _guard = crate::common::test_support::lock_global_state();
        let store = Arc::new(HistoryJobStore::new());
        store.set(
            "manager-drain".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "manager-drain".to_string(),
                ..Default::default()
            },
        );
        let previous = install_store(&store);
        let (stop_tx, stop_rx) = watch::channel(false);
        let manager = tokio::spawn(run_history_manager(stop_rx));
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop_tx.send(true).expect("send stop");
        tokio::time::timeout(Duration::from_secs(10), manager)
            .await
            .expect("manager did not stop")
            .expect("manager task");
        let status = store.get("manager-drain").expect("job").status;
        restore_store(previous);
        assert_ne!(
            status,
            HistoryStatus::Running,
            "worker was still running when the manager returned"
        );
    }

    // Ported from bugfix_test.go: TestHistoryCachePathCannotEscapeCacheDirectory.
    #[test]
    fn history_cache_path_cannot_escape_cache_directory() {
        let _guard = crate::common::test_support::lock_global_state();
        let base = std::env::temp_dir().join(format!("ddg-history-cache-{}", std::process::id()));
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_history_path = base.to_string_lossy().into_owned();
        crate::config::apply_configuration_paths(&candidate);
        let got = history_cache_file_path("..");
        let contained = crate::common::path_is_within_base(&base, &got);
        crate::config::apply_configuration_paths(&crate::config::Config::default());
        assert!(
            contained,
            "historyCacheFilePath() escaped cache directory: {got:?}"
        );
    }

    // Regression for review #17b: the checkpoint is written through a synced
    // temporary file renamed into place, leaving no partial files behind.
    #[test]
    fn history_cache_write_is_atomic_and_readable() {
        let _guard = crate::common::test_support::lock_global_state();
        let root = tempfile::tempdir().expect("temp root");
        let mut candidate = crate::config::Config::default();
        candidate.overwrite_history_path = root.path().to_string_lossy().into_owned();
        crate::config::apply_configuration_paths(&candidate);

        let cache = HistoryCache {
            latest_archived: "42".to_string(),
            running_before: "43".to_string(),
            ..HistoryCache::default()
        };
        write_history_cache("channel", &cache).expect("write cache");
        let path = history_cache_file_path("channel");
        let bytes = std::fs::read(&path).expect("read cache");
        let parsed: HistoryCache = serde_json::from_slice(&bytes).expect("parse cache");
        let entries = std::fs::read_dir(path.parent().expect("cache parent"))
            .expect("read cache dir")
            .count();

        crate::config::apply_configuration_paths(&crate::config::Config::default());
        assert_eq!(parsed.latest_archived, "42");
        assert_eq!(parsed.running_before, "43");
        assert_eq!(entries, 1, "temporary checkpoint files were left behind");
    }

    // Task 2: one bounded offline integration pass over the real history
    // checkpoint helpers on a persisted cache file (no Discord session,
    // network, or credentials). Mirrors handle_history's page writes: the
    // pre-page running checkpoint, the interrupted-page rewrite of
    // RunningBefore, and completion via complete_incremental_cache.
    #[test]
    fn offline_discord_history_persisted_cache_interrupt_reload_and_promotion() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_cfg = crate::config::get();
        let root = tempfile::tempdir().expect("temp root");
        let mut candidate = (*previous_cfg).clone();
        candidate.overwrite_history_path =
            root.path().join("history").to_string_lossy().into_owned();
        crate::config::apply_configuration_paths(&candidate);

        let channel = "offline-history-channel";
        let incremental = uses_incremental_checkpoint("", "");
        let cache_path = history_cache_file_path(channel);
        std::fs::create_dir_all(cache_path.parent().expect("cache parent"))
            .expect("create history cache dir");
        // Cache file as left by a previous run: scan in progress,
        // checkpoint at 100, resume cursor at the page before 90.
        std::fs::write(
            &cache_path,
            r#"{"Updated":"2024-01-02T03:04:05Z","Running":true,"RunningBefore":"90","CompletedSince":"50","LatestArchived":"100","PendingLatest":""}"#,
        )
        .expect("seed persisted history cache");

        // Existing persisted cache reloads and resumes.
        let mut cache = open_history_cache(channel);
        let existing = cache.clone();
        let existing_resume = checkpoint_resume(&cache);

        // Interrupted page: checkpoint the page cursor before the request,
        // note the page high-water mark (200 > since 100), then rewrite the
        // same cursor on interruption instead of promoting.
        let page_before = existing_resume.before.clone().unwrap_or_default();
        let since_boundary = existing_resume
            .since
            .as_deref()
            .and_then(|since| since.parse::<u64>().ok())
            .unwrap_or(0);
        cache.updated = Some("2024-01-02T03:04:06Z".to_string());
        cache.running = true;
        cache.running_before = page_before.clone();
        write_history_cache(channel, &cache).expect("checkpoint interrupted page");
        let page_first = "200";
        if cache.pending_latest.is_empty()
            && page_first.parse::<u64>().expect("page id") > since_boundary
        {
            cache.pending_latest = page_first.to_string();
        }
        cache.running_before = page_before.clone();
        write_history_cache(channel, &cache).expect("rewrite interrupted page cursor");
        let interrupted = open_history_cache(channel);
        let interrupted_resume = checkpoint_resume(&interrupted);

        // Retry the reloaded page to completion: PendingLatest (200) is
        // promoted to LatestArchived and the running cursor is cleared.
        let mut cache = interrupted.clone();
        cache.updated = Some("2024-01-02T03:04:07Z".to_string());
        cache.running = true;
        cache.running_before = interrupted_resume.before.clone().unwrap_or_default();
        write_history_cache(channel, &cache).expect("checkpoint retried page");
        let completed = complete_incremental_cache(&cache);
        write_history_cache(channel, &completed).expect("write promoted cache");
        let promoted = open_history_cache(channel);
        let promoted_resume = checkpoint_resume(&promoted);

        crate::config::apply_configuration_paths(&*previous_cfg);

        assert!(incremental, "empty range must use incremental checkpoint");
        assert_eq!(existing.latest_archived, "100");
        assert_eq!(existing.running_before, "90");
        assert!(existing.running && existing.pending_latest.is_empty());
        assert_eq!(existing_resume.since.as_deref(), Some("100"));
        assert_eq!(existing_resume.before.as_deref(), Some("90"));

        assert_eq!(
            interrupted.latest_archived, "100",
            "interrupted page must not advance LatestArchived"
        );
        assert_eq!(interrupted.pending_latest, "200");
        assert!(interrupted.running);
        assert_eq!(interrupted.running_before, "90");
        assert_eq!(interrupted_resume.since.as_deref(), Some("100"));
        assert_eq!(interrupted_resume.before.as_deref(), Some("90"));

        assert_eq!(
            promoted.latest_archived, "200",
            "completed page must promote PendingLatest"
        );
        assert!(!promoted.running);
        assert!(promoted.running_before.is_empty() && promoted.pending_latest.is_empty());
        assert!(promoted.updated.is_some());
        assert_eq!(promoted_resume.since.as_deref(), Some("200"));
        assert_eq!(promoted_resume.before, None);
    }

    // Regression for review #9: the checkpoint file must round-trip with the
    // Go cache format (PascalCase keys, time.Time string) and still read the
    // old snake_case files written by earlier Rust builds.
    #[test]
    fn history_cache_uses_go_json_field_names() {
        let cache = HistoryCache {
            updated: Some("2024-01-02T03:04:05Z".to_string()),
            running: true,
            running_before: "111".to_string(),
            completed_since: "222".to_string(),
            latest_archived: "333".to_string(),
            pending_latest: "444".to_string(),
        };
        let json = serde_json::to_value(&cache).expect("serialize cache");
        for key in [
            "Updated",
            "Running",
            "RunningBefore",
            "CompletedSince",
            "LatestArchived",
            "PendingLatest",
        ] {
            assert!(json.get(key).is_some(), "missing Go field {key}: {json}");
        }
        let go_written = serde_json::json!({
            "Updated": "2023-05-06T07:08:09Z",
            "Running": true,
            "RunningBefore": "10",
            "CompletedSince": "20",
            "LatestArchived": "30",
            "PendingLatest": "40"
        });
        let parsed: HistoryCache =
            serde_json::from_value(go_written).expect("Go checkpoint deserializes");
        assert_eq!(parsed.running_before, "10");
        assert_eq!(parsed.latest_archived, "30");
        assert_eq!(parsed.pending_latest, "40");
        assert!(parsed.running);

        let legacy: HistoryCache = serde_json::from_value(serde_json::json!({
            "latest_archived": "99"
        }))
        .expect("legacy checkpoint deserializes");
        assert_eq!(legacy.latest_archived, "99");
    }

    // Regression for legacy checkpoint recovery: Go decodes the checkpoint
    // with encoding/json, which is case-insensitive, treats null as absent,
    // ignores unknown keys, and keeps the last duplicate. An old interrupted
    // scan must still resume from RunningBefore instead of restarting.
    #[test]
    fn legacy_checkpoint_load_and_resume_matches_go_decoder() {
        let legacy: HistoryCache = serde_json::from_value(serde_json::json!({
            "updated": null,
            "RUNNING": true,
            "runningBefore": "150",
            "LatestArchived": "100",
            "CompletedSince": "50",
            "futureField": {"nested": true}
        }))
        .expect("legacy checkpoint deserializes");
        assert!(legacy.running);
        assert_eq!(legacy.running_before, "150");
        assert_eq!(legacy.latest_archived, "100");
        assert_eq!(legacy.completed_since, "50");
        assert_eq!(legacy.updated, None);

        let resume = checkpoint_resume(&legacy);
        assert_eq!(resume.since.as_deref(), Some("100"));
        assert_eq!(resume.before.as_deref(), Some("150"));

        let duplicated: HistoryCache = serde_json::from_str(
            r#"{"Running": true, "RunningBefore": "1", "RunningBefore": "2"}"#,
        )
        .expect("duplicate checkpoint fields deserialize");
        assert_eq!(duplicated.running_before, "2", "last duplicate must win");
    }

    #[test]
    fn checkpoint_resume_requires_running_and_cursor() {
        let not_running = HistoryCache {
            running: false,
            running_before: "150".to_string(),
            ..HistoryCache::default()
        };
        assert_eq!(checkpoint_resume(&not_running).before, None);

        let missing_cursor = HistoryCache {
            running: true,
            ..HistoryCache::default()
        };
        assert_eq!(checkpoint_resume(&missing_cursor).before, None);

        let no_checkpoint = HistoryCache::default();
        assert_eq!(
            checkpoint_resume(&no_checkpoint),
            CheckpointResume::default()
        );
    }

    // CompletedSince is retained only so old cache files unmarshal; Go never
    // uses it as a resume boundary, so a legacy cache must not skip messages.
    #[test]
    fn legacy_completed_since_is_not_a_resume_boundary() {
        let legacy = HistoryCache {
            completed_since: "50".to_string(),
            ..HistoryCache::default()
        };
        assert_eq!(checkpoint_resume(&legacy), CheckpointResume::default());
    }

    // BUGFIX: Go stores Updated as time.Time, so a non-RFC3339 timestamp makes
    // json.Unmarshal reject the whole file and lose the checkpoint. The port
    // keeps it as a string and still recovers the resume cursor.
    #[test]
    fn legacy_checkpoint_with_unparseable_timestamp_still_recovers() {
        let cache: HistoryCache = serde_json::from_value(serde_json::json!({
            "Updated": "not-a-timestamp",
            "Running": true,
            "RunningBefore": "42"
        }))
        .expect("legacy timestamp checkpoint deserializes");
        assert_eq!(cache.updated.as_deref(), Some("not-a-timestamp"));
        assert_eq!(checkpoint_resume(&cache).before.as_deref(), Some("42"));
    }

    // Ported from bugfix_test.go: TestCollectArchivedThreadsPaginates.
    #[test]
    fn collect_archived_threads_paginates() {
        struct TestThread {
            id: &'static str,
            archived: Option<chrono::DateTime<Utc>>,
        }
        impl ArchivedThread for TestThread {
            fn archive_timestamp(&self) -> Option<chrono::DateTime<Utc>> {
                self.archived
            }
        }

        let newer = Utc::now();
        let older = newer - TimeDelta::hours(1);
        let mut calls = 0;
        let threads = collect_archived_threads(|before| {
            calls += 1;
            if calls == 1 {
                assert!(
                    before.is_none(),
                    "first page unexpectedly received a cursor"
                );
                Ok(ArchivedThreadsPage {
                    has_more: true,
                    threads: vec![
                        TestThread {
                            id: "newer",
                            archived: Some(newer),
                        },
                        TestThread {
                            id: "older",
                            archived: Some(older),
                        },
                    ],
                })
            } else {
                assert_eq!(before, Some(older), "second page cursor");
                Ok(ArchivedThreadsPage {
                    has_more: false,
                    threads: vec![TestThread {
                        id: "oldest",
                        archived: None,
                    }],
                })
            }
        })
        .expect("archived threads paginate");
        assert_eq!(calls, 2);
        assert_eq!(threads.len(), 3);
    }

    // Ported from bugfix_test.go: TestSetHistoryJobStatusAndTerminalPriority.
    #[test]
    fn set_history_job_status_and_terminal_priority() {
        let _guard = crate::common::test_support::lock_global_state();
        let store = Arc::new(HistoryJobStore::new());
        store.set(
            "channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                ..Default::default()
            },
        );
        let previous = install_store(&store);
        assert!(set_history_job_status(
            "channel",
            HistoryStatus::ErrorReadMessageHistoryPerms
        ));
        let job = store.get("channel").expect("job");
        restore_store(previous);
        assert_eq!(job.status, HistoryStatus::ErrorReadMessageHistoryPerms);
        assert!(
            job.updated
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                > Duration::ZERO,
            "job update timestamp was not persisted"
        );

        let status = merge_history_terminal_status(
            HistoryStatus::CompletedNoMoreMessages,
            HistoryStatus::ErrorRequesting,
        );
        let status = merge_history_terminal_status(status, HistoryStatus::CompletedToSinceFilter);
        assert_eq!(
            status,
            HistoryStatus::ErrorRequesting,
            "completion overwrote an error status"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditHistoryCancellationCannotBeOverwrittenByWorkerStatus.
    #[test]
    fn history_cancellation_cannot_be_overwritten_by_worker_status() {
        for worker_status in [
            HistoryStatus::Running,
            HistoryStatus::CompletedNoMoreMessages,
            HistoryStatus::ErrorRequesting,
        ] {
            let store = HistoryJobStore::new();
            store.set(
                "channel".to_string(),
                HistoryJob {
                    status: HistoryStatus::Running,
                    ..Default::default()
                },
            );
            let (found, changed) = store.request_cancel("channel");
            assert!(found && changed);
            store.set_status("channel", worker_status);
            let want = if worker_status == HistoryStatus::Running {
                HistoryStatus::AbortRequested
            } else {
                HistoryStatus::AbortCompleted
            };
            assert_eq!(
                store.get("channel").expect("job").status,
                want,
                "worker status {worker_status:?} overwrote cancellation"
            );
        }
    }

    // Ported from audit_round3_test.go:
    // TestHistoryChannelLookupFailsGracefullyWhileDisconnected.
    #[tokio::test]
    async fn history_channel_lookup_fails_gracefully_while_disconnected() {
        let _guard = crate::common::test_support::lock_global_state();
        let store = Arc::new(HistoryJobStore::new());
        store.set(
            "channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Running,
                ..Default::default()
            },
        );
        let previous = install_store(&store);
        let result = handle_history(None, "channel", "", "").await;
        let status = store.get("channel").expect("job").status;
        restore_store(previous);
        assert_eq!(result, -1, "disconnected history result, want error");
        assert_eq!(status, HistoryStatus::ErrorRequesting);
    }

    // Ported from audit_round2_test.go:
    // TestHistoryCancellationSurvivesChannelLookupFailure (job-store half).
    #[test]
    fn history_cancellation_survives_channel_lookup_failure() {
        let store = HistoryJobStore::new();
        store.set(
            "missing-channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Running,
                ..Default::default()
            },
        );
        let (found, changed) = store.request_cancel("missing-channel");
        assert!(
            found && changed,
            "running history job could not be cancelled"
        );
        // The worker reports the channel-lookup failure afterwards.
        store.set_status("missing-channel", HistoryStatus::ErrorRequesting);
        assert_eq!(
            store.get("missing-channel").expect("job").status,
            HistoryStatus::AbortCompleted,
            "channel lookup error erased cancellation"
        );
    }

    // Ported from download_manager_test.go:
    // TestEffectiveHistoryDownloadWorkersHonorsGlobalLimit.
    #[test]
    fn effective_history_download_workers_honors_global_limit() {
        let _guard = crate::common::test_support::lock_global_state();
        let saved = crate::config::get();
        let mut cfg = (*saved).clone();
        cfg.history_download_workers = 20;
        cfg.history_max_jobs = 4;
        cfg.process_limit = 12;
        crate::config::set(cfg);
        let got = effective_history_download_workers();
        crate::config::set((*saved).clone());
        assert_eq!(got, 3);
    }

    // Regression: shutdown cancellation transitions the *current* store
    // state atomically. Updates landing after a snapshot (progress, a
    // worker finishing, a manager claim) must survive — the old
    // snapshot-and-`set` shutdown overwrote them with stale copies.
    #[test]
    fn shutdown_cancel_all_uses_current_state_not_stale_snapshot() {
        let store = HistoryJobStore::new();
        let job = |status: HistoryStatus, key: &str| HistoryJob {
            status,
            target_channel_id: key.to_string(),
            ..Default::default()
        };
        store.set(
            "run-channel".to_string(),
            HistoryJob {
                download_count: 5,
                download_size: 100,
                ..job(HistoryStatus::Running, "run-channel")
            },
        );
        store.set(
            "done-channel".to_string(),
            job(HistoryStatus::Running, "done-channel"),
        );
        store.set(
            "claimed-channel".to_string(),
            job(HistoryStatus::Waiting, "claimed-channel"),
        );
        store.set(
            "wait-channel".to_string(),
            job(HistoryStatus::Waiting, "wait-channel"),
        );
        store.set(
            "err-channel".to_string(),
            job(HistoryStatus::ErrorRequesting, "err-channel"),
        );

        // The stale snapshot the old shutdown loop would have written back.
        let _stale_snapshot = store.snapshot();
        store.set_progress("run-channel", 9, 999);
        store.set_status("done-channel", HistoryStatus::CompletedNoMoreMessages);
        let claimed = store
            .start_waiting("claimed-channel")
            .expect("manager claim");
        assert_eq!(claimed.status, HistoryStatus::Running);

        assert_eq!(store.request_cancel_all_active(), 3);

        let running = store.get("run-channel").expect("job");
        assert_eq!(running.status, HistoryStatus::AbortRequested);
        assert_eq!(
            (running.download_count, running.download_size),
            (9, 999),
            "stale snapshot overwrote worker progress"
        );
        assert_eq!(
            store.get("done-channel").expect("job").status,
            HistoryStatus::CompletedNoMoreMessages,
            "finished job was resurrected to AbortRequested"
        );
        assert_eq!(
            store.get("claimed-channel").expect("job").status,
            HistoryStatus::AbortRequested,
            "just-claimed worker lost its AbortRequested to a stale Waiting"
        );
        assert_eq!(
            store.get("wait-channel").expect("job").status,
            HistoryStatus::AbortCompleted
        );
        assert_eq!(
            store.get("err-channel").expect("job").status,
            HistoryStatus::ErrorRequesting
        );
    }

    // Regression: `handle_history` runs only atomically claimed `Running`
    // jobs. The sole production caller (the history manager) claims via
    // `start_waiting` before spawning, so rejecting `Waiting`, missing,
    // and aborted jobs here changes no production flow — it closes the
    // direct-invocation races where a Waiting-cancel or a database reset
    // landed between a snapshot check and the crawl. Rejection must not
    // mutate the job.
    #[tokio::test]
    async fn handle_history_only_runs_claimed_running_jobs() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_stopping = runtime_is_stopping();
        set_runtime_stopping(false);
        let store = Arc::new(HistoryJobStore::new());
        store.set(
            "waiting-channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "waiting-channel".to_string(),
                ..Default::default()
            },
        );
        store.set(
            "abort-channel".to_string(),
            HistoryJob {
                status: HistoryStatus::AbortRequested,
                ..Default::default()
            },
        );
        store.set(
            "aborted-channel".to_string(),
            HistoryJob {
                status: HistoryStatus::AbortCompleted,
                ..Default::default()
            },
        );
        let previous = install_store(&store);

        assert_eq!(
            handle_history(None, "waiting-channel", "", "").await,
            -1,
            "unclaimed waiting job ran directly"
        );
        assert_eq!(
            store.get("waiting-channel").expect("job").status,
            HistoryStatus::Waiting,
            "deferred job must stay waiting for the manager claim"
        );

        assert_eq!(
            handle_history(None, "missing-channel", "", "").await,
            -1,
            "job with no lifecycle ran"
        );
        assert!(
            store.get("missing-channel").is_none(),
            "missing job was created by a rejected run"
        );

        assert_eq!(handle_history(None, "abort-channel", "", "").await, -1);
        assert_eq!(
            store.get("abort-channel").expect("job").status,
            HistoryStatus::AbortRequested,
            "rejected run erased the pending abort"
        );
        assert!(history_abort_requested("abort-channel"));

        assert_eq!(handle_history(None, "aborted-channel", "", "").await, -1);
        assert_eq!(
            store.get("aborted-channel").expect("job").status,
            HistoryStatus::AbortCompleted
        );

        restore_store(previous);
        set_runtime_stopping(previous_stopping);
    }

    // Regression: the reset gate defers a direct `handle_history` call
    // until the job is claimed, exactly as it defers `start_waiting`. The
    // claimed job (`start_waiting` after the gate drops) proceeds past the
    // gate to the session check, which offline reports ErrorRequesting.
    #[tokio::test]
    async fn reset_gate_defers_direct_handle_history_until_claimed() {
        let _guard = crate::common::test_support::lock_global_state();
        let store = Arc::new(HistoryJobStore::new());
        let previous = install_store(&store);
        let reset_guard = store
            .try_begin_database_reset()
            .expect("reset gate acquired with no active jobs");

        assert!(store.queue(
            "waiting-channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "waiting-channel".to_string(),
                ..Default::default()
            },
        ));
        assert_eq!(
            handle_history(None, "waiting-channel", "", "").await,
            -1,
            "job ran against the database mid-reset"
        );
        assert_eq!(
            store.get("waiting-channel").expect("job").status,
            HistoryStatus::Waiting,
            "deferred job must stay waiting, not be cancelled"
        );

        drop(reset_guard);
        assert!(
            store.start_waiting("waiting-channel").is_some(),
            "job not claimable after reset finished"
        );
        assert_eq!(handle_history(None, "waiting-channel", "", "").await, -1);
        assert_eq!(
            store.get("waiting-channel").expect("job").status,
            HistoryStatus::ErrorRequesting,
            "claimed job did not proceed past the lifecycle gate (offline)"
        );

        restore_store(previous);
    }

    // Regression: abort remains visible to a worker until it exits. The
    // worker's per-channel `set_status(Running)` never erased
    // `AbortRequested` (existing guard, retained), but a terminal worker
    // report converts `AbortRequested -> AbortCompleted` while the worker
    // is still winding down — that conversion must not hide the abort
    // from the worker's remaining polls.
    #[tokio::test]
    async fn abort_remains_visible_to_worker_until_exit() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous_stopping = runtime_is_stopping();
        set_runtime_stopping(false);
        let store = Arc::new(HistoryJobStore::new());
        store.set(
            "channel".to_string(),
            HistoryJob {
                status: HistoryStatus::Running,
                ..Default::default()
            },
        );
        let previous = install_store(&store);

        let (found, changed) = store.request_cancel("channel");
        assert!(found && changed, "running job could not be cancelled");
        assert!(history_abort_requested("channel"));

        store.set_status("channel", HistoryStatus::Running);
        assert_eq!(
            store.get("channel").expect("job").status,
            HistoryStatus::AbortRequested,
            "worker Running report erased the abort"
        );
        assert!(history_abort_requested("channel"));

        store.set_status("channel", HistoryStatus::ErrorRequesting);
        assert_eq!(
            store.get("channel").expect("job").status,
            HistoryStatus::AbortCompleted
        );
        assert!(
            history_abort_requested("channel"),
            "abort became invisible before the worker exited"
        );
        assert!(
            wait_for_history_request_delay("channel", Duration::from_secs(60)).await,
            "request delay did not observe the abort"
        );

        restore_store(previous);
        set_runtime_stopping(previous_stopping);
    }

    // Offline Discord fixture: a two-page history crawl over the real
    // `handle_history` loop, checkpoint file, download handler and SQLite
    // index. Cancellation lands during page two after page one was committed,
    // then a failed page must keep the same checkpoint, and the final retry
    // must not duplicate any stored record.
    #[tokio::test]
    async fn offline_discord_history_cancel_failed_page_and_retry_checkpoint() {
        use crate::offline_discord::{OfflineEnv, message_json, png_bytes};

        let _guard = crate::common::test_support::lock_global_state();
        let previous_stopping = runtime_is_stopping();
        set_runtime_stopping(false);
        let previous_manager = crate::download_manager::current_download_manager();
        crate::download_manager::set_download_manager(None);
        set_archived_threads_api_base(None);

        let env = OfflineEnv::start(|cfg, root| {
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.history_request_count = 2;
            cfg.history_download_workers = 1;
            cfg.process_limit = 1;
            cfg.history_max_jobs = 1;
        })
        .await;
        // The archived-thread lookup uses a raw client, so point it at the
        // loopback fixture as a test-only adapter seam.
        set_archived_threads_api_base(Some(env.discord.base_url.clone()));

        let media = png_bytes();
        let base = env.discord.base_url.clone();
        for id in [400u64, 300, 200, 100] {
            env.discord
                .add_media(&format!("/media/{id}.png"), 200, media.clone());
        }
        let messages = [400u64, 300, 200, 100]
            .into_iter()
            .map(|id| {
                let filename = format!("{id}.png");
                let url = format!("{base}/media/{id}.png");
                message_json(id, 2000, "", &[(&filename, &url, media.len())])
            })
            .collect::<Vec<_>>();
        env.discord.set_messages(2000, messages);

        let store = Arc::new(HistoryJobStore::new());
        let previous_store = install_store(&store);
        let claim = |store: &HistoryJobStore| {
            assert!(store.queue(
                "2000".to_string(),
                HistoryJob {
                    status: HistoryStatus::Waiting,
                    target_channel_id: "2000".to_string(),
                    ..Default::default()
                },
            ));
            assert!(
                store.start_waiting("2000").is_some(),
                "history job was not claimed"
            );
        };

        // Phase 1: cancel while page two is downloading, after page one was
        // already committed to the checkpoint.
        let gate = env.discord.gate_media("/media/200.png");
        claim(&store);
        let task = tokio::spawn(async { handle_history(None, "2000", "", "").await });
        gate.wait_until_requested().await;
        let (found, changed) = store.request_cancel("2000");
        assert!(
            found && changed,
            "running history job could not be cancelled"
        );
        gate.release();
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("history task timed out")
            .expect("history task panicked");

        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::AbortCompleted
        );
        let cache = open_history_cache("2000");
        assert!(cache.running, "cancelled crawl did not keep its checkpoint");
        assert_eq!(cache.running_before, "300", "page-one cursor was not kept");
        assert_eq!(cache.latest_archived, "");
        assert_eq!(cache.pending_latest, "400");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            3,
            "page one plus the gated file should be stored, the aborted one not"
        );

        // Phase 2: a failed page keeps the same committed checkpoint.
        env.discord.set_media_status("/media/100.png", 500);
        claim(&store);
        let downloaded = handle_history(None, "2000", "", "").await;
        assert_eq!(downloaded, 0, "failed retry downloaded something");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::ErrorDownloading
        );
        let cache = open_history_cache("2000");
        assert!(cache.running);
        assert_eq!(cache.running_before, "300");
        assert_eq!(cache.latest_archived, "");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            3,
            "failed page advanced or duplicated the index"
        );

        // Phase 3: retry from the reloaded checkpoint; only the missing file
        // is downloaded and the completed scan promotes the checkpoint.
        env.discord.set_media_status("/media/100.png", 200);
        claim(&store);
        let downloaded = handle_history(None, "2000", "", "").await;
        assert_eq!(downloaded, 1, "retry downloaded more than the missing file");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::CompletedNoMoreMessages
        );
        let cache = open_history_cache("2000");
        assert!(
            !cache.running,
            "completed crawl left the checkpoint running"
        );
        assert_eq!(cache.latest_archived, "400");
        assert_eq!(cache.pending_latest, "");
        assert_eq!(cache.running_before, "");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            4,
            "retry duplicated stored downloads"
        );
        assert!(env.downloads_dir().join("100.png").exists());

        let requests = env.discord.message_requests();
        assert!(
            requests.iter().any(|request| request.before == Some(300)),
            "resume did not use the committed checkpoint cursor: {requests:?}"
        );

        set_archived_threads_api_base(None);
        restore_store(previous_store);
        crate::download_manager::set_download_manager(previous_manager);
        set_runtime_stopping(previous_stopping);
    }

    // Offline Discord regression: runtime shutdown landing DURING a gated
    // media request. The cancel regression above cancels through the job
    // store only; this one also raises the runtime-stopping flag, cancels
    // every active job, and stops the history manager (the
    // history-relevant signals of `run_shutdown` in main.rs, which then
    // drains its workers) while the gated `/media/200.png` download is in
    // flight. Page one (400, 300) is already committed, so the checkpoint
    // must stay at RunningBefore=300 with the gated file stored exactly
    // once and 100.png untouched; after the shutdown latch is cleared, a
    // retry must resume from 300 and finish without duplicating either.
    // `signal_background_stop` is deliberately not raised: it is a
    // one-way process latch with no reset, so raising it would poison
    // every later download in this test binary.
    #[tokio::test]
    async fn offline_discord_history_runtime_shutdown_during_gated_media_keeps_cursor_and_retry() {
        use crate::offline_discord::{OfflineEnv, message_json, png_bytes};

        let _guard = crate::common::test_support::lock_global_state();
        let env = OfflineEnv::start(|cfg, root| {
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.history_request_count = 2;
            cfg.history_download_workers = 1;
            cfg.process_limit = 1;
            cfg.history_max_jobs = 1;
            cfg.history_manager_rate = 1;
        })
        .await;

        let media = png_bytes();
        let base = env.discord.base_url.clone();
        for id in [400u64, 300, 200, 100] {
            env.discord
                .add_media(&format!("/media/{id}.png"), 200, media.clone());
        }
        let messages = [400u64, 300, 200, 100]
            .into_iter()
            .map(|id| {
                let filename = format!("{id}.png");
                let url = format!("{base}/media/{id}.png");
                message_json(id, 2000, "", &[(&filename, &url, media.len())])
            })
            .collect::<Vec<_>>();
        env.discord.set_messages(2000, messages);

        let store = Arc::new(HistoryJobStore::new());
        // Restores the previous store, download manager, and runtime
        // stopping flag on drop (including panic); the latch and manager
        // installed here are cleared so the manager loop can claim below.
        let _globals = OfflineHistoryGlobals::install(&store);
        // The archived-thread lookup uses a raw client, so point it at the
        // loopback fixture as a test-only adapter seam.
        set_archived_threads_api_base(Some(env.discord.base_url.clone()));

        let claim = |store: &HistoryJobStore| {
            assert!(store.queue(
                "2000".to_string(),
                HistoryJob {
                    status: HistoryStatus::Waiting,
                    target_channel_id: "2000".to_string(),
                    ..Default::default()
                },
            ));
            assert!(
                store.start_waiting("2000").is_some(),
                "history job was not claimed"
            );
        };

        // Phase 1: queue the job for the manager to claim itself, let page
        // one commit and page two block on the gated media request, then
        // shut the runtime down mid-request.
        assert!(store.queue(
            "2000".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "2000".to_string(),
                ..Default::default()
            },
        ));
        let gate = env.discord.gate_media("/media/200.png");
        let (stop_tx, stop_rx) = watch::channel(false);
        let manager = tokio::spawn(run_history_manager(stop_rx));
        let manager_abort = manager.abort_handle();
        if tokio::time::timeout(Duration::from_secs(10), gate.wait_until_requested())
            .await
            .is_err()
        {
            gate.release();
            manager_abort.abort();
            panic!("gated media request /media/200.png never arrived");
        }

        set_runtime_stopping(true);
        let cancelled = store.request_cancel_all_active();
        let abort_visible = history_abort_requested("2000");
        let _ = stop_tx.send_replace(true);
        gate.release();
        match tokio::time::timeout(Duration::from_secs(30), manager).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => panic!("history manager panicked during shutdown drain: {error}"),
            Err(_) => {
                manager_abort.abort();
                panic!("history manager did not drain its worker on shutdown");
            }
        }

        assert!(runtime_is_stopping());
        assert_eq!(cancelled, 1, "shutdown did not cancel the running job");
        assert!(abort_visible, "shutdown abort was not visible mid-request");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::AbortCompleted
        );
        let cache = open_history_cache("2000");
        assert!(cache.running, "shutdown crawl did not keep its checkpoint");
        assert_eq!(
            cache.running_before, "300",
            "committed page-one cursor moved"
        );
        assert_eq!(cache.latest_archived, "");
        assert_eq!(cache.pending_latest, "400");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            3,
            "page one plus the gated file should be stored, the aborted one not"
        );
        assert!(env.downloads_dir().join("200.png").exists());
        assert!(!env.downloads_dir().join("100.png").exists());

        // Phase 2: clear the shutdown latch (a fresh runtime) and retry
        // from the committed cursor; only 100.png is missing.
        set_runtime_stopping(false);
        claim(&store);
        let downloaded = tokio::time::timeout(
            Duration::from_secs(30),
            handle_history(None, "2000", "", ""),
        )
        .await
        .expect("retry history task timed out");
        assert_eq!(downloaded, 1, "retry downloaded more than the missing file");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::CompletedNoMoreMessages
        );
        let cache = open_history_cache("2000");
        assert!(
            !cache.running,
            "completed retry left the checkpoint running"
        );
        assert_eq!(cache.latest_archived, "400");
        assert_eq!(cache.pending_latest, "");
        assert_eq!(cache.running_before, "");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            4,
            "retry duplicated stored downloads"
        );
        for id in [400u64, 300, 200, 100] {
            assert!(
                env.downloads_dir().join(format!("{id}.png")).exists(),
                "file {id}.png is missing after retry"
            );
        }

        let requests = env.discord.message_requests();
        let resumed_at_committed_cursor = requests
            .iter()
            .filter(|request| request.before == Some(300))
            .count();
        assert!(
            resumed_at_committed_cursor >= 2,
            "shutdown page and retry must both use the committed cursor 300: {requests:?}"
        );
        // `_globals` restores the previous store, download manager, and
        // runtime-stopping flag here (also on panic above).
    }

    // Offline Discord regression: a SQLite write failure while storing a
    // history page must not advance past the last committed cursor. Page
    // one (400, 300) commits, page two (200, 100) fails at the download
    // index insert, and the checkpoint must stay at RunningBefore=300
    // (not the failing page's end) with no records or files for page two.
    // Dropping the failure and retrying from that cursor must converge:
    // only the missing files are stored, exactly once, and the scan
    // completes and promotes the checkpoint. The failure is injected the
    // same way database.rs tests do it — a BEFORE INSERT trigger raising
    // ABORT — installed here through a short-lived second rusqlite
    // connection from test code only; no production seam is widened.
    #[tokio::test]
    async fn offline_discord_history_sqlite_write_failure_keeps_cursor_and_retry_converges() {
        use crate::offline_discord::{OfflineEnv, message_json, png_bytes};

        let _guard = crate::common::test_support::lock_global_state();
        let previous_stopping = runtime_is_stopping();
        set_runtime_stopping(false);
        let previous_manager = crate::download_manager::current_download_manager();
        crate::download_manager::set_download_manager(None);
        set_archived_threads_api_base(None);

        let env = OfflineEnv::start(|cfg, root| {
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.history_request_count = 2;
            cfg.history_download_workers = 1;
            cfg.process_limit = 1;
            cfg.history_max_jobs = 1;
        })
        .await;
        // The archived-thread lookup uses a raw client, so point it at the
        // loopback fixture as a test-only adapter seam.
        set_archived_threads_api_base(Some(env.discord.base_url.clone()));

        let media = png_bytes();
        let base = env.discord.base_url.clone();
        for id in [400u64, 300, 200, 100] {
            env.discord
                .add_media(&format!("/media/{id}.png"), 200, media.clone());
        }
        let messages = [400u64, 300, 200, 100]
            .into_iter()
            .map(|id| {
                let filename = format!("{id}.png");
                let url = format!("{base}/media/{id}.png");
                message_json(id, 2000, "", &[(&filename, &url, media.len())])
            })
            .collect::<Vec<_>>();
        env.discord.set_messages(2000, messages);

        let store = Arc::new(HistoryJobStore::new());
        let previous_store = install_store(&store);
        let claim = |store: &HistoryJobStore| {
            assert!(store.queue(
                "2000".to_string(),
                HistoryJob {
                    status: HistoryStatus::Waiting,
                    target_channel_id: "2000".to_string(),
                    ..Default::default()
                },
            ));
            assert!(
                store.start_waiting("2000").is_some(),
                "history job was not claimed"
            );
        };

        // Inject the SQLite write failure for page two only, through a
        // second short-lived connection to the same database file.
        let run_sqlite_sql = |sql: &str, what: &str| {
            let connection = rusqlite::Connection::open(crate::database::sqlite_database_path())
                .unwrap_or_else(|err| panic!("{what}: open sqlite database: {err}"));
            connection
                .execute_batch(sql)
                .unwrap_or_else(|err| panic!("{what}: {err}"));
        };
        run_sqlite_sql(
            "PRAGMA busy_timeout = 5000;
             CREATE TRIGGER IF NOT EXISTS ddg_test_fail_history_page2_insert
             BEFORE INSERT ON downloads
             WHEN NEW.url LIKE '%/200.png%' OR NEW.url LIKE '%/100.png%'
             BEGIN SELECT RAISE(ABORT, 'simulated SQLite write failure'); END;",
            "install sqlite write-failure trigger",
        );

        // Phase 1: page one commits; storing page two fails in SQLite, so
        // the crawl stops incomplete at the last committed cursor.
        claim(&store);
        let downloaded = handle_history(None, "2000", "", "").await;
        assert_eq!(downloaded, 2, "only the committed page should download");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::ErrorDownloading
        );
        let cache = open_history_cache("2000");
        assert!(
            cache.running,
            "failed crawl must keep its checkpoint running"
        );
        assert_eq!(
            cache.running_before, "300",
            "sqlite failure advanced past the last committed cursor"
        );
        assert_eq!(cache.latest_archived, "");
        assert_eq!(cache.pending_latest, "400");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            2,
            "sqlite failure stored part of the failing page"
        );
        for id in [200u64, 100] {
            let url = format!("{base}/media/{id}.png");
            assert!(
                !crate::database::db_has_download(&url, "2000"),
                "failed page-two insert for {id} was indexed"
            );
            assert!(
                !env.downloads_dir().join(format!("{id}.png")).exists(),
                "untracked page-two file {id}.png was left behind"
            );
        }
        for id in [400u64, 300] {
            assert!(
                env.downloads_dir().join(format!("{id}.png")).exists(),
                "committed page-one file {id}.png is missing"
            );
        }

        // Phase 2: remove the failure and retry from the committed
        // cursor; only the missing files are stored, once each, and the
        // completed scan promotes the checkpoint.
        run_sqlite_sql(
            "PRAGMA busy_timeout = 5000;
             DROP TRIGGER IF EXISTS ddg_test_fail_history_page2_insert;",
            "remove sqlite write-failure trigger",
        );
        claim(&store);
        let downloaded = handle_history(None, "2000", "", "").await;
        assert_eq!(downloaded, 2, "retry should download only the missing page");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::CompletedNoMoreMessages
        );
        let cache = open_history_cache("2000");
        assert!(
            !cache.running,
            "completed retry left the checkpoint running"
        );
        assert_eq!(cache.latest_archived, "400");
        assert_eq!(cache.pending_latest, "");
        assert_eq!(cache.running_before, "");
        assert_eq!(
            crate::database::db_download_count_by_channel("2000"),
            4,
            "retry duplicated stored downloads"
        );
        for id in [400u64, 300, 200, 100] {
            assert!(
                env.downloads_dir().join(format!("{id}.png")).exists(),
                "file {id}.png is missing after retry"
            );
        }
        for id in [200u64, 100] {
            let url = format!("{base}/media/{id}.png");
            assert!(
                crate::database::db_has_download(&url, "2000"),
                "retried insert for {id} was not indexed"
            );
        }

        let requests = env.discord.message_requests();
        let resumed_at_committed_cursor = requests
            .iter()
            .filter(|request| request.before == Some(300))
            .count();
        assert!(
            resumed_at_committed_cursor >= 2,
            "retry did not resume from the committed checkpoint cursor: {requests:?}"
        );

        set_archived_threads_api_base(None);
        restore_store(previous_store);
        crate::download_manager::set_download_manager(previous_manager);
        set_runtime_stopping(previous_stopping);
    }

    // Focused failed-restart regression: a persisted running checkpoint
    // (RunningBefore=300, PendingLatest=400) is restarted with no Discord
    // session. The real claimed `handle_history` must fail with
    // ErrorRequesting without touching the checkpoint file, and a retry
    // with the working fixture must resume at 300 instead of restarting.
    #[tokio::test]
    async fn offline_discord_history_failed_restart_preserves_checkpoint_and_retry_resumes() {
        use crate::offline_discord::{OfflineEnv, message_json, png_bytes};

        let _guard = crate::common::test_support::lock_global_state();
        let env = OfflineEnv::start(|cfg, root| {
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.history_request_count = 2;
            cfg.history_download_workers = 1;
            cfg.process_limit = 1;
            cfg.history_max_jobs = 1;
        })
        .await;

        let media = png_bytes();
        let base = env.discord.base_url.clone();
        for id in [400u64, 300, 200, 100] {
            env.discord
                .add_media(&format!("/media/{id}.png"), 200, media.clone());
        }
        let messages = [400u64, 300, 200, 100]
            .into_iter()
            .map(|id| {
                let filename = format!("{id}.png");
                let url = format!("{base}/media/{id}.png");
                message_json(id, 2000, "", &[(&filename, &url, media.len())])
            })
            .collect::<Vec<_>>();
        env.discord.set_messages(2000, messages);

        let store = Arc::new(HistoryJobStore::new());
        let _globals = OfflineHistoryGlobals::install(&store);
        set_archived_threads_api_base(Some(env.discord.base_url.clone()));

        // Seed a valid persisted running checkpoint, as left by an
        // interrupted scan whose latest page (400) is not yet promoted.
        let seeded = HistoryCache {
            updated: Some("2024-01-02T03:04:05Z".to_string()),
            running: true,
            running_before: "300".to_string(),
            latest_archived: String::new(),
            pending_latest: "400".to_string(),
            ..HistoryCache::default()
        };
        write_history_cache("2000", &seeded).expect("seed persisted running checkpoint");
        let cache_path = history_cache_file_path("2000");
        let seeded_bytes = std::fs::read(&cache_path).expect("read seeded checkpoint");
        let reloaded = open_history_cache("2000");
        assert!(reloaded.running);
        assert_eq!(reloaded.running_before, "300");
        assert_eq!(reloaded.pending_latest, "400");

        let claim = |store: &HistoryJobStore| {
            assert!(store.queue(
                "2000".to_string(),
                HistoryJob {
                    status: HistoryStatus::Waiting,
                    target_channel_id: "2000".to_string(),
                    ..Default::default()
                },
            ));
            assert!(
                store.start_waiting("2000").is_some(),
                "history job was not claimed"
            );
        };

        // Failed restart: no Discord session, so the claimed job errors
        // before any REST request and must not rewrite the checkpoint.
        crate::discord::clear_test_session();
        assert!(!crate::discord::discord_session_available());
        claim(&store);
        let result = handle_history(None, "2000", "", "").await;
        assert_eq!(result, -1, "restart without a session must fail");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::ErrorRequesting
        );
        assert_eq!(
            std::fs::read(&cache_path).expect("read checkpoint after failure"),
            seeded_bytes,
            "failed restart rewrote the persisted checkpoint"
        );
        let cache = open_history_cache("2000");
        assert!(cache.running, "failed restart lost the running checkpoint");
        assert_eq!(cache.running_before, "300");
        assert_eq!(cache.latest_archived, "");
        assert_eq!(cache.pending_latest, "400");
        assert_eq!(cache.updated.as_deref(), Some("2024-01-02T03:04:05Z"));
        assert!(
            env.discord.message_requests().is_empty(),
            "failed restart issued REST requests without a session"
        );
        assert_eq!(crate::database::db_download_count_by_channel("2000"), 0);

        // Retry with the working fixture: resumes at the preserved cursor
        // (only 200/100 are missing) and promotes the checkpoint.
        env.discord.install_session();
        claim(&store);
        let downloaded = tokio::time::timeout(
            Duration::from_secs(30),
            handle_history(None, "2000", "", ""),
        )
        .await
        .expect("retry history task timed out");
        assert_eq!(downloaded, 2, "retry did not resume at the saved cursor");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::CompletedNoMoreMessages
        );
        let cache = open_history_cache("2000");
        assert!(
            !cache.running,
            "completed retry left the checkpoint running"
        );
        assert_eq!(cache.latest_archived, "400");
        assert_eq!(cache.pending_latest, "");
        assert_eq!(cache.running_before, "");
        assert_eq!(crate::database::db_download_count_by_channel("2000"), 2);
        for id in [200u64, 100] {
            assert!(
                env.downloads_dir().join(format!("{id}.png")).exists(),
                "file {id}.png is missing after retry"
            );
        }
        for id in [400u64, 300] {
            assert!(
                !env.downloads_dir().join(format!("{id}.png")).exists(),
                "retry restarted from the top instead of resuming at 300"
            );
        }
        let requests = env.discord.message_requests();
        assert!(
            requests.iter().any(|request| request.before == Some(300)),
            "retry did not use the preserved cursor: {requests:?}"
        );
        assert!(
            requests.iter().all(|request| request.before.is_some()),
            "retry restarted without a cursor: {requests:?}"
        );
        // `_globals`/`env` restore the store, manager, config and session
        // on drop (also on panic above).
    }

    // Offline Discord regression: a pre-HTTP checkpoint that cannot be
    // persisted must stop as ErrorDownloading before any message request.
    // The fixture's history cache path is a regular file, so creating the
    // checkpoint directory fails before the REST call.
    #[tokio::test]
    async fn offline_discord_history_pre_http_checkpoint_failure_stops_before_message_requests() {
        use crate::offline_discord::{OfflineEnv, message_json};

        let _guard = crate::common::test_support::lock_global_state();
        let env = OfflineEnv::start(|cfg, root| {
            let cache_file = root.join("history-cache-file");
            std::fs::write(&cache_file, b"not a directory").expect("create history cache file");
            cfg.overwrite_history_path = cache_file.to_string_lossy().into_owned();
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
            cfg.history_request_count = 2;
            cfg.history_download_workers = 1;
            cfg.process_limit = 1;
            cfg.history_max_jobs = 1;
        })
        .await;
        env.discord
            .set_messages(2000, vec![message_json(100, 2000, "", &[])]);

        let store = Arc::new(HistoryJobStore::new());
        let _globals = OfflineHistoryGlobals::install(&store);
        set_archived_threads_api_base(Some(env.discord.base_url.clone()));
        assert!(
            history_cache_file_path("2000")
                .parent()
                .expect("history cache parent")
                .is_file(),
            "test setup must point the history cache at a regular file"
        );

        assert!(store.queue(
            "2000".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "2000".to_string(),
                ..Default::default()
            },
        ));
        assert!(
            store.start_waiting("2000").is_some(),
            "history job was not claimed"
        );
        let downloaded = tokio::time::timeout(
            Duration::from_secs(30),
            handle_history(None, "2000", "", ""),
        )
        .await
        .expect("history task timed out");
        assert_eq!(downloaded, 0);
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::ErrorDownloading
        );
        assert!(
            env.discord.message_requests().is_empty(),
            "checkpoint failure issued REST message requests: {:?}",
            env.discord.message_requests()
        );
        // `_globals`/`env` restore the store, manager, config and session
        // on drop (also on panic above).
    }

    // Offline Discord regression: a completion checkpoint that cannot be
    // committed after a successful short page must never report
    // Completed*. The pre-page checkpoint is written normally, then the
    // checkpoint file inside the tempdir is replaced by a directory while
    // the first media download is gated, so the atomic rename of the
    // completed cache deterministically fails.
    #[tokio::test]
    async fn offline_discord_history_completion_checkpoint_failure_never_reports_completed() {
        use crate::offline_discord::{OfflineEnv, message_json, png_bytes};

        let _guard = crate::common::test_support::lock_global_state();
        let env = OfflineEnv::start(|cfg, root| {
            cfg.channels = vec![crate::config::Source {
                channel_id: "2000".to_string(),
                destination: root.join("downloads").to_string_lossy().into_owned(),
                ..Default::default()
            }];
            // A short page (2 < 10) takes the completion-commit branch.
            cfg.history_request_count = 10;
            cfg.history_download_workers = 1;
            cfg.process_limit = 1;
            cfg.history_max_jobs = 1;
        })
        .await;

        let media = png_bytes();
        let base = env.discord.base_url.clone();
        for id in [400u64, 300] {
            env.discord
                .add_media(&format!("/media/{id}.png"), 200, media.clone());
        }
        let messages = [400u64, 300]
            .into_iter()
            .map(|id| {
                let filename = format!("{id}.png");
                let url = format!("{base}/media/{id}.png");
                message_json(id, 2000, "", &[(&filename, &url, media.len())])
            })
            .collect::<Vec<_>>();
        env.discord.set_messages(2000, messages);

        let store = Arc::new(HistoryJobStore::new());
        let _globals = OfflineHistoryGlobals::install(&store);
        set_archived_threads_api_base(Some(env.discord.base_url.clone()));

        assert!(store.queue(
            "2000".to_string(),
            HistoryJob {
                status: HistoryStatus::Waiting,
                target_channel_id: "2000".to_string(),
                ..Default::default()
            },
        ));
        assert!(
            store.start_waiting("2000").is_some(),
            "history job was not claimed"
        );

        let gate = env.discord.gate_media("/media/400.png");
        let task = tokio::spawn(async { handle_history(None, "2000", "", "").await });
        let task_abort = task.abort_handle();
        if tokio::time::timeout(Duration::from_secs(10), gate.wait_until_requested())
            .await
            .is_err()
        {
            gate.release();
            task_abort.abort();
            panic!("gated media request /media/400.png never arrived");
        }

        let cache_path = history_cache_file_path("2000");
        assert!(
            cache_path.is_file(),
            "pre-page checkpoint must exist before the gated download: {cache_path:?}"
        );
        std::fs::remove_file(&cache_path).expect("remove checkpoint file for sabotage");
        std::fs::create_dir(&cache_path).expect("replace checkpoint file with a directory");
        gate.release();

        let downloaded = tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("history task timed out")
            .expect("history task panicked");
        assert_eq!(downloaded, 2, "both downloads completed before the commit");
        assert_eq!(
            store.get("2000").expect("job").status,
            HistoryStatus::ErrorDownloading,
            "failed completion checkpoint must not report Completed*"
        );
        assert!(
            cache_path.is_dir(),
            "completion checkpoint target must be the sabotage directory"
        );
        let cache = open_history_cache("2000");
        assert_eq!(
            cache.latest_archived, "",
            "completion checkpoint was persisted despite the rename failure"
        );
        assert_eq!(crate::database::db_download_count_by_channel("2000"), 2);
        let _ = std::fs::remove_dir(&cache_path);
        // `_globals`/`env` restore the store, manager, config and session
        // on drop (also on panic above).
    }
}
