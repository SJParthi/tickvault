//! I-P1-11 meta-guard — every DEDUP key in `crates/storage/src/` and
//! `crates/app/src/` that includes `security_id` MUST also include `segment`
//! (or `exchange_segment`) and `feed`, each as a column of its own.
//!
//! Rationale: Dhan reuses numeric `security_id` across different
//! `ExchangeSegment` values. If a QuestDB DEDUP UPSERT key omits
//! `segment`, two distinct instruments that happen to share an id
//! would dedupe into one row and silently corrupt storage. This
//! file scans every `DEDUP_KEY_*` constant in both crates and fails
//! the build if any of them lacks `segment`.
//!
//! 2026-12-24: the key is split into its columns. Before, any text holding
//! "segment" or "exchange" passed (`exchange_timestamp` alone was enough), and
//! only the storage crate was read.
//!
//! See: `.claude/rules/project/security-id-uniqueness.md` (I-P1-11)
//! and `.claude/rules/project/gap-enforcement.md` (STORAGE-GAP-01).

#![cfg(test)]

use std::path::{Path, PathBuf};

/// The crates that create tables.
fn scanned_src_dirs() -> [PathBuf; 2] {
    let storage = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    [storage.join("src"), storage.join("../app/src")]
}

/// The columns of a DEDUP key body.
fn columns(body: &str) -> Vec<&str> {
    body.split(',').map(str::trim).collect()
}

/// What an instrument key still needs to name one instrument of one feed:
/// empty for a key with no `security_id`.
fn missing_identity_columns(body: &str) -> Vec<&'static str> {
    let columns = columns(body);
    let mut missing = Vec::new();
    if columns.contains(&"security_id") {
        if !columns.contains(&"segment") && !columns.contains(&"exchange_segment") {
            missing.push("segment");
        }
        if !columns.contains(&"feed") {
            missing.push("feed");
        }
    }
    missing
}

fn read_rust_files(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| {
        // 2026-08-10: was a silent `else { return; }` — an unreadable or
        // MISSING directory became "nothing to check, pass", so the guard
        // could report green while scanning zero files.
        panic!("guard corpus unreadable {:?}: {}", dir, e)
    });
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(read_rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs")
            && let Ok(content) = std::fs::read_to_string(&path)
        {
            out.push((path, content));
        }
    }
    out
}

/// Returns every `DEDUP_KEY_*` constant with its `"..."` body, across all
/// scanned src files. Robust to rustfmt wrapping the declaration across lines
/// (`const X: &str =\n    "...";`): when the declaration line has no quote, the
/// body is found on a following continuation line.
fn collect_dedup_key_declarations() -> Vec<(PathBuf, usize, String, String)> {
    let mut out = Vec::new();
    let files = scanned_src_dirs()
        .into_iter()
        .flat_map(|dir| read_rust_files(&dir));
    for (path, content) in files {
        let lines: Vec<&str> = content.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if !trimmed.contains("DEDUP_KEY_") || trimmed.starts_with("//") {
                continue;
            }
            // Only match declarations: `const DEDUP_KEY_X: &str = "..."`.
            if !trimmed.contains("const ") || !trimmed.contains(": &str") {
                continue;
            }
            // Extract the constant name — between `const ` and `:`.
            let after_const = line.split("const ").nth(1).unwrap_or("");
            let name = after_const
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            // The quoted body may be on this line OR a continuation line. Scan
            // forward up to a few lines until the first `"..."` literal appears.
            let mut body: Option<String> = None;
            for probe in lines.iter().skip(idx).take(4) {
                if let Some(s) = probe.find('"') {
                    let start = s + 1;
                    if let Some(e) = probe[start..].find('"') {
                        body = Some(probe[start..start + e].to_string());
                        break;
                    }
                }
            }
            if let Some(body) = body {
                out.push((path.clone(), idx.saturating_add(1), name, body));
            }
        }
    }
    out
}

// ============================================================================
// Meta-guard — every DEDUP key touching security_id must include segment
// ============================================================================

