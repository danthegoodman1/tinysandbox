//! Concurrency ceilings shared by every sandbox built from the same [`Pools`].
//!
//! [`Limits`](super::Limits) bounds one execution. The resources here are
//! bounded across executions, because what they protect — OS threads, file
//! descriptors, and blocking-pool capacity — is owned by the process rather
//! than by any one sandbox. Hosts that run several tenants in one process give
//! each tenant its own `Pools` so one tenant cannot exhaust another's share.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::Semaphore;

const GUEST_WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
const GUEST_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Capacity of the resources that sandboxes sharing a [`Pools`] contend for.
///
/// The defaults match the values tinysandbox has always enforced, so a sandbox
/// built without explicit pools behaves exactly as before.
///
/// ```
/// use std::sync::Arc;
/// use tinysandbox::sandbox::{PoolCapacity, Pools, Sandbox};
///
/// let tenant = Pools::new(PoolCapacity::default().with_jq_workers(4));
/// let sandbox = Sandbox::builder().pools(Arc::clone(&tenant)).build();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolCapacity {
    /// Concurrent `jq` guests. Each holds an OS thread while it evaluates.
    pub jq_workers: usize,
    /// Concurrent `js` guests. Each holds an OS thread while it evaluates.
    pub js_workers: usize,
    /// Concurrent blocking VFS operations dispatched to the blocking pool.
    pub blocking_vfs_workers: usize,
    /// Open file handles held at once across every sharing sandbox.
    pub open_files: usize,
    /// Threads that release handles a cancelled execution abandoned.
    pub cleanup_threads: usize,
}

impl Default for PoolCapacity {
    fn default() -> Self {
        Self {
            jq_workers: 16,
            js_workers: 16,
            blocking_vfs_workers: 128,
            open_files: 16384,
            cleanup_threads: 4,
        }
    }
}

impl PoolCapacity {
    /// Sets the concurrent `jq` guest ceiling.
    #[must_use]
    pub const fn with_jq_workers(mut self, jq_workers: usize) -> Self {
        self.jq_workers = jq_workers;
        self
    }

    /// Sets the concurrent `js` guest ceiling.
    #[must_use]
    pub const fn with_js_workers(mut self, js_workers: usize) -> Self {
        self.js_workers = js_workers;
        self
    }

    /// Sets the concurrent blocking VFS operation ceiling.
    #[must_use]
    pub const fn with_blocking_vfs_workers(mut self, blocking_vfs_workers: usize) -> Self {
        self.blocking_vfs_workers = blocking_vfs_workers;
        self
    }

    /// Sets the shared open-handle ceiling.
    #[must_use]
    pub const fn with_open_files(mut self, open_files: usize) -> Self {
        self.open_files = open_files;
        self
    }

    /// Sets the handle-cleanup thread count.
    #[must_use]
    pub const fn with_cleanup_threads(mut self, cleanup_threads: usize) -> Self {
        self.cleanup_threads = cleanup_threads;
        self
    }
}

/// Work handed to a cleanup thread. Releasing a handle can call a remote
/// backend, so it must not block an executor thread or require a runtime.
pub(crate) type CleanupJob = Box<dyn FnOnce() + Send>;
pub(crate) type GuestJob = Box<dyn FnOnce() + Send + 'static>;

struct WorkerPoolInner {
    state: Mutex<WorkerPoolState>,
    wake: Condvar,
}

struct WorkerPoolState {
    queue: VecDeque<GuestJob>,
    idle_workers: usize,
    live_workers: usize,
    max_workers: usize,
    shutdown: bool,
}

/// Reusable bounded OS thread pool for Wasmtime guest workers (`jq` and `js`).
///
/// Threads are allocated lazily on demand up to `max_workers` with a 16 MiB
/// stack, reused across invocations to avoid per-command thread creation and
/// stack `mmap`/`munmap` overhead, exit after `idle_timeout` of inactivity, and
/// wake/exit immediately when the owning [`Pools`] drops.
struct GuestWorkerPool {
    name: &'static str,
    inner: Arc<WorkerPoolInner>,
    idle_timeout: Duration,
}

