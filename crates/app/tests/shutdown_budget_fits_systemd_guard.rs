//! Source-scan ratchet — the app's shutdown budgets MUST fit inside
//! systemd's `TimeoutStopSec`.
//!
//! **The defect this pins closed (found 2026-08-21).** The shutdown path in
//! `crates/app/src/main.rs` runs two bounded waits SEQUENTIALLY:
//!
//! | constant | value | order |
//! |---|---|---|
//! | `DHAN_LANE_SHUTDOWN_FLUSH_BUDGET_SECS` | 20s | first (main.rs:3552) |
//! | `SEAL_WRITER_SHUTDOWN_BUDGET_SECS` | 75s | second (main.rs:3585) |
//! | `SEAL_ESCALATION_SHUTDOWN_BUDGET_SECS` | 5s | third (added 2026-08-28) |
//! | `WAL_SPILL_SHUTDOWN_BUDGET_SECS` | 10s | fourth (added 2026-08-28) |
//! | `DHAN_SOCKET_STOP_BUDGET_SECS` | 5s | now FIRST, before all four (added 2026-10-02, Z11d) |
//! | `SEAL_UNWRITTEN_MARK_FINISH_BUDGET_SECS` | 2s | after the escalation queue (counted 2026-10-11, CONC-1) |
//! | `INSTANCE_LOCK_RELEASE_BUDGET_SECS` | 3s | after the WAL drain (added 2026-10-11, CONC-4) |
//! | `SHUTDOWN_FLUSH_TIMEOUT_SECS` (core) | 10s | last, the Telegram flush (counted 2026-10-11, CONC-1) |
//!
//! **⚠ CORRECTED 2026-10-11 (audit CONC-1).** Until this date the guard summed
//! only the first five rows. The crash-marker finish and the Telegram flush
//! were already bounded waits on the same sequential path, so the real worst
//! case was 137 s against `TimeoutStopSec=145`: an 8 s margin where the
//! second test claimed at least 20. Both are now in the sum.
//!
//! …for a worst case of **95 seconds**, while `deploy/systemd/tickvault.service`
//! carried `TimeoutStopSec=30`. systemd therefore SIGKILLed the process 65s
//! before the app was willing to stop.
//!
//! The cost was not theoretical. If the lane flush used its full 20s, the
//! seal writer received **10s of its 75s budget**; at the measured
//! ~10,200 seals/sec that drains ~102,000 of a possible 600,000 seals at the
//! 25,000-instrument ceiling (that ceiling is `AGGREGATOR_MAX_SLOTS ×
//! TF_COUNT` and was written at TF_COUNT=24; the 2026-09-19 nine-frame
//! collapse put it at 225,000 and `TF_COUNT` 10 since 2026-09-22 puts it at
//! **250,000**, so the same 10s drains ~102,000 of 250,000 — the seals LOST
//! are unchanged, only the fraction moved).
//! The remainder — **including every instrument's final bar of the session
//! on every frame** (this read "final daily bar" until 2026-09-19; the D1
//! frame it named is retired, and the widest surviving frame is M60) — was
//! destroyed by the SIGKILL, with no counter moving,
//! because a killed process cannot log its own death.
//!
//! The sharpest part: the 75s constant's OWN comment reasons about this exact
//! hazard ("overrunning systemd's stop timeout earns a SIGKILL, which loses
//! the very tail this exists to save") and was then set to 2.5x the timeout it
//! names. A correct comment is not a gate. Nothing compared the two files, so
//! they drifted — the identical shape as the `WATCHDOG_INTERVAL_SECS x 2 <=
//! WatchdogSec` pin in `systemd_boot_notify_guard.rs`, which is why this guard
//! is written as its sibling.
//!
//! **2026-12-24: the list cannot be forgotten.** The sum was a hand-kept list,
//! so a new wait under a new name was not counted and nothing failed. Every
//! call on the stop path of `main.rs` must now be named here, either as a wait
//! with its budget (`STOP_PATH_WAITS`, summed) or as reviewed and not waiting
//! (`NOT_A_WAIT`); an unknown name fails. Honest limit: what a listed function
//! does inside is judged when its row is written, not on every run.
//!
//! This pins the RELATIONSHIP, never the literals: raise either app budget, or
//! lower the timeout, and the build fails with the arithmetic spelled out.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/app -> repo root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let p = repo_root().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

