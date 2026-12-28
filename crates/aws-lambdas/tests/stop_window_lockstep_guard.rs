//! Build-failing ratchet pinning the **evening stop-window lockstep**.
//!
//! The operator's trading window is 08:30–16:30 IST (operator Quote 37,
//! 2026-10-21, plan item 64 — the stop moved back 17:30 → 16:30; it was
//! 08:30–17:30 from operator Quote 14, 2026-08-08; the START is unchanged). FIVE
//! places encode the evening edge, and **four of them will actively fight the
//! schedule if they disagree** — this is not a cosmetic consistency test:
//!
//! | Site | If it stays at the old time |
//! |---|---|
//! | `main.tf` `daily_stop` cron | the box simply stops at the old time |
//! | `hard_stop_guard::in_up_window` | runs HOURLY and **force-stops** any box outside its window → kills the box at 17:00, pages, and silently cancels the extra hour |
//! | `start_watchdog::OPERATING_CLOSE_IST_MINUTES` | the curfew guard **stops** the box 30 min early |
//! | `start_watchdog::STOP_TRIGGER_UTC_HOUR` + its cron | stop-verify fires 45 min BEFORE the stop → a false "auto-stop FAILED" page every trading day |
//! | `.github/workflows/deploy-aws.yml` (2 branches) | a deploy that self-started the box **stops it again inside the window**, and a box down during a paid hour is reported as "intentionally stopped" |
//!
//! So a partial edit does not merely look inconsistent — it produces either a
//! prematurely-killed box or a guaranteed daily false page. A comment cannot
//! catch that; this test can.
//!
//! Authority: `.claude/rules/project/daily-universe-scope-expansion-2026-05-27.md`
//! §7 (schedule note).

#![cfg(test)]

use std::path::{Path, PathBuf};

use tickvault_aws_lambdas::hard_stop_guard::in_up_window;
use tickvault_aws_lambdas::start_watchdog::{
    OPERATING_CLOSE_IST_MINUTES, START_CHECK_UTC_MINUTE, START_RETRY_INTERVAL_MINUTES,
    START_RETRY_LAST_UTC_MINUTE, START_TRIGGER_UTC_HOUR, STOP_TRIGGER_UTC_HOUR,
    STOP_TRIGGER_UTC_MINUTE,
};

use chrono::{TimeZone, Utc};

/// The single source of truth for this test: 00:35 IST (D+1 Tue-Sat) = 19:05 UTC (Mon-Fri)
/// (2026-12-27, operator Quote 71 Choice B full MCX session; 16:30 IST = 11:00 UTC before).
const STOP_IST_HOUR: u32 = 0;
const STOP_IST_MINUTE: u32 = 35;
const STOP_UTC_HOUR: u32 = 19;
const STOP_UTC_MINUTE: u32 = 5;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/aws-lambdas parent")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
}

/// IST is a fixed +05:30 offset, so the UTC/IST pair must be self-consistent
/// (wrapping cleanly across midnight IST for the Choice B 00:35 D+1 stop).
#[test]
fn stop_time_utc_and_ist_agree() {
    let ist_minutes = STOP_IST_HOUR * 60 + STOP_IST_MINUTE;
    let utc_minutes = STOP_UTC_HOUR * 60 + STOP_UTC_MINUTE;
    assert_eq!(
        ist_minutes,
        (utc_minutes + 5 * 60 + 30) % (24 * 60),
        "00:35 IST (next day) must equal 19:05 UTC (+05:30 mod 1440) — this test's own anchors drifted"
    );
}

