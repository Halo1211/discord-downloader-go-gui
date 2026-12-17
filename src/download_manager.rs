//! Bounded asynchronous worker queue for real-time downloads.
//!
//! Port of `download_manager.go`. The Go manager is a fixed set of goroutines
//! draining a buffered channel; here it is a fixed set of Tokio tasks draining
//! a bounded `mpsc` channel. Behaviour that matters is preserved:
//!
//! * submissions are coalesced per `channel + NUL + normalized URL`; a second
//!   request for an in-flight key returns success without running the job;
//! * the queue is bounded, so producers wait for capacity instead of growing
//!   memory without limit;
//! * history batches share the same reservation map but run their own workers,
//!   waiting for a busy key to be released (with a 250 ms poll, like Go);
//! * stopping marks the manager as stopped, waits for blocked submitters,
//!   drains the queue, and waits for reservations to be released.
//!
//! The manager is deliberately independent of the concrete download request
//! type: a job is a `FnOnce() -> Future`, so the download and history modules
//! can submit work without creating a module cycle.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::FutureExt as _;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::database::{db_has_download, normalize_download_url};

/// Channel used for requests that have no Discord message or channel.
pub const DEFAULT_CHANNEL_ID: &str = "0";

/// Type of the future produced by a queued job.
pub type DownloadFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
/// A unit of queued work.
pub type DownloadJob = Box<dyn FnOnce() -> DownloadFuture + Send + 'static>;

struct QueuedJob {
    key: String,
    job: DownloadJob,
}

/// Releases an in-flight key even if the worker task unwinds.
struct InFlightGuard {
    manager: Arc<DownloadManager>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.manager.release_key(&self.key);
    }
}

/// Tracks one submission that reserved a key and counted itself as a
/// submitter. A successful send hands the reservation to the worker's
/// [`InFlightGuard`], so this guard then only maintains the submitter count.
/// If the send never completes -- including when the submit future is
/// cancelled while blocked on a full queue -- the guard releases the
/// reservation as well, so a cancelled submit cannot block the key or hang
/// shutdown.
struct SubmitGuard<'a> {
    manager: &'a DownloadManager,
    key: String,
    enqueued: bool,
}

impl Drop for SubmitGuard<'_> {
    fn drop(&mut self) {
        if !self.enqueued {
            self.manager.release_key(&self.key);
        }
        self.manager.submitters.fetch_sub(1, Ordering::AcqRel);
        self.manager.submitter_notify.notify_waiters();
    }
}

/// Snapshot returned by [`DownloadManager::stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadManagerStats {
    pub workers: usize,
    pub queued: usize,
    pub in_flight: usize,
    pub stopped: bool,
}

#[derive(Default)]
struct Inner {
    in_flight: HashSet<String>,
    finished: HashMap<String, Arc<Notify>>,
    stopped: bool,
}

/// Bounded real-time download queue.
pub struct DownloadManager {
    workers: usize,
    sender: Mutex<Option<mpsc::Sender<QueuedJob>>>,
    receiver: AsyncMutex<mpsc::Receiver<QueuedJob>>,
    inner: Mutex<Inner>,
    worker_handles: Mutex<Vec<JoinHandle<()>>>,
    submitters: AtomicUsize,
    submitter_notify: Notify,
    active_count: watch::Sender<usize>,
}

impl DownloadManager {
    /// Starts a manager with `workers` tasks and a queue of `queue_size`.
    ///
    /// Does not publish the manager globally; use [`start_download_manager`]
    /// for that. Must be called from within a Tokio runtime.
    pub fn start(workers: usize, queue_size: usize) -> Result<Arc<Self>> {
        let workers = workers.max(1);
        let queue_size = queue_size.max(workers);
        let runtime = tokio::runtime::Handle::try_current()
            .context("download manager requires an active Tokio runtime")?;
        let (sender, receiver) = mpsc::channel(queue_size);
        let (active_count, _) = watch::channel(0usize);
        let manager = Arc::new(Self {
            workers,
            sender: Mutex::new(Some(sender)),
            receiver: AsyncMutex::new(receiver),
            inner: Mutex::new(Inner::default()),
            worker_handles: Mutex::new(Vec::with_capacity(workers)),
            submitters: AtomicUsize::new(0),
            submitter_notify: Notify::new(),
            active_count,
        });
        for _ in 0..workers {
            let worker = Arc::clone(&manager);
            let handle = runtime.spawn(async move { worker.worker_loop().await });
            manager.worker_handles.lock().push(handle);
        }
        info!("download manager started with {workers} worker(s) and queue size {queue_size}");
        Ok(manager)
    }

