//! A dedicated tokio runtime for the Dhan socket READ tasks (2026-10-02).
//!
//! # The problem this removes
//!
//! Until this module, the sixteen socket read tasks ran on the process's ONE
//! tokio runtime — two worker threads on the deployed box
//! (`TICKVAULT_TOKIO_WORKER_THREADS=2`) — together with the frame drain (the
//! per-frame decode + candle fold, the busiest task in the process) and every
//! background task: QuestDB DDL, partition archive, the depth steering loop,
//! contract attach, token renewal, the API server, health pollers.
//!
//! tokio does not preempt. A task that runs for 20 ms without reaching an
//! `.await` holds its worker for 20 ms. With two workers, the drain on one
//! and any synchronous stretch of background work on the other (a `std::fs`
//! call, a long sort, the seal escalation's inline disk write when its queue
//! is full) left NO worker to poll the sockets. A socket that is not polled
//! does not read, and does not answer Dhan's ping — "more than 40 seconds"
//! of that and Dhan closes it. The reader's own code was already
//! non-blocking ([`super::pool_supervisor::WalRingSink`] is one WAL
//! `try_send` and one ring `try_send`); what it could not control was whether
//! it got a thread at all.
//!
//! # The fix
//!
//! The read tasks run on a runtime of their own, on OS threads named
//! `tv-ws-reader`. Since 2026-12-24 the order-update line runs here too: it
//! parses each order message on this thread, a few a day, so watch
//! `reader_runtime_lag` if that ever grows. Beside the sockets only that lag
//! probe is spawned here. The operating system
//! DOES preempt, so a busy drain or a stuck background task now costs the
//! readers a scheduler time slice, never an unbounded wait. Everything the
//! reader touches across the boundary is runtime-agnostic: tokio `mpsc`
//! channels, atomics, `ArcSwap`. Each socket's wire writer is spawned from
//! inside its read task, so it lands on this runtime too.
//!
//! # Install once, from `main`, and only from `main`
//!
//! [`install_reader_runtime`] is called once at boot. Until it is called —
//! which is every unit and integration test — [`spawn_on_reader_runtime`]
//! falls back to `tokio::spawn` on the caller's runtime, which is exactly the
//! previous behaviour. That keeps paused-clock tests deterministic: a task on
//! a second runtime would not see a test's paused clock.
//!
//! The runtime is held in a `static` and therefore never dropped. Dropping a
//! runtime from inside async code panics, and the read tasks must outlive
//! every other task anyway: shutdown closes the sockets first (Z11d).
//!
//! # Core pinning (2026-10-02, owner-approved `libc` dependency)
//!
//! Each reader thread pins itself to ONE core with `sched_setaffinity`, from
//! the runtime builder's `on_thread_start`. The core is
//! [`WS_READER_CORE_ENV`] (a core id, or `off`); absent, it is
//! [`DEFAULT_WS_READER_CORE`] when the process's allowed set contains it, and
//! no pin otherwise. Core 0 is NEVER used: it services network interrupts,
//! and the reader depends on that softirq work. A refused or failed pin runs
//! the reader unpinned and is logged once at boot (`HOT-PATH-03`); boot never
//! fails over it. `tv_ws_reader_pinned_core` carries the pinned core, or -1.
//! Linux only; every other target runs unpinned.
//!
//! # What this does NOT do
//!
//! * It does not change thread priority.
//! * It does not keep other threads OFF the pinned core: the process may
//!   still run any thread on it. The pin removes the reader's migrations,
//!   not its neighbours.
//!
//! # Complexity
//!
//! [`spawn_on_reader_runtime`] is O(1): one `OnceLock` load and one spawn,
//! once per connection at dial time — never per frame. The pin is one
//! syscall per reader thread, once, at thread start.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU64, Ordering};

/// Environment variable holding the reader runtime's thread count.
///
/// `0` turns the dedicated runtime OFF: the read tasks share the main runtime
/// as they did before 2026-10-02. That is the rollback, and it needs no
/// rebuild — set it in the systemd unit and restart.
pub const WS_READER_THREADS_ENV: &str = "TICKVAULT_WS_READER_THREADS";

/// Thread count when the variable is absent or unusable.
///
/// One thread, because the per-frame work on this runtime is a TLS decrypt,
/// a WebSocket frame decode and two `try_send`s — microseconds — across at
/// most sixteen sockets. A second thread would buy parallel decrypt that the
/// measured frame rate does not need, and costs one more runnable thread on a
/// process confined to two cores.
pub const DEFAULT_WS_READER_THREADS: usize = 1;

/// Largest accepted thread count. Beyond the process's two-core confinement
/// any further thread is a context switch, not throughput; the ceiling only
/// stops a typo from spawning hundreds.
pub const MAX_WS_READER_THREADS: usize = 4;

/// Thread name, so `top -H` / `perf` on the box can attribute CPU to the
/// readers separately from `tv-worker`.
pub const WS_READER_THREAD_NAME: &str = "tv-ws-reader";