/// Strip `//`-comments so a doc-comment mention can never vacuously satisfy a
/// pin (the house convention — see `systemd_boot_notify_guard.rs`).
fn strip_comments(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read `const <NAME>: u64 = <N>;` from real (non-comment) source.
fn const_secs(src: &str, name: &str) -> u64 {
    let code = strip_comments(src);
    let needle = format!("const {name}: u64 =");
    let at = code
        .find(&needle)
        .unwrap_or_else(|| panic!("{name} not found in production source — was it renamed?"));
    code[at + needle.len()..]
        .split(';')
        .next()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or_else(|| panic!("{name} is not a plain integer literal"))
}

const MAIN: &str = "crates/app/src/main.rs";

/// Every bounded wait between "shutdown classified" and the end of the
/// process, in order: the function called, what its arguments must name (empty
/// when the limit lives inside it), the constant that bounds it, and the file
/// that defines the constant. They run one after the other, so they are summed.
const STOP_PATH_WAITS: &[(&str, &str, &str, &str)] = &[
    (
        "stop_feed_sockets",
        "DHAN_SOCKET_STOP_BUDGET",
        "DHAN_SOCKET_STOP_BUDGET_SECS",
        MAIN,
    ),
    (
        "timeout",
        "DHAN_LANE_SHUTDOWN_FLUSH_BUDGET",
        "DHAN_LANE_SHUTDOWN_FLUSH_BUDGET_SECS",
        MAIN,
    ),
    (
        "timeout",
        "SEAL_WRITER_SHUTDOWN_BUDGET",
        "SEAL_WRITER_SHUTDOWN_BUDGET_SECS",
        MAIN,
    ),
    // A poll inside a loop that ends at SEAL_ESCALATION_SHUTDOWN_BUDGET.
    (
        "sleep",
        "SEAL_ESCALATION_JOIN_POLL",
        "SEAL_ESCALATION_SHUTDOWN_BUDGET_SECS",
        MAIN,
    ),
    (
        "timeout",
        "SEAL_UNWRITTEN_MARK_FINISH_BUDGET",
        "SEAL_UNWRITTEN_MARK_FINISH_BUDGET_SECS",
        MAIN,
    ),
    (
        "shutdown",
        "WAL_SPILL_SHUTDOWN_BUDGET",
        "WAL_SPILL_SHUTDOWN_BUDGET_SECS",
        "crates/storage/src/ws_frame_spill.rs",
    ),
    (
        "save_at_stop",
        "",
        "SHUTDOWN_LOSS_SAVE_BUDGET_SECS",
        "crates/app/src/shutdown_loss_carryover.rs",
    ),
    (
        "release_instance_lock_at_shutdown",
        "INSTANCE_LOCK_RELEASE_BUDGET",
        "INSTANCE_LOCK_RELEASE_BUDGET_SECS",
        MAIN,
    ),
    (
        "shutdown_order_runtime",
        "ORDER_RUNTIME_SHUTDOWN_BUDGET",
        "ORDER_RUNTIME_SHUTDOWN_BUDGET_SECS",
        "crates/app/src/order_runtime.rs",
    ),
    (
        "shutdown_trade_diary",
        "TRADE_DIARY_SHUTDOWN_BUDGET",
        "TRADE_DIARY_SHUTDOWN_BUDGET_SECS",
        "crates/app/src/trade_diary/mod.rs",
    ),
    (
        "shutdown_flush",
        "",
        "SHUTDOWN_FLUSH_TIMEOUT_SECS",
        "crates/core/src/notification/service.rs",
    ),
    (
        "flush_log_worker_guards",
        "LOG_GUARD_FLUSH_BUDGET",
        "LOG_GUARD_FLUSH_BUDGET_SECS",
        "crates/app/src/observability.rs",
    ),
];

/// Calls on the stop path that were read and do not hold it up. Put a name
/// here only when it returns at once; anything that can wait gets a budget and
/// a row above.
const NOT_A_WAIT: &[&str] = &[
    "abort",
    "abort_handle",
    "and_then",
    "as_ref",
    "as_secs",
    "begin_shutdown",
    "clone",
    "code_str",
    "counter!",
    "ctrl_c", // in its own task: a second Ctrl+C ends the process
    "drop",
    "error!",
    "escalation_seals_lost",
    "exit",
    "finish_unwritten_mark_after_writer_timeout", // on a blocking thread, waited for with a budget
    "finish_unwritten_mark_at_shutdown",          // the same
    "get",
    "increment",
    "info!",
    "is_err",
    "is_finished",
    "join", // only after is_finished
    "last_writer_held_seals",
    "load",
    "lock", // a slot no one holds while waiting
    "map_or",
    "notify", // starts a background send
    "notify_one",
    "now",
    "ok",
    "saturating_add",
    "saturating_sub",
    "seals_dropped",
    "seals_dropped_below_floor",
    "send", // a watch channel
    "spawn",
    "spawn_blocking",
    "store",
    "take",
    "timestamp",
    "warn!",
];

/// The code of `main.rs` from the "shutdown classified" line to the end of
/// that function, without comments and string contents.
fn stop_path(main_rs: &str) -> String {
    let code = strip_comments(main_rs);
    let (_, tail) = code
        .split_once("\"shutdown classified\"")
        .expect("the stop path starts at the `shutdown classified` line");
    let body = tail.split("\n}\n").next().unwrap_or_default();
    let mut out = String::new();
    for line in body.lines() {
        out.push_str(line.split(" // ").next().unwrap_or_default());
        out.push('\n');
    }
    without_strings(&out)
}

/// `"text"` becomes `""`, so a word before a bracket in a message is no call.
fn without_strings(code: &str) -> String {
    let mut out = String::new();
    let (mut inside, mut escaped) = (false, false);
    for ch in code.chars() {
        if ch == '"' && !escaped {
            inside = !inside;
            out.push(ch);
        } else if !inside {
            out.push(ch);
        }
        escaped = inside && ch == '\\' && !escaped;
    }
    out
}

/// Every call in `code`: its name (with `!` for a macro) and its arguments.
/// Constructors and constants (`Some(`, `FOO(`) are skipped.
fn calls(code: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (open, _) in code.match_indices('(') {
        let before = &code[..open];
        let (before, bang) = before
            .strip_suffix('!')
            .map_or((before, ""), |rest| (rest, "!"));
        let start = before
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |at| at + 1);
        let name = &before[start..];
        if !name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') {
            continue;
        }
        let mut depth = 0_usize;
        let end = code[open..]
            .char_indices()
            .find(|(_, c)| {
                match *c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => (),
                }
                depth == 0
            })
            .map_or(code.len(), |(at, _)| open + at);
        found.push((format!("{name}{bang}"), code[open + 1..end].to_string()));
    }
    found
}

