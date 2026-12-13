//! Meta-guard: every storage table-name constant MUST have a retention
//! decision — i.e. it must be covered by the partition manager's HOUR/DAY
//! sweep lists OR the EXEMPT list in `partition_manager.rs`.
//!
//! This prevents the 2026-06-05 stale-coverage bug from ever recurring: the
//! sweep lists had drifted to name DELETED tables while OMITTING every live
//! growing table, so nothing was swept (a storage/cost runaway). With this
//! guard, adding a new `*_audit`/data table with a `…TABLE…` constant but
//! forgetting to give it a retention decision fails the build.

use std::fs;
use std::path::Path;

/// Collect every lowercase snake-case string literal in a file. The three
/// retention lists (and the pinning unit tests) in `partition_manager.rs` name
/// each covered table, so a table is "covered" iff its name appears here.
fn string_literals(text: &str) -> Vec<String> {
    text.split('"')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1) // odd segments are inside quotes
        .map(|(_, s)| s.to_string())
        .filter(|s| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
        .collect()
}

/// Is this a plausible bare table name — lowercase/digits/underscore only?
///
/// This is what excludes DDL strings (spaces, uppercase) from being mistaken
/// for table names.
fn looks_like_table_name(val: &str) -> bool {
    !val.is_empty()
        && val
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Every `NAME = "value"` pair in a file, for constants whose value is a bare
/// table name. Used to build the alias-resolution map from `constants.rs`.
fn table_name_bindings(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !t.contains("const ") || !t.contains(": &str") {
            continue;
        }
        let Some(name_start) = t.find("const ") else {
            continue;
        };
        let after = &t[name_start + 6..];
        let Some(colon) = after.find(':') else {
            continue;
        };
        let name = after[..colon].trim().to_string();
        if let Some(start) = t.find("= \"") {
            let rest = &t[start + 3..];
            if let Some(end) = rest.find('"') {
                let val = &rest[..end];
                if looks_like_table_name(val) {
                    out.push((name, val.to_string()));
                }
            }
        }
    }
    out
}

/// Extract the table NAME behind every `const …TABLE… : &str = …` declaration
/// in a storage module — whether it is written as a string literal or as an
/// ALIAS of a constant declared in `crates/common/src/constants.rs`.
///
/// The alias arm was added 2026-08-15 after a test audit found this guard blind
/// to the two HIGHEST-VOLUME tables in the system. `TICKS_TABLE` and
/// `MARKET_DEPTH_TABLE` are both written as
/// `pub const X_TABLE: &str = QUESTDB_TABLE_X;` — no `= "` on the line — so the
/// old literal-only extractor skipped them entirely, and the literal they point
/// at lives in the `common` crate, outside the `src` directory this guard walks.
///
/// A guard whose stated purpose is "adding a new data table but forgetting a
/// retention decision fails the build" was therefore silent about `ticks` and
/// `market_depth`. Both happened to be covered by hand; nothing forced that.
fn table_name_constants(text: &str, aliases: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if !t.contains("const ") || !t.contains("TABLE") || !t.contains(": &str") {
            continue;
        }
        // Arm 1: a direct string literal — `= "foo_audit";`
        if let Some(start) = t.find("= \"") {
            let rest = &t[start + 3..];
            if let Some(end) = rest.find('"') {
                let val = &rest[..end];
                if looks_like_table_name(val) {
                    out.push(val.to_string());
                    continue;
                }
            }
        }
        // Arm 2: an ALIAS — `= QUESTDB_TABLE_FOO;` — resolved through the map.
        let Some(eq) = t.find('=') else { continue };
        let rhs = t[eq + 1..].trim().trim_end_matches(';').trim();
        // Accept both a bare identifier and a path-qualified one.
        let ident = rhs.rsplit("::").next().unwrap_or(rhs).trim();
        if ident.is_empty() || ident.contains(' ') || ident.contains('"') {
            continue;
        }
        if let Some((_, val)) = aliases.iter().find(|(name, _)| name == ident) {
            out.push(val.clone());
        }
    }
    out
}