/// Name of a blocking-pool thread of the reader runtime: unpinned, and named
/// apart so `top -H` never mistakes it for a reader.
pub const WS_READER_BLOCKING_THREAD_NAME: &str = "tv-ws-reader-bk";

static READER_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Environment variable naming the core the reader threads pin to: a core
/// id, or `off`. Absent means [`DEFAULT_WS_READER_CORE`] when allowed.
pub const WS_READER_CORE_ENV: &str = "TICKVAULT_WS_READER_CORE";

/// Default reader core. The deployed unit confines the process to cores 1-2
/// (`AllowedCPUs=1-2`), so core 1 is the first core the process owns that
/// is not core 0.
pub const DEFAULT_WS_READER_CORE: usize = 1;

/// The core that is never pinned to: it services network interrupts, so a
/// reader there would contend with the softirq work it depends on.
pub const NEVER_PIN_CORE: usize = 0;

/// Largest core id the affinity mask can express (`CPU_SETSIZE` - 1 on glibc).
pub const MAX_WS_READER_CORE: usize = 1023;

/// Core the reader threads are pinned to, or -1. Written by
/// `on_thread_start`, read once at boot for the log and the gauge.
static PINNED_CORE: AtomicI64 = AtomicI64::new(-1);
/// Reader threads whose pin syscall failed.
static PIN_FAILURES: AtomicU64 = AtomicU64::new(0);
/// The last failed pin's OS error number (0 = none).
static PIN_LAST_ERRNO: AtomicI32 = AtomicI32::new(0);
/// Pin attempts made (passed or failed), so the boot report can wait for
/// every worker's pin before it reads the outcome.
static PIN_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
/// How long [`install_reader_runtime`] waits for every worker's pin attempt.
const PIN_SETTLE_DEADLINE_SECS: u64 = 1;
/// [`PIN_SETTLE_DEADLINE_SECS`] as a `Duration`.
const PIN_SETTLE_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(PIN_SETTLE_DEADLINE_SECS);

/// What the reader threads will do about core pinning, decided once in
/// `main` from [`WS_READER_CORE_ENV`] and the process's allowed core set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderCorePlan {
    /// Pin every reader thread to this core.
    Pin(usize),
    /// The operator set `off`.
    Off,
    /// No variable, and [`DEFAULT_WS_READER_CORE`] is not in the allowed set
    /// (a one-core container, or a host confined elsewhere).
    DefaultNotAllowed,
    /// The operator named a core the process may not run on.
    NotAllowed(usize),
    /// The operator named core 0.
    RefusedCoreZero,
    /// The value was not `off` and not a core id up to [`MAX_WS_READER_CORE`].
    Invalid,
    /// Not Linux: there is no affinity call here.
    Unsupported,
}

impl ReaderCorePlan {
    /// The core to pin to, if any.
    #[must_use]
    pub const fn core(self) -> Option<usize> {
        match self {
            Self::Pin(core) => Some(core),
            _ => None,
        }
    }

    /// True when the operator asked for something the process could not do,
    /// which is worth a coded warning. `Off`, `Unsupported` and a default that
    /// does not fit the host are deliberate or expected, not faults.
    #[must_use]
    pub const fn is_refusal(self) -> bool {
        matches!(
            self,
            Self::NotAllowed(_) | Self::RefusedCoreZero | Self::Invalid
        )
    }
}

/// Resolves the pin plan from the raw environment value and a predicate
/// answering "may this process run on core N?". Pure, so every branch is
/// testable without a machine.
#[must_use]
pub fn resolve_ws_reader_core(
    raw: Option<&str>,
    core_allowed: impl Fn(usize) -> bool,
) -> ReaderCorePlan {
    let value = raw.map(str::trim).filter(|v| !v.is_empty());
    let Some(value) = value else {
        return if core_allowed(DEFAULT_WS_READER_CORE) {
            ReaderCorePlan::Pin(DEFAULT_WS_READER_CORE)
        } else {
            ReaderCorePlan::DefaultNotAllowed
        };
    };
    if value.eq_ignore_ascii_case("off") {
        return ReaderCorePlan::Off;
    }
    match value.parse::<usize>() {
        Ok(NEVER_PIN_CORE) => ReaderCorePlan::RefusedCoreZero,
        Ok(core) if core <= MAX_WS_READER_CORE => {
            if core_allowed(core) {
                ReaderCorePlan::Pin(core)
            } else {
                ReaderCorePlan::NotAllowed(core)
            }
        }
        _ => ReaderCorePlan::Invalid,
    }
}

