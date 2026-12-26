//! Where the frame drain runs (2026-10-30, plan ITEM DT, owner order of
//! 30 Oct 2026: "always less than one microsecond").
//!
//! # Default: unchanged
//!
//! With [`DRAIN_THREAD_ENV`] absent, empty or `off`, [`spawn_frame_drain`]
//! is `tokio::spawn`, exactly as before: the drain shares the main runtime's
//! workers with every background task.
//!
//! # `on`: its own OS thread
//!
//! The drain gets an OS thread named [`DRAIN_THREAD_NAME`] that nothing
//! else runs on, with a current-thread tokio runtime of its own, pinned to
//! the readers' core (or the core named in the variable). The drain's work
//! is unchanged: the same `run_frame_drain` future, polled by a different
//! executor. Everything it awaits (the frame ring's `Notify`, tokio timers,
//! the shutdown `Notify`, the seed channel, `consume_budget`) works across
//! runtimes, and the drain spawns no task of its own. Its blocking steps
//! (`block_in_place` in `blocking_flush` / `off_worker`) see a current-thread
//! runtime and run inline, which blocks only the drain thread: nothing else
//! is on it to wait.
//!
//! With a drain priority recorded by [`set_drain_placement`] (the real-time
//! switch, refused unless the kernel's real-time throttle is active) the thread also
//! takes `SCHED_FIFO` at that priority.
//!
//! # Failure handling
//!
//! The thread and its runtime are built BEFORE the future is handed over,
//! so a refused thread or runtime falls back to `tokio::spawn` with the
//! future intact, logged once with a coded line. A refused pin or priority
//! keeps the thread, unpinned or at normal priority, also logged.
//!
//! # Complexity
//!
//! [`spawn_frame_drain`] runs once per lane start: one thread, one runtime,
//! optional placement syscalls and cold scheduler registration. Nothing here
//! runs per frame.

use std::sync::OnceLock;

use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::reader_runtime;
use tracing::{info, warn};

/// Environment variable: `off` (default), `on` (pin to the readers' core),
/// or a core id other than 0.
pub const DRAIN_THREAD_ENV: &str = "TICKVAULT_DRAIN_THREAD";

/// The drain thread's name, so `top -H` / `perf` attribute it.
pub const DRAIN_THREAD_NAME: &str = "tv-feed-drain";

/// Stack for the drain thread. The drain's future is large (one select loop
/// over many arms); 8 MiB is the main thread's default, well above it.
const DRAIN_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Bounded wait for shutting down the drain thread's current-thread Tokio
/// runtime on exit (DT2: replaces leaking the runtime so epoll/eventfd
/// handles and runtime memory are released cleanly without hanging).
pub const DRAIN_RUNTIME_SHUTDOWN_TIMEOUT_MS: u64 = 500;
const DRAIN_RUNTIME_SHUTDOWN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(DRAIN_RUNTIME_SHUTDOWN_TIMEOUT_MS);

/// Bounded wait for joining the drain OS thread inside [`DrainJoin::join`]
/// after its future delivers its result (or unwinds).
pub const DRAIN_THREAD_JOIN_TIMEOUT_MS: u64 = 1_500;
const DRAIN_THREAD_JOIN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(DRAIN_THREAD_JOIN_TIMEOUT_MS);

/// Total bounded teardown budget (in whole seconds, rounded up) for a dedicated
/// drain OS thread: bounded Tokio runtime shutdown plus bounded OS-thread join.
/// Included in `main`'s compile-time `DHAN_LANE_SHUTDOWN_FLUSH_BUDGET_SECS` check.
pub const DRAIN_THREAD_TEARDOWN_BUDGET_SECS: u64 =
    (DRAIN_RUNTIME_SHUTDOWN_TIMEOUT_MS + DRAIN_THREAD_JOIN_TIMEOUT_MS).div_ceil(1_000);

/// What the operator asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainThreadPlan {
    /// The default: `tokio::spawn` on the main runtime.
    Shared,
    /// Own thread. `None`: the readers' pinned core, or unpinned when they
    /// are not pinned. `Some(core)`: that core.
    Own(Option<usize>),
    /// Core 0 (it services network interrupts) or not `off`/`on`/a core id.
    /// Boot runs the drain shared and logs a coded line.
    Invalid,
}