#[test]
fn every_dedup_key_with_security_id_must_include_segment() {
    let decls = collect_dedup_key_declarations();
    assert!(
        !decls.is_empty(),
        "no DEDUP_KEY_* declarations found — did the storage module move?"
    );

    let mut violations: Vec<String> = Vec::new();
    for (path, line, name, body) in &decls {
        let missing = missing_identity_columns(body);
        if !missing.is_empty() {
            violations.push(format!(
                "{}:{} — {} = \"{}\" contains `security_id` but NOT {missing:?}. \
                 Dhan reuses security_id across segments; without `segment` in \
                 the DEDUP key, two distinct instruments with the same id \
                 silently collapse into one row, and without `feed` two feeds do.",
                path.display(),
                line,
                name,
                body
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "I-P1-11 / STORAGE-GAP-01 violation — DEDUP keys touching `security_id` \
         MUST include `segment`:\n\n{}\n\n\
         Rule: .claude/rules/project/security-id-uniqueness.md",
        violations.join("\n\n")
    );
}

/// A column that only looks like the segment or the feed is not one.
#[test]
fn missing_identity_columns_reads_whole_columns_only() {
    for (body, missing) in [
        ("ts, security_id, segment, feed", vec![]),
        ("ts, security_id, exchange_segment, feed", vec![]),
        ("ts, order_id, event", vec![]),
        ("ts, security_id, feed", vec!["segment"]),
        ("ts, security_id, exchange_timestamp, feed", vec!["segment"]),
        ("ts, security_id, segment_note, feed", vec!["segment"]),
        ("ts, security_id, segment, feed_seq", vec!["feed"]),
        ("ts,security_id", vec!["segment", "feed"]),
    ] {
        assert_eq!(missing_identity_columns(body), missing, "{body}");
    }
}

#[test]
fn every_dedup_key_is_listed_here_for_auditing() {
    // Ratchet-style audit: the list of DEDUP keys in the codebase must
    // be explicit so a reviewer can eyeball which tables the ban covers.
    // If this count changes, update the assertion AND verify the new key
    // includes `segment` (the test above enforces that independently).
    //
    // #T1a (2026-05-20): the 9 Wave-6 `DEDUP_KEY_CANDLES_*_SHADOW`
    // constants collapsed into a single shared `DEDUP_KEY_CANDLES`.
    // #T2a (2026-05-20): the QuestDB audit-table cleanup deleted 10
    // `*_audit_persistence.rs` modules, removing their `DEDUP_KEY_*`
    // constants (aggregator_seal, bar_correction, decision, open_price,
    // order_update_ws, pnl, self_trade, signal, sl_replacement,
    // volume_nse).
    // #T3 (2026-05-20): instrument_persistence.rs deleted — removes
    // DEDUP_KEY_DERIVATIVE_CONTRACTS + DEDUP_KEY_SUBSCRIBED_INDICES.
    // #T4 (2026-05-20): market_depth / previous_close / indicator_snapshots
    // / obi_snapshots tables dropped — removes DEDUP_KEY_MARKET_DEPTH,
    // DEDUP_KEY_PREVIOUS_CLOSE, DEDUP_KEY_INDICATORS, DEDUP_KEY_OBI.
    // #T5 (2026-05-26): PR-E removed candle_persistence.rs alongside
    // the historical_candles table, eliminating its DEDUP_KEY_CANDLES
    // declaration. Set drops to 2; threshold lowered accordingly.
    //
    // Current set touching `security_id` (2 declaration sites):
    //   DEDUP_KEY_TICKS (tick_persistence.rs),
    //   DEDUP_KEY_CANDLES (shadow_persistence.rs — shared by all 21
    //   plain candle tables).
    //
    // The 2026-05-27 daily-universe lifecycle contracts added
    // `DEDUP_KEY_INSTRUMENT_LIFECYCLE` + `DEDUP_KEY_INSTRUMENT_LIFECYCLE_AUDIT`
    // (both segment-paired per I-P1-11), so the threshold rose from 2 to 4
    // as anticipated. Cluster-C (2026-07-14) rebuilt `DEDUP_KEY_PNL_AUDIT`
    // (pnl_audit_persistence.rs — segment-paired per I-P1-11), raising the
    // observed count further; the assert stays `>= 4`.
    // Stage-2 dead-WS sweep (2026-07-17): `DEDUP_KEY_TICKS` died with the
    // deleted `tick_persistence.rs` (the dead Dhan tick chain — no live
    // writer remained after the Dhan lane 2026-07-13 + Groww live feed
    // 2026-07-15 retirements). The `ticks` TABLE itself stays in QuestDB
    // read-only (SEBI retention — never dropped); only the writer-side
    // constant is gone. Current set touching `security_id`:
    //   DEDUP_KEY_CANDLES (shadow_persistence.rs),
    //   DEDUP_KEY_INSTRUMENT_LIFECYCLE (instrument_lifecycle_persistence.rs),
    //   DEDUP_KEY_INSTRUMENT_LIFECYCLE_AUDIT (instrument_lifecycle_persistence.rs),
    //   DEDUP_KEY_PNL_AUDIT (pnl_audit_persistence.rs).
    //   (Plus the feed-scoreboard/coverage/rest-fetch/spot-1m families that
    //   carry security_id — the scanner lists them all; every one is
    //   segment-paired, enforced independently by the test above.)
    // 2026-08-09: `DEDUP_KEY_TICKS` is BACK — the Dhan live main-feed WS was
    // re-authorized and `tick_persistence.rs` rebuilt with it. The stage-2
    // note above is history, not current state.
    // 2026-08-15: `DEDUP_KEY_MARKET_DEPTH` added (depth_persistence.rs) for
    // the one-common-table depth capture. It carries an extra discriminator
    // the other keys do not need — `depth_kind` — because depth-20 and
    // depth-200 both emit a level 5 bid for the same instrument-second from
    // different sockets, and without it one silently overwrites the other.
    // The segment/feed halves are enforced by the two tests above; the
    // discriminator is enforced at its declaration site.
    let decls = collect_dedup_key_declarations();
    let keys_with_security_id: Vec<&str> = decls
        .iter()
        .filter(|(_, _, _, body)| body.contains("security_id"))
        .map(|(_, _, name, _)| name.as_str())
        .collect();
    assert!(
        keys_with_security_id.len() >= 4,
        "expected at least 4 DEDUP_KEY_* constants touching security_id \
         (DEDUP_KEY_CANDLES, DEDUP_KEY_INSTRUMENT_LIFECYCLE, \
         DEDUP_KEY_INSTRUMENT_LIFECYCLE_AUDIT, DEDUP_KEY_PNL_AUDIT), got {}: {:?}. \
         A decrease means a table was removed — verify the removal was intentional.",
        keys_with_security_id.len(),
        keys_with_security_id,
    );
}

// ============================================================================
// Meta-guard — every audit-table DEDUP key MUST include the designated
// timestamp column `ts` (regression: 2026-05-18 production boot)
// ============================================================================
//
// QuestDB requires the designated timestamp column to be part of every
// `DEDUP UPSERT KEYS(...)` clause. On 2026-05-18 the production boot
// returned HTTP 400 for audit tables (e.g. `last_tick_audit` WARN)
// because their DEDUP key constants omitted `ts` and the DDL
// format string did not prepend it. The 4 latent siblings
// (`order_update_ws_audit`, `sl_replacement_audit`, `open_price_audit`,
// `self_trade_audit`) carried the same omission but had not yet been
// wired into the boot path.
//
// This guard scans every `DEDUP_KEY_*_AUDIT` constant in the storage
// crate and fails the build if any of them omits `ts`. Tables whose
// DDL prepends `ts` at format time may be listed in
// `DDL_PREPENDS_TS_AT_FORMAT_TIME` so the guard allows them. Any new
// audit-table constant added without `ts` (and without an explicit
// format-time prepend) blocks the build.

// #T2a (2026-05-20): the sole entry `DEDUP_KEY_AGGREGATOR_SEAL_AUDIT`
// was removed when the `aggregator_seal_audit` table was dropped by the
// QuestDB table cleanup. The allowlist is now empty.
const DDL_PREPENDS_TS_AT_FORMAT_TIME: &[&str] = &[];

#[test]
fn every_audit_dedup_key_must_include_designated_timestamp_ts() {
    let decls = collect_dedup_key_declarations();
    let mut violations: Vec<String> = Vec::new();

    for (path, line, name, body) in &decls {
        if !name.ends_with("_AUDIT") {
            continue;
        }
        if DDL_PREPENDS_TS_AT_FORMAT_TIME.contains(&name.as_str()) {
            continue;
        }
        // Match `ts` as a whole token (avoid false positives like
        // `candle_ts` or `last_seen_ltt`).
        let has_ts_token = body.split([',', ' ']).map(str::trim).any(|tok| tok == "ts");
        if !has_ts_token {
            violations.push(format!(
                "{}:{} — {} = \"{}\" omits the designated timestamp column `ts`. \
                 QuestDB returns HTTP 400 from `/exec` at boot when the DDL's \
                 `DEDUP UPSERT KEYS(...)` clause does not include the designated \
                 timestamp column. Fix by prepending `ts, ` to the constant body, \
                 OR add the constant name to `DDL_PREPENDS_TS_AT_FORMAT_TIME` if \
                 the DDL format string explicitly prepends `ts`.",
                path.display(),
                line,
                name,
                body
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Audit-table DEDUP key missing `ts` (2026-05-18 production regression):\n\n{}\n\n\
         Cause: last_tick_audit returned HTTP 400 at boot because \
         their DEDUP keys lacked the designated timestamp column. See \
         .claude/rules/project/phase-0-architecture.md (audit-table template).",
        violations.join("\n\n"),
    );
}

// ============================================================================
// Meta-guard — per-feed MARKET-DATA DEDUP keys MUST include `feed`
// (per-feed identity, operator 2026-06-23)
// ============================================================================
//
// A row that is genuinely ONE feed's market data (a Dhan tick vs a Groww tick,
// a Dhan 1m candle vs a Groww 1m candle, a Dhan prev-day OHLC vs a Groww one,
// a Dhan WS lifecycle event vs a Groww one) MUST carry `feed` in its DEDUP key
// so the two feeds never collapse into one row. This ratchets that contract:
// removing `feed` from any of these keys fails the build.
//
// This is the ORIGINAL (pre-2026-06-28) per-feed MARKET-DATA subset. The
// broader rule "feed in EVERY persisted table's key" is enforced by
// `every_persisted_table_dedup_key_must_include_feed` below (operator override
// 2026-06-28 — see that test). This subset is retained as the live-feed
// market-data core; both guards now require `feed` on all of these.
// Stage-2 dead-WS sweep (2026-07-17): `DEDUP_KEY_TICKS` removed from this
// subset — its declaration site (`tick_persistence.rs`) was deleted with the
// dead Dhan tick chain (no live `ticks` writer remains; the table is
// read-only, SEBI-retained). The surviving three keys stay pinned.
// Dead-code sweep batch 1 (2026-07-18): `DEDUP_KEY_PREV_DAY_OHLCV` removed
// from this subset — its declaration site (`prev_day_ohlcv_persistence.rs`)
// was deleted as verified-dead (feeder `prev_day_ohlcv_boot.rs` gone since
// PR-C3, 2026-07-14; zero callers). The `prev_day_ohlcv` table stays
// read-only, SEBI-retained, DB-side DEDUP config intact — the same shape as
// the DEDUP_KEY_TICKS removal above. The surviving two keys stay pinned.
// REBUILD 2026-08-09: `DEDUP_KEY_TICKS` is RE-ADDED to this pinned subset.
// `tick_persistence.rs` was rebuilt for the re-authorized Dhan live main-feed
// WS (`websocket-connection-scope-lock.md`, dated operator quote), so the
// constant exists again — and this is the strongest pin available for it:
// the test below panics if the constant is renamed, removed, or ever loses
// `feed`. `ticks` is the table where losing a key column is most expensive
// (its DEDUP additionally carries `capture_seq`, the intra-second tiebreaker
// without which second-granular Dhan timestamps collapse every tick but the
// last in each second).
// 2026-10-02 (item 45h): `DEDUP_KEY_FEED_AUX_PACKETS` joins — the OI,
// previous-close, market-status, disconnect, out-of-window-tick and
// connect-snapshot rows (`feed_aux_packets`), keyed
// `(ts, security_id, segment, kind, capture_seq, feed)`.
const FEED_KEYED_MARKET_DATA_KEYS: &[&str] = &[
    "DEDUP_KEY_TICKS",
    "DEDUP_KEY_CANDLES",
    "DEDUP_KEY_WS_EVENT_AUDIT",
    "DEDUP_KEY_FEED_AUX_PACKETS",
];

#[test]
fn per_feed_market_data_dedup_keys_must_include_feed() {
    let decls = collect_dedup_key_declarations();
    for expected in FEED_KEYED_MARKET_DATA_KEYS {
        let found = decls.iter().find(|(_, _, name, _)| name == expected);
        let (path, line, _name, body) = found.unwrap_or_else(|| {
            panic!(
                "per-feed DEDUP key `{expected}` not found in storage src — was it \
                 renamed/removed? It MUST exist and include `feed` (operator \
                 2026-06-23 per-feed identity)."
            )
        });
        assert!(
            body.contains("feed"),
            "{}:{} — {} = \"{}\" MUST include `feed` in its DEDUP key so a Dhan \
             and a Groww row for the same instrument/minute stay DISTINCT rows \
             (per-feed identity, operator 2026-06-23). Removing `feed` would \
             collapse the two feeds into one row.",
            path.display(),
            line,
            expected,
            body
        );
    }
}

// ============================================================================
// Meta-guard — EVERY persisted-table DEDUP key MUST include `feed`
// (operator override 2026-06-28 — feed in-key on every persisted table)
// ============================================================================
//
// Operator override 2026-06-28 SUPERSEDES the 2026-06-23 "masters = label-only"
// decision: every persisted QuestDB table's DEDUP UPSERT key must now include
// `feed`, accepting the per-feed-duplicate-universe consequence (each feed gets
// its own row for the same logical key). All writers stamp `'dhan'` today; the
// per-feed-populate work is a SEPARATE follow-up.
//
// Scans EVERY `DEDUP_KEY_*` constant in storage src and fails if any omits the
// bare `feed` token. Removing `feed` from ANY persisted key fails the build.
//
// CORRECTED 2026-09-03: this said "The allowlist is EMPTY — there is no
// persisted table exempt from the rule" — three lines above two entries. It
// was true when written and was never updated when `cross_fill_audit` joined
// on 2026-07-20 and `table_storage_daily` on 2026-08-29. Both exemptions were
// SOUND and are justified immediately below; the CLAIM about them was not.
// (2026-09-05: `cross_fill_audit` is gone — one entry remains.)
// The failure direction is the reassuring one: a reader auditing feed-in-key
// coverage reads "EMPTY — no table is exempt" and stops, never learning that
// two are, or why. `data-integrity.md` repeated the same sentence and is
// corrected in the same commit.
//
// `feed_not_applicable_entries_each_carry_a_dated_justification` below now
// fails the build if a further entry is ever added without its reason, which
// is what the violation message has always demanded and nothing enforced.
// 2026-09-05: the `cross_fill_audit` entry is REMOVED, and it is worth one
// line why rather than a silent deletion. Its 2026-07-20 justification was
// sound — the table's `lane` column WAS its per-feed identity — but
// `DEDUP_KEY_CROSS_FILL_AUDIT` is declared nowhere in the storage crate: the
// table went with the Groww feed removal and the exemption stayed. An
// exemption for a name that does not exist costs nothing today and pre-exempts
// whatever is given that name tomorrow, unreviewed, because the reasoning
// above it already reads as settled. `feed_not_applicable_entries_each_name_a\
// _constant_that_still_exists` now fails the build on that shape; if a
// cross-fill table returns, re-add the entry with a fresh dated reason.
// 2026-08-29 (per-table disk-footprint measurement): `table_storage_daily` is
// exempt because its measured ENTITY is a QuestDB table, not a feed. One row
// records how many bytes `market_depth` occupies on disk — and `market_depth`
// holds rows from every feed at once, so its footprint is not divisible by
// feed and never will be. The obvious "fix" of adding a `feed` column would
// mean either writing the SAME byte count once per feed (a total that
// multiplies when summed — worse than no column) or inventing a per-feed
// attribution QuestDB does not expose. `table_name` IS the identity here, and
// it is in the key.
const FEED_NOT_APPLICABLE_KEYS: &[&str] = &["DEDUP_KEY_TABLE_STORAGE_DAILY"];

#[test]
fn every_persisted_table_dedup_key_must_include_feed() {
    let decls = collect_dedup_key_declarations();
    assert!(
        !decls.is_empty(),
        "no DEDUP_KEY_* declarations found — did the storage module move?"
    );

    let mut violations: Vec<String> = Vec::new();
    for (path, line, name, body) in &decls {
        if FEED_NOT_APPLICABLE_KEYS.contains(&name.as_str()) {
            continue;
        }
        // Match `feed` as a whole token (split on ',' and ' ') so a column like
        // `feed_seq` (none today) could not falsely satisfy the check.
        let has_feed = body
            .split([',', ' '])
            .map(str::trim)
            .any(|tok| tok == "feed");
        if !has_feed {
            violations.push(format!(
                "{}:{} — {} = \"{}\" omits `feed`. operator override 2026-06-28: \
                 feed must be in the DEDUP key of EVERY persisted table so a Dhan \
                 and a (future) Groww row for the same logical key stay DISTINCT \
                 rows. Add `feed` to the key (and the CREATE DDL + the \
                 ALTER/backfill/DEDUP-ENABLE self-heal). If a table is genuinely \
                 exempt, add its constant name to FEED_NOT_APPLICABLE_KEYS WITH a \
                 dated operator quote justifying it.",
                path.display(),
                line,
                name,
                body
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "feed-in-key violation (operator override 2026-06-28) — every persisted \
         DEDUP key MUST include `feed`:\n\n{}\n\n\
         Rule: .claude/rules/project/data-integrity.md (feed-in-key everywhere)",
        violations.join("\n\n")
    );
}

// ============================================================================
// Self-tests for the helpers
// ============================================================================

// Stage-2 dead-WS sweep (2026-07-17): the self-test previously anchored on
// `DEDUP_KEY_TICKS` (tick_persistence.rs), which was deleted with the dead
// Dhan tick chain. Re-pointed to `DEDUP_KEY_CANDLES` (shadow_persistence.rs
// — the LIVE seal-chain key) so the scanner's discovery is still proven
// non-vacuous against a real declaration.
#[test]
fn self_test_collect_finds_candles_dedup_key() {
    let decls = collect_dedup_key_declarations();
    let names: Vec<&str> = decls.iter().map(|(_, _, n, _)| n.as_str()).collect();
    assert!(
        names.contains(&"DEDUP_KEY_CANDLES"),
        "DEDUP_KEY_CANDLES must be discovered by the scanner. Names: {:?}",
        names
    );
}

#[test]
fn self_test_collect_returns_non_empty_bodies() {
    let decls = collect_dedup_key_declarations();
    for (path, line, name, body) in &decls {
        assert!(
            !body.is_empty(),
            "empty body for {} at {}:{}",
            name,
            path.display(),
            line
        );
    }
}

/// Every `FEED_NOT_APPLICABLE_KEYS` entry must carry a dated justification in
/// this file.
///
/// The violation message in `every_persisted_table_dedup_key_must_include_feed`
/// has always instructed: *"add its constant name to FEED_NOT_APPLICABLE_KEYS
/// WITH a dated operator quote justifying it"*. Nothing enforced the second
/// half, so an exemption could be added as a bare string and the rule it
/// escapes would look untouched.
///
/// That is not hypothetical here. Both current entries ARE justified — but the
/// comment three lines above them claimed the list was EMPTY for six weeks,
/// which is what a silent addition looks like from the outside.
/// A feed-in-key exemption must name a constant that EXISTS.
///
/// `DEDUP_KEY_CROSS_FILL_AUDIT` is in `FEED_NOT_APPLICABLE_KEYS` and is
/// declared NOWHERE in `crates/*/src` — the table it exempted was never built,
/// or was removed. The exemption outlived it, and nothing noticed, because the
/// list is only ever read to SKIP names: a skip for a name that never appears
/// costs nothing and says nothing.
///
/// What it costs is later. The next person to add a `cross_fill_audit` table
/// inherits a feed-in-key exemption they never asked for and no reviewer sees,
/// because the justification comment above the list already reads as though
/// the decision was made. That is precisely the stale-row class this file's
/// own 2026-09-03 correction records, one level up: there the stale claim was
/// in prose, here it is in the enforcement itself.
///
/// The sibling `feed_not_applicable_entries_each_carry_a_dated_justification`
/// checks that an entry has a REASON. This checks that it has a SUBJECT.
#[test]
fn feed_not_applicable_entries_each_name_a_constant_that_still_exists() {
    let decls = collect_dedup_key_declarations();
    assert!(
        !decls.is_empty(),
        "no DEDUP_KEY_* declarations found — the scanner is broken and this test \
         would pass vacuously"
    );
    let declared: std::collections::BTreeSet<&str> =
        decls.iter().map(|(_, _, name, _)| name.as_str()).collect();

    let stale: Vec<&str> = FEED_NOT_APPLICABLE_KEYS
        .iter()
        .copied()
        .filter(|name| !declared.contains(name))
        .collect();

    assert!(
        stale.is_empty(),
        "STALE feed-in-key exemption(s): {stale:?}\n\n\
         Each name in FEED_NOT_APPLICABLE_KEYS exempts a DEDUP key from the operator's \
         2026-06-28 feed-in-key override. These names match no constant in the storage \
         crate, so they exempt nothing today — and pre-exempt whatever is given that name \
         tomorrow, silently. Remove the entry (and its justification comment) when its \
         table goes; re-add it with a fresh dated reason if the table returns."
    );
}

#[test]
fn feed_not_applicable_entries_each_carry_a_dated_justification() {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dedup_segment_meta_guard.rs"),
    )
    .expect("this guard can read its own source");

    // A justification is a COMMENT line naming the table and carrying a date.
    // Requiring both is what stops a bare re-listing of the name from passing.
    let dated_comments: Vec<&str> = src
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("//"))
        .filter(|l| {
            l.as_bytes().windows(10).any(|w| {
                w[0..2] == *b"20"
                    && w[2..4].iter().all(u8::is_ascii_digit)
                    && w[4] == b'-'
                    && w[5..7].iter().all(u8::is_ascii_digit)
                    && w[7] == b'-'
                    && w[8..10].iter().all(u8::is_ascii_digit)
            })
        })
        .collect();

    assert!(
        !dated_comments.is_empty(),
        "found no dated comments at all — the scanner broke, not the file"
    );

    let mut undocumented: Vec<String> = Vec::new();
    for entry in FEED_NOT_APPLICABLE_KEYS {
        // `DEDUP_KEY_CROSS_FILL_AUDIT` -> `cross_fill_audit`, the name the
        // justification prose actually uses.
        let table = entry
            .strip_prefix("DEDUP_KEY_")
            .unwrap_or(entry)
            .to_ascii_lowercase();
        if !dated_comments.iter().any(|c| c.contains(&table)) {
            undocumented.push(format!("{entry} (looked for `{table}`)"));
        }
    }

    assert!(
        undocumented.is_empty(),
        "EXEMPTION WITHOUT A REASON: {} entry/entries in FEED_NOT_APPLICABLE_KEYS \
         have no dated comment in this file naming the table:\n    {}\n\n\
         Every exemption from the 2026-06-28 feed-in-key override must say WHEN \
         it was granted and WHY that table's identity is not per-feed — the two \
         existing entries do. An exemption nobody wrote a reason for is \
         indistinguishable from one nobody decided, which is the state this \
         whole guard exists to make impossible.",
        undocumented.len(),
        undocumented.join("\n    ")
    );
}