impl GuestWorkerPool {
    fn new(name: &'static str, max_workers: usize, idle_timeout: Duration) -> Self {
        Self {
            name,
            inner: Arc::new(WorkerPoolInner {
                state: Mutex::new(WorkerPoolState {
                    queue: VecDeque::new(),
                    idle_workers: 0,
                    live_workers: 0,
                    max_workers: max_workers.max(1),
                    shutdown: false,
                }),
                wake: Condvar::new(),
            }),
            idle_timeout,
        }
    }

    fn spawn(&self, job: GuestJob) -> std::io::Result<()> {
        let should_spawn = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.queue.push_back(job);
            if state.idle_workers > 0 {
                self.inner.wake.notify_one();
                false
            } else if state.live_workers < state.max_workers {
                state.live_workers += 1;
                true
            } else {
                // Every worker is already live and busy (e.g. a prior job just
                // dropped its admission permit before re-entering the wait
                // loop); it will immediately pick up the queued job.
                self.inner.wake.notify_one();
                false
            }
        };
        if !should_spawn {
            return Ok(());
        }

        let inner = Arc::clone(&self.inner);
        let idle_timeout = self.idle_timeout;
        let spawned = std::thread::Builder::new()
            .name(self.name.to_owned())
            .stack_size(GUEST_WORKER_STACK_BYTES)
            .spawn(move || run_guest_worker(inner, idle_timeout));

        if let Err(err) = spawned {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.live_workers = state.live_workers.saturating_sub(1);
            if state.live_workers == 0 {
                let _ = state.queue.pop_back();
                return Err(err);
            }
            // Another live worker will drain the queued job.
            self.inner.wake.notify_one();
        }
        Ok(())
    }

    #[cfg(test)]
    fn live_workers(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_workers
    }

    #[cfg(test)]
    fn idle_workers(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .idle_workers
    }
}

impl Drop for GuestWorkerPool {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        self.inner.wake.notify_all();
    }
}

fn run_guest_worker(inner: Arc<WorkerPoolInner>, idle_timeout: Duration) {
    struct LiveGuard {
        inner: Arc<WorkerPoolInner>,
    }
    impl Drop for LiveGuard {
        fn drop(&mut self) {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.live_workers = state.live_workers.saturating_sub(1);
        }
    }
    let _guard = LiveGuard {
        inner: Arc::clone(&inner),
    };

    loop {
        let job = {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = state.queue.pop_front() {
                    break Some(job);
                }
                if state.shutdown {
                    break None;
                }
                state.idle_workers += 1;
                let (next_state, timeout) = inner
                    .wake
                    .wait_timeout(state, idle_timeout)
                    .unwrap_or_else(|e| e.into_inner());
                state = next_state;
                state.idle_workers = state.idle_workers.saturating_sub(1);
                if let Some(job) = state.queue.pop_front() {
                    break Some(job);
                }
                if state.shutdown || timeout.timed_out() {
                    break None;
                }
            }
        };
        let Some(job) = job else { break };
        job();
    }
}

/// Resources shared by every sandbox built with these pools.
///
/// Build one per isolation domain and pass it to
/// [`SandboxBuilder::pools`](super::SandboxBuilder::pools). Sandboxes built
/// without one share a process-wide default, which keeps a single-sandbox
/// embedding working with no configuration.
pub struct Pools {
    capacity: PoolCapacity,
    jq_workers: Arc<Semaphore>,
    #[cfg(feature = "js")]
    js_workers: Arc<Semaphore>,
    jq_pool: GuestWorkerPool,
    #[cfg(feature = "js")]
    js_pool: GuestWorkerPool,
    blocking_vfs_workers: Arc<Semaphore>,
    open_files: AtomicUsize,
    cleanup: OnceLock<std::sync::mpsc::Sender<CleanupJob>>,
}

impl fmt::Debug for Pools {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Pools")
            .field("capacity", &self.capacity)
            .field("open_files", &self.open_files.load(Ordering::Relaxed))
            .finish()
    }
}