/// Resolves [`DRAIN_THREAD_ENV`]. Pure.
#[must_use]
pub fn resolve_drain_thread(raw: Option<&str>) -> DrainThreadPlan {
    let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return DrainThreadPlan::Shared;
    };
    if value.eq_ignore_ascii_case("off") {
        return DrainThreadPlan::Shared;
    }
    if value.eq_ignore_ascii_case("on") {
        return DrainThreadPlan::Own(None);
    }
    match value.parse::<usize>() {
        Ok(reader_runtime::NEVER_PIN_CORE) => DrainThreadPlan::Invalid,
        Ok(core) if core <= reader_runtime::MAX_WS_READER_CORE => DrainThreadPlan::Own(Some(core)),
        _ => DrainThreadPlan::Invalid,
    }
}

/// The core an [`DrainThreadPlan::Own`] drain pins to, given where the
/// readers were pinned (`-1` = not pinned). Pure.
#[must_use]
pub fn drain_core(plan: DrainThreadPlan, reader_pinned_core: i64) -> Option<usize> {
    match plan {
        DrainThreadPlan::Own(Some(core)) => Some(core),
        DrainThreadPlan::Own(None) => usize::try_from(reader_pinned_core).ok(),
        DrainThreadPlan::Shared | DrainThreadPlan::Invalid => None,
    }
}

/// Placement decided in `main`: the plan and the drain's `SCHED_FIFO`
/// priority (`None` = normal). Unset (every test) = [`DrainThreadPlan::Shared`].
static PLACEMENT: OnceLock<(DrainThreadPlan, Option<u8>)> = OnceLock::new();

/// Records the drain placement. Called once from `main`, before any lane.
// TEST-EXEMPT: one OnceLock set at boot; a test setting it would move every other drain test off the shared runtime. The value it stores is resolve_drain_thread, tested below
pub fn set_drain_placement(plan: DrainThreadPlan, rt_priority: Option<u8>) {
    let _first = PLACEMENT.set((plan, rt_priority));
}

/// The recorded placement, or the default.
#[must_use]
pub fn drain_placement() -> (DrainThreadPlan, Option<u8>) {
    PLACEMENT
        .get()
        .copied()
        .unwrap_or((DrainThreadPlan::Shared, None))
}

/// Why the drain's join returned no value.
#[derive(Debug)]
pub enum DrainJoinError {
    /// The shared-runtime task was cancelled or panicked.
    Task(tokio::task::JoinError),
    /// The drain thread ended without sending a result (it panicked; in a
    /// release build `panic = "abort"` ends the process instead).
    ThreadEnded,
}

impl std::fmt::Display for DrainJoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Task(err) => write!(f, "{err}"),
            Self::ThreadEnded => f.write_str("the drain thread ended without a result"),
        }
    }
}