/// What is wrong with a stop path, in words; empty when every wait is listed.
fn unlisted_waits(code: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let mut used = vec![0_usize; STOP_PATH_WAITS.len()];
    for (name, arguments) in calls(code) {
        let rows: Vec<usize> = (0..STOP_PATH_WAITS.len())
            .filter(|&row| STOP_PATH_WAITS[row].0 == name)
            .collect();
        if rows.is_empty() {
            if !NOT_A_WAIT.contains(&name.as_str()) {
                problems.push(format!("`{name}` is called but is in neither list"));
            }
            continue;
        }
        match rows
            .iter()
            .find(|&&row| arguments.contains(STOP_PATH_WAITS[row].1))
        {
            Some(&row) => used[row] += 1,
            None => problems.push(format!("`{name}({arguments})` has no listed budget")),
        }
    }
    for (row, count) in used.iter().enumerate() {
        if *count != 1 {
            problems.push(format!(
                "`{}` is listed once and called {count} times",
                STOP_PATH_WAITS[row].2
            ));
        }
    }
    // `something.await` with no call in front of it waits without a limit.
    for (at, _) in code.match_indices(".await") {
        if !code[..at].trim_end().ends_with(')') {
            let line = code[..at].lines().last().unwrap_or_default().trim();
            problems.push(format!("`{line}.await` waits without a limit"));
        }
    }
    problems
}