/// Resolves the pin plan for THIS process: reads the allowed core set once.
/// Not Linux: always [`ReaderCorePlan::Unsupported`].
#[must_use]
pub fn resolve_ws_reader_core_for_process(raw: Option<&str>) -> ReaderCorePlan {
    #[cfg(target_os = "linux")]
    {
        match affinity::allowed_cpu_set() {
            Some(set) => resolve_ws_reader_core(raw, |core| affinity::cpu_in_set(&set, core)),
            // The kernel would not say: treat every core as not allowed, so
            // nothing is pinned blind.
            None => resolve_ws_reader_core(raw, |_| false),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = raw;
        ReaderCorePlan::Unsupported
    }
}

/// The core the reader threads are pinned to, or -1 when none is.
#[must_use]
pub fn reader_pinned_core() -> i64 {
    PINNED_CORE.load(Ordering::Relaxed)
}

/// How many reader threads failed to pin, and the last OS error number.
#[must_use]
pub fn reader_pin_failures() -> (u64, i32) {
    (
        PIN_FAILURES.load(Ordering::Relaxed),
        PIN_LAST_ERRNO.load(Ordering::Relaxed),
    )
}

/// Pins the calling thread to `core`, recording the outcome. Runs in
/// `on_thread_start`, so it must not log (`main` builds the runtime before a
/// subscriber exists) and must not panic.
fn pin_this_reader_thread(core: usize) {
    #[cfg(target_os = "linux")]
    {
        match affinity::pin_current_thread(core) {
            Ok(()) => PINNED_CORE.store(i64::try_from(core).unwrap_or(-1), Ordering::Relaxed),
            Err(errno) => {
                PIN_FAILURES.fetch_add(1, Ordering::Relaxed);
                PIN_LAST_ERRNO.store(errno, Ordering::Relaxed);
            }
        }
        // Last, with Release: a reader that sees the count sees the outcome.
        PIN_ATTEMPTS.fetch_add(1, Ordering::Release);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = core;
        PIN_ATTEMPTS.fetch_add(1, Ordering::Release);
    }
}

/// The two affinity syscalls, and nothing else that needs `unsafe`.
///
/// The crate root denies `unsafe_code` outside tests (audit CR-5,
/// 2026-10-11); this module is one of the two production opt-outs (the other is the
/// `statvfs` probe in tickvault-storage, 2026-10-12). Every block in
/// it is bounds-checked and carries a SAFETY note.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // APPROVED: the two affinity syscalls; every block bounds-checked, see SAFETY
mod affinity {
    /// The calling thread's allowed core set (in `main`, before any runtime,
    /// that is the process's — the systemd `AllowedCPUs` cpuset shows here).
    pub(super) fn allowed_cpu_set() -> Option<libc::cpu_set_t> {
        let mut set = empty_set();
        // SAFETY: `set` is a valid, writable `cpu_set_t` and the size passed is its exact size.
        let rc =
            unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) }; // SAFETY: see above
        (rc == 0).then_some(set)
    }

    /// True when `core` is in `set`. Bounds-checked: `CPU_ISSET` indexes the
    /// mask without a check of its own.
    pub(super) fn cpu_in_set(set: &libc::cpu_set_t, core: usize) -> bool {
        if core > super::MAX_WS_READER_CORE {
            return false;
        }
        // SAFETY: `core` is below CPU_SETSIZE (checked above), so the bit index is inside the mask.
        unsafe { libc::CPU_ISSET(core, set) } // SAFETY: see above
    }

    /// Pins the calling thread to `core`. `Err` carries the OS error number.
    pub(super) fn pin_current_thread(core: usize) -> Result<(), i32> {
        if core > super::MAX_WS_READER_CORE {
            return Err(libc::EINVAL);
        }
        let mut set = empty_set();
        // SAFETY: `core` is below CPU_SETSIZE (checked above); `set` is a valid, owned mask.
        unsafe { libc::CPU_SET(core, &mut set) }; // SAFETY: see above
        // SAFETY: `set` is a valid `cpu_set_t` and the size passed is its exact size; pid 0 is this thread.
        let rc =
            unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) }; // SAFETY: see above
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL))
        }
    }

    /// Restores the calling thread to `set` (the process's own core set).
    /// A thread inherits its creator's affinity, so a blocking-pool thread
    /// spawned from a pinned worker starts pinned until this runs.
    pub(super) fn set_current_thread_mask(set: &libc::cpu_set_t) -> Result<(), i32> {
        // SAFETY: `set` is a valid `cpu_set_t` and the size passed is its exact size; pid 0 is this thread.
        let rc = unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), set) }; // SAFETY: see above
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL))
        }
    }

    /// Puts the calling thread on `SCHED_FIFO` at `priority` (2026-10-30,
    /// plan ITEM DT). `Err` carries the OS error number, usually `EPERM`
    /// when the process has neither `CAP_SYS_NICE` nor an `RLIMIT_RTPRIO`.
    pub(super) fn set_current_thread_fifo(priority: i32) -> Result<(), i32> {
        // SAFETY: `sched_param` is a plain C struct of integers (musl adds
        // reserved fields); all-zero is a valid value we then fill.
        let mut param: libc::sched_param = unsafe { std::mem::zeroed() }; // SAFETY: see above
        param.sched_priority = priority;
        // RESET_ON_FORK: a thread this one spawns (a blocking-pool thread) starts
        // back on SCHED_OTHER instead of inheriting the real-time policy.
        let policy = libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK;
        // The raw syscall, not libc's `sched_setscheduler` wrapper: musl (the
        // prod target) stubs that wrapper to return ENOSYS, because POSIX
        // defines it per process while Linux applies it per thread. The
        // kernel reads only `sched_priority`, the first field on both libcs.
        // SAFETY: `param` is a valid, initialised `sched_param` that outlives the call; pid 0 is this thread.
        let rc =
            unsafe { libc::syscall(libc::SYS_sched_setscheduler, 0, policy, &raw const param) }; // SAFETY: see above
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL))
        }
    }

    /// The calling thread's scheduling policy (`SCHED_OTHER` = 0,
    /// `SCHED_FIFO` = 1), or -1 when the kernel would not say.
    pub(super) fn current_thread_policy() -> i32 {
        // The raw syscall, for the same reason as above (musl stubs the wrapper).
        // SAFETY: no pointer arguments; pid 0 is this thread.
        let rc = unsafe { libc::syscall(libc::SYS_sched_getscheduler, 0) }; // SAFETY: see above
        i32::try_from(rc).unwrap_or(-1)
    }

    fn empty_set() -> libc::cpu_set_t {
        // SAFETY: `cpu_set_t` is a plain array of integers; all-zero is the valid empty set.
        unsafe { std::mem::zeroed() } // SAFETY: see above
    }
}