    async fn worker_loop(self: Arc<Self>) {
        loop {
            let job = {
                // Only one task may wait on the receiver at a time; the others
                // queue on the mutex and pick up the next item immediately.
                let mut receiver = self.receiver.lock().await;
                receiver.recv().await
            };
            let Some(QueuedJob { key, job }) = job else {
                break;
            };
            // BUGFIX(final #7): a panicking download used to abort the worker task and
            // leak its in-flight key, which blocked the URL for the lifetime of
            // the manager. Catch the panic, release the key and keep serving.
            //
            // BUGFIX(review3 #9): the closure that *builds* the future ran
            // before `catch_unwind`, so a panic there still killed the worker
            // and leaked the key. Construct and poll inside the guarded async
            // block, and release the key from a drop guard.
            let guard = InFlightGuard {
                manager: Arc::clone(&self),
                key,
            };
            if std::panic::AssertUnwindSafe(async {
                let future = job();
                future.await
            })
            .catch_unwind()
            .await
            .is_err()
            {
                error!("Download worker panicked while processing {:?}", guard.key);
            }
            drop(guard);
        }
    }

    /// Queues a job, coalescing with an identical URL in the same channel.
    ///
    /// Returns `false` when the manager is stopped, `true` when the job was
    /// queued or an identical job is already queued/running.
    pub async fn submit<F, Fut>(&self, input_url: &str, channel_id: &str, job: F) -> bool
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let key = download_queue_key(input_url, channel_id);
        let sender = {
            let sender_guard = self.sender.lock();
            let Some(sender) = sender_guard.as_ref() else {
                return false;
            };
            let mut inner = self.inner.lock();
            if inner.stopped {
                return false;
            }
            if inner.in_flight.contains(&key) {
                return true;
            }
            inner.in_flight.insert(key.clone());
            inner.finished.insert(key.clone(), Arc::new(Notify::new()));
            self.submitters.fetch_add(1, Ordering::AcqRel);
            // Publish while still holding the in-flight lock so observers can
            // never see an active count that is newer/older than the state it
            // describes (concurrent submit/release used to reorder these).
            let in_flight = inner.in_flight.len();
            self.active_count.send_replace(in_flight);
            sender.clone()
        };