/// The longest the stop path can take, in seconds.
fn worst_case_secs() -> u64 {
    STOP_PATH_WAITS
        .iter()
        .map(|(_, _, constant, file)| const_secs(&read(file), constant))
        .sum()
}

/// Read `TimeoutStopSec=<N>` from the unit file, ignoring `#` comments.
fn timeout_stop_secs(unit: &str) -> u64 {
    unit.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| l.strip_prefix("TimeoutStopSec="))
        .unwrap_or_else(|| panic!("TimeoutStopSec not found in tickvault.service"))
        .trim()
        .parse()
        .expect("TimeoutStopSec must be a plain integer (seconds)")
}

#[test]
fn app_shutdown_budgets_fit_inside_systemd_stop_timeout() {
    let timeout = timeout_stop_secs(&read("deploy/systemd/tickvault.service"));
    // The waits are SEQUENTIAL on the same path, so the worst case is the
    // SUM. Summing (rather than taking the max) is the whole point: the bug
    // was that the seal writer inherited only the remainder after the lane
    // flush had already spent its budget.
    let worst_case = worst_case_secs();
    let rows: String = STOP_PATH_WAITS
        .iter()
        .map(|(_, _, constant, file)| {
            format!("  {constant} = {}s\n", const_secs(&read(file), constant))
        })
        .collect();
    assert!(
        worst_case < timeout,
        "SHUTDOWN BUDGET OVERRUN — systemd will SIGKILL the app mid-drain.\n\
         {rows}\
         worst-case app shutdown = {worst_case}s\n\
         systemd TimeoutStopSec  = {timeout}s\n\
         A SIGKILL here destroys the day's final bar for every instrument and\n\
         every timeframe still buffered, and the process cannot log its own\n\
         death — the loss is silent.\n\
         Fix by raising TimeoutStopSec in deploy/systemd/tickvault.service to\n\
         at least {}s, NOT by shrinking a drain budget that was sized from a\n\
         live measurement.",
        worst_case + 25
    );
}

#[test]
fn stop_timeout_keeps_a_real_margin_not_a_hairline() {
    let timeout = timeout_stop_secs(&read("deploy/systemd/tickvault.service"));
    let worst_case = worst_case_secs();
    let margin = timeout.saturating_sub(worst_case);

    // A one-second margin technically passes the test above while leaving no
    // room for the process teardown that follows the drain (API + otel
    // shutdown, partition detach). 20s is the floor.
    assert!(
        margin >= 20,
        "TimeoutStopSec={timeout}s leaves only {margin}s over the {worst_case}s worst-case \
         drain. The final teardown (API + otel shutdown, partition detach) runs AFTER the \
         drain and needs headroom; a hairline margin is a SIGKILL on a slow day. Require >= 20s."
    );
}

