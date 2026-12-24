//! Config keys that look like switches and control nothing.
//!
//! No config struct in this workspace uses `#[serde(deny_unknown_fields)]` —
//! **zero occurrences** — so any key that matches no field is silently
//! discarded at load. The key stays in the file, reads like a live control, and
//! does nothing. This branch already fixed exactly one instance of that
//! (`groww_enabled = false` in `production.toml`, a switch for a field that no
//! longer existed); the CLASS was never swept.
//!
//! Sweeping it found **10 more**, and three of them are in `production.toml`:
//!
//! ```toml
//! [network]
//! # Static IP verification mandatory for order APIs (SEBI April 2026)
//! ip_verification_enabled = true
//! ip_check_interval_secs  = 300
//!
//! [risk]
//! auto_halt_on_error = true
//! ```
//!
//! An operator auditing that file would reasonably conclude a regulatory IP
//! control is switched on and errors auto-halt trading. Neither key is read by
//! anything. The IP verifier itself was retired in July — it has no production
//! callers — so `= true` is not merely ignored, it names a mechanism that no
//! longer exists.
//!
//! **What this test does and does not do.** It does NOT delete the keys and it
//! does NOT add `deny_unknown_fields`. The second is the real fix and is
//! deliberately not taken here: it changes boot behaviour, and a stale key
//! would stop the app starting rather than be ignored — a fine trade, but one
//! that belongs in its own change with the operator's eyes on it, not smuggled
//! into an audit. What it does is stop the set GROWING silently, and put the
//! ten on the record where the next reader trips over them.
//!
//! The re-wire path is real for at least one of them: the boot IP gate is
//! documented as needing to be re-armed before live orders. That is an argument
//! for keeping the key and knowing it is inert — not for pretending it works.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/common -> crates -> repo root")
        .to_path_buf()
}

/// Keys known to have no reader, each with why it is still in the file.
///
/// This list may SHRINK freely — wiring a key up or deleting it is progress.
/// Growing it means a new dead switch was written, and that needs saying out
/// loud in the same change.
const KNOWN_INERT: &[(&str, &str)] = &[
    (
        "morning_run_ist",
        "base.toml [cross_verify], schedule for a comparator that no longer runs.",
    ),
    (
        "intraday_run_ist",
        "base.toml [cross_verify], same comparator.",
    ),
    (
        "timeframes_intraday",
        "base.toml [cross_verify], same comparator.",
    ),
    (
        "tolerance_price",
        "base.toml [cross_verify], same comparator.",
    ),
    (
        "tolerance_volume",
        "base.toml [cross_verify], same comparator.",
    ),
    (
        "block_trading_on_mismatch",
        "base.toml [cross_verify]. Reads as a trading kill-switch driven by \
         comparator disagreement. Nothing reads it.",
    ),
];

/// Keys that DO match a struct field, which nothing outside `config.rs` reads.
///
/// The check above cannot see these: a key's own field declaration in
/// `config.rs` satisfies its word match. Changing one of them changes nothing
/// (at most boot refuses a malformed value), so none may be relied on in an
/// incident. This list may only SHRINK: wire a key or delete it with its field.
const UNREAD_FIELDS: &[&str] = &[
    // [dhan]: Master URLs are constants; the socket count is a constant.
    "instrument_csv_fallback_url",
    "instrument_csv_url",
    "max_websocket_connections",
    // [dhan_data_api]: Its limiter was deleted; pacing is a fixed constant.
    "target_rps",
    // [features]: Rollback flags of an old wave; `FeaturesConfig` says it is plumbing only.
    "audit_tables_enabled",
    "fast_boot_60s_deadline",
    "hotpath_async_writers",
    "market_open_self_test",
    "phase2_emit_guard",
    "previous_close_persist",
    "realtime_guarantee_score",
    "ws_depth_ou_sleep_until_open",
    "ws_main_sleep_until_open",
    // [feeds.truedata]: The TrueData feed is off and not built yet.
    "bidask",
    "max_symbols",
    "use_tcp_fallback",
    // [greeks]: The greeks pipeline was deleted.
    "dividend_yield",
    "fetch_interval_secs",
    "iv_solver_max_iterations",
    "iv_solver_tolerance",
    "risk_free_rate",
    // [historical]: The candle fetcher it configured was deleted.
    "lookback_days",
    "max_retries",
    "request_delay_ms",
    "request_timeout_secs",
    // [index_constituency]: The downloader it configured was replaced by `master_download`.
    "download_timeout_secs",
    "inter_batch_delay_ms",
    "max_concurrent_downloads",
    // [instrument]: The CSV downloader it configured was replaced by `master_download`.
    "build_window_end",
    "build_window_start",
    "csv_cache_directory",
    "csv_cache_filename",
    "csv_download_timeout_secs",
    "daily_download_time",
    // [network]: The connect timeout is a constant.
    "websocket_connect_timeout_ms",
    // [questdb]: The app talks to QuestDB over HTTP only.
    "ilp_port",
    "pg_port",
    // [scoreboard]: Nothing reads the fold switch.
    "presence_fold_enabled",
    // [trading]: Format-checked at boot only. `order_cutoff_time` stops no order.
    "data_collection_end",
    "data_collection_start",
    "market_open_time",
    "order_cutoff_time",
    "timezone",
    // [websocket]: Settings of the deleted connection pool; the live feed uses constants.
    "connection_stagger_ms",
    "max_consecutive_pong_failures",
    "ping_interval_secs",
    "pong_timeout_secs",
    "reconnect_initial_delay_ms",
    "reconnect_max_attempts",
    "reconnect_max_delay_ms",
    "subscription_batch_size",
];