/// The `NAME -> "table"` map, read from the crate that actually holds the
/// literals. Resolving aliases needs it; without it arm 2 above is inert.
fn common_table_aliases() -> Vec<(String, String)> {
    let constants = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../common/src/constants.rs")
        .canonicalize()
        .expect("crates/common/src/constants.rs must exist — the alias map depends on it");
    let text = fs::read_to_string(&constants).expect("read constants.rs");
    table_name_bindings(&text)
}

#[test]
fn every_storage_table_constant_has_a_retention_decision() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let pm =
        fs::read_to_string(src.join("partition_manager.rs")).expect("read partition_manager.rs");
    let covered = string_literals(&pm);
    let aliases = common_table_aliases();

    let mut missing: Vec<String> = Vec::new();
    let mut seen_any_alias = false;
    for entry in fs::read_dir(&src).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        for tbl in table_name_constants(&text, &aliases) {
            if tbl == "ticks" || tbl == "market_depth" {
                seen_any_alias = true;
            }
            if !covered.contains(&tbl) {
                missing.push(format!("{tbl}  (constant in {})", path.display()));
            }
        }
    }

    // NON-VACUITY. The alias arm is the whole point of the 2026-08-15 fix, and
    // an alias resolver that silently resolves nothing looks exactly like one
    // that works — the failure mode this guard exists to catch, reproduced
    // inside the guard itself. `ticks` and `market_depth` are BOTH declared as
    // aliases, so if neither surfaces, arm 2 is dead.
    assert!(
        seen_any_alias,
        "the alias resolver found neither `ticks` nor `market_depth` — both are declared as \
         `pub const X_TABLE: &str = QUESTDB_TABLE_X;`, so arm 2 of table_name_constants has \
         stopped resolving and this guard is once again blind to the two highest-volume tables"
    );

    assert!(
        missing.is_empty(),
        "these storage table-name constants have NO retention decision — add each \
         to HOUR_PARTITIONED_TABLES / DAY_PARTITIONED_TABLES or \
         RETENTION_EXEMPT_TABLES in partition_manager.rs:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn guard_helpers_are_sane() {
    // self-test the extractors so a future refactor can't silently neuter them
    let sample = r#"
        pub const FOO_TABLE: &str = "foo_audit";
        const BAR_DDL: &str = "CREATE TABLE x ( a int )";
        let xs = &["foo_audit", "kept"];
    "#;
    let no_aliases: Vec<(String, String)> = Vec::new();
    assert_eq!(
        table_name_constants(sample, &no_aliases),
        vec!["foo_audit".to_string()]
    );
    assert!(string_literals(sample).contains(&"foo_audit".to_string()));
    assert!(string_literals(sample).contains(&"kept".to_string()));
    // the DDL string (has spaces/uppercase) must NOT be treated as a table name
    assert!(
        !table_name_constants(sample, &no_aliases)
            .iter()
            .any(|t| t.contains(' '))
    );

    // ARM 2 self-test — the alias form that made this guard blind to `ticks`
    // and `market_depth` until 2026-08-15. Without the alias map it must
    // resolve to NOTHING (proving the old behaviour); with it, to the name.
    let aliased = r#"pub const TICKS_TABLE: &str = QUESTDB_TABLE_TICKS;"#;
    assert!(
        table_name_constants(aliased, &no_aliases).is_empty(),
        "premise: with no alias map an aliased const is invisible — this is exactly \
         the blindness the fix removes"
    );
    let map = vec![("QUESTDB_TABLE_TICKS".to_string(), "ticks".to_string())];
    assert_eq!(
        table_name_constants(aliased, &map),
        vec!["ticks".to_string()],
        "arm 2 must resolve an aliased table constant through the common-crate map"
    );

    // The binding extractor that BUILDS that map.
    let decls = r#"
        pub const QUESTDB_TABLE_TICKS: &str = "ticks";
        pub const SOME_DDL: &str = "CREATE TABLE x ( a int )";
    "#;
    let bindings = table_name_bindings(decls);
    assert_eq!(
        bindings,
        vec![("QUESTDB_TABLE_TICKS".to_string(), "ticks".to_string())],
        "table_name_bindings must capture the name->value pair and skip DDL strings"
    );

    // The real map must be non-empty, or every alias silently resolves to
    // nothing and arm 2 is decoration.
    assert!(
        common_table_aliases()
            .iter()
            .any(|(n, _)| n.starts_with("QUESTDB_TABLE_")),
        "constants.rs yielded no QUESTDB_TABLE_* bindings — the alias map is empty"
    );
}