/// Regression (2026-12-24): the sum above was a list kept by hand, so a wait
/// added under a new name was never counted.
#[test]
fn test_regression_every_wait_on_the_stop_path_is_counted() {
    let code = stop_path(&read(MAIN));
    assert!(calls(&code).len() > 60, "the scan is broken");
    let problems = unlisted_waits(&code);
    assert!(
        problems.is_empty(),
        "the stop path of main.rs changed:\n  {}\nA call that can wait needs a constant \
         budget and a row in STOP_PATH_WAITS (and its name in the TimeoutStopSec rationale of \
         tickvault.service); one that returns at once goes into NOT_A_WAIT.",
        problems.join("\n  ")
    );
    // Each way a new wait can be added is refused.
    for (added, why) in [
        ("tickvault_app::x::drain_everything().await;", "a new name"),
        ("tickvault_app::x::write_it_all(dir);", "a blocking call"),
        (
            "tokio::time::timeout(NEW_BUDGET, handle).await;",
            "a new budget",
        ),
        (
            "tokio::time::timeout(SEAL_WRITER_SHUTDOWN_BUDGET, x).await;",
            "a budget twice",
        ),
        ("let _ = other_task.await;", "a bare wait"),
        ("receiver.recv();", "a channel"),
        ("std::thread::sleep(LONG);", "a sleep"),
    ] {
        assert!(
            !unlisted_waits(&format!("{code}\n{added}")).is_empty(),
            "{why}"
        );
    }
    // And a listed wait that is gone must leave the list.
    let gone = code.replace("save_at_stop(", "code_str(");
    assert!(!unlisted_waits(&gone).is_empty());
    assert_eq!(without_strings(r#"a("b (c\" d")"#), r#"a("")"#);
}

#[test]
fn the_stop_timeout_is_documented_as_derived_not_guessed() {
    let unit = read("deploy/systemd/tickvault.service");
    // The value is load-bearing arithmetic, so the unit file must NAME every
    // constant it is derived from. Renaming a constant without updating the
    // rationale leaves the next reader unable to re-derive the number.
    for (_, _, needle, _) in STOP_PATH_WAITS {
        assert!(
            unit.contains(needle),
            "tickvault.service must name {needle} in the TimeoutStopSec rationale so the \
             value can be re-derived rather than guessed at."
        );
    }
}

/// Z11b (2026-10-02): under `panic = "abort"` the panic hook is the last code
/// that runs, so it must give the WAL writer its bounded drain BEFORE handing
/// over to the default hook (after which the process aborts), and after the
/// synchronous panic line (which must never wait behind anything). The
/// writer-thread skip lives inside `drain_registered_for_abort`; this pins
/// that the hook reaches it and in which order.
#[test]
fn the_panic_hook_drains_the_wal_before_it_aborts() {
    let main_rs = strip_comments(&read("crates/app/src/main.rs"));
    let hook_at = main_rs
        .find("std::panic::set_hook(")
        .expect("main.rs installs a panic hook");
    let hook = &main_rs[hook_at..];
    let end = hook
        .find("default_panic_hook(panic_info)")
        .expect("the hook chains to the default hook");
    let hook = &hook[..end];
    let sync_line = hook
        .find("append_panic_line_sync(")
        .expect("the hook writes the synchronous panic line");
    let drain = hook
        .find("drain_registered_for_abort(")
        .expect("the hook must drain the WAL spill before the default hook aborts the process");
    assert!(
        sync_line < drain,
        "the synchronous panic line must be written before the WAL drain waits"
    );
    // Audit OBS-1 (2026-10-11): errors.log is not shipped to CloudWatch, the
    // hourly errors.jsonl file is. The hook writes the crash there too, and
    // before the WAL drain, which waits up to its budget.
    let jsonl_line = hook
        .find("append_panic_jsonl_line_sync(")
        .expect("the hook writes the panic line into the shipped errors.jsonl stream");
    assert!(
        jsonl_line < drain,
        "the shipped errors.jsonl panic line must be written before the WAL drain waits"
    );
    // Review of OBS-1 (2026-10-11): the call must target ERRORS_JSONL_DIR, the
    // directory the CloudWatch agent tails. Any other directory keeps the
    // order above green while the crash line never reaches the shipped stream.
    let jsonl_call = &hook[jsonl_line..];
    let jsonl_call = &jsonl_call[..jsonl_call
        .find(");")
        .expect("the errors.jsonl panic call ends with );")];
    assert!(
        jsonl_call.contains("ERRORS_JSONL_DIR"),
        "the errors.jsonl panic line must be written into observability::ERRORS_JSONL_DIR, \
         the directory the CloudWatch agent ships: {jsonl_call}"
    );
    let agent = read("deploy/aws/cloudwatch-agent.json");
    assert!(
        agent.contains("\"/opt/tickvault/data/logs/machine/errors.jsonl.2*\""),
        "the CloudWatch agent must tail data/logs/machine/errors.jsonl.2*, the directory \
         ERRORS_JSONL_DIR names (pinned to data/logs/machine in observability.rs)"
    );
    // Review of OBS-1 (2026-10-11): in the abort build the tracing line that
    // carries `wal_drain` dies with the process, so the drain outcome gets its
    // own synchronous line, after the drain and before the default hook.
    let drain_line = hook
        .find("append_panic_wal_drain_jsonl_line_sync(")
        .expect("the hook writes the WAL drain outcome synchronously");
    assert!(
        drain < drain_line,
        "the WAL drain outcome line must be written after the drain returns"
    );
    let drain_call = &hook[drain_line..];
    let drain_call = &drain_call[..drain_call
        .find(");")
        .expect("the drain outcome call ends with );")];
    assert!(
        drain_call.contains("ERRORS_JSONL_DIR"),
        "the WAL drain outcome line must go to the shipped errors.jsonl directory: {drain_call}"
    );
    assert!(
        hook.contains("WAL_ABORT_DRAIN_BUDGET"),
        "the hook's WAL drain must be bounded by WAL_ABORT_DRAIN_BUDGET"
    );

    let spill_rs = read("crates/storage/src/ws_frame_spill.rs");
    let body_at = spill_rs
        .find("pub fn drain_registered_for_abort(")
        .expect("drain_registered_for_abort exists");
    let body = &spill_rs[body_at..];
    let skip = body
        .find("WAL_WRITER_THREAD_NAME")
        .expect("the drain must skip the writer thread, which cannot wait for itself");
    let wait = body
        .find(".wait(")
        .expect("the drain waits on the handshake");
    assert!(
        skip < wait,
        "the writer-thread skip must come before any wait"
    );
}

/// Audit CR-3 (2026-10-11): the panic hook is installed before any boot work
/// that can panic or that a panic must cover — the config load, the first
/// spawned task, the first OS thread and the WAL writer — and after the
/// one-shot CLI short-circuits, which never run the app. Until this date it
/// sat after ~40 spawns and the WAL thread, so an early panic left only the
/// default stderr message. (2026-10-11, review of G5-crash: the config load
/// is now `boot_helpers::layered_config_figment`, since G6-input INP-14; the
/// anchor below follows it.)
#[test]
fn the_panic_hook_is_installed_before_any_boot_work() {
    let main_rs = strip_comments(&read("crates/app/src/main.rs"));
    let start = main_rs
        .find("async fn async_main(")
        .expect("main.rs has async_main");
    let body = &main_rs[start..];
    let hook = body
        .find("std::panic::set_hook(")
        .expect("async_main installs the panic hook");
    let cli = body
        .find("ensure_questdb::is_invocation(")
        .expect("async_main short-circuits the ensure-questdb CLI");
    assert!(
        cli < hook,
        "the hook must come after the one-shot CLI short-circuits"
    );
    for later in [
        "tokio::spawn(",
        "WsFrameSpill::new_with_guard(",
        "std::thread::Builder::new(",
        "layered_config_figment(",
    ] {
        let at = body
            .find(later)
            .unwrap_or_else(|| panic!("async_main no longer contains {later}"));
        assert!(
            hook < at,
            "the panic hook must be installed before the first {later} in async_main"
        );
    }
}

/// Z11d (2026-10-02): the sockets must be CLOSED before the lane drain is
/// stopped, and the drain before the WAL writer. Until then nothing closed
/// the sockets, so they kept appending to a WAL whose writer was being shut
/// down, and records landing after its last empty poll were lost silently.
#[test]
fn shutdown_closes_the_sockets_before_the_lane_and_the_wal() {
    let main_rs = strip_comments(&read("crates/app/src/main.rs"));
    let stop = main_rs
        .find("stop_feed_sockets(DHAN_SOCKET_STOP_BUDGET)")
        .expect("shutdown must close the Dhan feed sockets");
    let lane = main_rs
        .find("dhan_feed_shutdown.notify_one()")
        .expect("shutdown signals the lane drain");
    let wal = main_rs
        .find("spill.shutdown(")
        .expect("shutdown drains the WAL writer");
    assert!(
        stop < lane,
        "the sockets must close before the lane drain is signalled"
    );
    assert!(lane < wal, "the lane must stop before the WAL writer does");

    let stack = strip_comments(&read("crates/app/src/dhan_feed_stack.rs"));
    let body_at = stack
        .find("async fn request_stop_and_wait(")
        .expect("the socket-stop wait exists");
    let body = &stack[body_at..];
    let request = body.find("stop.request()").expect("it requests the stop");
    let wait = body
        .find("alive.load(")
        .expect("it waits on the live socket count");
    assert!(
        request < wait,
        "the stop is requested before the wait begins"
    );
}