/// The Rust stop-trigger constants must match the terraform cron.
#[test]
fn start_watchdog_stop_trigger_matches_the_cron() {
    assert_eq!(
        STOP_TRIGGER_UTC_HOUR, STOP_UTC_HOUR,
        "start_watchdog::STOP_TRIGGER_UTC_HOUR must match main.tf daily_stop cron hour"
    );
    assert_eq!(STOP_TRIGGER_UTC_MINUTE, STOP_UTC_MINUTE);

    let tf = read(&repo_root().join("deploy/aws/terraform/main.tf"));
    let live_tf: String = tf
        .lines()
        .map(|l| l.split('#').next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let expected = format!("cron({STOP_UTC_MINUTE} {STOP_UTC_HOUR} ? * MON-FRI *)");
    assert!(
        live_tf.contains(&expected),
        "main.tf must schedule daily_stop at `{expected}` (= {STOP_IST_HOUR:02}:{STOP_IST_MINUTE:02} IST Tue-Sat)"
    );
    assert!(
        !live_tf.contains("cron(0 11 ? * MON-FRI *)"),
        "main.tf still carries the OLD 16:30 IST daily_stop cron (Quote 37) — \
         the box would stop hours before Choice B MCX close (Quote 71)"
    );
    assert!(
        !live_tf.contains("cron(0 12 ? * MON-FRI *)"),
        "main.tf still carries the OLD 17:30 IST daily_stop cron (Quote 14) — \
         the box would stop hours before Choice B MCX close (Quote 71)"
    );
}

/// The morning check's cron must list exactly the slots `is_start_retry`
/// knows: the first one pages, every later one only retries the start. A slot
/// in one place and not the other is a missing retry or a second page.
#[test]
fn start_check_retry_slots_match_the_cron() {
    let step = usize::try_from(START_RETRY_INTERVAL_MINUTES).expect("small interval");
    let minutes: Vec<String> = (START_CHECK_UTC_MINUTE..=START_RETRY_LAST_UTC_MINUTE)
        .step_by(step)
        .map(|m| m.to_string())
        .collect();
    let expected = format!(
        "schedule_expression = \"cron({} {START_TRIGGER_UTC_HOUR} ? * MON-FRI *)\"",
        minutes.join(",")
    );
    let tf = read(&repo_root().join("deploy/aws/terraform/start-watchdog-lambda.tf"));
    let rule = tf
        .split("resource \"aws_cloudwatch_event_rule\" \"start_watchdog_check\" {")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("start-watchdog-lambda.tf must declare the start_watchdog_check rule");
    assert!(
        rule.contains(&expected),
        "the start_watchdog_check rule must carry `{expected}`"
    );
}

/// The stop-VERIFY must fire AFTER the stop, never before.
///
/// This is the concrete failure the old timing produced: a verify firing before
/// the stop reports "auto-stop FAILED" while the box is legitimately still
/// running — a false page every single trading day.
#[test]
fn stop_verify_fires_after_the_stop() {
    let tf = read(&repo_root().join("deploy/aws/terraform/start-watchdog-lambda.tf"));

    // Collect every MON-FRI cron in the file and find the stop_check one by
    // requiring it to be strictly after the stop trigger.
    let mut verify: Option<(u32, u32)> = None;
    for line in tf.lines() {
        let t = line.trim_start();
        if t.starts_with('#') || !t.contains("schedule_expression") {
            continue;
        }
        let Some(open) = t.find("cron(") else {
            continue;
        };
        let rest = &t[open + 5..];
        let Some(close) = rest.find(')') else {
            continue;
        };
        let fields: Vec<&str> = rest[..close].split_whitespace().collect();
        if fields.len() < 5 || fields[4] != "MON-FRI" {
            continue;
        }
        let (Ok(m), Ok(h)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>()) else {
            continue;
        };
        // The stop_check is the only single-minute MON-FRI schedule in the late band.
        if h >= STOP_UTC_HOUR {
            verify = Some((h, m));
        }
    }
    let (vh, vm) = verify
        .expect("start-watchdog-lambda.tf must carry a stop_check cron at or after the stop hour");
    let verify_minutes = vh * 60 + vm;
    let stop_minutes = STOP_UTC_HOUR * 60 + STOP_UTC_MINUTE;
    assert!(
        verify_minutes > stop_minutes,
        "stop_check fires at {vh:02}:{vm:02} UTC but the stop is {STOP_UTC_HOUR:02}:{STOP_UTC_MINUTE:02} UTC. \
         Verifying BEFORE the stop reports a false 'auto-stop FAILED' every trading day."
    );
}

/// The curfew guard must not close before the scheduled stop (session-relative
/// minutes since trading-day 00:00 IST: 24*60 + 35 = 1,475 for 00:35 D+1 IST).
#[test]
fn curfew_close_is_not_before_the_stop() {
    let stop_session_ist_minutes = STOP_UTC_HOUR * 60 + STOP_UTC_MINUTE + 5 * 60 + 30;
    assert!(
        OPERATING_CLOSE_IST_MINUTES >= stop_session_ist_minutes,
        "start_watchdog::OPERATING_CLOSE_IST_MINUTES is {OPERATING_CLOSE_IST_MINUTES} \
         but the scheduled session stop is {stop_session_ist_minutes} ({STOP_IST_HOUR:02}:{STOP_IST_MINUTE:02} D+1 IST). \
         The curfew guard STOPS the box outside operating hours, so a close before the \
         stop kills the box early every day."
    );
}

/// The hourly never-cross guard must consider the whole scheduled window "up",
/// including the exact 19:05 UTC stop minute (so hourly curfew at cron(5 * * * ? *)
/// never races daily_stop + drain_hold) and across midnight IST on Friday night
/// (Sat 00:20 IST = Fri 18:50 UTC is IN; Mon 00:20 IST = Sun 18:50 UTC is OUT).
#[test]
fn hard_stop_up_window_covers_the_whole_scheduled_day() {
    // 2026-08-11 is a Tuesday. Build UTC instants and check the IST semantics.
    let at = |h: u32, m: u32| {
        Utc.with_ymd_and_hms(2026, 8, 11, h, m, 0)
            .single()
            .expect("valid UTC instant")
    };

    // 03:00 UTC = 08:30 IST — the scheduled START must be inside.
    assert!(
        in_up_window(at(3, 0)),
        "08:30 IST (the scheduled start) must be inside the up-window"
    );
    // 19:04 UTC = 00:34 D+1 IST — one minute before the stop must be inside.
    assert!(
        in_up_window(at(19, 4)),
        "00:34 IST must be inside the up-window — otherwise the hourly guard \
         force-stops the box before its scheduled 00:35 IST stop"
    );
    // 19:05 UTC = 00:35 D+1 IST — the stop minute itself is inclusive.
    assert!(
        in_up_window(at(19, 5)),
        "00:35 IST (19:05 UTC, the scheduled stop minute) must be inside the up-window"
    );
    // 19:06 UTC = 00:36 D+1 IST — past the stop, the guard SHOULD act.
    assert!(
        !in_up_window(at(19, 6)),
        "00:36 IST (19:06 UTC) must be OUTSIDE the up-window — the guard is the backstop for \
         a failed stop, so it must not stay permissive all night"
    );
    // Friday night crossing midnight IST: 2026-08-14 is Friday.
    // Fri 18:50 UTC = Sat 00:20 IST (still Friday's Choice B trading night -> IN).
    let fri_night = Utc
        .with_ymd_and_hms(2026, 8, 14, 18, 50, 0)
        .single()
        .expect("valid UTC instant");
    assert!(
        in_up_window(fri_night),
        "Fri 18:50 UTC (Sat 00:20 IST) is Friday's trading night and must be IN"
    );
    let fri_stop = Utc
        .with_ymd_and_hms(2026, 8, 14, 19, 5, 0)
        .single()
        .expect("valid UTC instant");
    assert!(
        in_up_window(fri_stop),
        "Fri 19:05 UTC (Sat 00:35 IST) must be IN (inclusive stop edge)"
    );
    let fri_after = Utc
        .with_ymd_and_hms(2026, 8, 14, 19, 6, 0)
        .single()
        .expect("valid UTC instant");
    assert!(
        !in_up_window(fri_after),
        "Fri 19:06 UTC (Sat 00:36 IST) must be OUT"
    );
    // Weekends are always out, including Sun 18:50 UTC = Mon 00:20 IST!
    let sat = Utc
        .with_ymd_and_hms(2026, 8, 15, 6, 0, 0)
        .single()
        .expect("valid UTC instant");
    assert!(
        !in_up_window(sat),
        "Saturday daytime must always be outside the up-window"
    );
    let sun_night = Utc
        .with_ymd_and_hms(2026, 8, 16, 18, 50, 0)
        .single()
        .expect("valid UTC instant");
    assert!(
        !in_up_window(sun_night),
        "Sun 18:50 UTC (Mon 00:20 IST) is NOT a trading night and must be OUT"
    );
}

/// The operator-facing strings must state the CURRENT stop time.
///
/// Deliberately asserts the POSITIVE, not the absence of "16:30". A first
/// draft of this test banned the old time anywhere in the file and immediately
/// failed on its own re-blessing comment — because house convention REQUIRES
/// dated history to name the value it superseded ("the banner read 16:30 …").
/// Banning the old string would have forced deleting that provenance, which is
/// the opposite of what the rules want. What actually matters is that the
/// string the OPERATOR reads is correct, so that is what is checked.
#[test]
fn operator_facing_messages_state_the_current_stop_time() {
    let root = repo_root();
    let stop = format!("{STOP_IST_HOUR:02}:{STOP_IST_MINUTE:02} IST");

    // The console HTML holds the real banner the operator sees.
    let html = read(&root.join("crates/aws-lambdas/src/operator_control_console.html"));
    let banner = html
        .lines()
        .find(|l| l.contains("stoppedbanner"))
        .expect("console HTML must carry the stopped-box banner");
    assert!(
        banner.contains(&format!("auto-stops {stop}")),
        "the stopped-box banner must say `auto-stops {stop}`; it reads:\n  {banner}"
    );

    // The console offline message and the operator-control assertion must agree.
    let front = read(&root.join("crates/aws-lambdas/src/qdb_console_front.rs"));
    assert!(
        front.contains(&format!("08:30\u{2013}{stop}")),
        "qdb_console_front OFFLINE_MSG must state the 08:30-{stop} window"
    );
    let ctl = read(&root.join("crates/aws-lambdas/src/operator_control.rs"));
    assert!(
        ctl.contains(&format!("auto-stops {stop}")),
        "operator_control must assert the banner's CURRENT text (`auto-stops {stop}`)"
    );
}

/// The 12-hour clock times inside the operator-facing SNS/Telegram bodies are a
/// SEVENTH lockstep site, and the one a reader trusts most.
#[test]
fn operator_facing_stop_times_are_in_lockstep() {
    let root = repo_root();
    let body = read(&root.join("crates/aws-lambdas/src/start_watchdog.rs"));

    // 24h -> 12h with meridiem, the form the message bodies actually use.
    let (h12, meridiem) = match STOP_IST_HOUR {
        0 => (12, "AM"),
        h if h < 12 => (h, "AM"),
        12 => (12, "PM"),
        h => (h - 12, "PM"),
    };
    let current = format!("{h12}:{STOP_IST_MINUTE:02} {meridiem} IST");

    assert!(
        body.contains(&current),
        "start_watchdog.rs operator-facing bodies must name the CURRENT stop \
         time as `{current}` (derived from the Lambda's own UTC trigger \
         constants). A body naming any other time tells the operator the wrong \
         hour — commandment 9 requires a precise IST 12-hour time."
    );

    // Inverted pins: the retired 4:30 PM and 5:30 PM texts must never come back.
    for retired in ["4:30 PM", "5:30 PM"] {
        assert!(
            !body.contains(retired),
            "the retired {retired} IST stop time must not reappear in any \
             operator-facing body in start_watchdog.rs (operator moved the stop to \
             12:35 AM IST on 2026-12-27, Quote 71)."
        );
    }

    // EIGHTH site: the app's own shutdown Telegram (`NotificationEvent::ShutdownInitiated`).
    let events = read(&root.join("crates/core/src/notification/events.rs"));
    let events_code: String = events
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        events_code.contains(&current),
        "notification/events.rs shutdown bodies must name the CURRENT stop time \
         as `{current}`"
    );
    for retired in ["4:30 PM", "5:30 PM"] {
        assert!(
            !events_code.contains(retired),
            "the retired {retired} IST stop time must not reappear in \
             notification/events.rs — it is rendered straight onto the operator's phone"
        );
    }
}