        let mut guard = SubmitGuard {
            manager: self,
            key: key.clone(),
            enqueued: false,
        };
        let job: DownloadJob = Box::new(move || -> DownloadFuture { Box::pin(job()) });
        let delivered = sender.send(QueuedJob { key, job }).await.is_ok();
        if delivered {
            // The worker's InFlightGuard now owns the reservation.
            guard.enqueued = true;
            true
        } else {
            // The channel closed underneath us; the guard undoes the
            // reservation when it drops.
            false
        }
    }

    /// Reserves a key without queueing work (history batches run their own
    /// workers but must respect real-time in-flight downloads).
    pub fn reserve(&self, input_url: &str, channel_id: &str) -> bool {
        let key = download_queue_key(input_url, channel_id);
        let mut inner = self.inner.lock();
        if inner.stopped || inner.in_flight.contains(&key) {
            return false;
        }
        inner.in_flight.insert(key.clone());
        inner.finished.insert(key, Arc::new(Notify::new()));
        // Publish under the in-flight lock; see `submit`.
        let in_flight = inner.in_flight.len();
        self.active_count.send_replace(in_flight);
        true
    }

    /// Releases a reservation made by [`reserve`](Self::reserve).
    pub fn release(&self, input_url: &str, channel_id: &str) {
        self.release_key(&download_queue_key(input_url, channel_id));
    }

    fn release_key(&self, key: &str) {
        let mut inner = self.inner.lock();
        let existed = inner.in_flight.remove(key);
        if let Some(note) = inner.finished.remove(key) {
            note.notify_waiters();
        }
        // Publish under the in-flight lock; see `submit`.
        if existed {
            let in_flight = inner.in_flight.len();
            self.active_count.send_replace(in_flight);
        }
    }

    /// Waits until `input_url`/`channel_id` can be reserved, mirroring the
    /// `runHistoryDownload` loop. Returns `None` when the manager stops or the
    /// caller's abort predicate turns true.
    pub async fn acquire_history_slot(
        self: &Arc<Self>,
        input_url: &str,
        channel_id: &str,
        aborted: impl Fn() -> bool,
    ) -> Option<HistorySlot> {
        let key = download_queue_key(input_url, channel_id);
        loop {
            // BUGFIX: cancellation must win even when the key is immediately free.
            if aborted() || background_stop_requested() {
                return None;
            }
            if self.reserve(input_url, channel_id) {
                return Some(HistorySlot {
                    manager: Arc::clone(self),
                    key,
                });
            }
            let (stopped, note) = {
                let inner = self.inner.lock();
                (inner.stopped, inner.finished.get(&key).cloned())
            };
            if stopped || aborted() || background_stop_requested() {
                return None;
            }
            let Some(note) = note else {
                // BUGFIX(final #8): Go's runHistoryDownload `continue`s without waiting
                // when the finished entry disappeared between the reservation
                // attempt and the lookup, which spins a core. Yield instead.
                tokio::task::yield_now().await;
                continue;
            };
            tokio::select! {
                _ = note.notified() => {}
                _ = wait_for_background_stop() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    /// True while the key is queued, running or reserved.
    pub fn is_in_flight(&self, input_url: &str, channel_id: &str) -> bool {
        self.inner
            .lock()
            .in_flight
            .contains(&download_queue_key(input_url, channel_id))
    }

    /// Marks the manager stopped, drains queued jobs and waits for reservations.
    ///
    /// Safe to call more than once; subsequent calls only wait for outstanding
    /// reservations, exactly like the Go `stopAndWait`.
    pub async fn stop_and_wait(&self) {
        self.inner.lock().stopped = true;

        // Let blocked producers finish their send before the queue is closed.
        // BUGFIX(final #10): registering the waiter only when the notified future is
        // first polled lost the wakeup if the last submitter decremented
        // and called notify_waiters between the counter check and that
        // first poll, hanging shutdown forever. `enable` registers the
        // waiter before the re-check, so the notification cannot be lost.
        loop {
            let notified = self.submitter_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.submitters.load(Ordering::Acquire) == 0 {
                break;
            }
            notified.await;
        }
        drop(self.sender.lock().take());

        let handles: Vec<JoinHandle<()>> = self.worker_handles.lock().drain(..).collect();
        for handle in handles {
            if let Err(err) = handle.await {
                warn!("Download worker did not shut down cleanly: {err}");
            }
        }

        let mut active = self.active_count.subscribe();
        while *active.borrow_and_update() != 0 {
            if active.changed().await.is_err() {
                break;
            }
        }
    }

    /// Workers, queued jobs, in-flight keys and stopped flag.
    pub fn stats(&self) -> DownloadManagerStats {
        let sender_guard = self.sender.lock();
        let queued = sender_guard
            .as_ref()
            .map(|sender| sender.max_capacity() - sender.capacity())
            .unwrap_or(0);
        let inner = self.inner.lock();
        DownloadManagerStats {
            workers: self.workers,
            queued,
            in_flight: inner.in_flight.len(),
            stopped: inner.stopped,
        }
    }
}

/// Reservation held by a history download; releasing happens on drop.
pub struct HistorySlot {
    manager: Arc<DownloadManager>,
    key: String,
}

impl HistorySlot {
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for HistorySlot {
    fn drop(&mut self) {
        self.manager.release_key(&self.key);
    }
}

/// Key used for coalescing: downloads deduplicate per channel.
pub fn download_queue_key(input_url: &str, channel_id: &str) -> String {
    let mut key = String::with_capacity(channel_id.len() + 1 + input_url.len());
    key.push_str(channel_id);
    key.push('\0');
    key.push_str(&normalize_download_url(input_url));
    key
}

//#region Global manager

static MANAGER: LazyLock<RwLock<Option<Arc<DownloadManager>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Installs (or clears) the process-wide manager (`setDownloadManager`).
pub fn set_download_manager(manager: Option<Arc<DownloadManager>>) {
    *MANAGER.write() = manager;
}

/// Returns the process-wide manager (`currentDownloadManager`).
pub fn current_download_manager() -> Option<Arc<DownloadManager>> {
    MANAGER.read().clone()
}

/// Starts and publishes a manager (`startDownloadManager`).
pub fn start_download_manager(workers: usize, queue_size: usize) -> Result<Arc<DownloadManager>> {
    let manager = DownloadManager::start(workers, queue_size)?;
    set_download_manager(Some(Arc::clone(&manager)));
    Ok(manager)
}

/// Queues a real-time request (`queueRealTimeDownload`).
pub async fn queue_real_time_download<F, Fut>(input_url: &str, channel_id: &str, job: F) -> bool
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    match current_download_manager() {
        Some(manager) => manager.submit(input_url, channel_id, job).await,
        None => false,
    }
}

/// Whether a URL is queued, running or reserved in the current manager.
pub fn download_is_in_flight(input_url: &str, channel_id: &str) -> bool {
    current_download_manager()
        .map(|manager| manager.is_in_flight(input_url, channel_id))
        .unwrap_or(false)
}

/// Queue statistics for status/GUI output.
pub fn download_manager_stats() -> Option<DownloadManagerStats> {
    current_download_manager().map(|manager| manager.stats())
}

/// Signals runtime shutdown to history downloads waiting for a key
/// (`runtimeBackgroundStop` in `main.go`).
pub fn signal_background_stop() {
    BACKGROUND_STOPPED.store(true, Ordering::Release);
    BACKGROUND_STOP_NOTIFY.notify_one();
}

/// True once [`signal_background_stop`] was called.
pub fn background_stop_requested() -> bool {
    BACKGROUND_STOPPED.load(Ordering::Acquire)
}

async fn wait_for_background_stop() {
    if background_stop_requested() {
        return;
    }
    BACKGROUND_STOP_NOTIFY.notified().await;
}

static BACKGROUND_STOPPED: AtomicBool = AtomicBool::new(false);
static BACKGROUND_STOP_NOTIFY: Notify = Notify::const_new();

//#endregion

//#region History helper

/// Reasons a history download did not reach the download pipeline.
#[derive(Debug, thiserror::Error)]
pub enum HistoryDownloadError {
    #[error("history download interrupted")]
    Interrupted,
    #[error("download already stored for this channel")]
    Duplicate,
}

/// Reserves the key, skips records already stored, then runs the history job.
///
/// Mirrors `runHistoryDownload`. `allow_duplicates` is the resolved
/// `SavePossibleDuplicates` value for the source, which the caller reads from
/// the configuration; `aborted` reports whether the history job was cancelled.
pub async fn run_history_download<F, Fut, T>(
    input_url: &str,
    channel_id: &str,
    allow_duplicates: bool,
    aborted: impl Fn() -> bool,
    job: F,
) -> std::result::Result<T, HistoryDownloadError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    if aborted() || background_stop_requested() {
        return Err(HistoryDownloadError::Interrupted);
    }
    let Some(manager) = current_download_manager() else {
        return Ok(job().await);
    };
    let Some(slot) = manager
        .acquire_history_slot(input_url, channel_id, &aborted)
        .await
    else {
        return Err(HistoryDownloadError::Interrupted);
    };
    let _slot = slot;
    if aborted() || background_stop_requested() {
        return Err(HistoryDownloadError::Interrupted);
    }
    if !allow_duplicates && db_has_download(input_url, channel_id) {
        // Go's runHistoryDownload returns the download result with a
        // `downloadSkippedDuplicate` status here. The Rust signature is
        // Result-based and the only caller (handlers.rs history worker)
        // treats this error as a skip, so the observable behaviour matches;
        // keep the mapping in sync if a second caller ever appears.
        return Err(HistoryDownloadError::Duplicate);
    }
    Ok(job().await)
}

//#endregion

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn canceled_history_does_not_claim_an_available_slot() {
        let manager = DownloadManager::start(1, 1).expect("start manager");
        let url = "https://example.com/history.png";
        assert!(
            manager
                .acquire_history_slot(url, "channel", || true)
                .await
                .is_none()
        );
        assert!(!manager.is_in_flight(url, "channel"));
        manager.stop_and_wait().await;
    }

    use super::*;

    #[test]
    fn queue_key_normalizes_discord_signatures() {
        let first = download_queue_key(
            "https://cdn.discordapp.com/attachments/1/2/f.png?ex=a&is=b&hm=c",
            "channel",
        );
        let second = download_queue_key(
            "https://cdn.discordapp.com/attachments/1/2/f.png?ex=d&is=e&hm=f",
            "channel",
        );
        assert_eq!(first, second);
        assert_ne!(
            first,
            download_queue_key("https://example.com/x", "channel")
        );
        assert_ne!(first, download_queue_key("https://example.com/x", "other"));
    }

    #[tokio::test]
    async fn duplicate_submission_runs_once() {
        let manager = DownloadManager::start(1, 4).expect("start manager");
        let executions = Arc::new(AtomicUsize::new(0));
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let wait = Arc::new(AsyncMutex::new(Some(wait)));

        let first = {
            let executions = Arc::clone(&executions);
            let wait = Arc::clone(&wait);
            manager
                .submit("https://example.com/a.png", "channel", move || async move {
                    executions.fetch_add(1, Ordering::AcqRel);
                    if let Some(wait) = wait.lock().await.take() {
                        let _ = wait.await;
                    }
                })
                .await
        };
        assert!(first);
        let second = {
            let executions = Arc::clone(&executions);
            manager
                .submit("https://example.com/a.png", "channel", move || async move {
                    executions.fetch_add(1, Ordering::AcqRel);
                })
                .await
        };
        assert!(second);
        assert!(manager.is_in_flight("https://example.com/a.png", "channel"));

        let _ = release.send(());
        for _ in 0..100 {
            if !manager.is_in_flight("https://example.com/a.png", "channel") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(executions.load(Ordering::Acquire), 1);
        manager.stop_and_wait().await;
    }

    // Regression: cancelling a submit blocked on a full queue must release its
    // own reservation and submitter slot, but not the reservation of a job
    // that was already enqueued successfully.
    #[tokio::test]
    async fn canceled_blocked_submit_releases_only_its_own_key() {
        let manager = DownloadManager::start(1, 1).expect("start manager");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let release_rx = Arc::new(AsyncMutex::new(Some(release_rx)));

        // A occupies the only worker.
        assert!(
            manager
                .submit("https://example.com/a.png", "channel", move || async move {
                    let _ = started_tx.send(());
                    if let Some(wait) = release_rx.lock().await.take() {
                        let _ = wait.await;
                    }
                })
                .await
        );
        started_rx.await.expect("worker never started A");

        // B fills the single queue slot.
        let b_ran = Arc::new(AtomicUsize::new(0));
        let b = {
            let b_ran = Arc::clone(&b_ran);
            manager
                .submit("https://example.com/b.png", "channel", move || async move {
                    b_ran.fetch_add(1, Ordering::AcqRel);
                })
                .await
        };
        assert!(b);

        // C waits for capacity; the timeout drops the blocked submit future.
        let canceled = tokio::time::timeout(
            Duration::from_millis(50),
            manager.submit("https://example.com/c.png", "channel", || async {}),
        )
        .await;
        assert!(canceled.is_err(), "submit did not block on the full queue");

        assert!(
            !manager.is_in_flight("https://example.com/c.png", "channel"),
            "canceled submit leaked its reservation"
        );
        assert!(
            manager.is_in_flight("https://example.com/b.png", "channel"),
            "canceled submit released the queued job's reservation"
        );

        let _ = release_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), manager.stop_and_wait())
            .await
            .expect("stop hung: canceled submitter was not accounted for");
        assert_eq!(b_ran.load(Ordering::Acquire), 1, "queued job did not run");
    }

    // Regression for review3 #9: a panic while *constructing* the future must
    // not kill the worker or leak the in-flight key.
    #[tokio::test]
    async fn worker_survives_panic_during_job_construction() {
        let manager = DownloadManager::start(1, 4).expect("start manager");
        assert!(
            manager
                .submit(
                    "https://example.com/panic.png",
                    "channel",
                    || -> DownloadFuture {
                        panic!("panic while building the future");
                    }
                )
                .await
        );
        let ran = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ran);
        assert!(
            manager
                .submit("https://example.com/after.png", "channel", move || {
                    let counter = Arc::clone(&counter);
                    async move {
                        counter.fetch_add(1, Ordering::AcqRel);
                    }
                })
                .await
        );
        for _ in 0..100 {
            if ran.load(Ordering::Acquire) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let leaked = manager.is_in_flight("https://example.com/panic.png", "channel");
        tokio::time::timeout(Duration::from_secs(2), manager.stop_and_wait())
            .await
            .expect("stop hung with a leaked in-flight key");
        assert_eq!(
            ran.load(Ordering::Acquire),
            1,
            "worker died after the panic"
        );
        assert!(!leaked, "in-flight key leaked after the panic");
    }

    #[tokio::test]
    async fn stop_waits_for_reserved_download() {
        let manager = DownloadManager::start(1, 1).expect("start manager");
        assert!(manager.reserve("https://example.com/b.png", "channel"));

        let stopper = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { manager.stop_and_wait().await })
        };
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !stopper.is_finished(),
            "manager stopped with a live reservation"
        );

        manager.release("https://example.com/b.png", "channel");
        tokio::time::timeout(Duration::from_secs(2), stopper)
            .await
            .expect("manager did not stop")
            .expect("stop task panicked");
    }

    #[tokio::test]
    async fn stop_is_idempotent() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = current_download_manager();
        let manager = start_download_manager(2, 2).expect("start global manager");
        manager.stop_and_wait().await;
        manager.stop_and_wait().await;
        set_download_manager(previous);
    }

    #[tokio::test]
    async fn submit_after_stop_is_rejected() {
        let manager = DownloadManager::start(1, 1).expect("start manager");
        manager.stop_and_wait().await;
        let accepted = manager
            .submit("https://example.com/c.png", "channel", || async {})
            .await;
        assert!(!accepted);
    }

    #[tokio::test]
    async fn queued_jobs_are_drained_on_stop() {
        let manager = DownloadManager::start(1, 4).expect("start manager");
        let executions = Arc::new(AtomicUsize::new(0));
        for index in 0..3 {
            let executions = Arc::clone(&executions);
            let url = format!("https://example.com/{index}.png");
            assert!(
                manager
                    .submit(&url, "channel", move || async move {
                        executions.fetch_add(1, Ordering::AcqRel);
                    })
                    .await
            );
        }
        manager.stop_and_wait().await;
        assert_eq!(executions.load(Ordering::Acquire), 3);
    }

    // Ported from audit_regression_test.go:
    // TestAuditHistoryWaitsForPendingDownloadOutcome.
    #[tokio::test]
    async fn history_waits_for_pending_download_outcome() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = current_download_manager();
        let manager = start_download_manager(1, 1).expect("start global manager");
        assert!(manager.reserve("invalid-url", "0"), "reservation failed");

        let mut worker = tokio::spawn(async move {
            run_history_download(
                "invalid-url",
                "0",
                false,
                || false,
                || async { crate::downloads::DownloadStatus::FailedInvalidSource },
            )
            .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut worker)
                .await
                .is_err(),
            "history prematurely completed"
        );
        manager.release("invalid-url", "0");
        let outcome = tokio::time::timeout(Duration::from_secs(1), worker)
            .await
            .expect("history did not resume")
            .expect("history task panicked");
        manager.stop_and_wait().await;
        set_download_manager(previous);
        assert_eq!(
            outcome.expect("original failure is retried"),
            crate::downloads::DownloadStatus::FailedInvalidSource
        );
    }
}