/// RAII exit latch set when the drain OS thread leaves its body (on normal
/// return, early return, or panic unwind), waking any bounded joiner.
struct ThreadDoneGuard {
    done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl Drop for ThreadDoneGuard {
    fn drop(&mut self) {
        let mut finished = self
            .done
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *finished = true;
        self.done.1.notify_all();
    }
}

/// Waits up to `timeout` for `done` to flip true, then calls `handle.join()`
/// to reap the OS thread cleanly without blocking unboundedly.
fn wait_and_join_thread(
    handle: std::thread::JoinHandle<()>,
    done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    timeout: std::time::Duration,
) -> bool {
    let (lock, cvar) = &*done;
    let deadline = std::time::Instant::now() + timeout;
    let mut finished = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*finished {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let (guard, wait_res) = cvar
            .wait_timeout(finished, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finished = guard;
        if wait_res.timed_out() {
            break;
        }
    }
    let exited = *finished;
    drop(finished);
    if exited {
        let _join_res = handle.join();
        true
    } else {
        warn!(
            code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
            source = "drain_thread_join_timeout",
            timeout_ms = timeout.as_millis(),
            "the frame drain OS thread did not finish exiting within its bounded join timeout"
        );
        false
    }
}

/// The running drain, wherever it runs.
pub enum DrainJoin<T> {
    /// On the main runtime.
    Shared(tokio::task::JoinHandle<T>),
    /// On its own non-detached OS thread: awaits the result asynchronously and
    /// reaps `thread` via a bounded wait on `done` when [`Self::join`] finishes.
    Own {
        /// Delivers the future's output without pinning a blocking worker while
        /// the drain is running.
        result_rx: tokio::sync::oneshot::Receiver<T>,
        /// Non-detached OS thread handle reaped on join.
        thread: std::thread::JoinHandle<()>,
        /// Exit latch tripped by [`ThreadDoneGuard`] as the thread exits.
        done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    },
}

impl<T> DrainJoin<T> {
    /// Waits for the drain to end, reaping the dedicated OS thread within a
    /// bounded wait when running on [`Self::Own`].
    ///
    /// # Errors
    /// [`DrainJoinError`] when it ended without a value.
    pub async fn join(self) -> Result<T, DrainJoinError> {
        match self {
            Self::Shared(handle) => handle.await.map_err(DrainJoinError::Task),
            Self::Own {
                result_rx,
                thread,
                done,
            } => {
                let output = result_rx
                    .await
                    .map_err(|_closed| DrainJoinError::ThreadEnded);
                let _reaped = tokio::task::spawn_blocking(move || {
                    wait_and_join_thread(thread, done, DRAIN_THREAD_JOIN_TIMEOUT)
                })
                .await;
                output
            }
        }
    }

    /// True when the drain runs on its own thread.
    #[must_use]
    pub const fn is_own_thread(&self) -> bool {
        matches!(self, Self::Own { .. })
    }
}

/// Spawns the frame drain at the placement `main` recorded.
pub fn spawn_frame_drain<F>(future: F) -> DrainJoin<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (plan, rt_priority) = drain_placement();
    if plan == DrainThreadPlan::Invalid {
        warn!(
            code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
            source = "drain_thread_invalid",
            "the frame drain runs on the shared runtime — TICKVAULT_DRAIN_THREAD is not \
             off, on, or a core id other than 0"
        );
    }
    spawn_frame_drain_with(
        future,
        plan,
        drain_core(plan, reader_runtime::reader_pinned_core()),
        rt_priority,
    )
}

/// [`spawn_frame_drain`] with the placement given, for tests.
pub fn spawn_frame_drain_with<F>(
    future: F,
    plan: DrainThreadPlan,
    core: Option<usize>,
    rt_priority: Option<u8>,
) -> DrainJoin<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    if !matches!(plan, DrainThreadPlan::Own(_)) {
        return DrainJoin::Shared(tokio::spawn(future));
    }
    // Built here, before the thread exists, so a failure keeps the future.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!(
                code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
                source = "drain_thread_runtime_refused",
                %err,
                "the frame drain runs on the shared runtime — its own runtime could not be built"
            );
            return DrainJoin::Shared(tokio::spawn(future));
        }
    };
    let (future_tx, future_rx) = std::sync::mpsc::sync_channel::<F>(1);
    let (result_tx, result_rx) = tokio::sync::oneshot::channel::<F::Output>();
    let done = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let thread_done = std::sync::Arc::clone(&done);
    let spawned = std::thread::Builder::new()
        // APPROVED: one name String per lane start (cold), never per frame
        .name(String::from(DRAIN_THREAD_NAME))
        .stack_size(DRAIN_THREAD_STACK_BYTES)
        .spawn(move || {
            struct RuntimeShutdownGuard(Option<tokio::runtime::Runtime>);

            impl Drop for RuntimeShutdownGuard {
                fn drop(&mut self) {
                    if let Some(rt) = self.0.take() {
                        rt.shutdown_timeout(DRAIN_RUNTIME_SHUTDOWN_TIMEOUT);
                    }
                }
            }

            // LIFO drop order: `registration` -> `future_rx` -> `runtime_guard`
            // -> `result_tx` -> `_done_guard`. Both normal exit and panic unwind
            // complete bounded runtime shutdown and send/drop `result_tx`
            // strictly BEFORE `_done_guard` sets `done = true`.
            let _done_guard = ThreadDoneGuard { done: thread_done };
            let result_tx = result_tx;
            let runtime_guard = RuntimeShutdownGuard(Some(runtime));
            let future_rx = future_rx;
            let Ok(future) = future_rx.recv() else {
                return;
            };
            drop(future_rx);
            place_this_thread(core, rt_priority);
            let registration = tickvault_storage::hot_thread_sched::register_drain_thread();
            let Some(rt) = runtime_guard.0.as_ref() else {
                return;
            };
            let output = rt.block_on(future);
            drop(registration);
            // DT2: shut down the current-thread runtime with a bounded timeout
            // instead of leaking it, releasing its epoll/eventfd descriptors
            // and heap allocations cleanly on exit (and on panic unwind via Drop).
            drop(runtime_guard);
            let _receiver_gone_is_fine = result_tx.send(output);
        });
    match spawned {
        Ok(thread) => match future_tx.send(future) {
            Ok(()) => DrainJoin::Own {
                result_rx,
                thread,
                done,
            },
            // The thread is gone already (unreachable: it waits on recv).
            Err(std::sync::mpsc::SendError(future)) => {
                let _reaped = wait_and_join_thread(thread, done, DRAIN_THREAD_JOIN_TIMEOUT);
                DrainJoin::Shared(tokio::spawn(future))
            }
        },
        Err(err) => {
            warn!(
                code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
                source = "drain_thread_spawn_refused",
                %err,
                "the frame drain runs on the shared runtime — its own thread could not be created"
            );
            // The closure held only the receiving end; the future never left.
            DrainJoin::Shared(tokio::spawn(future))
        }
    }
}