/// The 21 live candle tables are swept by iterating `candle_table_names()` (the
/// single source of truth) in `detach_old_partitions`. This cross-references
/// that source — closing the gap where #1022's meta-guard was blind to candle
/// tables (it only saw literals inside `partition_manager.rs`). Catches both
/// (a) deletion of the candle sweep loop and (b) a future `_shadow` rename.
#[test]
fn candle_tables_are_swept_via_single_source() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let pm =
        fs::read_to_string(src.join("partition_manager.rs")).expect("read partition_manager.rs");
    // 2026-09-18 — assert the EMITTED accessor by name, not by substring.
    //
    // `emitted_candle_table_names()` CONTAINS the literal `candle_table_names()`,
    // so the original `pm.contains("candle_table_names()")` check passed
    // unchanged the moment retention was re-pointed at the filtered set — a
    // guard satisfied by the very edit it exists to notice. Both directions are
    // pinned now: the emitted accessor must be present, and the unfiltered one
    // must NOT be, because sweeping all TF_COUNT names asks QuestDB about
    // fifteen dropped tables once per retention cycle forever.
    assert!(
        pm.contains("emitted_candle_table_names()"),
        "partition_manager must sweep candle tables via emitted_candle_table_names() — \
         the candle retention loop is missing (the #1022 phantom-`_shadow`-name bug \
         would return)"
    );
    let pm_prod = tickvault_common::source_scan::strip_rust_comments(
        &tickvault_common::source_scan::production_code_only(&pm),
    );
    assert!(
        !pm_prod.contains("shadow_persistence::candle_table_names()"),
        "partition_manager must NOT sweep the unfiltered TF_COUNT set — the retired \
         frames have no table, so every cycle would log a warn for each of them"
    );

    let names = tickvault_storage::shadow_persistence::candle_table_names();

    // The count is asserted BY NAME, not as a bare number. A count tells you
    // a number moved; it does not tell you WHICH table lost its retention
    // sweep — and an unswept candle table grows until the disk fills, which
    // is a slow failure nobody attributes to a test that once said "21".
    //
    // 24 → 9 on 2026-09-19, when the operator's nine-frame directive DELETED
    // the other fifteen variants. Those fifteen did not lose their retention
    // sweep — they got something stronger: `retired_candle_table_names()`
    // DROPS them at boot, so there is no table left to sweep. The ledger here
    // is therefore the LIVE set, and the sibling test below is what proves no
    // live name ever drifts into that drop list.
    // 2026-10-22 (plan item 62): `candles_3s` / `candles_5s` left the fold;
    // they are archive-only (`ARCHIVE_ONLY_CANDLE_TABLES`), pinned below.
    let expected = [
        // Second scale.
        "candles_1s",
        // Minute scale.
        "candles_1m",
        "candles_3m",
        "candles_5m",
        "candles_15m",
        "candles_30m",
        "candles_60m",
        // Since 2026-09-22 ("no views anywhere") 10m is a folded table.
        "candles_10m",
    ];
    let actual: std::collections::BTreeSet<&str> = names.iter().copied().collect();
    let want: std::collections::BTreeSet<&str> = expected.iter().copied().collect();
    let missing: Vec<_> = want.difference(&actual).collect();
    let extra: Vec<_> = actual.difference(&want).collect();
    assert!(
        missing.is_empty(),
        "these candle tables lost their retention sweep — they will grow \
         without bound: {missing:?}"
    );
    assert!(
        extra.is_empty(),
        "new candle tables appeared without being added to this ledger — \
         confirm each is swept, then list it here: {extra:?}"
    );

    for n in names {
        assert!(
            n.starts_with("candles_") && !n.contains("_shadow"),
            "candle table name must be plain candles_<TF> (no _shadow): {n}"
        );
    }
}