impl Pools {
    /// Builds pools with the given capacity.
    ///
    /// A zero ceiling would deadlock the work it admits, so every field is
    /// raised to at least one.
    pub fn new(capacity: PoolCapacity) -> Arc<Self> {
        let capacity = PoolCapacity {
            jq_workers: capacity.jq_workers.max(1),
            js_workers: capacity.js_workers.max(1),
            blocking_vfs_workers: capacity.blocking_vfs_workers.max(1),
            open_files: capacity.open_files.max(1),
            cleanup_threads: capacity.cleanup_threads.max(1),
        };
        Arc::new(Self {
            jq_workers: Arc::new(Semaphore::new(capacity.jq_workers)),
            #[cfg(feature = "js")]
            js_workers: Arc::new(Semaphore::new(capacity.js_workers)),
            jq_pool: GuestWorkerPool::new(
                "tinysandbox-jq",
                capacity.jq_workers,
                GUEST_WORKER_IDLE_TIMEOUT,
            ),
            #[cfg(feature = "js")]
            js_pool: GuestWorkerPool::new(
                "tinysandbox-js-runtime",
                capacity.js_workers,
                GUEST_WORKER_IDLE_TIMEOUT,
            ),
            blocking_vfs_workers: Arc::new(Semaphore::new(capacity.blocking_vfs_workers)),
            open_files: AtomicUsize::new(0),
            cleanup: OnceLock::new(),
            capacity,
        })
    }