/// The FIFTH site: `.github/workflows/deploy-aws.yml`.
///
/// The expected boundary is DERIVED from this file's own `STOP_IST_*` constants,
/// so moving the window moves this assertion with it and cannot drift again.
#[test]
fn deploy_workflow_encodes_the_same_evening_edge() {
    let wf = read(&repo_root().join(".github/workflows/deploy-aws.yml"));
    let expected = STOP_IST_HOUR * 100 + STOP_IST_MINUTE;

    // Only LIVE shell lines count. A comment carrying an old figure is stale
    // prose, not a decision, and this guard exists for decisions.
    let live: Vec<(usize, &str)> = wf
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l))
        .filter(|(_, l)| !l.trim_start().starts_with('#'))
        // Select ONLY the up-window branches (start at 08:30 IST).
        .filter(|(_, l)| l.contains("$HHMM") && l.contains("-ge 830"))
        .collect();

    assert!(
        live.len() >= 2,
        "expected at least the two window branches in deploy-aws.yml (UP_WINDOW and the \
         auto-stop guard); found {} — if a branch was removed, remove it here too rather \
         than weakening the count",
        live.len()
    );

    for (lineno, line) in &live {
        // A stopped host cannot be woken once EventBridge's stop begins.
        // The separate finalizer still avoids stopping an already-running host at the edge.
        let comparator = if line.contains("UP_WINDOW=yes") {
            "-lt"
        } else {
            "-le"
        };
        assert!(
            line.contains(&format!("{comparator} {expected}")),
            "deploy-aws.yml:{lineno} must use {comparator} {expected} at the {STOP_IST_HOUR:02}:{STOP_IST_MINUTE:02} IST stop: {}",
            line.trim()
        );
    }

    // Belt and braces: no live line anywhere may carry the retired 16:30 or 17:30 figures.
    for (i, line) in wf.lines().enumerate() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        for retired in ["1630", "1730"] {
            assert!(
                !line.contains(retired),
                "deploy-aws.yml:{} still carries the retired {retired} IST edge on a LIVE line. \
                 Operator Quote 71 (2026-12-27) moved the stop to 00:35 IST Tue-Sat. Line: {}",
                i + 1,
                line.trim()
            );
        }
    }

    // An automatic install is refused from 10 minutes before the 00:35 IST stop
    // through 08:29 IST Tue-Sat (covering the stop, post-close sweeps, and drain hold).
    let hhmm = |minute: u32| minute / 60 * 100 + minute % 60;
    let stop = STOP_IST_HOUR * 60 + STOP_IST_MINUTE;
    let refused = format!(
        "[ \"$HHMM\" -ge {} ] && [ \"$HHMM\" -lt 830 ]; then echo \"DEPLOY_SKIP_REASON=too_close_to_stop\"",
        hhmm(stop - 10)
    );
    assert!(
        wf.contains(&refused),
        "deploy-aws.yml must refuse an automatic install close to the stop: {refused}"
    );
}