/// Keys read through a method of their config struct: `(key, method)`.
const READ_THROUGH_METHOD: &[(&str, &str)] =
    &[("digest_window_secs", "digest_window_secs_clamped")];

const CONFIG_FILES: &[&str] = &[
    "config/base.toml",
    "config/production.toml",
    "config/local.toml",
];

/// Every `key = value` name declared in the config files.
fn declared_keys() -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for rel in CONFIG_FILES {
        let Ok(body) = std::fs::read_to_string(repo_root().join(rel)) else {
            continue;
        };
        for line in body.lines() {
            let t = line.trim();
            if t.starts_with('#') || t.starts_with('[') {
                continue;
            }
            let Some((lhs, _)) = t.split_once('=') else {
                continue;
            };
            let name = lhs.trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            {
                keys.insert(name.to_string());
            }
        }
    }
    keys
}

/// Every production source file (never tests — a key mentioned only by a test
/// is not read by the running program).
fn production_files() -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![repo_root().join("crates")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !matches!(n, "target" | "tests" | "benches" | "fuzz") {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|s| s.to_str()) == Some("rs")
                && let Ok(body) = std::fs::read_to_string(&p)
            {
                out.push((p, body));
            }
        }
    }
    out
}

/// Concatenated production source.
fn production_source() -> String {
    production_files()
        .into_iter()
        .map(|(_, body)| body)
        .collect()
}