    /// Returns the process-wide pools used by sandboxes that request none.
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<Pools>> = OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Pools::new(PoolCapacity::default())))
    }

    /// Returns the capacity these pools enforce, after the minimum is applied.
    pub fn capacity(&self) -> PoolCapacity {
        self.capacity
    }

    /// Returns the handles currently open across every sharing sandbox.
    pub fn open_files(&self) -> usize {
        self.open_files.load(Ordering::Relaxed)
    }

    pub(crate) fn jq_workers(&self) -> Arc<Semaphore> {
        Arc::clone(&self.jq_workers)
    }

    #[cfg(feature = "js")]
    pub(crate) fn js_workers(&self) -> Arc<Semaphore> {
        Arc::clone(&self.js_workers)
    }

    pub(crate) fn spawn_jq_worker(&self, job: GuestJob) -> std::io::Result<()> {
        self.jq_pool.spawn(job)
    }

    #[cfg(feature = "js")]
    pub(crate) fn spawn_js_worker(&self, job: GuestJob) -> std::io::Result<()> {
        self.js_pool.spawn(job)
    }

    pub(crate) fn blocking_vfs_workers(&self) -> Arc<Semaphore> {
        Arc::clone(&self.blocking_vfs_workers)
    }

    pub(crate) fn acquire_file(&self) -> bool {
        self.open_files
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.capacity.open_files).then_some(n + 1)
            })
            .is_ok()
    }

    pub(crate) fn release_file(&self) {
        self.open_files.fetch_sub(1, Ordering::AcqRel);
    }

    /// Runs `job` on a cleanup thread, or inline when no thread can take it.
    pub(crate) fn spawn_cleanup(&self, job: CleanupJob) {
        let sender = self.cleanup.get_or_init(|| {
            let (sender, receiver) = std::sync::mpsc::channel::<CleanupJob>();
            let receiver = Arc::new(Mutex::new(receiver));
            for _ in 0..self.capacity.cleanup_threads {
                let receiver = Arc::clone(&receiver);
                // Dropping the pools closes the channel, which drains the queue
                // and then ends every worker.
                let worker = std::thread::Builder::new()
                    .name("tinysandbox-fs-cleanup".into())
                    .spawn(move || {
                        loop {
                            // A while-let scrutinee keeps its temporaries alive
                            // through the body, serializing even unrelated jobs.
                            let next = receiver.lock().unwrap_or_else(|e| e.into_inner()).recv();
                            let Ok(job) = next else { break };
                            job();
                        }
                    });
                if worker.is_err() {
                    break;
                }
            }
            sender
        });
        if let Err(returned) = sender.send(job) {
            returned.0();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_capacity_cannot_deadlock_the_work_it_admits() {
        let pools = Pools::new(
            PoolCapacity::default()
                .with_jq_workers(0)
                .with_open_files(0)
                .with_cleanup_threads(0),
        );
        assert_eq!(pools.capacity().jq_workers, 1);
        assert_eq!(pools.capacity().open_files, 1);
        assert_eq!(pools.capacity().cleanup_threads, 1);
    }

    #[test]
    fn separate_pools_account_for_handles_independently() {
        let first = Pools::new(PoolCapacity::default().with_open_files(1));
        let second = Pools::new(PoolCapacity::default().with_open_files(1));
        assert!(first.acquire_file());
        assert!(!first.acquire_file(), "the ceiling is enforced");
        assert!(
            second.acquire_file(),
            "a separate domain keeps its own budget"
        );
        first.release_file();
        assert!(first.acquire_file());
    }

    #[test]
    fn cleanup_runs_inline_once_the_queue_is_gone() {
        let pools = Pools::new(PoolCapacity::default().with_cleanup_threads(1));
        let (done, finished) = std::sync::mpsc::channel();
        pools.spawn_cleanup(Box::new(move || done.send(()).unwrap()));
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("queued cleanup runs");
    }

    #[test]
    fn cleanup_workers_enter_independently_and_retain_their_own_admission() {
        use std::sync::mpsc;
        use std::time::Duration;

        for workers in [1, 4] {
            let pools = Pools::new(PoolCapacity::default().with_cleanup_threads(workers));
            let (entered, entries) = mpsc::channel();
            let (finished, completions) = mpsc::channel();
            // Dropping these senders also releases every job on assertion failure.
            let mut releases = Vec::new();
            for id in 0..workers {
                assert!(pools.acquire_file());
                let owner = Arc::clone(&pools);
                let entered = entered.clone();
                let finished = finished.clone();
                let (release, wait) = mpsc::channel();
                releases.push(Some(release));
                pools.spawn_cleanup(Box::new(move || {
                    let _ = entered.send(id);
                    let _ = wait.recv();
                    owner.release_file();
                    drop(owner);
                    let _ = finished.send(id);
                }));
            }
            for _ in 0..workers {
                entries
                    .recv_timeout(Duration::from_secs(5))
                    .expect("every worker enters before any release");
            }
            assert_eq!(pools.open_files(), workers);
            for (id, release) in releases.iter_mut().enumerate() {
                release.take().unwrap().send(()).unwrap();
                assert_eq!(
                    completions.recv_timeout(Duration::from_secs(5)).unwrap(),
                    id
                );
                assert_eq!(pools.open_files(), workers - id - 1);
            }
            let weak = Arc::downgrade(&pools);
            drop(pools);
            assert!(
                weak.upgrade().is_none(),
                "cleanup does not retain idle pools"
            );
        }
    }

    #[test]
    fn guest_worker_pool_reuses_threads_exits_on_idle_and_shuts_down_on_drop() {
        use std::sync::mpsc;

        let wait_until = |cond: &dyn Fn() -> bool, msg: &str| {
            let started = std::time::Instant::now();
            while !cond() && started.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(cond(), "{msg}");
        };

        // 1. Thread reuse across sequential jobs and clean exit on idle timeout.
        // Wait for the worker to re-enter the idle loop between jobs so the
        // test does not race job completion against the next spawn().
        let pool = GuestWorkerPool::new("test-guest-idle", 2, Duration::from_millis(120));
        let (tx, rx) = mpsc::channel();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let tx = tx.clone();
            pool.spawn(Box::new(move || {
                tx.send(std::thread::current().id()).unwrap();
            }))
            .unwrap();
            seen.push(rx.recv_timeout(Duration::from_secs(2)).unwrap());
            wait_until(
                &|| pool.idle_workers() == 1,
                "worker should return to idle loop",
            );
        }
        assert!(
            seen.windows(2).all(|pair| pair[0] == pair[1]),
            "sequential jobs should reuse the warm worker: {seen:?}"
        );
        assert_eq!(pool.live_workers(), 1);
        wait_until(
            &|| pool.live_workers() == 0,
            "idle worker should exit cleanly",
        );

        // 2. Dropping Pools shuts down idle workers promptly with zero Arc retention.
        let pools = Pools::new(PoolCapacity::default().with_jq_workers(2));
        let weak = Arc::downgrade(&pools);
        let inner = Arc::clone(&pools.jq_pool.inner);
        let (done_tx, done_rx) = mpsc::channel();
        pools
            .spawn_jq_worker(Box::new(move || done_tx.send(()).unwrap()))
            .unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        wait_until(
            &|| pools.jq_pool.idle_workers() == 1,
            "worker should park idle before Pools drop",
        );
        assert_eq!(pools.jq_pool.live_workers(), 1);
        drop(pools);
        assert!(weak.upgrade().is_none(), "workers must not retain Pools");
        wait_until(
            &|| inner.state.lock().unwrap().live_workers == 0,
            "dropping Pools must terminate idle guest workers",
        );
    }
}