/// RT4-#7 (2026-12-27): `start_watchdog_post_close_sweep_11` must fire at
/// `cron(30,40,55 19 ? * MON-FRI *)` — never at minute `:50`, which collides
/// with `tv_hard_stop_guard`'s hourly `cron(50 * * * ? *)` and races two
/// concurrent stop Lambdas on the same minute.
#[test]
fn post_close_sweep_11_avoids_hard_stop_guard_50_collision() {
    let root = repo_root();
    let watchdog_tf = read(&root.join("deploy/aws/terraform/start-watchdog-lambda.tf"));
    let sweep_11 = watchdog_tf
        .split("resource \"aws_cloudwatch_event_rule\" \"start_watchdog_post_close_sweep_11\" {")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("start-watchdog-lambda.tf must declare start_watchdog_post_close_sweep_11");
    assert!(
        sweep_11.contains("schedule_expression = \"cron(30,40,55 19 ? * MON-FRI *)\""),
        "start_watchdog_post_close_sweep_11 must pin `30,40,55` (19:30,19:40,19:55 UTC):\n{sweep_11}"
    );
    assert!(
        !sweep_11.contains("30,40,50"),
        "start_watchdog_post_close_sweep_11 must not collide with tv_hard_stop_guard at :50"
    );

    let budget_tf = read(&root.join("deploy/aws/terraform/budget-guards.tf"));
    let guard_rule = budget_tf
        .split("resource \"aws_cloudwatch_event_rule\" \"tv_hard_stop_guard\" {")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("budget-guards.tf must declare tv_hard_stop_guard");
    let guard_minute = guard_rule
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || !trimmed.contains("schedule_expression") {
                return None;
            }
            let inner = trimmed.split("cron(").nth(1)?.split(')').next()?;
            inner.split_whitespace().next()
        })
        .expect("tv_hard_stop_guard must have a cron minute");
    let sweep_minutes: Vec<&str> = sweep_11
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || !trimmed.contains("schedule_expression") {
                return None;
            }
            let inner = trimmed.split("cron(").nth(1)?.split(')').next()?;
            Some(inner.split_whitespace().next()?.split(',').collect())
        })
        .expect("start_watchdog_post_close_sweep_11 must have cron minutes");
    assert!(
        !sweep_minutes.contains(&guard_minute),
        "post_close_sweep_11 minutes {sweep_minutes:?} must not collide with tv_hard_stop_guard minute `{guard_minute}`"
    );
}