/// Production source where a config field can be READ: every file but
/// `config.rs` (which declares and range-checks the fields), without comment
/// lines and without the trailing `mod tests` block.
fn field_reader_source() -> String {
    let config = Path::new("common").join("src").join("config.rs");
    let mut out = String::new();
    for (path, body) in production_files() {
        if path.ends_with(&config) {
            continue;
        }
        let code = body
            .split_once("#[cfg(test)]\nmod tests {")
            .map_or(body.as_str(), |(code, _)| code);
        for line in code.lines() {
            if !line.trim_start().starts_with("//") {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Whether `src` accesses a field or method called `key` (`.key`). By name
/// only: a same-named field of another struct also counts, so this can miss an
/// unread key and never invents one.
fn has_field_read(src: &str, key: &str) -> bool {
    src.match_indices(key).any(|(i, _)| {
        let after = src[i + key.len()..].chars().next();
        src[..i].ends_with('.') && after.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
    })
}

fn has_reader(src: &str, key: &str) -> bool {
    // Word-boundary match: `foo` must not be satisfied by `foo_bar`.
    src.match_indices(key).any(|(i, _)| {
        let before = src[..i].chars().next_back();
        let after = src[i + key.len()..].chars().next();
        let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        boundary(before) && boundary(after)
    })
}

#[test]
fn no_new_config_key_is_silently_ignored() {
    let src = production_source();
    assert!(
        src.len() > 100_000,
        "production source scan returned {} bytes — it is broken, and a broken \
         scan would report every key as unread",
        src.len()
    );

    let known: BTreeSet<&str> = KNOWN_INERT.iter().map(|(k, _)| *k).collect();
    let mut new_inert = Vec::new();
    for key in declared_keys() {
        if !has_reader(&src, &key) && !known.contains(key.as_str()) {
            new_inert.push(key);
        }
    }

    assert!(
        new_inert.is_empty(),
        "these config keys have NO reader in production source:\n  {}\n\n\
         No config struct sets serde(deny_unknown_fields), so a key that \
         matches no field is silently discarded at load — it stays in the file \
         reading like a live control and does nothing. If the key is meant to \
         work, wire it. If it is a leftover, delete it. If it is deliberately \
         inert pending a re-wire, add it to KNOWN_INERT with the reason.",
        new_inert.join("\n  ")
    );
}

/// A key whose only appearance is its struct field is as dead as one with no
/// field at all, and reads even more like a live control.
#[test]
fn no_new_config_field_is_loaded_and_never_read() {
    let src = field_reader_source();
    assert!(src.len() > 100_000, "the source scan is broken");
    let listed: BTreeSet<&str> = UNREAD_FIELDS
        .iter()
        .copied()
        .chain(KNOWN_INERT.iter().map(|(k, _)| *k))
        .collect();
    let declared = declared_keys();
    let is_read = |key: &str| {
        has_field_read(&src, key)
            || READ_THROUGH_METHOD
                .iter()
                .any(|(k, method)| *k == key && has_field_read(&src, method))
    };

    let new_unread: Vec<&String> = declared
        .iter()
        .filter(|k| !listed.contains(k.as_str()) && !is_read(k))
        .collect();
    assert!(
        new_unread.is_empty(),
        "these config keys load into a struct field that no production code \
         reads, so changing them does nothing: {new_unread:?}. Read the field \
         where the behaviour lives, or delete the key and its field."
    );

    let finished: Vec<&&str> = UNREAD_FIELDS
        .iter()
        .filter(|k| !declared.contains(**k) || is_read(k))
        .collect();
    assert!(
        finished.is_empty(),
        "these keys are now read or gone; remove them from UNREAD_FIELDS: {finished:?}"
    );
}

#[test]
fn has_field_read_needs_a_field_access() {
    assert!(has_field_read("let x = cfg.target_rps;", "target_rps"));
    assert!(!has_field_read("target_rps: 3,", "target_rps"));
    assert!(!has_field_read("cfg.target_rps_floor", "target_rps"));
}

#[test]
fn the_known_inert_list_only_shrinks() {
    let src = production_source();
    let revived: Vec<&str> = KNOWN_INERT
        .iter()
        .filter(|(k, _)| has_reader(&src, k))
        .map(|(k, _)| *k)
        .collect();
    assert!(
        revived.is_empty(),
        "these keys are listed as inert but now HAVE a reader — good news, and \
         the list must shrink in the same change so it does not keep claiming \
         a live control is dead:\n  {}",
        revived.join("\n  ")
    );
}

#[test]
fn the_retired_ip_gate_is_not_advertised_as_a_live_control() {
    // Wave-12: `ip_verification_enabled`, `ip_check_interval_secs`, and
    // `auto_halt_on_error` were deleted from production.toml so operators are
    // never misled by dead safety/regulatory switches. Pin that none of them
    // silently return without a real production reader.
    let prod = std::fs::read_to_string(repo_root().join("config/production.toml"))
        .expect("production.toml must exist");
    let prod_non_comment: String = prod
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let src = production_source();
    for key in [
        "ip_verification_enabled",
        "ip_check_interval_secs",
        "auto_halt_on_error",
    ] {
        if prod_non_comment.contains(key) {
            assert!(
                has_reader(&src, key),
                "{key} was re-added to production.toml without a real reader in production source"
            );
        }
    }
}

#[test]
fn guard_self_test() {
    let src = production_source();
    assert!(
        has_reader(&src, "security_id"),
        "word-boundary matcher cannot find a key that is demonstrably read"
    );
    assert!(
        !has_reader(&src, "definitely_not_a_config_key_anywhere"),
        "word-boundary matcher invents readers for keys that do not exist"
    );
    // A prefix must NOT satisfy a longer key, or every short key looks read.
    assert!(
        !has_reader("let questdb_host = 1;", "questdb"),
        "matcher treats `questdb` as read because `questdb_host` exists — it \
         would mark almost every key as having a reader"
    );
}