/// Pins the drain thread and sets its priority, logging the outcome once.
fn place_this_thread(core: Option<usize>, rt_priority: Option<u8>) {
    let pinned = core.map(reader_runtime::pin_current_thread_to_core);
    let fifo = rt_priority.map(reader_runtime::set_current_thread_fifo);
    match (pinned, fifo) {
        (Some(Err(errno)), _) | (_, Some(Err(errno))) => warn!(
            code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
            source = "drain_thread_placement_refused",
            core = ?core,
            rt_priority = ?rt_priority,
            pin_ok = matches!(pinned, Some(Ok(()))),
            fifo_ok = matches!(fifo, Some(Ok(()))),
            os_errno = errno,
            "the frame drain runs on its own thread, but its core pin or real-time priority \
             was refused"
        ),
        _ => info!(
            core = ?core,
            rt_priority = ?rt_priority,
            "the frame drain runs on its own thread"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_drain_thread_is_shared_unless_asked() {
        for raw in [None, Some(""), Some(" "), Some("off"), Some("OFF")] {
            assert_eq!(
                resolve_drain_thread(raw),
                DrainThreadPlan::Shared,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn test_resolve_drain_thread_on_or_a_core() {
        assert_eq!(resolve_drain_thread(Some("on")), DrainThreadPlan::Own(None));
        assert_eq!(resolve_drain_thread(Some("ON")), DrainThreadPlan::Own(None));
        assert_eq!(
            resolve_drain_thread(Some("1")),
            DrainThreadPlan::Own(Some(1))
        );
        for bad in ["0", "x", "-1", "1.5", "99999"] {
            assert_eq!(
                resolve_drain_thread(Some(bad)),
                DrainThreadPlan::Invalid,
                "{bad}"
            );
        }
    }

    #[test]
    fn test_drain_core_follows_the_readers_or_the_named_core() {
        assert_eq!(drain_core(DrainThreadPlan::Own(None), 1), Some(1));
        assert_eq!(drain_core(DrainThreadPlan::Own(None), -1), None);
        assert_eq!(drain_core(DrainThreadPlan::Own(Some(3)), 1), Some(3));
        assert_eq!(drain_core(DrainThreadPlan::Shared, 1), None);
        assert_eq!(drain_core(DrainThreadPlan::Invalid, 1), None);
    }

    #[test]
    fn test_drain_placement_defaults_to_shared_until_set_drain_placement_runs() {
        // Tests never call `set_drain_placement`.
        assert_eq!(drain_placement().0, DrainThreadPlan::Shared);
    }

    #[test]
    fn join_error_display_names_the_cause() {
        assert_eq!(
            DrainJoinError::ThreadEnded.to_string(),
            "the drain thread ended without a result"
        );
    }

    /// A drain-shaped future: timers, a `Notify` from another runtime, a
    /// bounded channel, and a value out. Same output on both placements.
    async fn drain_like(
        mut rx: tokio::sync::mpsc::Receiver<u64>,
        stop: std::sync::Arc<tokio::sync::Notify>,
    ) -> (u64, u64, bool) {
        let mut sum = 0_u64;
        let mut count = 0_u64;
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(1));
        loop {
            tokio::select! {
                biased;
                () = stop.notified() => return (sum, count, false),
                v = rx.recv() => match v {
                    Some(v) => { sum = sum.wrapping_add(v); count += 1; }
                    None => return (sum, count, true),
                },
                _ = tick.tick() => {}
            }
        }
    }

    async fn run_on(plan: DrainThreadPlan) -> ((u64, u64, bool), bool) {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let stop = std::sync::Arc::new(tokio::sync::Notify::new());
        let join = spawn_frame_drain_with(
            drain_like(rx, std::sync::Arc::clone(&stop)),
            plan,
            None,
            None,
        );
        let own = join.is_own_thread();
        for v in 0..10_000_u64 {
            tx.send(v * 3).await.unwrap();
        }
        drop(tx);
        (join.join().await.unwrap(), own)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_spawn_frame_drain_with_own_thread_gives_the_same_output_as_shared() {
        let (shared, shared_own) = run_on(DrainThreadPlan::Shared).await;
        let (own, own_own) = run_on(DrainThreadPlan::Own(None)).await;
        assert!(!shared_own);
        assert!(own_own);
        assert_eq!(shared, own);
        assert_eq!(own, (3 * (9_999 * 10_000 / 2), 10_000, true));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_spawn_frame_drain_with_own_thread_runs_on_a_named_thread_and_sees_a_shutdown_notify()
     {
        let stop = std::sync::Arc::new(tokio::sync::Notify::new());
        let s2 = std::sync::Arc::clone(&stop);
        let join = spawn_frame_drain_with(
            async move {
                let name = std::thread::current().name().map(str::to_owned);
                s2.notified().await;
                name
            },
            DrainThreadPlan::Own(None),
            None,
            None,
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        stop.notify_one();
        assert_eq!(
            join.join().await.unwrap().as_deref(),
            Some(DRAIN_THREAD_NAME)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "current_thread")]
    async fn own_thread_pins_to_the_requested_core_when_allowed() {
        let core = 0_usize;
        if !reader_runtime::current_thread_allows_core(core) {
            return;
        }
        let join = spawn_frame_drain_with(
            async move { reader_runtime::current_thread_allows_core(core) },
            DrainThreadPlan::Own(Some(core)),
            Some(core),
            None,
        );
        assert!(join.join().await.unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_receiver_does_not_hang_the_thread() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&finished);
        let join = spawn_frame_drain_with(
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                flag.store(true, std::sync::atomic::Ordering::Release);
                7_u8
            },
            DrainThreadPlan::Own(None),
            None,
            None,
        );
        drop(join);
        // The thread still runs the future to its end (its result send then
        // finds no receiver, which is ignored).
        for _ in 0..200 {
            if finished.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the drain thread did not finish its future after the receiver was dropped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_wave43_dt2_drain_join_bounded_and_no_runtime_leak() {
        // 1. Exported teardown budget accounts for both runtime shutdown and thread join.
        assert_eq!(
            DRAIN_THREAD_TEARDOWN_BUDGET_SECS,
            (DRAIN_RUNTIME_SHUTDOWN_TIMEOUT_MS + DRAIN_THREAD_JOIN_TIMEOUT_MS).div_ceil(1_000)
        );
        assert!(DRAIN_THREAD_TEARDOWN_BUDGET_SECS >= 2);

        // 2. Repeated spawn + join cycles release runtime FDs (behavioral proof
        //    that `runtime` is shut down cleanly rather than leaked).
        #[cfg(target_os = "linux")]
        let fds_before = std::fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .count();
        for round in 0..25_u32 {
            let join = spawn_frame_drain_with(
                async move { round.wrapping_mul(7) },
                DrainThreadPlan::Own(None),
                None,
                None,
            );
            assert!(join.is_own_thread());
            assert_eq!(join.join().await.expect("own drain completes"), round * 7);
        }
        #[cfg(target_os = "linux")]
        {
            let fds_after = std::fs::read_dir("/proc/self/fd")
                .expect("read /proc/self/fd")
                .count();
            // Leaking 25 Tokio runtimes would add 50+ epoll/eventfd FDs;
            // allow small jitter from concurrent test threads in the binary.
            assert!(
                fds_after <= fds_before + 20,
                "possible runtime FD leak across 25 drain cycles: before={fds_before}, after={fds_after}"
            );
        }

        // 3. Normal exit with a wedged blocking task still completes within the
        //    bounded runtime shutdown timeout (not unbounded Runtime::drop).
        let (norm_release_tx, norm_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (norm_started_tx, norm_started_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let norm_started = std::time::Instant::now();
        let normal_with_stuck_blocking = spawn_frame_drain_with(
            async move {
                let _blocking = tokio::task::spawn_blocking(move || {
                    let _ = norm_started_tx.send(());
                    let _ = norm_release_rx.recv();
                });
                let _ = norm_started_rx.recv();
                99_u32
            },
            DrainThreadPlan::Own(None),
            None,
            None,
        );
        assert_eq!(
            normal_with_stuck_blocking
                .join()
                .await
                .expect("bounded normal exit with stuck blocking task"),
            99
        );
        let norm_elapsed = norm_started.elapsed();
        assert!(
            norm_elapsed >= DRAIN_RUNTIME_SHUTDOWN_TIMEOUT
                && norm_elapsed
                    < DRAIN_RUNTIME_SHUTDOWN_TIMEOUT + std::time::Duration::from_secs(3),
            "normal exit should spend bounded shutdown_timeout (~{DRAIN_RUNTIME_SHUTDOWN_TIMEOUT_MS}ms), got {norm_elapsed:?}"
        );
        let _ = norm_release_tx.send(());

        // 4. Panicking future with a wedged blocking task must ALSO run bounded
        //    RuntimeShutdownGuard::drop strictly BEFORE ThreadDoneGuard sets
        //    `done = true` (proving neither unbounded Runtime::drop nor early
        //    `done = true` before runtime shutdown finishes).
        let (panic_release_tx, panic_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (panic_started_tx, panic_started_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let panic_started = std::time::Instant::now();
        let panicking = spawn_frame_drain_with(
            async move {
                let _blocking = tokio::task::spawn_blocking(move || {
                    let _ = panic_started_tx.send(());
                    let _ = panic_release_rx.recv();
                });
                let _ = panic_started_rx.recv();
                panic!("simulated drain panic");
            },
            DrainThreadPlan::Own(None),
            None,
            None,
        );
        let done_latch = match &panicking {
            DrainJoin::Own { done, .. } => std::sync::Arc::clone(done),
            DrainJoin::Shared(_) => panic!("expected own drain thread"),
        };
        let outcome: Result<(), DrainJoinError> = panicking.join().await;
        assert!(matches!(outcome, Err(DrainJoinError::ThreadEnded)));
        assert!(
            *done_latch
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            "done latch must be true after panic join completes"
        );
        let panic_elapsed = panic_started.elapsed();
        assert!(
            panic_elapsed >= DRAIN_RUNTIME_SHUTDOWN_TIMEOUT
                && panic_elapsed
                    < DRAIN_RUNTIME_SHUTDOWN_TIMEOUT + std::time::Duration::from_secs(3),
            "panic unwind must run bounded RuntimeShutdownGuard before done=true (~{DRAIN_RUNTIME_SHUTDOWN_TIMEOUT_MS}ms), got {panic_elapsed:?}"
        );
        let _ = panic_release_tx.send(());

        // 5. Bounded wait_and_join_thread returns false within timeout when a
        //    thread refuses to signal completion (never hangs shutdown).
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let never_done =
            std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let stuck_handle = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let started = std::time::Instant::now();
        let reaped = wait_and_join_thread(
            stuck_handle,
            never_done,
            std::time::Duration::from_millis(25),
        );
        assert!(!reaped, "stuck thread must hit bounded timeout");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "bounded join must not hang"
        );
        let _ = tx.send(());
    }
}