/// The emitted and retired candle-name sets must never intersect, and no LIVE
/// frame may sit in the drop list.
///
/// Added 2026-09-18 with the nine-frame directive, when the model was
/// "emitted + retired PARTITION `candle_table_names()`" — true while the
/// retired frames were still enum variants, so the ordinal set spanned all 24
/// names.
///
/// **That model died on 2026-09-19**, when the directive DELETED those fifteen
/// variants. `candle_table_names()` now derives from `TfIndex::ALL`, so it
/// returns the nine LIVE names and the retired fifteen are outside it by
/// construction — `union == all` became arithmetically unsatisfiable, and the
/// orphan check it guarded became unreachable through this accessor.
///
/// What survives is the half that was always the safety property, restated as
/// two checks a derived ordinal set CAN still make:
///
///   * `emitted == all` — every live frame gets its table created; a frame
///     that folds bars into a table nothing creates is the silent-loss case.
///   * `retired ∩ all == ∅` — no LIVE frame is in the boot drop list. That is
///     the catastrophic direction: a table dropped every morning and written
///     all day, losing a full session on every restart.
///
/// The orphan class the old union check covered — a table that once existed,
/// stopped being emitted, and was never added to the retired ledger — is NOT
/// derivable from today's enum, and this test no longer claims to catch it.
/// `RETIRED_CANDLE_TABLES` is a hand-written historical fact for exactly that
/// reason; its own docblock carries the argument.
#[test]
fn emitted_and_retired_candle_names_never_intersect() {
    use std::collections::BTreeSet;

    let all: BTreeSet<&str> = tickvault_storage::shadow_persistence::candle_table_names()
        .iter()
        .copied()
        .collect();
    let emitted: BTreeSet<&str> =
        tickvault_storage::shadow_persistence::emitted_candle_table_names()
            .into_iter()
            .collect();
    let retired: BTreeSet<&str> =
        tickvault_storage::shadow_persistence::retired_candle_table_names()
            .into_iter()
            .collect();

    let overlap: Vec<_> = emitted.intersection(&retired).collect();
    assert!(
        overlap.is_empty(),
        "a candle table is both created and dropped in the same boot: {overlap:?}"
    );

    let dropped_live: Vec<_> = retired.intersection(&all).collect();
    assert!(
        dropped_live.is_empty(),
        "these LIVE fold frames are in the boot DROP list — their table would be \
         destroyed every morning and rewritten all day, losing a full session on \
         every restart: {dropped_live:?}"
    );

    assert_eq!(
        emitted, all,
        "every live fold frame must have its table created — a frame missing \
         here folds bars into a table nothing creates"
    );

    // Anti-vacuity in both directions: an empty emitted set would mean no candle
    // is ever written, and an empty retired set would mean this whole change is
    // a no-op. Either would leave every assertion above trivially true.
    assert!(
        !emitted.is_empty() && !retired.is_empty(),
        "both sets must be non-empty or the assertions above are vacuous"
    );

    // The operator's 2026-09-18 directive names the frames that keep a TABLE;
    // 2026-09-22 ("no views anywhere") turned `candles_10m` from a derived view
    // over candles_1m into a folded table, so it is in the set now.
    let want: BTreeSet<&str> = [
        "candles_1s",
        "candles_1m",
        "candles_3m",
        "candles_5m",
        "candles_15m",
        "candles_30m",
        "candles_60m",
        "candles_10m",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        emitted, want,
        "the emitted candle tables must be exactly the operator's eight fold frames \
         (10m has been a folded table since 2026-09-22; 3s and 5s left on 2026-10-22)"
    );
}