/// Pins the calling thread to `core` (2026-10-30, plan ITEM DT: the frame
/// drain's own thread and the background threads use the same call the
/// readers do). `Err` carries the OS error number; not Linux: `ENOSYS`.
///
/// # Errors
/// The kernel refused the mask (a core outside the cpuset), or the core is
/// above [`MAX_WS_READER_CORE`].
pub fn pin_current_thread_to_core(core: usize) -> Result<(), i32> {
    #[cfg(target_os = "linux")]
    {
        affinity::pin_current_thread(core)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = core;
        Err(libc::ENOSYS)
    }
}

/// True when this thread may run on `core` (its current allowed set).
/// Not Linux: always false, so nothing is pinned blind.
#[must_use]
pub fn current_thread_allows_core(core: usize) -> bool {
    #[cfg(target_os = "linux")]
    {
        affinity::allowed_cpu_set().is_some_and(|set| affinity::cpu_in_set(&set, core))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = core;
        false
    }
}

/// Puts the calling thread on `SCHED_FIFO` at `priority` (plan ITEM DT).
/// Call it only after [`super::hot_thread_placement::decide_hot_rt`] said
/// the kernel's real-time throttle is active.
///
/// # Errors
/// The OS error number (`EPERM` without `CAP_SYS_NICE` / `RLIMIT_RTPRIO`,
/// `EINVAL` for a priority outside 1..=99); not Linux: `ENOSYS`.
pub fn set_current_thread_fifo(priority: u8) -> Result<(), i32> {
    #[cfg(target_os = "linux")]
    {
        affinity::set_current_thread_fifo(i32::from(priority))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = priority;
        Err(libc::ENOSYS)
    }
}

/// True when the calling thread runs on `SCHED_FIFO`. Not Linux: false.
#[must_use]
pub fn current_thread_is_fifo() -> bool {
    #[cfg(target_os = "linux")]
    {
        (affinity::current_thread_policy() & !libc::SCHED_RESET_ON_FORK) == libc::SCHED_FIFO
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Reader threads now on `SCHED_FIFO`.
static RT_APPLIED: AtomicU64 = AtomicU64::new(0);
/// Reader threads whose `SCHED_FIFO` call failed, and the last error number.
static RT_FAILURES: AtomicU64 = AtomicU64::new(0);
static RT_LAST_ERRNO: AtomicI32 = AtomicI32::new(0);

/// How many reader threads took `SCHED_FIFO`, how many failed, and the last
/// OS error number, for the boot log.
#[must_use]
pub fn reader_rt_outcome() -> (u64, u64, i32) {
    (
        RT_APPLIED.load(Ordering::Relaxed),
        RT_FAILURES.load(Ordering::Relaxed),
        RT_LAST_ERRNO.load(Ordering::Relaxed),
    )
}

/// Applies the reader `SCHED_FIFO` priority to the calling worker. Runs in
/// `on_thread_start`: no logging, no panic.
fn apply_reader_rt_priority(priority: u8) {
    match set_current_thread_fifo(priority) {
        Ok(()) => {
            RT_APPLIED.fetch_add(1, Ordering::Relaxed);
        }
        Err(errno) => {
            RT_FAILURES.fetch_add(1, Ordering::Relaxed);
            RT_LAST_ERRNO.store(errno, Ordering::Relaxed);
        }
    }
}

/// Resolves the reader thread count from the raw environment value.
///
/// Fail-SAFE: absent, empty, non-numeric or above [`MAX_WS_READER_THREADS`]
/// all give [`DEFAULT_WS_READER_THREADS`]. `0` is honoured: it is the
/// documented off switch.
#[must_use]
pub fn resolve_ws_reader_threads(raw: Option<&str>) -> usize {
    match raw.map(str::trim) {
        Some(v) if !v.is_empty() => match v.parse::<usize>() {
            Ok(n) if n <= MAX_WS_READER_THREADS => n,
            _ => DEFAULT_WS_READER_THREADS,
        },
        _ => DEFAULT_WS_READER_THREADS,
    }
}

/// Builds (but does not install) a reader runtime with `threads` workers,
/// each pinned to `pin_core` when it is `Some`.
///
/// Only the workers are pinned. Tokio names each thread when it SPAWNS it,
/// and it spawns the workers first, one after another, inside `build()`, so
/// the first `threads` names handed out are the workers' — decided on the
/// building thread, not by which thread happens to start running first. A
/// later blocking-pool thread (`spawn_blocking`, or the hand-off a
/// `block_in_place` makes; the read tasks use neither) is named
/// [`WS_READER_BLOCKING_THREAD_NAME`] and put back on the core set the caller
/// had when the runtime was built: a new thread inherits its creator's
/// affinity, and its creator may be a pinned worker.
///
/// Separate from [`install_reader_runtime`] so a test can build one without
/// touching the process-global slot.
///
/// `rt_priority` (plan ITEM DT, 2026-10-30): a `SCHED_FIFO` priority each
/// worker takes at start, `None` for normal (the default). Set only when
/// [`super::hot_thread_placement::HOT_RT_PRIORITY_ENV`] asks and the kernel's
/// real-time throttle is active. Blocking-pool threads never take it.
///
/// # Errors
/// The OS refused to create a thread.
pub fn build_reader_runtime(
    threads: usize,
    pin_core: Option<usize>,
    rt_priority: Option<u8>,
) -> std::io::Result<tokio::runtime::Runtime> {
    let workers = threads.max(1);
    let named = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(workers)
        .thread_name_fn(move || {
            if named.fetch_add(1, Ordering::Relaxed) < workers {
                // APPROVED: one name String per thread spawn (cold), never per frame
                String::from(WS_READER_THREAD_NAME)
            } else {
                // APPROVED: one name String per thread spawn (cold), never per frame
                String::from(WS_READER_BLOCKING_THREAD_NAME)
            }
        })
        .enable_all();
    let rt_priority = rt_priority.filter(|p| *p > 0);
    if pin_core.is_some() || rt_priority.is_some() {
        #[cfg(target_os = "linux")]
        let unpinned_set = affinity::allowed_cpu_set();
        builder.on_thread_start(move || {
            if std::thread::current().name() == Some(WS_READER_THREAD_NAME) {
                if let Some(core) = pin_core {
                    pin_this_reader_thread(core);
                }
                if let Some(priority) = rt_priority {
                    apply_reader_rt_priority(priority);
                }
                // DT0 (2026-10-29): the worker's thread id, once, so the
                // telemetry thread can read its scheduling wait.
                let _slot = tickvault_storage::hot_thread_sched::register_ws_reader_thread();
            } else if pin_core.is_some() {
                // Best effort: on failure the thread stays on the reader's
                // core, which is the behaviour before this fix, not a fault.
                #[cfg(target_os = "linux")]
                if let Some(set) = unpinned_set.as_ref() {
                    let _restored = affinity::set_current_thread_mask(set);
                }
            }
        });
    } else {
        builder.on_thread_start(|| {
            if std::thread::current().name() == Some(WS_READER_THREAD_NAME) {
                // DT0 (2026-10-29): see the pinned branch above.
                let _slot = tickvault_storage::hot_thread_sched::register_ws_reader_thread();
            }
        });
    }
    builder.build()
}

/// Waits, at most `deadline`, until `expected` pin attempts have been
/// recorded since `before`, so the boot report reads every worker's outcome
/// rather than whichever pinned first. Returns whether they all arrived.
fn wait_for_pin_attempts(before: u64, expected: u64, deadline: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if PIN_ATTEMPTS.load(Ordering::Acquire).saturating_sub(before) >= expected {
            return true;
        }
        if start.elapsed() >= deadline {
            return false;
        }
        // APPROVED-BLOCKING: runs once in `main` before any runtime exists; at most `PIN_SETTLE_DEADLINE`. APPROVED: boot-only bounded wait, never on a hot path.
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// What [`install_reader_runtime`] did, for the boot log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderRuntimeInstall {
    /// A dedicated runtime with this many threads now carries the read tasks.
    Installed(usize),
    /// `threads == 0`: the operator turned it off; read tasks share the main
    /// runtime.
    Disabled,
    /// A runtime was already installed; nothing changed.
    AlreadyInstalled,
}

/// Installs the dedicated reader runtime. Called once, from `main`, before
/// any socket is dialled, and never from inside a runtime (it runs one
/// empty task to completion so a worker has passed its pin before the boot
/// log reads [`reader_pinned_core`]).
///
/// `rt_priority`: the workers' `SCHED_FIFO` priority, `None` for normal
/// (plan ITEM DT; see [`build_reader_runtime`]).
///
/// # Errors
/// The OS refused to create a thread. The caller logs it and boots on the
/// shared runtime — a slower reader is better than no feed.
pub fn install_reader_runtime(
    threads: usize,
    pin_core: Option<usize>,
    rt_priority: Option<u8>,
) -> std::io::Result<ReaderRuntimeInstall> {
    if threads == 0 {
        return Ok(ReaderRuntimeInstall::Disabled);
    }
    if READER_RUNTIME.get().is_some() {
        return Ok(ReaderRuntimeInstall::AlreadyInstalled);
    }
    let attempts_before = PIN_ATTEMPTS.load(Ordering::Acquire);
    let runtime = build_reader_runtime(threads, pin_core, rt_priority)?;
    // APPROVED-BLOCKING: runs once in `main`, before any runtime or socket exists, and waits only for one empty task on a fresh worker.
    let _warmed = runtime.block_on(runtime.spawn(async {}));
    if pin_core.is_some() {
        // A worker whose pin has not run yet would otherwise be missing from
        // the boot report. One that never runs within the deadline counts as
        // a failed pin, so the report says UNPINNED rather than pinned.
        let expected = u64::try_from(threads).unwrap_or(u64::MAX);
        if !wait_for_pin_attempts(attempts_before, expected, PIN_SETTLE_DEADLINE) {
            PIN_FAILURES.fetch_add(1, Ordering::Relaxed);
        }
    }
    match READER_RUNTIME.set(runtime) {
        Ok(()) => Ok(ReaderRuntimeInstall::Installed(threads)),
        // A racing installer won; ours is dropped here, outside any async
        // context (this is called from `main` before `block_on`).
        Err(_ours) => Ok(ReaderRuntimeInstall::AlreadyInstalled),
    }
}

/// The installed reader runtime's handle, if any.
#[must_use]
pub fn reader_runtime_handle() -> Option<tokio::runtime::Handle> {
    // APPROVED: Handle is an Arc; cloned once per socket spawn, never per frame
    READER_RUNTIME.get().map(|rt| rt.handle().clone())
}

/// Spawns a socket read task: on the dedicated reader runtime when one is
/// installed, otherwise on the caller's runtime (`tokio::spawn`).
///
/// # Panics
/// Like `tokio::spawn`, when no runtime is installed and the caller is not
/// inside one.
pub fn spawn_on_reader_runtime<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match READER_RUNTIME.get() {
        Some(rt) => rt.spawn(future),
        None => tokio::spawn(future),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_ws_reader_threads_defaults_on_absent_or_garbage() {
        assert_eq!(resolve_ws_reader_threads(None), DEFAULT_WS_READER_THREADS);
        for bad in ["", "  ", "abc", "-1", "1.5", "99", "18446744073709551616"] {
            assert_eq!(
                resolve_ws_reader_threads(Some(bad)),
                DEFAULT_WS_READER_THREADS,
                "input {bad:?} must fall back to the default"
            );
        }
    }

    #[test]
    fn resolve_ws_reader_threads_honours_zero_as_off_and_valid_counts() {
        assert_eq!(resolve_ws_reader_threads(Some("0")), 0);
        assert_eq!(resolve_ws_reader_threads(Some(" 2 ")), 2);
        assert_eq!(
            resolve_ws_reader_threads(Some(&MAX_WS_READER_THREADS.to_string())),
            MAX_WS_READER_THREADS
        );
    }

    #[test]
    fn install_reader_runtime_with_zero_threads_is_disabled_and_installs_nothing() {
        assert_eq!(
            install_reader_runtime(0, None, None).expect("zero never touches the OS"),
            ReaderRuntimeInstall::Disabled
        );
    }

    /// DT0 (2026-10-29): a reader worker registers its thread id at start,
    /// pinned or not, so the telemetry thread can read its scheduling wait.
    #[test]
    fn test_build_reader_runtime_registers_the_worker_thread_id() {
        use tickvault_storage::hot_thread_sched::{HotThread, registered_thread_id};
        let rt = build_reader_runtime(1, None, None).expect("one thread");
        rt.block_on(async { tokio::spawn(async {}).await.expect("task ran") });
        if std::path::Path::new("/proc/thread-self").exists() {
            assert!(
                registered_thread_id(HotThread::WsReader0) > 0,
                "the first reader worker took slot 0"
            );
        }
    }

    #[test]
    fn build_reader_runtime_names_its_threads_and_runs_tasks() {
        let rt = build_reader_runtime(1, None, None).expect("one thread");
        let name = rt.block_on(async {
            tokio::spawn(async {
                std::thread::current()
                    .name()
                    .map(str::to_owned)
                    .unwrap_or_default()
            })
            .await
            .expect("task ran")
        });
        assert_eq!(name, WS_READER_THREAD_NAME);
    }

    /// Without an installed runtime the spawn lands on the caller's runtime,
    /// which is what every test in the workspace relies on. This test never
    /// installs, so it cannot leak a runtime into its siblings.
    #[tokio::test]
    async fn test_spawn_on_reader_runtime_and_reader_runtime_handle_fall_back_to_the_callers_runtime()
     {
        if reader_runtime_handle().is_some() {
            return;
        }
        // A current-thread test runtime runs its tasks on the test thread.
        let caller = std::thread::current().id();
        let ran_on = spawn_on_reader_runtime(async { std::thread::current().id() })
            .await
            .expect("task ran");
        assert_eq!(ran_on, caller);
    }

    #[test]
    fn test_resolve_ws_reader_core_default_off_zero_invalid_and_not_allowed() {
        let all = |_core: usize| true;
        let none = |_core: usize| false;
        assert_eq!(
            resolve_ws_reader_core(None, all),
            ReaderCorePlan::Pin(DEFAULT_WS_READER_CORE)
        );
        assert_eq!(
            resolve_ws_reader_core(Some("  "), all),
            ReaderCorePlan::Pin(DEFAULT_WS_READER_CORE)
        );
        assert_eq!(
            resolve_ws_reader_core(None, none),
            ReaderCorePlan::DefaultNotAllowed
        );
        for off in ["off", "OFF", " Off "] {
            assert_eq!(resolve_ws_reader_core(Some(off), all), ReaderCorePlan::Off);
        }
        // Core 0 is refused even when the process may run there.
        assert_eq!(
            resolve_ws_reader_core(Some("0"), all),
            ReaderCorePlan::RefusedCoreZero
        );
        assert_eq!(
            resolve_ws_reader_core(Some("2"), all),
            ReaderCorePlan::Pin(2)
        );
        assert_eq!(
            resolve_ws_reader_core(Some("2"), |c| c == 1),
            ReaderCorePlan::NotAllowed(2)
        );
        for bad in ["-1", "abc", "1.5", "1024", "99999999999999999999"] {
            assert_eq!(
                resolve_ws_reader_core(Some(bad), all),
                ReaderCorePlan::Invalid,
                "input {bad:?}"
            );
        }
        assert_eq!(
            resolve_ws_reader_core(Some("1023"), all),
            ReaderCorePlan::Pin(MAX_WS_READER_CORE)
        );
    }

    #[test]
    fn test_reader_core_plan_core_and_is_refusal() {
        assert_eq!(ReaderCorePlan::Pin(3).core(), Some(3));
        for plan in [
            ReaderCorePlan::Off,
            ReaderCorePlan::DefaultNotAllowed,
            ReaderCorePlan::NotAllowed(5),
            ReaderCorePlan::RefusedCoreZero,
            ReaderCorePlan::Invalid,
            ReaderCorePlan::Unsupported,
        ] {
            assert_eq!(plan.core(), None, "{plan:?}");
        }
        assert!(ReaderCorePlan::NotAllowed(5).is_refusal());
        assert!(ReaderCorePlan::RefusedCoreZero.is_refusal());
        assert!(ReaderCorePlan::Invalid.is_refusal());
        assert!(!ReaderCorePlan::Pin(1).is_refusal());
        assert!(!ReaderCorePlan::Off.is_refusal());
        assert!(!ReaderCorePlan::DefaultNotAllowed.is_refusal());
        assert!(!ReaderCorePlan::Unsupported.is_refusal());
    }

    #[test]
    fn test_resolve_ws_reader_core_for_process_never_pins_core_zero() {
        for raw in [None, Some("0"), Some("off"), Some("1"), Some("2")] {
            let plan = resolve_ws_reader_core_for_process(raw);
            assert_ne!(plan.core(), Some(NEVER_PIN_CORE), "input {raw:?}");
            #[cfg(not(target_os = "linux"))]
            assert_eq!(plan, ReaderCorePlan::Unsupported);
        }
        assert_eq!(resolve_ws_reader_core_for_process(Some("off")).core(), None);
    }

    /// Builds a pinned runtime on a core this test process may use (other
    /// than 0) and checks, from inside a reader thread, that the kernel now
    /// confines that thread to exactly that core.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_reader_runtime_pins_threads_and_reader_pinned_core_reports_it() {
        let Some(set) = affinity::allowed_cpu_set() else {
            return;
        };
        let Some(core) = (1..=MAX_WS_READER_CORE).find(|c| affinity::cpu_in_set(&set, *c)) else {
            return; // a one-core box: nothing to pin to but core 0
        };
        let rt = build_reader_runtime(1, Some(core), None).expect("one thread");
        let only_that_core = rt.block_on(async move {
            tokio::spawn(async move {
                let mine = affinity::allowed_cpu_set().expect("own mask");
                (0..=MAX_WS_READER_CORE)
                    .filter(|c| affinity::cpu_in_set(&mine, *c))
                    .eq(std::iter::once(core))
            })
            .await
            .expect("task ran")
        });
        assert!(only_that_core, "reader thread must run on core {core} only");
        assert_eq!(reader_pinned_core(), i64::try_from(core).expect("small"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_regression_build_reader_runtime_leaves_blocking_threads_unpinned() {
        let Some(set) = affinity::allowed_cpu_set() else {
            return;
        };
        let allowed = (0..=MAX_WS_READER_CORE)
            .filter(|c| affinity::cpu_in_set(&set, *c))
            .count();
        let Some(core) = (1..=MAX_WS_READER_CORE).find(|c| affinity::cpu_in_set(&set, *c)) else {
            return;
        };
        if allowed < 2 {
            return; // one allowed core: pinned and unpinned look the same
        }
        let rt = build_reader_runtime(1, Some(core), None).expect("one thread");
        let blocking_allowed = rt.block_on(async {
            // The worker is itself a task on the blocking pool's FIFO queue.
            // If this `spawn_blocking` is queued before the worker's thread
            // has popped it, the second thread can start first and take the
            // worker, so each runs under the other's name. Running a spawned
            // task proves a worker is already executing, so the blocking job
            // below can only go to a new thread. Production builds the
            // runtime at boot and spawns blocking work long after.
            tokio::spawn(async {}).await.expect("a worker is running");
            tokio::task::spawn_blocking(|| {
                assert_eq!(
                    std::thread::current().name(),
                    Some(WS_READER_BLOCKING_THREAD_NAME)
                );
                let mine = affinity::allowed_cpu_set().expect("own mask");
                (0..=MAX_WS_READER_CORE)
                    .filter(|c| affinity::cpu_in_set(&mine, *c))
                    .count()
            })
            .await
            .expect("blocking task ran")
        });
        assert_eq!(
            blocking_allowed, allowed,
            "a blocking-pool thread must keep the process's whole core set"
        );
    }

    /// Plan ITEM DT: a reader runtime built with a priority puts its workers
    /// on SCHED_FIFO, and a blocking-pool thread a worker spawns does NOT
    /// inherit it (SCHED_RESET_ON_FORK). Where this host refuses SCHED_FIFO
    /// (no CAP_SYS_NICE / RLIMIT_RTPRIO), the refusal is counted instead.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_set_current_thread_fifo_reader_rt_outcome_current_thread_is_fifo_on_reader_workers_only()
     {
        let probe = std::thread::spawn(|| set_current_thread_fifo(1))
            .join()
            .expect("probe thread");
        if probe.is_err() {
            let (_, failures_before, _) = reader_rt_outcome();
            let rt = build_reader_runtime(1, None, Some(1)).expect("one thread");
            rt.block_on(async { tokio::spawn(async {}).await.expect("worker ran") });
            assert!(
                reader_rt_outcome().1 > failures_before,
                "a refused SCHED_FIFO must be counted"
            );
            return;
        }
        let rt = build_reader_runtime(1, None, Some(2)).expect("one thread");
        let (worker_fifo, blocking_fifo) = rt.block_on(async {
            tokio::spawn(async {
                let worker = current_thread_is_fifo();
                let blocking = tokio::task::spawn_blocking(current_thread_is_fifo)
                    .await
                    .expect("blocking task ran");
                (worker, blocking)
            })
            .await
            .expect("worker ran")
        });
        assert!(worker_fifo, "the reader worker must run on SCHED_FIFO");
        assert!(
            !blocking_fifo,
            "a blocking-pool thread must start back on SCHED_OTHER"
        );
        assert!(reader_rt_outcome().0 >= 1);
    }

    #[test]
    fn test_build_reader_runtime_without_rt_priority_stays_normal() {
        let rt = build_reader_runtime(1, None, None).expect("one thread");
        let fifo = rt.block_on(async {
            tokio::spawn(async { current_thread_is_fifo() })
                .await
                .expect("worker ran")
        });
        assert!(!fifo, "no priority asked: the worker stays SCHED_OTHER");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_pin_current_thread_to_core_current_thread_allows_core_refuse_an_impossible_core() {
        let err = std::thread::spawn(|| pin_current_thread_to_core(MAX_WS_READER_CORE + 1))
            .join()
            .expect("thread");
        assert_eq!(err, Err(libc::EINVAL));
        assert!(!current_thread_allows_core(MAX_WS_READER_CORE + 1));
    }

    #[test]
    fn test_wait_for_pin_attempts_returns_on_arrival_and_on_deadline() {
        let now = PIN_ATTEMPTS.load(Ordering::Acquire);
        assert!(wait_for_pin_attempts(now, 0, std::time::Duration::ZERO));
        assert!(!wait_for_pin_attempts(
            now,
            u64::MAX,
            std::time::Duration::from_millis(5)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_reader_pin_failures_counts_a_refused_pin_without_panicking() {
        let Some(set) = affinity::allowed_cpu_set() else {
            return;
        };
        let Some(outside) = (1..=MAX_WS_READER_CORE).find(|c| !affinity::cpu_in_set(&set, *c))
        else {
            return;
        };
        let (before, _) = reader_pin_failures();
        std::thread::spawn(move || pin_this_reader_thread(outside))
            .join()
            .expect("pin never panics");
        let (after, errno) = reader_pin_failures();
        assert_eq!(after - before, 1);
        assert_eq!(errno, libc::EINVAL);
    }
}
