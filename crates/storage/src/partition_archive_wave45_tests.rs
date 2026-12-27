//! Wave 45 extracted inline tests and hardening tests for `partition_archive`.

use super::*;

#[cfg(test)]
mod cases {
    use super::*;

    // (2026-10-29: `test_split_partition_parents_reads_day_and_hour_splits`
    // left with `split_partition_parents`, a helper only the deleted rebuild
    // copy used.)

    /// The exact envelope QuestDB returns for a missing table is absence,
    /// not failure — the 2026-09-23 shape that kept the day unlatched.
    #[test]
    fn a_missing_table_reads_as_absent_not_failed() {
        let body = r#"{"query":"SELECT name FROM table_partitions('rest_spot_1m')","error":"table does not exist [table=rest_spot_1m]","position":0}"#;
        assert!(is_table_absent_response(body));
        let upper = r#"{"error":"Table Does Not Exist [table=x]"}"#;
        assert!(is_table_absent_response(upper));
    }

    /// Every OTHER error must stay a failure, or a real outage latches the day.
    #[test]
    fn other_errors_are_never_read_as_absence() {
        for body in [
            r#"{"error":"timeout, query aborted"}"#,
            r#"{"error":"table is suspended [table=ticks]"}"#,
            r#"{"error":"unexpected token"}"#,
            "",
            "service unavailable",
        ] {
            assert!(!is_table_absent_response(body), "misread: {body}");
        }
    }

    /// A 2xx result set carrying the phrase as DATA has no error key and
    /// must never be read as absence.
    #[test]
    fn the_phrase_without_an_error_envelope_is_not_absence() {
        let body = r#"{"columns":[{"name":"name"}],"dataset":[["table does not exist"]]}"#;
        assert!(!is_table_absent_response(body));
    }

    #[test]
    fn partition_listing_variants_are_distinct() {
        assert_ne!(
            PartitionListing::TableAbsent,
            PartitionListing::Eligible(Vec::new())
        );
    }

    /// Hour-granular archival must DEFER while a spill replay could still be
    /// POSTing rows back with their ORIGINAL timestamps.
    ///
    /// The rescue payload is raw ILP, so a replay writes into the partition
    /// the rows were BORN in -- and at `depth_hot_hours = 4` that partition
    /// is droppable four hours later, while the file is still on disk. The
    /// pre-drop recount catches it and refuses, but its own comment concedes
    /// the window cannot be closed without a table lock QuestDB does not
    /// offer, so the right move is not to open the window at all.
    #[test]
    fn hour_window_defers_to_the_day_path_while_spill_data_is_pending() {
        let dir = std::env::temp_dir().join(format!(
            "tv-archive-spill-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");

        assert!(
            !super::spill_dir_has_pending_data(&dir),
            "an empty spill directory must not defer archival"
        );

        std::fs::write(dir.join("depth-spill-0001.ilp"), b"x").expect("write");
        assert!(
            super::spill_dir_has_pending_data(&dir),
            "a spill file a replay could still drain MUST defer the hour window"
        );

        // ⚠ CHANGED 2026-10-09: the quarantine tree no longer counts. The
        // replay never reads it (it holds files QuestDB refused for good), so
        // it cannot write into a partition; counting it deferred the hour
        // window for as long as a single set-aside file existed.
        std::fs::remove_file(dir.join("depth-spill-0001.ilp")).expect("rm");
        std::fs::create_dir_all(dir.join("quarantine")).expect("mkdir");
        std::fs::write(dir.join("quarantine").join("refused.ilp"), b"x").expect("write");
        assert!(
            !super::spill_dir_has_pending_data(&dir),
            "a quarantine subdirectory is never replayed, so it is not pending"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// An unreadable directory must count as PENDING, never as clear.
    #[test]
    fn an_unreadable_spill_directory_defers_rather_than_permits() {
        let f = std::env::temp_dir().join(format!(
            "tv-archive-not-a-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&f, b"not a directory").expect("write");
        assert!(
            super::spill_dir_has_pending_data(&f),
            "cannot-check must never read as safe-to-drop"
        );
        std::fs::remove_file(&f).ok();
    }

    /// A fresh scratch folder for the spill-pending tests, removed on drop.
    struct SpillScratch(std::path::PathBuf);
    impl SpillScratch {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "tv-archive-spill-pending-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for SpillScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // Regression: 2026-10-09 — a drained spill file is emptied to 0 bytes and
    // kept, and the old check counted ANY entry, so after the first spill the
    // hour-window depth archive was deferred to the day path forever.
    #[test]
    fn test_regression_drained_spill_files_and_quarantine_are_not_pending() {
        let dir = SpillScratch::new("drained");
        std::fs::write(dir.path().join("ticks-dhan-2026100909.ilp"), b"").expect("write");
        std::fs::write(dir.path().join("depth-dhan-2026100910.dspl"), b"").expect("write");
        let quarantine = dir.path().join(crate::tick_spill_replay::QUARANTINE_DIR);
        std::fs::create_dir_all(&quarantine).expect("quarantine");
        std::fs::write(quarantine.join("refused.ilp"), b"refused rows\n").expect("write");
        assert!(
            !super::spill_dir_has_pending_data(dir.path()),
            "only drained 0-byte files and quarantine/ are present: nothing can be replayed"
        );
    }

    /// A non-empty file of ANY name still counts as pending, so a new spill
    /// format is covered without an extension list.
    #[test]
    fn a_non_empty_spill_file_of_any_extension_is_pending() {
        for (i, name) in [
            "ticks-dhan-2026100909.ilp",
            "depth-dhan-2026100910.dspl",
            "unknown.bin",
        ]
        .iter()
        .enumerate()
        {
            let dir = SpillScratch::new(&format!("nonempty-{i}"));
            std::fs::write(dir.path().join("drained.ilp"), b"").expect("write");
            std::fs::write(dir.path().join(name), b"rows\n").expect("write");
            assert!(
                super::spill_dir_has_pending_data(dir.path()),
                "{name} must count"
            );
        }
    }

    /// Audit DA-13b review: a file drained to its end whose latest acks are
    /// not yet confirmed can still be rewound and sent again by a QuestDB
    /// suspicion episode, into an hour this archive would drop. Pending.
    ///
    /// Bite: drop the `has_unconfirmed_ack` read in `spill_file_pending` and the
    /// first assert fails.
    #[test]
    fn test_regression_da13b_a_drained_file_with_unconfirmed_acks_is_pending() {
        let dir = SpillScratch::new("unconfirmed-ack");
        let path = dir.path().join("depth-dhan-2026100910.dspl");
        std::fs::write(&path, b"rows\n").expect("write");
        let len = std::fs::metadata(&path).expect("meta").len();
        crate::tick_spill_replay::record_resume_offset(&path, len);
        let mut view = crate::tick_spill_replay::SpillSinkView::current();
        view.live = false;
        view.suspect = false;
        // Far ahead of any real probe count, so it can never be confirmed.
        view.clean_probes = u64::MAX / 2;
        crate::tick_spill_replay::note_spill_ack(&path, &view, 0, len);
        assert!(
            super::spill_dir_has_pending_data(dir.path()),
            "unconfirmed acks: a rewind may still send these rows again"
        );
        crate::tick_spill_replay::forget_resume_offset(&path);
        crate::tick_spill_replay::record_resume_offset(&path, len);
        assert!(
            !super::spill_dir_has_pending_data(dir.path()),
            "no acks pending: drained to its end holds nothing"
        );
        crate::tick_spill_replay::forget_resume_offset(&path);
    }

    // Regression: 2026-10-09 (review of BND-1) — the replay never empties the
    // NEWEST spill file (the writer may still append to it); it records the
    // drained offset instead. Counting every non-empty file kept the hour
    // window deferred after every spill episode, until a newer spill came.
    #[test]
    fn test_regression_a_newest_file_drained_to_its_end_is_not_pending() {
        let dir = SpillScratch::new("newest-drained");
        let newest = dir.path().join("ticks-dhan-2026100910.ilp");
        std::fs::write(&newest, b"rows\nmore rows\n").expect("write");
        assert!(
            super::spill_dir_has_pending_data(dir.path()),
            "an undrained newest file holds rows a replay will post"
        );

        let len = std::fs::metadata(&newest).expect("meta").len();
        crate::tick_spill_replay::record_resume_offset(&newest, len);
        assert!(
            !super::spill_dir_has_pending_data(dir.path()),
            "a newest file the replay drained to its end holds nothing to replay"
        );

        // The writer appends after the drain: those bytes are pending again.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&newest)
            .expect("open");
        std::io::Write::write_all(&mut file, b"late rows\n").expect("append");
        drop(file);
        assert!(
            super::spill_dir_has_pending_data(dir.path()),
            "bytes appended past the drained offset are pending"
        );

        // A restart forgets the offset: the file counts until it is re-drained.
        crate::tick_spill_replay::forget_resume_offset(&newest);
        assert!(super::spill_dir_has_pending_data(dir.path()));
    }

    /// A missing folder holds nothing; an empty folder holds nothing.
    #[test]
    fn a_missing_or_empty_spill_folder_is_not_pending() {
        let dir = SpillScratch::new("empty");
        assert!(!super::spill_dir_has_pending_data(dir.path()));
        assert!(!super::spill_dir_has_pending_data(
            &dir.path().join("absent")
        ));
    }

    /// Anything the check cannot classify counts as pending: an unknown
    /// sub-folder may hold rows, and "could not check" never reads as safe.
    #[test]
    fn an_unknown_sub_folder_counts_as_pending() {
        let dir = SpillScratch::new("unknown-sub");
        std::fs::create_dir_all(dir.path().join("replaying")).expect("subdir");
        assert!(super::spill_dir_has_pending_data(dir.path()));
    }

    // ---- Content-addressed sidecar archive keys (2026-08-25) -------------
    //
    // These pin the property that unblocked retention on the live box without
    // weakening the never-overwrite guarantee: a changed partition is written
    // to a key DERIVED FROM ITS CONTENT, so it can never land on top of an
    // existing archive.

    const SHA_A: &str = "3b1f2c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809";
    const SHA_B: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    #[test]
    fn canonical_archive_key_is_one_stable_key_per_partition() {
        let a = canonical_archive_key("ticks", "2026-07-24T13");
        assert_eq!(a, canonical_archive_key("ticks", "2026-07-24T13"));
        assert!(
            a.ends_with("/ticks/2026-07-24T13.csv.gz"),
            "shape changed: {a}"
        );
        assert_ne!(a, canonical_archive_key("ticks", "2026-07-24T14"));
        assert_ne!(a, canonical_archive_key("market_depth", "2026-07-24T13"));
    }

    #[test]
    fn a_sidecar_key_can_never_collide_with_the_canonical_key() {
        // The whole safety argument rests on this: if these could ever be
        // equal, the sidecar upload would overwrite the object the
        // never-overwrite policy exists to protect.
        let canonical = canonical_archive_key("ticks", "2026-07-24T13");
        for sha in [SHA_A, SHA_B] {
            assert_ne!(
                canonical,
                sidecar_archive_key("ticks", "2026-07-24T13", sha),
                "sidecar key collided with the canonical key"
            );
        }
    }

    #[test]
    fn different_content_yields_different_sidecar_keys() {
        // Two distinct exports of the same partition must never share a key,
        // or the second would destroy the first.
        assert_ne!(
            sidecar_archive_key("ticks", "2026-07-24T13", SHA_A),
            sidecar_archive_key("ticks", "2026-07-24T13", SHA_B)
        );
    }

    #[test]
    fn identical_content_yields_the_same_sidecar_key_so_retries_reuse() {
        // Idempotence is what stops a retry loop uploading a duplicate object
        // on every run for a partition that is no longer changing.
        assert_eq!(
            sidecar_archive_key("ticks", "2026-07-24T13", SHA_A),
            sidecar_archive_key("ticks", "2026-07-24T13", SHA_A)
        );
    }

    #[test]
    fn the_sidecar_key_carries_the_full_digest_not_a_prefix() {
        // A truncated digest reintroduces collision risk on the one path
        // whose entire safety argument is "a different digest is a different
        // key". Pin the full 64 hex characters.
        let key = sidecar_archive_key("ticks", "2026-07-24T13", SHA_A);
        assert!(key.contains(SHA_A), "full digest missing from key: {key}");
        assert!(
            key.ends_with(&format!(".sha-{SHA_A}.csv.gz")),
            "unexpected sidecar shape: {key}"
        );
    }

    #[test]
    fn the_conflict_arm_never_uploads_to_the_canonical_key() {
        // Source-scan ratchet. The mismatch arm must resolve to the sidecar
        // key and nothing else — if a future edit points its upload back at
        // `s3_key` while the canonical object is still present, the
        // never-overwrite guarantee is silently gone and no unit test that
        // does not read the source would notice.
        let src = include_str!("partition_archive.rs");
        let arm = src
            .split("Some(meta) => {")
            .nth(1)
            .expect("the S3 mismatch arm must exist");
        let arm = arm
            .split("\n            None => {")
            .next()
            .expect("the mismatch arm must be followed by the absent arm");
        assert!(
            arm.contains("sidecar_archive_key("),
            "the mismatch arm must derive a content-addressed key"
        );
        assert!(
            arm.contains("&sidecar_key,"),
            "the mismatch arm must upload to the sidecar key"
        );
        assert!(
            !arm.contains("&s3_key,"),
            "the mismatch arm must NEVER upload to the canonical key"
        );
    }

    // -----------------------------------------------------------------
    // INTRADAY class (2026-08-19) — ticks + second-level candles are
    // current-day; minute-level and above are the history that indicators
    // and strategies read and keep the 15-day window.
    // -----------------------------------------------------------------

    #[test]
    fn intraday_class_covers_ticks_and_every_second_level_candle() {
        // These are the heaviest tables on the box after depth. Before the
        // split they inherited `market_data_hot_days`, which at the
        // 25,000-instrument target commits several hundred GB on a 200 GB
        // root — and a full disk stops EVERY table, not just these.
        //
        // The names stay LITERAL on purpose. `is_intraday_table` derives the
        // boundary from `seconds_per_bucket() < SECONDS_PER_MINUTE`, so
        // deriving the expectation from that same predicate would pass under
        // ANY boundary constant — a tautology. A literal `candles_1s` here
        // and a literal `candles_1m` in the test below are what actually pin
        // the minute boundary in place.
        //
        // What the literals CANNOT do is notice a retired frame: this list
        // named `candles_2s`, `candles_14s` and `candles_30s` until the
        // 2026-09-19 collapse took TF_COUNT to 9, and all three went on
        // asserting about tables nothing produces. The liveness check below
        // is the half that closes that, so a future retirement fails loudly
        // instead of leaving the boundary pinned to a ghost.
        let live = crate::shadow_persistence::candle_table_names();
        for table in ["ticks", "candles_1s", "candles_3s", "candles_5s"] {
            // 2026-10-22 (plan item 62): `candles_3s` / `candles_5s` are no
            // longer written but stay archive-only on the intraday window.
            let archive_only =
                crate::shadow_persistence::ARCHIVE_ONLY_CANDLE_TABLES.contains(&table);
            assert!(
                table == "ticks" || archive_only || live.contains(&table),
                "{table} is not a live candle table — a frame was retired and \
             this guard is now pinning the boundary to a name nothing \
             writes (live: {live:?})"
            );
            assert_eq!(
                retention_class(table),
                RetentionClass::Intraday,
                "{table} must be current-day, not on the 15-day market-data window"
            );
        }
    }

    #[test]
    fn minute_and_above_candles_stay_on_the_market_data_window() {
        // The other half, and the one that would silently destroy the
        // operator's stated requirement if it regressed: minute-level history
        // is what indicators and strategies read. Sweeping it at 2 days would
        // leave them with nothing to warm up from.
        //
        // Literal, and liveness-checked, for the reasons the test above
        // gives. This list carried `candles_1d` until the 2026-09-19 collapse
        // retired D1.
        let live = crate::shadow_persistence::candle_table_names();
        for table in ["candles_1m", "candles_5m", "candles_15m", "candles_60m"] {
            assert!(
                live.contains(&table),
                "{table} is not a live candle table — a frame was retired and \
             this guard is now pinning the boundary to a name nothing \
             writes (live: {live:?})"
            );
            assert_eq!(
                retention_class(table),
                RetentionClass::MarketData,
                "{table} is HISTORY — it must keep the market-data window"
            );
        }
    }

    #[test]
    fn intraday_class_covers_every_sub_minute_timeframe() {
        // Pins the literal list against the timeframe enum in the ONE
        // direction that matters: a new second-level timeframe added to
        // `TfIndex` without being added to `INTRADAY_TABLES` would silently
        // inherit the 15-day window. The list stays literal on purpose (the
        // class boundary is a retention decision, not an enum property), so
        // this test is what keeps the two honest.
        let second_level: Vec<&str> = crate::shadow_persistence::candle_table_names()
            .into_iter()
            .filter(|t| t.ends_with('s'))
            .collect();
        assert!(
            !second_level.is_empty(),
            "no second-level candle tables found — the filter has drifted and \
         this guard is vacuous"
        );
        for table in second_level {
            assert_eq!(
                retention_class(table),
                RetentionClass::Intraday,
                "{table} is sub-minute but did not classify as Intraday"
            );
        }
    }

    #[test]
    fn depth_still_outranks_intraday_and_market_data() {
        // Ordering matters: market_depth is hour-partitioned like ticks, so a
        // reordering that tested Intraday or MarketData first would move the
        // single heaviest table onto a longer window.
        assert_eq!(
            retention_class(crate::depth_persistence::MARKET_DEPTH_TABLE),
            RetentionClass::Depth
        );
    }

    #[test]
    fn current_day_classes_floor_at_one_day_not_two() {
        // The operator correction, 2026-08-19: "why two days bro ... nowhere
        // for the previous day it will never ever have any depths". At a
        // 2-day floor yesterday's depth was retained; at 1 it is dropped.
        let mut c = cfg(90, 35);
        c.depth_hot_days = 1;
        c.intraday_hot_days = 1;
        assert_eq!(
            hot_window_days(crate::depth_persistence::MARKET_DEPTH_TABLE, &c),
            1,
            "depth must be able to express current-day-only"
        );
        assert_eq!(hot_window_days("ticks", &c), 1);
        assert_eq!(hot_window_days("candles_1s", &c), 1);
    }

    #[test]
    fn zero_is_still_forbidden_on_every_class() {
        // The ONE genuinely dangerous value, and the reason a floor exists at
        // all: at 0 the cutoff becomes `now()`, which matches the partition
        // being actively written. No class may reach it from config.
        let mut c = cfg(0, 0);
        c.depth_hot_days = 0;
        c.intraday_hot_days = 0;
        for table in [
            crate::depth_persistence::MARKET_DEPTH_TABLE,
            "ticks",
            "candles_1s",
            "candles_1m",
            "ws_event_audit",
        ] {
            let days = hot_window_days(table, &c);
            assert!(
                days >= MIN_HOT_DAYS_MARKET_DATA,
                "{table} reached {days} — a 0-day window would select the \
             partition currently being written"
            );
            assert_ne!(days, 0, "{table} must never resolve to a zero window");
        }
    }

    #[test]
    fn audit_classes_keep_the_two_day_floor() {
        // The other half of the split. Audit tables are NOT tied to market
        // hours and can receive writes at any hour, so their partitions are
        // not reliably stable one day back. They keep the 2-day floor, and
        // lowering the market-data floor must not have moved them.
        let mut c = cfg(1, 1);
        c.depth_hot_days = 1;
        assert_eq!(hot_window_days("ws_event_audit", &c), MIN_HOT_DAYS);
        assert_eq!(hot_window_days("partition_archive_audit", &c), MIN_HOT_DAYS);
        // ...and minute-level history is on the audit-side floor too.
        assert_eq!(hot_window_days("candles_1m", &c), MIN_HOT_DAYS);
    }

    #[test]
    fn the_two_floors_are_ordered_and_neither_is_zero() {
        // Guards the invariant rather than the literals: if someone raises
        // the market-data floor above the general one, or drops either to 0,
        // that is a design change and must fail here first.
        assert!(
            MIN_HOT_DAYS_MARKET_DATA >= 1,
            "a zero floor makes the in-flight partition eligible"
        );
        assert!(
            MIN_HOT_DAYS_MARKET_DATA <= MIN_HOT_DAYS,
            "the current-day classes must not be forced to retain MORE than \
         the audit classes"
        );
        assert_eq!(MIN_HOT_DAYS, 2, "audit floor unchanged");
        assert_eq!(MIN_HOT_DAYS_MARKET_DATA, 1, "current-day floor");
    }

    #[test]
    fn a_one_day_window_can_never_select_todays_partition() {
        // The safety argument stated as a test on the real SQL builder rather
        // than left in prose. `minTimestamp < dateadd('d', -1, now())` is a
        // ROLLING 24h cutoff: today's partition starts at today 00:00, which
        // is always later than now()-24h, so it cannot match. At 0 the cutoff
        // is now() itself and it CAN match — which is what the floor stops.
        let one = crate::partition_manager::build_detach_list_sql("market_depth", 1);
        assert!(
            one.contains("dateadd('d', -1, now())"),
            "1-day window must build a rolling 24h cutoff, got: {one}"
        );
        let zero = crate::partition_manager::build_detach_list_sql("market_depth", 0);
        assert!(
            zero.contains("dateadd('d', -0, now())"),
            "sanity: the 0 form is what the floor exists to prevent reaching"
        );
    }

    // Regression: audit 2026-11-15 (live-4) — the archive day list compared
    // IST-stamped partitions with UTC now(), so ticks hours 11:00-15:00 of D
    // reached S3 only on D+2.
    #[test]
    fn test_regression_live4_archive_day_list_sql_selects_all_of_yesterday_and_none_of_today() {
        let ist = i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
        let shift = format!("dateadd('s', {ist}, now())");
        // Model of the server-side filter: `minTimestamp < cutoff`, with the
        // cutoff read from the SQL (IST-shifted or not). Stamps are IST as Z.
        let eligible = |sql: &str, now_utc: i64, min_ts: i64| {
            let shifted = sql.contains(&shift);
            assert!(sql.contains("dateadd('d', -1, "), "{sql}");
            let cutoff = now_utc + if shifted { ist } else { 0 } - 86_400;
            min_ts < cutoff
        };
        let day = 86_400_i64;
        let hour = 3_600_i64;
        for table in ["ticks", "tick_quotes", "market_depth", "market_depth_book"] {
            let sql = archive_day_list_sql(table, 1);
            assert_eq!(
                sql,
                crate::partition_manager::build_ist_day_list_sql(table, 1),
                "{table}: IST-stamped class uses the IST frame"
            );
            for (h, m) in [(15_i64, 44_i64), (16, 21)] {
                // D+1 at h:m IST, as UTC seconds in the IST-as-Z frame.
                let now_utc = day + h * hour + m * 60 - ist;
                for d_hour in 9..=15 {
                    assert!(
                        eligible(&sql, now_utc, d_hour * hour),
                        "{table} at {h}:{m}: hour T{d_hour} of D must be eligible"
                    );
                }
                for today_hour in 0..=h {
                    assert!(
                        !eligible(&sql, now_utc, day + today_hour * hour),
                        "{table} at {h}:{m}: hour T{today_hour} of D+1 must stay"
                    );
                }
            }
        }
        // Tables whose class is not IST-stamped keep the UTC form.
        for table in ["ws_event_audit", "candles_1m"] {
            assert_eq!(
                archive_day_list_sql(table, 2),
                crate::partition_manager::build_detach_list_sql(table, 2),
                "{table}"
            );
        }
    }

    #[test]
    fn intraday_hot_days_clamps_to_the_min_hot_days_floor() {
        // "Current day only" means the floor, because a day-partitioned
        // table's current partition cannot be dropped while rows still land
        // in it. Configuring 0 must not be able to express something unsafe.
        let cfg = PartitionRetentionConfig {
            intraday_hot_days: 0,
            ..PartitionRetentionConfig::default()
        };
        assert_eq!(
            hot_window_days("ticks", &cfg),
            MIN_HOT_DAYS_MARKET_DATA,
            "a zero intraday window must clamp to the current-day floor, never to zero"
        );
    }
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn cfg(retention_days: u32, market_data_hot_days: u32) -> PartitionRetentionConfig {
        PartitionRetentionConfig {
            retention_days,
            market_data_hot_days,
            depth_hot_days: 3,
            archive_enabled: true,
            archive_bucket: String::new(),
            max_partitions_per_run: 200,
            ..PartitionRetentionConfig::default()
        }
    }

    // ---- depth retention class (2026-08-15) --------------------------------

    #[test]
    fn market_depth_is_its_own_retention_class_not_market_data() {
        // `market_depth` is HOUR-partitioned, so a naive class check that
        // tests the market-data list first would classify it on the 15-day
        // window — 735 GB minimum on a 100 GB root at the measured ~21 GB/day.
        // The depth test must come FIRST, and this proves it does.
        assert_eq!(
            retention_class(crate::depth_persistence::MARKET_DEPTH_TABLE),
            RetentionClass::Depth,
            "market_depth must NOT inherit the 15-day market-data window"
        );
        // Re-blessed 2026-08-19: `ticks` moved to the Intraday class, so the
        // market-data comparator here is now a MINUTE candle — the data that
        // actually still lives on the 15-day window.
        assert_eq!(retention_class("candles_1m"), RetentionClass::MarketData);
        // Item 45h: the auxiliary packet table is market data on the 15-day
        // window (archived, then detached), never Standard and never Intraday.
        assert_eq!(
            retention_class(crate::feed_aux_persistence::FEED_AUX_PACKETS_TABLE),
            RetentionClass::MarketData
        );
    }

    #[test]
    fn depth_hot_window_is_far_shorter_than_the_market_data_window() {
        let c = cfg(90, 35);
        let depth = hot_window_days(crate::depth_persistence::MARKET_DEPTH_TABLE, &c);
        // Re-blessed 2026-08-19: compares against a MINUTE candle. `ticks` is
        // no longer market-data class, and comparing against it would now be
        // comparing two current-day windows — which proves nothing.
        let market = hot_window_days("candles_1m", &c);
        assert!(
            depth < market,
            "depth ({depth}d) must retain a SHORTER hot window than minute \
         candles ({market}d) — it is ~1000x the bytes per instrument-day"
        );
        assert_eq!(depth, 3);
    }

    #[test]
    fn depth_hot_window_respects_the_min_hot_days_floor() {
        // Re-blessed 2026-08-19: depth now floors at MIN_HOT_DAYS_MARKET_DATA
        // (1 day), not the general 2. What this test actually protects is
        // unchanged and is the part that matters — a 0 from config must never
        // reach the sweep, because at 0 the cutoff is `now()` and the
        // partition being written this second becomes eligible. TODAY stays
        // untouchable; YESTERDAY is now correctly dropped, which is the whole
        // point of the operator's current-day-only design.
        let mut c = cfg(90, 35);
        c.depth_hot_days = 0;
        assert_eq!(
            hot_window_days(crate::depth_persistence::MARKET_DEPTH_TABLE, &c),
            MIN_HOT_DAYS_MARKET_DATA
        );
    }

    #[test]
    fn market_depth_is_actually_swept_not_merely_classified() {
        // A retention CLASS on a table nobody sweeps is decoration. The
        // archiver's worklist is built from the partition-manager lists, so
        // membership there is what makes the class bite.
        assert!(
            HOUR_PARTITIONED_TABLES.contains(&crate::depth_persistence::MARKET_DEPTH_TABLE),
            "market_depth must be in a swept-table list or its retention class \
         never runs and the table grows until the disk dies"
        );
    }

    #[test]
    fn market_depth_book_is_swept_on_the_depth_window_like_market_depth() {
        // Plan item 49e step 3: the array-row table holds the same depth, so
        // it must take the depth window, never the 15-day market-data one it
        // would get from HOUR-list membership alone.
        let book = crate::depth_persistence::MARKET_DEPTH_BOOK_TABLE;
        assert_eq!(retention_class(book), RetentionClass::Depth);
        assert!(HOUR_PARTITIONED_TABLES.contains(&book));
        let c = cfg(90, 35);
        assert_eq!(
            hot_window_days(book, &c),
            hot_window_days(crate::depth_persistence::MARKET_DEPTH_TABLE, &c)
        );
    }

    #[test]
    fn every_retention_class_maps_to_a_configured_window() {
        // Exhaustiveness by construction: adding a class without a config
        // knob would not compile in `hot_window_days`, but a class that maps
        // to an EXISTING knob by accident would. This pins that the three
        // classes read three DIFFERENT knobs.
        let c = cfg(90, 35);
        let standard = hot_window_days("ws_event_audit", &c);
        // Re-blessed 2026-08-19 for the fourth class. `ticks` reads the
        // INTRADAY window now; `candles_1m` is the market-data representative.
        let market = hot_window_days("candles_1m", &c);
        let depth = hot_window_days(crate::depth_persistence::MARKET_DEPTH_TABLE, &c);
        let intraday = hot_window_days("ticks", &c);
        assert_eq!(
            (standard, market, depth, intraday),
            (90, 35, 3, MIN_HOT_DAYS)
        );
    }

    // ---- retention-class mapping -------------------------------------------

    #[test]
    fn test_retention_class_ticks_is_intraday() {
        // Renamed and re-blessed 2026-08-19. `ticks` runs ~14 GB/day at the
        // 25,000-instrument target; 35 days of it is ~480 GB on a 200 GB root.
        assert_eq!(retention_class("ticks"), RetentionClass::Intraday);
        assert_eq!(
            retention_class("option_greeks_1m"),
            RetentionClass::Intraday
        );
    }

    #[test]
    fn test_retention_class_every_candle_table_is_intraday_or_market_data() {
        // Re-blessed 2026-08-19: the candle tables now split by bucket length
        // rather than all landing in one class. Every table must still land in
        // exactly one of the two — a candle table falling through to Standard
        // (90 days) would be far worse than either.
        for table in crate::shadow_persistence::candle_table_names() {
            let class = retention_class(table);
            assert!(
                matches!(class, RetentionClass::Intraday | RetentionClass::MarketData),
                "candle table {table} classified as {class:?} — must be \
             Intraday (sub-minute) or MarketData (minute and above)"
            );
        }
    }

    #[test]
    fn test_retention_class_chain_tables_are_market_data() {
        // 2026-07-16 operator directive: the per-minute chain captures are
        // the heaviest daily volume — they ride the market-data hot window
        // (35d) instead of the 90d Standard class.
        assert_eq!(
            retention_class("rest_option_chain_1m"),
            RetentionClass::MarketData
        );
        assert_eq!(
            retention_class("rest_option_contract_1m"),
            RetentionClass::MarketData
        );
    }

    #[test]
    fn test_retention_class_audit_tables_are_standard() {
        for table in [
            "ws_event_audit",
            "instrument_fetch_audit",
            "prev_day_ohlcv",
            "feed_scoreboard_daily",
            "rest_spot_1m",
            "partition_archive_audit",
        ] {
            assert_eq!(
                retention_class(table),
                RetentionClass::Standard,
                "audit/daily table must be standard class: {table}"
            );
        }
    }

    #[test]
    fn test_hot_window_days_maps_classes_to_config() {
        let c = cfg(90, 14);
        // Re-blessed 2026-08-19: `ticks` reads `intraday_hot_days` now, which
        // the cfg() helper leaves at its default (the MIN_HOT_DAYS floor), NOT
        // the market-data window this line used to assert.
        assert_eq!(hot_window_days("ticks", &c), MIN_HOT_DAYS);
        assert_eq!(hot_window_days("candles_1s", &c), MIN_HOT_DAYS);
        assert_eq!(hot_window_days("candles_1m", &c), 14);
        assert_eq!(hot_window_days("ws_event_audit", &c), 90);
        assert_eq!(hot_window_days("partition_archive_audit", &c), 90);
    }

    // ---- MIN_HOT_DAYS floor ------------------------------------------------

    #[test]
    fn test_min_hot_days_floor_const_is_two() {
        assert_eq!(MIN_HOT_DAYS, 2, "today + yesterday must be untouchable");
    }

    #[test]
    fn test_effective_hot_days_floor_overrides_zero_and_one() {
        // Audit-class floor (2): 0 and 1 both clamp up.
        assert_eq!(effective_hot_days(0, MIN_HOT_DAYS), MIN_HOT_DAYS);
        assert_eq!(effective_hot_days(1, MIN_HOT_DAYS), MIN_HOT_DAYS);
        assert_eq!(effective_hot_days(2, MIN_HOT_DAYS), 2);
        assert_eq!(effective_hot_days(14, MIN_HOT_DAYS), 14);
        assert_eq!(effective_hot_days(90, MIN_HOT_DAYS), 90);
        // Current-day floor (1): 0 clamps up, 1 is honoured as-is — the whole
        // point of the split. Neither floor can ever yield 0.
        assert_eq!(effective_hot_days(0, MIN_HOT_DAYS_MARKET_DATA), 1);
        assert_eq!(effective_hot_days(1, MIN_HOT_DAYS_MARKET_DATA), 1);
        assert_eq!(effective_hot_days(35, MIN_HOT_DAYS_MARKET_DATA), 35);
    }

    #[test]
    fn test_hot_window_days_applies_floor_per_class() {
        // Even a hostile market_data_hot_days = 0 can never select today's
        // or yesterday's partitions.
        let c = cfg(0, 0);
        assert_eq!(hot_window_days("ticks", &c), MIN_HOT_DAYS);
        assert_eq!(hot_window_days("ws_event_audit", &c), MIN_HOT_DAYS);
    }

    #[test]
    fn test_eligibility_boundary_hot_days_minus_one_stays_hot() {
        // The cutoff SQL is `minTimestamp < dateadd('d', -N, now())` — a
        // partition exactly N−1 days old fails the strict `<` and stays hot.
        // Pin the builder emits the effective (clamped) N verbatim so the
        // boundary lives server-side, unchanged from the detach path.
        let n = effective_hot_days(14, MIN_HOT_DAYS);
        let sql = build_detach_list_sql("ticks", n);
        assert!(
            sql.contains("dateadd('d', -14, now())"),
            "cutoff must carry the effective hot window: {sql}"
        );
    }

    // ---- partition_range_bounds --------------------------------------------

    #[test]
    fn test_partition_range_bounds_day() {
        let (start, end) = partition_range_bounds("2026-04-01").expect("day partition");
        assert_eq!(start, "2026-04-01T00:00:00.000000Z");
        assert_eq!(end, "2026-04-02T00:00:00.000000Z");
    }

    #[test]
    fn test_partition_range_bounds_hour() {
        let (start, end) = partition_range_bounds("2026-04-01T09").expect("hour partition");
        assert_eq!(start, "2026-04-01T09:00:00.000000Z");
        assert_eq!(end, "2026-04-01T10:00:00.000000Z");
    }

    #[test]
    fn test_partition_range_bounds_month_rollover() {
        let (start, end) = partition_range_bounds("2026-06-30").expect("month rollover");
        assert_eq!(start, "2026-06-30T00:00:00.000000Z");
        assert_eq!(end, "2026-07-01T00:00:00.000000Z");
    }

    #[test]
    fn test_partition_range_bounds_year_rollover_and_hour_23() {
        let (_, end) = partition_range_bounds("2026-12-31").expect("year rollover");
        assert_eq!(end, "2027-01-01T00:00:00.000000Z");
        let (start, end) = partition_range_bounds("2026-12-31T23").expect("hour 23 rollover");
        assert_eq!(start, "2026-12-31T23:00:00.000000Z");
        assert_eq!(end, "2027-01-01T00:00:00.000000Z");
    }

    #[test]
    fn test_partition_range_bounds_leap_day() {
        let (_, end) = partition_range_bounds("2028-02-29").expect("leap day");
        assert_eq!(end, "2028-03-01T00:00:00.000000Z");
    }

    #[test]
    fn test_partition_range_bounds_rejects_garbage() {
        for bad in [
            "",
            "2026-13-01",          // invalid month
            "2026-04-01T24",       // invalid hour
            "2026-04-01T9",        // wrong width
            "2026-04-01'; DROP--", // injection (allowlist)
            "2026-04-01 09",       // space
            "not-a-date!!",
        ] {
            assert!(partition_range_bounds(bad).is_none(), "must reject {bad:?}");
        }
    }

    // ---- SQL builders (microsecond/int-literal landmine avoided) ----------

    #[test]
    fn test_build_export_sql_uses_explicit_string_range() {
        let (start, end) = partition_range_bounds("2026-04-01").expect("bounds");
        let sql = build_export_sql("ticks", &start, &end);
        assert_eq!(
            sql,
            "SELECT * FROM ticks WHERE ts >= '2026-04-01T00:00:00.000000Z' \
         AND ts < '2026-04-02T00:00:00.000000Z'"
        );
        // Never the rejected/landmine forms.
        assert!(
            !sql.contains("IN (SELECT"),
            "IN (SELECT…) on TIMESTAMP is rejected by QuestDB"
        );
        assert!(
            sql.contains('\''),
            "bounds must be string literals, not integer micros"
        );
    }

    #[test]
    fn test_build_count_sql_matches_export_range_exactly() {
        let (start, end) = partition_range_bounds("2026-04-01T09").expect("bounds");
        let count = build_count_sql("ticks", &start, &end);
        let export = build_export_sql("ticks", &start, &end);
        assert_eq!(
            count.replace("count(), max(ts)", "*"),
            export,
            "recount must cover the IDENTICAL range as the export"
        );
    }

    #[test]
    fn test_parse_count_response_valid_and_garbage() {
        let json = r#"{"columns":[{"name":"count","type":"LONG"},{"name":"max","type":"TIMESTAMP"}],"dataset":[[12345,"2026-04-01T09:59:59.000000Z"]],"count":1}"#;
        assert_eq!(
            parse_count_response(json),
            Some(RangeTally {
                rows: 12345,
                max_ts: Some("2026-04-01T09:59:59.000000Z".to_string()),
            })
        );
        // Empty range: count 0, max(ts) null.
        assert_eq!(
            parse_count_response(r#"{"dataset":[[0,null]]}"#),
            Some(RangeTally {
                rows: 0,
                max_ts: None
            })
        );
        assert_eq!(parse_count_response(r#"{"dataset":[[-1,null]]}"#), None);
        assert_eq!(parse_count_response("not json"), None);
        assert_eq!(parse_count_response(r#"{"dataset":[]}"#), None);
        assert_eq!(parse_count_response(r#"{"dataset":[["x",null]]}"#), None);
        // Fail-closed: a missing max(ts) cell is not "no max".
        assert_eq!(parse_count_response(r#"{"dataset":[[5]]}"#), None);
        // Fail-closed: a max(ts) cell of the wrong type.
        assert_eq!(parse_count_response(r#"{"dataset":[[5,7]]}"#), None);
    }

    fn wal_row(name: &str, suspended: bool, writer: Option<i64>, seq: Option<i64>) -> WalTableRow {
        WalTableRow {
            name: name.to_string(),
            suspended,
            writer_txn: writer,
            sequencer_txn: seq,
            error_tag: None,
            error_message: None,
        }
    }

    #[test]
    fn test_wal_apply_verdict_only_exact_txn_equality_is_applied() {
        let rows = vec![
            wal_row("ticks", false, Some(42), Some(42)),
            wal_row("market_depth", false, Some(40), Some(42)),
            wal_row("candles_1m", true, Some(42), Some(42)),
            wal_row("candles_5m", false, None, Some(42)),
            wal_row("candles_15m", false, Some(42), None),
        ];
        assert_eq!(wal_apply_verdict(&rows, "ticks"), WalApplyVerdict::Applied);
        assert_eq!(
            wal_apply_verdict(&rows, "market_depth"),
            WalApplyVerdict::Lagging {
                writer_txn: 40,
                sequencer_txn: 42
            }
        );
        // Suspended wins even when the txns happen to match.
        assert_eq!(
            wal_apply_verdict(&rows, "candles_1m"),
            WalApplyVerdict::Suspended
        );
        assert_eq!(
            wal_apply_verdict(&rows, "candles_5m"),
            WalApplyVerdict::TxnUnreadable
        );
        assert_eq!(
            wal_apply_verdict(&rows, "candles_15m"),
            WalApplyVerdict::TxnUnreadable
        );
        // A table the probe does not report cannot be proven applied.
        assert_eq!(
            wal_apply_verdict(&rows, "candles_1h"),
            WalApplyVerdict::NotReported
        );
        assert_eq!(
            wal_apply_verdict(&[], "ticks"),
            WalApplyVerdict::NotReported
        );
        // A writer AHEAD of the sequencer is not equality either.
        let ahead = vec![wal_row("ticks", false, Some(43), Some(42))];
        assert!(matches!(
            wal_apply_verdict(&ahead, "ticks"),
            WalApplyVerdict::Lagging { .. }
        ));
    }

    #[test]
    fn test_wal_apply_verdict_labels_are_stable_and_distinct() {
        let all = [
            WalApplyVerdict::Applied,
            WalApplyVerdict::Suspended,
            WalApplyVerdict::Lagging {
                writer_txn: 1,
                sequencer_txn: 2,
            },
            WalApplyVerdict::NotReported,
            WalApplyVerdict::TxnUnreadable,
        ];
        let labels: Vec<&str> = all.iter().map(WalApplyVerdict::as_str).collect();
        assert_eq!(
            labels,
            vec![
                "applied",
                "suspended",
                "lagging",
                "not_reported",
                "txn_unreadable"
            ]
        );
    }

    // ---- verify decision (every failure combination → keep) ----------------

    #[test]
    fn test_verify_archive_all_checks_pass_constructs_proof() {
        let proof = verify_archive(
            "ticks",
            "2026-04-01T09",
            100,
            5000,
            1200,
            "aabbcc",
            Some(100),
            Some(1200),
        )
        .expect("all checks pass");
        assert_eq!(proof.table(), "ticks");
        assert_eq!(proof.partition(), "2026-04-01T09");
        assert_eq!(proof.rows, 100);
        assert_eq!(proof.csv_bytes, 5000);
        assert_eq!(proof.gzip_bytes, 1200);
        assert_eq!(proof.gzip_sha256_hex, "aabbcc");
    }

    #[test]
    fn test_verify_archive_zero_row_partition_passes() {
        // Header-only export (0 data rows) with recount 0 is a legitimate
        // empty partition — verified and droppable.
        let proof = verify_archive(
            "ticks",
            "2026-04-01T09",
            0,
            20,
            40,
            "d1e2",
            Some(0),
            Some(40),
        )
        .expect("empty ok");
        assert_eq!(proof.rows, 0);
    }

    #[test]
    fn test_verify_archive_recount_unavailable_fails() {
        let err = verify_archive("t", "2026-04-01", 100, 5000, 1200, "d1e2", None, Some(1200))
            .expect_err("recount unavailable must fail");
        assert_eq!(err, VerifyFailure::RecountUnavailable);
        assert_eq!(err.outcome(), ArchiveOutcome::CountMismatch);
    }

    #[test]
    fn test_verify_archive_row_count_mismatch_fails() {
        let err = verify_archive(
            "t",
            "2026-04-01",
            100,
            5000,
            1200,
            "d1e2",
            Some(101),
            Some(1200),
        )
        .expect_err("recount != exported must fail");
        assert_eq!(
            err,
            VerifyFailure::RowCountMismatch {
                exported: 100,
                recount: 101
            }
        );
        assert_eq!(err.outcome(), ArchiveOutcome::CountMismatch);
    }

    #[test]
    fn test_verify_archive_s3_missing_fails() {
        let err = verify_archive("t", "2026-04-01", 100, 5000, 1200, "d1e2", Some(100), None)
            .expect_err("missing S3 object must fail");
        assert_eq!(err, VerifyFailure::S3ObjectMissing);
        assert_eq!(err.outcome(), ArchiveOutcome::SizeMismatch);
    }

    #[test]
    fn test_verify_archive_s3_size_mismatch_fails() {
        let err = verify_archive(
            "t",
            "2026-04-01",
            100,
            5000,
            1200,
            "d1e2",
            Some(100),
            Some(1199),
        )
        .expect_err("size mismatch must fail");
        assert_eq!(
            err,
            VerifyFailure::S3SizeMismatch {
                s3: 1199,
                local: 1200
            }
        );
        assert_eq!(err.outcome(), ArchiveOutcome::SizeMismatch);
    }

    #[test]
    fn test_verify_archive_multiple_failures_fail_on_first_check() {
        // Both legs broken → still Err (order: recount first). Every
        // combination of a failing check yields Err — never a proof.
        let err = verify_archive("t", "2026-04-01", 100, 5000, 1200, "d1e2", Some(99), None)
            .expect_err("multiple failures must fail");
        assert!(matches!(err, VerifyFailure::RowCountMismatch { .. }));
    }

    // ---- gzip line-count equivalence (verify leg (c)) -----------------------

    #[test]
    fn test_gzip_roundtrip_preserves_streamed_line_count() {
        use std::io::Read;
        // The bytes fed to the encoder ARE the file's decompressed content —
        // counting newlines on the stream is byte-equivalent to decompressing
        // and counting. Prove it on a synthetic 3-row CSV.
        let csv = b"ts,security_id\n1,13\n2,25\n3,51\n";
        let streamed_newlines = csv.iter().filter(|&&b| b == b'\n').count();
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(csv).expect("gzip write");
        let compressed = enc.finish().expect("gzip finish");
        let mut dec = flate2::read::GzDecoder::new(compressed.as_slice());
        let mut out = Vec::new();
        dec.read_to_end(&mut out).expect("gzip read");
        assert_eq!(out, csv);
        assert_eq!(
            out.iter().filter(|&&b| b == b'\n').count(),
            streamed_newlines
        );
        // rows = newlines − 1 header
        assert_eq!(streamed_newlines - 1, 3);
    }

    // ---- audit table contract -----------------------------------------------

    /// Every non-designated column in the CREATE has a heal line, and the
    /// DEDUP key is re-applied last — a column added to the CREATE without
    /// a matching ALTER would break the writer on any pre-existing table.
    #[test]
    fn partition_archive_audit_self_heal_ddl_covers_every_create_column() {
        let create = partition_archive_audit_create_ddl();
        let heal = partition_archive_audit_self_heal_ddl();
        // Columns are the `name TYPE,` pairs between the parens of the CREATE.
        let body = create
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(") timestamp("))
            .map(|(cols, _)| cols)
            .expect("CREATE DDL has a column list");
        let mut checked = 0usize;
        for spec in body.split(',') {
            let mut parts = spec.split_whitespace();
            let (Some(name), Some(ty)) = (parts.next(), parts.next()) else {
                continue;
            };
            if name == "ts" {
                continue; // the designated timestamp is never ALTERed in
            }
            let expect = format!("ADD COLUMN IF NOT EXISTS {name} {ty};");
            assert!(
                heal.iter().any(|s| s.contains(&expect)),
                "no self-heal line for column {name} {ty}: {heal:?}"
            );
            checked += 1;
        }
        assert_eq!(checked, 10, "the CREATE has ten non-designated columns");
        let last = heal.last().expect("non-empty");
        assert!(
            last.contains(&format!(
                "DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_PARTITION_ARCHIVE_AUDIT})"
            )),
            "the DEDUP key must be re-applied last: {last}"
        );
        assert!(
            heal.iter()
                .all(|s| s.starts_with("ALTER TABLE partition_archive_audit "))
        );
    }

    #[test]
    fn test_archive_audit_ddl_contains_expected_columns() {
        let ddl = partition_archive_audit_create_ddl();
        for col in [
            "ts ",
            "table_name",
            "partition_name",
            "outcome",
            "feed",
            "rows_archived",
            "csv_bytes",
            "gzip_bytes",
            "s3_key",
            "detail",
        ] {
            assert!(ddl.contains(col), "DDL missing column {col:?}: {ddl}");
        }
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS"));
        assert!(ddl.contains("PARTITION BY DAY"));
        assert!(ddl.contains(&format!(
            "DEDUP UPSERT KEYS({DEDUP_KEY_PARTITION_ARCHIVE_AUDIT})"
        )));
    }

    #[test]
    fn test_archive_audit_dedup_key_has_ts_and_feed() {
        // 2026-04-28 regression rule (`ts` in every audit DEDUP key) +
        // 2026-06-28 feed-in-key override.
        let has_token = |t: &str| {
            DEDUP_KEY_PARTITION_ARCHIVE_AUDIT
                .split([',', ' '])
                .map(str::trim)
                .any(|tok| tok == t)
        };
        assert!(has_token("ts"));
        assert!(has_token("feed"));
        assert!(has_token("table_name"));
        assert!(has_token("partition_name"));
    }

    #[test]
    fn test_archive_outcome_labels_stable() {
        assert_eq!(ArchiveOutcome::Verified.as_str(), "verified");
        assert_eq!(ArchiveOutcome::Dropped.as_str(), "dropped");
        assert_eq!(ArchiveOutcome::ExportFailed.as_str(), "export_failed");
        assert_eq!(ArchiveOutcome::CountMismatch.as_str(), "count_mismatch");
        assert_eq!(ArchiveOutcome::SizeMismatch.as_str(), "size_mismatch");
        assert_eq!(ArchiveOutcome::UploadFailed.as_str(), "upload_failed");
        assert_eq!(ArchiveOutcome::S3Conflict.as_str(), "s3_conflict");
        assert_eq!(ArchiveOutcome::AuditFailed.as_str(), "audit_failed");
        assert_eq!(ArchiveOutcome::DropFailed.as_str(), "drop_failed");
        for (outcome, label) in [
            (ArchiveOutcome::OrderRecordsSealed, "order_records_sealed"),
            (ArchiveOutcome::StateBackedUp, "state_backed_up"),
            (ArchiveOutcome::RestoreDrillPassed, "restore_drill_passed"),
            (ArchiveOutcome::RestoreDrillFailed, "restore_drill_failed"),
        ] {
            assert_eq!(outcome.as_str(), label);
        }
    }

    // ---- F5: quote-aware CSV record counting --------------------------------

    #[test]
    fn test_csv_record_counter_plain_rows_trailing_newline() {
        let mut c = CsvRecordCounter::default();
        c.update(b"ts,detail\n1,a\n2,b\n");
        assert_eq!(c.records(), 3, "header + 2 data records");
    }

    #[test]
    fn test_csv_record_counter_no_trailing_newline_counts_final_record() {
        let mut c = CsvRecordCounter::default();
        c.update(b"ts,detail\n1,a\n2,b");
        assert_eq!(c.records(), 3, "final unterminated record still counts");
    }

    #[test]
    fn test_csv_record_counter_embedded_newline_in_quoted_field() {
        // The F5 bug: a raw \n count would say 4 records here — the quoted
        // detail field carries an embedded newline. True records: 3.
        let body = b"ts,detail\n1,\"line one\nline two\"\n2,plain\n";
        assert_eq!(body.iter().filter(|&&b| b == b'\n').count(), 4);
        let mut c = CsvRecordCounter::default();
        c.update(body);
        assert_eq!(c.records(), 3, "embedded newline must not count");
    }

    #[test]
    fn test_csv_record_counter_escaped_quotes_inside_quoted_field() {
        // RFC-4180 `""` escape: toggles out+in with no newline between —
        // record counting stays correct.
        let body = b"ts,detail\n1,\"say \"\"hi\"\"\nnext\"\n";
        let mut c = CsvRecordCounter::default();
        c.update(body);
        assert_eq!(c.records(), 2, "header + 1 quoted record");
    }

    #[test]
    fn test_csv_record_counter_empty_body_is_zero_and_chunk_split_safe() {
        let c = CsvRecordCounter::default();
        assert_eq!(c.records(), 0, "empty body = 0 records (export failure)");
        // The same bytes split across arbitrary chunk boundaries (mid-quote,
        // mid-record) must count identically to one contiguous feed.
        let body: &[u8] = b"ts,detail\n1,\"a\nb\"\n2,c\n";
        let mut whole = CsvRecordCounter::default();
        whole.update(body);
        for split in 1..body.len() {
            let mut parts = CsvRecordCounter::default();
            parts.update(&body[..split]);
            parts.update(&body[split..]);
            assert_eq!(parts.records(), whole.records(), "split at {split}");
        }
    }

    // ---- F2: ILP-over-HTTP conf + discard_pending ---------------------------

    #[test]
    fn test_audit_ilp_conf_targets_http_port_with_ack_knobs() {
        let cfg = QuestDbConfig {
            host: "tv-questdb".to_string(),
            http_port: 9000,
            ilp_port: 9009,
            pg_port: 8812,
        };
        let conf = partition_archive_audit_ilp_http_conf(&cfg);
        assert_eq!(
            conf,
            "http::addr=tv-questdb:9000;protocol_version=1;retry_timeout=0;request_timeout=5000;"
        );
        assert!(
            !conf.contains("tcp::addr"),
            "ILP TCP is fire-and-forget — the verified-row ACK gate needs HTTP"
        );
    }

    #[test]
    fn test_audit_discard_pending_clears_buffer_for_next_flush() {
        let mut w = PartitionArchiveAuditWriter::for_test();
        let row = PartitionArchiveAuditRow {
            ts_ist_nanos: 1,
            table_name: "ticks".to_string(),
            partition_name: "2026-04-01".to_string(),
            outcome: ArchiveOutcome::AuditFailed,
            rows_archived: 0,
            csv_bytes: 0,
            gzip_bytes: 0,
            gzip_sha256: String::new(),
            s3_key: String::new(),
            detail: String::new(),
        };
        w.append_row(&row).expect("append");
        assert_eq!(w.pending(), 1);
        w.discard_pending();
        assert_eq!(w.pending(), 0);
        assert!(w.flush().is_ok(), "post-discard flush is a clean no-op");
    }

    #[test]
    fn test_archive_audit_row_writes_feed_all_symbol() {
        let mut w = PartitionArchiveAuditWriter::for_test();
        let row = PartitionArchiveAuditRow {
            ts_ist_nanos: 1_770_000_000_000_000_000,
            table_name: "ticks".to_string(),
            partition_name: "2026-04-01T09".to_string(),
            outcome: ArchiveOutcome::Verified,
            rows_archived: 100,
            csv_bytes: 5000,
            gzip_bytes: 1200,
            gzip_sha256: "ab12".to_string(),
            s3_key: "questdb-partitions/ticks/2026-04-01T09.csv.gz".to_string(),
            detail: String::new(),
        };
        w.append_row(&row).expect("append must succeed");
        assert_eq!(w.pending(), 1);
    }

    #[test]
    fn test_archive_audit_flush_disconnected_errors_rows_stay_pending() {
        let mut w = PartitionArchiveAuditWriter::for_test();
        let row = PartitionArchiveAuditRow {
            ts_ist_nanos: 1,
            table_name: "ticks".to_string(),
            partition_name: "2026-04-01".to_string(),
            outcome: ArchiveOutcome::UploadFailed,
            rows_archived: 0,
            csv_bytes: 0,
            gzip_bytes: 0,
            gzip_sha256: String::new(),
            s3_key: String::new(),
            detail: "S3 PutObject failed".to_string(),
        };
        w.append_row(&row).expect("append must succeed");
        let err = w.flush().expect_err("disconnected flush must error");
        assert!(err.to_string().contains("no ILP sender"));
        assert_eq!(w.pending(), 1);
        // Empty flush is a no-op Ok.
        let mut empty = PartitionArchiveAuditWriter::for_test();
        assert!(empty.flush().is_ok());
    }

    // ---- swept-table set + S3 key shape -------------------------------------

    #[test]
    fn test_swept_tables_cover_ticks_candles_and_audits_never_exempt() {
        let tables = swept_tables();
        assert!(tables.contains(&"ticks"));
        assert!(tables.contains(&"candles_1m"));
        // 2026-10-22 (plan item 62, Quote 34): archived until copied.
        assert!(tables.contains(&"candles_3s"));
        assert!(tables.contains(&"candles_5s"));
        assert!(tables.contains(&"top_volume_1s"));
        assert!(tables.contains(&"ws_event_audit"));
        assert!(tables.contains(&"partition_archive_audit"));
        // Exempt masters are filtered at run time; they must not be in the
        // sweep constants at all (pinned in partition_manager too).
        for exempt in RETENTION_EXEMPT_TABLES {
            assert!(
                !tables.contains(exempt),
                "exempt table must never be swept: {exempt}"
            );
        }
    }

    #[test]
    fn test_archive_constants_shape() {
        assert_eq!(ARCHIVE_S3_PREFIX, "questdb-partitions");
        assert_eq!(ARCHIVE_TEMP_DIR, "data/tmp/partition-archive");
        assert_eq!(PARTITION_ARCHIVE_AUDIT_TABLE, "partition_archive_audit");
        assert_eq!(ARCHIVE_FEED_ALL, "all");
        let key = format!("{ARCHIVE_S3_PREFIX}/ticks/2026-04-01T09.csv.gz");
        assert_eq!(key, "questdb-partitions/ticks/2026-04-01T09.csv.gz");
    }

    #[test]
    fn test_now_ist_nanos_is_ahead_of_utc() {
        // Non-WS system-clock timestamps carry +5:30 for QuestDB display
        // (data-integrity greeks rule).
        let utc = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let ist = now_ist_nanos();
        let delta = ist - utc;
        assert!(
            (IST_UTC_OFFSET_NANOS - 1_000_000_000..=IST_UTC_OFFSET_NANOS + 1_000_000_000)
                .contains(&delta),
            "ist-utc delta must be ~+5:30: {delta}"
        );
    }

    // ---- cross-verification hold (no-rest lock §12.15) ----

    fn d(y: i32, m: u32, day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default()
    }

    #[test]
    fn crossverify_hold_decision_lets_a_verified_day_proceed() {
        let today = d(2026, 9, 24);
        let out = crossverify_hold_decision("2026-09-23", today, |_| true);
        assert_eq!(out, CrossverifyHold::Proceed);
    }

    #[test]
    fn an_unverified_day_inside_the_ceiling_is_held() {
        let today = d(2026, 9, 24);
        for age in 0..=MAX_CROSSVERIFY_HOLD_DAYS {
            let day = today - chrono::Duration::days(age);
            let name = day.format("%Y-%m-%d").to_string();
            assert_eq!(
                crossverify_hold_decision(&name, today, |_| false),
                CrossverifyHold::Hold,
                "age {age} must hold"
            );
        }
    }

    #[test]
    fn an_unverified_day_past_the_ceiling_is_archived_anyway() {
        let today = d(2026, 9, 24);
        let day = today - chrono::Duration::days(MAX_CROSSVERIFY_HOLD_DAYS + 1);
        let name = day.format("%Y-%m-%d").to_string();
        assert_eq!(
            crossverify_hold_decision(&name, today, |_| false),
            CrossverifyHold::OverrideAfterCeiling
        );
    }

    #[test]
    fn an_hour_partition_reads_its_day() {
        let today = d(2026, 9, 24);
        let seen = std::cell::Cell::new(None);
        let out = crossverify_hold_decision("2026-09-23T14", today, |day| {
            seen.set(Some(day));
            false
        });
        assert_eq!(out, CrossverifyHold::Hold);
        assert_eq!(seen.get(), Some(d(2026, 9, 23)));
    }

    #[test]
    fn an_unparseable_partition_never_blocks() {
        let today = d(2026, 9, 24);
        for name in ["", "2026", "default", "not-a-date", "2026-13-40"] {
            assert_eq!(
                crossverify_hold_decision(name, today, |_| false),
                CrossverifyHold::Unparseable,
                "{name}"
            );
        }
    }

    #[test]
    fn the_hold_ceiling_is_bounded() {
        // A longer hold would let a broken verifier pin a week of partitions
        // on EBS; a shorter one would archive a Friday failure before Monday.
        assert!((1..=7).contains(&MAX_CROSSVERIFY_HOLD_DAYS));
    }

    // ---------------------------------------------------------------------------
    // Stub-server integration tests (review round 1) — the FULL
    // archive→verify→drop orchestration against local QuestDB (/exec + /exp),
    // ILP-over-HTTP, and S3 stubs. No live services: every network edge is a
    // 127.0.0.1 TcpListener owned by the test, so the F1 never-overwrite, F2
    // audit-gated drop, and F3 WAL gate are exercised END-TO-END.
    // ---------------------------------------------------------------------------

    mod fair_share_tests {
        use super::super::fair_share_worklist;

        /// Reproduces the prod worklist of 2026-08-25 exactly.
        ///
        /// `ticks` had 185 eligible partitions starting `2026-07-30`;
        /// `market_depth` had 4 starting `2026-08-24`; the cap was 200. Under the
        /// previous global oldest-first sort + truncate, every `ticks` entry sorts
        /// ahead of every `market_depth` entry, so the 200-slot budget was spent
        /// before `market_depth` was reached — zero attempts, every run, forever.
        ///
        /// BITE: replace the call below with
        /// `w.sort_by(|a, b| a.1.cmp(&b.1)); w.truncate(200);` and this fails with
        /// `market_depth scheduled: 0`.
        #[test]
        fn the_heaviest_table_is_not_starved_by_an_older_backlog() {
            let mut worklist: Vec<(&'static str, String)> = Vec::new();
            // The stuck 2026-06-02-class candle partitions: OLDEST of all, they
            // fail with s3_conflict every run and are re-listed the next one, so
            // they permanently occupy the head of a globally date-sorted queue.
            for tf in ["candles_1m", "candles_3m", "candles_5m", "candles_15m"] {
                for day in 1..=5 {
                    worklist.push((tf, format!("2026-06-{day:02}")));
                }
            }
            // 185 ticks partitions, all OLDER than any market_depth one.
            for day in 1..=37 {
                for hour in 9..14 {
                    worklist.push(("ticks", format!("2026-07-{day:02}T{hour:02}")));
                }
            }
            // 4 market_depth partitions, all NEWER — and the only ones that free
            // meaningful disk (~17 GB per hour-partition vs ticks' far smaller).
            for hour in 8..12 {
                worklist.push(("market_depth", format!("2026-08-24T{hour:02}")));
            }
            assert!(
                worklist.len() > 200,
                "the reproduction must EXCEED the cap, or the truncate is a no-op \
             and this test proves nothing — it did exactly that when first \
             written, and the bite-proof is what caught it"
            );

            let scheduled = fair_share_worklist(worklist, 200);

            let depth = scheduled
                .iter()
                .filter(|(t, _)| *t == "market_depth")
                .count();
            assert_eq!(
                depth, 4,
                "market_depth scheduled: {depth} — an older backlog on another \
             table must never consume the whole per-run budget"
            );
            assert!(scheduled.len() <= 200, "cap must still bound the run");
        }

        #[test]
        fn each_table_is_still_processed_oldest_first() {
            let worklist = vec![
                ("ticks", "2026-08-03T09".to_string()),
                ("ticks", "2026-08-01T09".to_string()),
                ("ticks", "2026-08-02T09".to_string()),
                ("market_depth", "2026-08-24T09".to_string()),
            ];
            let scheduled = fair_share_worklist(worklist, 0);
            let ticks: Vec<&str> = scheduled
                .iter()
                .filter(|(t, _)| *t == "ticks")
                .map(|(_, p)| p.as_str())
                .collect();
            assert_eq!(
                ticks,
                vec!["2026-08-01T09", "2026-08-02T09", "2026-08-03T09"],
                "monotonic per-table progress must survive the fair share"
            );
        }

        /// 2026-11-15 (Quote 60 open limit, review fix): candidates with nothing
        /// at their canonical key fill the per-run cap first, the exported ones
        /// take only the slots left, and the newest (unexported) hour survives a
        /// cap smaller than the candidate count.
        #[test]
        fn test_fair_share_preferring_unexported_fills_the_cap_with_unexported_first() {
            use super::super::fair_share_preferring_unexported;
            let hour = |table: &'static str, h: u32| (table, format!("2026-08-01T{h:02}"));
            let worklist = vec![
                hour("ticks", 9),
                hour("tick_quotes", 9),
                hour("ticks", 10),
                hour("tick_quotes", 10),
            ];
            let exported: std::collections::HashSet<(&'static str, String)> =
                [hour("ticks", 9), hour("tick_quotes", 9)]
                    .into_iter()
                    .collect();
            // No cap: every candidate, the unexported group first.
            assert_eq!(
                fair_share_preferring_unexported(worklist.clone(), &exported, 0),
                vec![
                    hour("ticks", 10),
                    hour("tick_quotes", 10),
                    hour("ticks", 9),
                    hour("tick_quotes", 9),
                ]
            );
            // Nothing exported: exactly the plain fair share.
            let none = std::collections::HashSet::new();
            assert_eq!(
                fair_share_preferring_unexported(worklist.clone(), &none, 3),
                fair_share_worklist(worklist.clone(), 3)
            );
            // Everything exported: exactly the plain fair share.
            let all: std::collections::HashSet<_> = worklist.iter().cloned().collect();
            assert_eq!(
                fair_share_preferring_unexported(worklist.clone(), &all, 3),
                fair_share_worklist(worklist, 3)
            );

            // More candidates than the cap, the one unexported hour the NEWEST:
            // the plain fair share (oldest first) would cut it.
            let backlog: Vec<_> = (9..=14).map(|h| hour("ticks", h)).collect();
            let old: std::collections::HashSet<_> = (9..=13).map(|h| hour("ticks", h)).collect();
            assert_eq!(
                fair_share_worklist(backlog.clone(), 2),
                vec![hour("ticks", 9), hour("ticks", 10)],
                "the plain cap keeps only exported hours"
            );
            assert_eq!(
                fair_share_preferring_unexported(backlog.clone(), &old, 2),
                vec![hour("ticks", 14), hour("ticks", 9)]
            );
            assert_eq!(
                fair_share_preferring_unexported(backlog.clone(), &old, 1),
                vec![hour("ticks", 14)]
            );
            // Unexported hours fill the cap: no exported hour gets a slot.
            let only_two: std::collections::HashSet<_> =
                (9..=12).map(|h| hour("ticks", h)).collect();
            assert_eq!(
                fair_share_preferring_unexported(backlog, &only_two, 2),
                vec![hour("ticks", 13), hour("ticks", 14)]
            );
        }

        /// 2026-11-15 review fix: the loop skips an exported candidate only once
        /// an unexported one was dropped in the same pass.
        #[test]
        fn test_skip_exported_candidate_only_after_a_fresh_drop() {
            use super::super::skip_exported_candidate;
            assert!(!skip_exported_candidate(false, false));
            assert!(!skip_exported_candidate(false, true));
            assert!(!skip_exported_candidate(true, false));
            assert!(skip_exported_candidate(true, true));
        }

        #[test]
        fn a_zero_cap_means_no_cap_and_keeps_every_item() {
            let worklist = vec![
                ("ticks", "2026-08-01T09".to_string()),
                ("market_depth", "2026-08-24T09".to_string()),
            ];
            assert_eq!(fair_share_worklist(worklist, 0).len(), 2);
        }

        #[test]
        fn a_cap_smaller_than_the_table_count_still_reaches_more_than_one_table() {
            let worklist = vec![
                ("ticks", "2026-07-01T09".to_string()),
                ("ticks", "2026-07-02T09".to_string()),
                ("market_depth", "2026-08-24T09".to_string()),
            ];
            let scheduled = fair_share_worklist(worklist, 2);
            assert_eq!(scheduled.len(), 2);
            assert!(
                scheduled.iter().any(|(t, _)| *t == "market_depth"),
                "round-robin must hand the second slot to the second table, not \
             to the older table's next partition"
            );
        }

        #[test]
        fn the_output_is_deterministic_across_runs() {
            let build = || {
                vec![
                    ("ticks", "2026-07-30T09".to_string()),
                    ("market_depth", "2026-08-24T08".to_string()),
                    ("candles_1m", "2026-06-02".to_string()),
                    ("ticks", "2026-07-30T10".to_string()),
                ]
            };
            assert_eq!(
                fair_share_worklist(build(), 3),
                fair_share_worklist(build(), 3),
                "selection must not depend on hash iteration order"
            );
        }

        #[test]
        fn an_empty_worklist_is_empty_and_does_not_hang() {
            assert!(fair_share_worklist(Vec::new(), 200).is_empty());
            assert!(fair_share_worklist(Vec::new(), 0).is_empty());
        }
    }

    mod hour_granular_eligibility_tests {
        use super::super::*;
        use crate::partition_manager::{build_closed_hour_list_sql, build_detach_list_sql};

        /// THE safety property. `ticks` carries the exchange last-trade time, and
        /// ~10% of a session's ticks arrive more than an hour behind it — into
        /// partitions that are already closed. Hour-archiving it would race a live
        /// write against a detach.
        #[test]
        fn ticks_can_never_reach_the_hour_path() {
            for configured in [0, 1, 4, 6, 24, u32::MAX] {
                assert_eq!(
                    hot_window_hours("ticks", configured),
                    None,
                    "ticks became hour-eligible at configured={configured} — its ts \
                 is the exchange last-trade time, so a closed hour still \
                 receives writes"
                );
            }
            assert!(
                !ARRIVAL_STAMPED_HOUR_TABLES.contains(&"ticks"),
                "ticks must never join the arrival-stamped allowlist"
            );
        }

        #[test]
        fn only_arrival_stamped_tables_are_listed() {
            // If this list ever grows, the new entry's `ts` must be the arrival
            // instant. That is not checkable from here, so the test pins the list
            // itself: adding a table is a deliberate act with a visible diff.
            assert_eq!(ARRIVAL_STAMPED_HOUR_TABLES, &["market_depth"]);
        }

        #[test]
        fn zero_hours_is_the_off_switch_not_an_empty_window() {
            // The dangerous reading of 0 is "keep nothing", which makes the cutoff
            // `now()` and matches the partition being actively written — the exact
            // hazard MIN_HOT_DAYS_MARKET_DATA's own comment warns about, one unit
            // down. It must mean OFF instead, falling back to the day path.
            assert_eq!(hot_window_hours("market_depth", 0), None);
        }

        #[test]
        fn a_configured_window_is_clamped_up_to_the_replay_floor() {
            // Below the floor is where WAL replay bites: a replayed frame carries
            // its ORIGINAL receipt, so a mid-session restart writes backwards into
            // closed hours.
            assert_eq!(hot_window_hours("market_depth", 1), Some(MIN_HOT_HOURS));
            assert_eq!(hot_window_hours("market_depth", 3), Some(MIN_HOT_HOURS));
            // At and above the floor the operator's value is honoured verbatim.
            assert_eq!(hot_window_hours("market_depth", 4), Some(4));
            assert_eq!(hot_window_hours("market_depth", 6), Some(6));
            assert!(MIN_HOT_HOURS >= 4, "the replay margin must not shrink");
        }

        #[test]
        fn the_hour_query_differs_from_the_day_query_only_in_its_unit() {
            // A copy-paste that left 'd' in place would silently do nothing at all
            // — the hour path would behave exactly like the day path it replaced,
            // and the 78 GB would still not be reclaimed. Cheap to assert, and the
            // failure is otherwise invisible.
            //
            // PR AA step 3: the hour query is judged by the hour's END, so a
            // 6-hour window reads `-7` hours on `minTimestamp`.
            let hours = build_closed_hour_list_sql("market_depth", 6);
            let days = build_detach_list_sql("market_depth", 7);

            assert!(hours.contains("dateadd('h', -7,"), "{hours}");
            assert!(
                !hours.contains("dateadd('d'"),
                "hour query still says days: {hours}"
            );
            // The day query has no IST shift, so strip the hour query's before
            // comparing: what must match is the SHAPE, minus unit and frame.
            assert_eq!(
                hours.replace("dateadd('h'", "dateadd('d'").replace(
                    &format!(
                        "dateadd('s', {}, now())",
                        tickvault_common::constants::IST_UTC_OFFSET_SECONDS
                    ),
                    "now()"
                ),
                days,
                "the two queries must differ ONLY in the unit and the IST shift"
            );
        }

        #[test]
        fn the_hour_cutoff_compares_against_ist_not_utc() {
            // THE TEST ABOVE PINNED THE BUG IN PLACE, and that is the lesson.
            //
            // It asserted `dateadd('h', -6, now())` literally — the correct guard
            // against a copy-pasted 'd', and simultaneously a hard pin on the UTC
            // `now()` that made the whole feature inert. Its own comment says "the
            // failure is otherwise invisible"; it was invisible to this test too.
            //
            // `minTimestamp` here is IST-shifted (depth_persistence's 2026-08-19
            // correction), so an unshifted `now()` makes the effective window
            // N + 5.5 hours. At the shipped depth_hot_hours = 4 that is 9.5 hours:
            // depth written at 09:00 IST first qualifies at 18:30 IST, an hour
            // after the box stops. A 14:00 pressure episode selected ZERO
            // partitions while the disk filled — the exact reclaim this path
            // exists to perform, never once performed.
            let sql = build_closed_hour_list_sql("market_depth", 4);
            assert!(
                sql.contains(&format!(
                    "dateadd('s', {}, now())",
                    tickvault_common::constants::IST_UTC_OFFSET_SECONDS
                )),
                "the hour cutoff must shift now() into the IST frame the data is \
             stamped in, or the window is silently 5.5 hours wider than \
             configured: {sql}"
            );
            assert!(
                !sql.contains("-4, now())"),
                "a bare UTC now() is the inert form this test exists to refuse: {sql}"
            );
        }

        #[test]
        fn the_table_name_is_quoted_so_the_query_is_well_formed() {
            // Caught in review: an escaping slip had produced
            // `table_partitions(.market_depth.)`, which QuestDB rejects. The
            // detach path treats a failed list query as "no eligible partitions",
            // so a malformed query reclaims nothing and says nothing.
            let sql = build_closed_hour_list_sql("market_depth", 6);
            assert!(
                sql.contains("table_partitions('market_depth')"),
                "table name must be single-quoted: {sql}"
            );
        }
        // ---- hour-window decision under disk pressure (2026-09-01) ----------
        //
        // The measured incident these pin: `market_depth` held 185.7 GB in 10
        // hourly partitions against a configured 4-hour window, on a 93%-full
        // volume, while the pressure episode reclaimed ZERO. Cause: the spill
        // dirs are non-empty BECAUSE the disk is full, so the hour window
        // deferred to a 2-day one that protects every partition the box wrote
        // that session.

        #[test]
        fn test_spill_dirs_for_table_is_own_folder_for_hour_tables() {
            // 2026-10-22 (plan item 62): `top_volume_<tf>` sees no folder of its
            // own. 2026-11-07 (PR AA step 3): each hour-path table sees only the
            // folder its writer spills to; any other table keeps both.
            for table in ["candles_1m", "order_audit", "top_volume_1m"] {
                assert_eq!(
                    spill_dirs_for_table(table),
                    [
                        crate::depth_persistence::DEPTH_SPILL_DIR,
                        crate::tick_persistence::TICK_SPILL_DIR,
                    ],
                    "{table} keeps the depth + tick check"
                );
            }
            assert_eq!(
                spill_dirs_for_table("market_depth"),
                [crate::depth_persistence::DEPTH_SPILL_DIR]
            );
            assert_eq!(
                spill_dirs_for_table("ticks"),
                [crate::tick_persistence::TICK_SPILL_DIR]
            );
        }

        /// Exhaustive truth table for `hour_window_decision`.
        ///
        /// Every (hours, spill_pending, under_pressure, may_force) combination,
        /// so a future edit cannot change one arm silently. The rule:
        /// off-allowlist stays on days; no spill takes hours; a spill under
        /// pressure FORCES hours (counted) only where forcing is allowed
        /// (`market_depth` behind its switch); every other spill defers.
        #[test]
        fn hour_window_decision_truth_table_is_exhaustive() {
            use HourWindowDecision as D;
            let cases = [
                (None, false, false, false, D::DaysByClass),
                (None, false, true, false, D::DaysByClass),
                (None, true, false, false, D::DaysByClass),
                (None, true, true, false, D::DaysByClass),
                (None, false, false, true, D::DaysByClass),
                (None, false, true, true, D::DaysByClass),
                (None, true, false, true, D::DaysByClass),
                (None, true, true, true, D::DaysByClass),
                (Some(4), false, false, false, D::Hours(4)),
                (Some(4), false, true, false, D::Hours(4)),
                (Some(4), true, false, false, D::DeferredToDays),
                (Some(4), true, true, false, D::DeferredToDays),
                (Some(4), false, false, true, D::Hours(4)),
                (Some(4), false, true, true, D::Hours(4)),
                (Some(4), true, false, true, D::DeferredToDays),
                (Some(4), true, true, true, D::ForcedHours(4)),
            ];
            for (hours, spill, pressure, force, want) in cases {
                assert_eq!(
                    hour_window_decision(hours, spill, pressure, force),
                    want,
                    "hours={hours:?} spill_pending={spill} under_pressure={pressure} may_force={force}"
                );
            }
        }

        #[test]
        fn pressure_keeps_the_hour_window_when_a_spill_is_pending() {
            // The exact incident shape: hour-capable table, spill pending,
            // pressure episode active. Before the fix this returned the day
            // window and the pass reclaimed nothing. Since PR AA step 3 only
            // `market_depth` (behind `market_depth_force_with_spill_pending`,
            // on by default) may be forced.
            assert_eq!(
                hour_window_decision(Some(4), true, true, true),
                HourWindowDecision::ForcedHours(4),
                "under pressure the hour window must survive a pending spill — \
             deferring is what made the 93%-full volume unreclaimable"
            );
            let cfg = PartitionRetentionConfig::default();
            assert!(cfg.market_depth_force_with_spill_pending);
            assert!(may_force_with_spill_pending("market_depth", &cfg));
        }

        #[test]
        fn without_pressure_a_pending_spill_still_defers() {
            // The conservative default is UNCHANGED off-pressure. This is the
            // half that must not regress: the deferral exists for a real race.
            for force in [false, true] {
                assert_eq!(
                    hour_window_decision(Some(4), true, false, force),
                    HourWindowDecision::DeferredToDays
                );
            }
        }

        #[test]
        fn no_spill_uses_the_hour_window_and_is_not_counted_as_forced() {
            // Forcing must be distinguishable from the ordinary hour path, or
            // the counter cannot tell an operator that a race window was opened.
            assert_eq!(
                hour_window_decision(Some(4), false, false, true),
                HourWindowDecision::Hours(4)
            );
            assert_eq!(
                hour_window_decision(Some(4), false, true, true),
                HourWindowDecision::Hours(4),
                "pressure alone must not mark the decision forced when there is \
             no spill to race against"
            );
        }

        #[test]
        fn a_table_off_the_allowlist_never_reaches_the_hour_path() {
            // `hours = None` is how every table `hour_window_for` keeps off the
            // hour path arrives here. Pressure must not promote one onto an hour
            // window it was never proven safe for.
            for pressure in [false, true] {
                for spill in [false, true] {
                    for force in [false, true] {
                        assert_eq!(
                            hour_window_decision(None, spill, pressure, force),
                            HourWindowDecision::DaysByClass,
                            "pressure={pressure} spill={spill} force={force} must stay on days"
                        );
                    }
                }
            }
        }

        #[test]
        fn the_pressure_marker_cannot_be_set_from_configuration() {
            // It is `#[serde(skip)]` on purpose: the only writer is
            // `disk_pressure_boot::pressure_config`. If TOML could set it, an
            // operator could force the race window open permanently without
            // ever being under pressure.
            let cfg: tickvault_common::config::PartitionRetentionConfig =
                toml::from_str("under_disk_pressure = true").expect("parses");
            assert!(
                !cfg.under_disk_pressure,
                "under_disk_pressure must be unreachable from TOML"
            );
            assert!(
                !tickvault_common::config::PartitionRetentionConfig::default().under_disk_pressure,
                "the default must be off"
            );
        }
    }

    mod archive_space_verdict_tests {
        use super::super::*;

        #[test]
        fn archive_space_verdict_reports_ample_at_or_above_the_floor() {
            assert_eq!(
                archive_space_verdict(Some(ARCHIVE_MIN_FREE_BYTES), ARCHIVE_MIN_FREE_BYTES),
                ArchiveSpaceVerdict::Ample,
                "exactly the floor must count as enough — the floor is the minimum \
             that works, not the first value that fails"
            );
            assert_eq!(
                archive_space_verdict(Some(ARCHIVE_MIN_FREE_BYTES * 10), ARCHIVE_MIN_FREE_BYTES),
                ArchiveSpaceVerdict::Ample
            );
        }

        #[test]
        fn below_the_floor_is_wedged() {
            assert_eq!(
                archive_space_verdict(Some(ARCHIVE_MIN_FREE_BYTES - 1), ARCHIVE_MIN_FREE_BYTES),
                ArchiveSpaceVerdict::Wedged
            );
            assert_eq!(
                archive_space_verdict(Some(0), ARCHIVE_MIN_FREE_BYTES),
                ArchiveSpaceVerdict::Wedged,
                "a completely full volume is the case this exists to name"
            );
        }

        /// An unreadable volume must NOT be reported as a full one. Reporting a
        /// `df` that merely failed as evidence of a wedged disk would be a
        /// fabricated finding, and it would page.
        #[test]
        fn an_unreadable_probe_is_unknown_not_wedged() {
            assert_eq!(
                archive_space_verdict(None, ARCHIVE_MIN_FREE_BYTES),
                ArchiveSpaceVerdict::Unknown
            );
            assert_ne!(
                archive_space_verdict(None, ARCHIVE_MIN_FREE_BYTES),
                ArchiveSpaceVerdict::Wedged,
                "'I could not measure' and 'it is full' are different claims and \
             must never collapse into one"
            );
        }

        /// The floor is sized against one gzipped partition, the largest of which
        /// is an hour of `market_depth`. A floor below that would let the pass
        /// start with no room for the export it is about to write.
        #[test]
        fn the_floor_is_large_enough_for_one_partition_export() {
            assert!(
                ARCHIVE_MIN_FREE_BYTES >= 1024 * 1024 * 1024,
                "a sub-gigabyte floor cannot cover one hour of market_depth \
             compressed, which is the working set this floor protects"
            );
        }
    }

    mod archive_backlog_tests {
        use super::super::*;
        use std::collections::{HashMap, HashSet};

        #[test]
        fn test_add_worklist_sizes_keeps_only_worklist_partitions_of_the_table() {
            let worklist: Vec<(&'static str, String)> = vec![
                ("market_depth", "2026-11-06T10".to_string()),
                ("market_depth", "2026-11-06T11".to_string()),
                ("tick_quotes", "2026-11-06T10".to_string()),
            ];
            let rows = vec![
                ("2026-11-06T10".to_string(), 70),
                ("2026-11-06T12".to_string(), 9_999), // not in the worklist
            ];
            let mut sizes = HashMap::new();
            add_worklist_sizes(&worklist, "market_depth", &rows, &mut sizes);
            assert_eq!(sizes.len(), 1, "an unlisted partition adds nothing");
            assert_eq!(
                sizes.get(&("market_depth", "2026-11-06T10".to_string())),
                Some(&70)
            );
            add_worklist_sizes(
                &worklist,
                "tick_quotes",
                &[("2026-11-06T10".to_string(), 5)],
                &mut sizes,
            );
            assert_eq!(
                sizes.get(&("tick_quotes", "2026-11-06T10".to_string())),
                Some(&5)
            );
        }

        #[test]
        fn test_backlog_bytes_left_skips_settled_and_saturates() {
            let mut sizes = HashMap::new();
            sizes.insert(("market_depth", "a".to_string()), u64::MAX);
            sizes.insert(("market_depth", "b".to_string()), 10);
            sizes.insert(("tick_quotes", "a".to_string()), 7);
            let mut settled = HashSet::new();
            assert_eq!(backlog_bytes_left(&sizes, &settled), u64::MAX);
            settled.insert(("market_depth", "a".to_string()));
            assert_eq!(backlog_bytes_left(&sizes, &settled), 17);
            settled.insert(("market_depth", "b".to_string()));
            settled.insert(("tick_quotes", "a".to_string()));
            assert_eq!(backlog_bytes_left(&sizes, &settled), 0);
            assert_eq!(backlog_bytes_left(&HashMap::new(), &settled), 0);
        }

        #[test]
        fn test_register_archive_snapshot_wait_gauge_names_the_series() {
            register_archive_snapshot_wait_gauge();
            assert_eq!(
                WAL_SNAPSHOT_WAIT_GAUGE,
                "tv_partition_archive_wal_snapshot_wait_secs"
            );
        }

        /// PR AA-G (finding 10): the drop counter the drain hold reads as
        /// progress, on a private ledger so the values are exact.
        #[test]
        fn test_archive_drops_total_and_last_archive_drop_unix_count_a_drop() {
            let ledger = ArchiveDropLedger::new();
            assert_eq!(ledger.total(), 0);
            assert_eq!(ledger.last_unix(), None, "None before the first drop");
            ledger.note(1_900_000_000);
            assert_eq!(ledger.total(), 1, "a drop raises the count by one");
            assert_eq!(ledger.last_unix(), Some(1_900_000_000));
            // The process accessors (`archive_drops_total`,
            // `last_archive_drop_unix`) only read `ARCHIVE_DROPS`; the equality
            // that stood here repeated their bodies (2026-11-11 review 2). The
            // accepted-only rule is pinned by the stub tests
            // `test_stub_full_flow_verifies_audits_then_drops` (one drop, one
            // count) and `test_regression_stub_refused_drop_is_not_counted_as_progress`.
            // What the process accessors CAN be checked for: once the process
            // ledger has counted a drop it always has a drop instant (read in
            // that order, so a racing drop cannot fail it).
            let total = archive_drops_total();
            let last = last_archive_drop_unix();
            if total > 0 {
                assert!(last.is_some(), "a counted drop always has an instant");
            }
        }

        // Regression: 2026-11-11 — PR AA-G review. `fetch_max` kept a drop
        // instant stamped during a forward clock step after the clock stepped
        // back, and swallowed every later drop until the clock passed it.
        #[test]
        fn test_regression_drop_ledger_keeps_the_latest_drop_not_the_largest_stamp() {
            let ledger = ArchiveDropLedger::new();
            ledger.note(1_900_000_600); // during a +10 min step
            ledger.note(1_900_000_060); // the clock is back
            assert_eq!(ledger.total(), 2);
            assert_eq!(
                ledger.last_unix(),
                Some(1_900_000_060),
                "the latest drop replaces a future stamp"
            );
        }

        /// The counter is raised only in the accepted-DROP arm, never on a failed
        /// drop, a verify or an upload (source scan of the production part).
        /// ⚠ CHANGED 2026-11-11 (review): the scan matched one exact spelling, so
        /// a second call written another way passed it; it now counts every
        /// write of the ledger and every call of `note`, however written, and
        /// places the one call inside `drop_copied_partition`'s accepted arm.
        #[test]
        fn test_archive_drops_total_is_raised_only_on_an_accepted_drop() {
            let src = include_str!("partition_archive.rs");
            let prod = src
                .split("\n#[cfg(test)]\nmod ")
                .next()
                .expect("production part");
            // The two atomics are written only inside `ArchiveDropLedger::note`
            // (whitespace removed, so formatting cannot hide a second write).
            let compact: String = prod.chars().filter(|c| !c.is_whitespace()).collect();
            assert_eq!(compact.matches("self.total.fetch_add(").count(), 1);
            assert_eq!(compact.matches("self.last_unix.store(").count(), 1);
            assert_eq!(compact.matches(".last_unix.fetch_").count(), 0);
            // Exactly one call of `.note(` on any ledger, however written.
            assert_eq!(
                compact.matches(".note(").count(),
                compact.matches("drop_ledger.note(").count(),
                "no other `.note(` call in this file"
            );
            let calls: Vec<usize> = prod
                .match_indices("drop_ledger.note(")
                .map(|(at, _)| at)
                .collect();
            assert_eq!(calls.len(), 1, "exactly one drop-ledger call site");
            assert_eq!(
                prod.matches("ARCHIVE_DROPS.note(").count(),
                0,
                "the process ledger is reached only through the archiver's field"
            );
            let site = calls[0];
            let fn_at = prod[..site].rfind("fn ").expect("inside a function");
            assert!(
                prod[fn_at..].starts_with("fn drop_copied_partition("),
                "the call sits in drop_copied_partition"
            );
            let ok_arm = prod[..site].rfind("Ok(()) => {").expect("inside an Ok arm");
            assert!(ok_arm > fn_at, "the Ok arm is drop_copied_partition's own");
            let between = &prod[ok_arm..site];
            assert!(
                between.contains("tv_partition_dropped_total") && !between.contains("Err("),
                "the call sits in the accepted-DROP arm"
            );
        }

        #[test]
        fn test_hot_window_hours_filters_eligible_tables_and_floor() {
            assert_eq!(hot_window_hours("ticks", 24), None);
            assert_eq!(hot_window_hours("market_depth", 0), None);
            assert_eq!(hot_window_hours("market_depth", 1), Some(MIN_HOT_HOURS));
            assert_eq!(hot_window_hours("market_depth", 12), Some(12));
        }

        #[test]
        fn test_partition_archive_audit_ilp_http_conf_formats_host_and_port() {
            let cfg = QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port: 19001,
                pg_port: 8812,
                ilp_port: 9009,
            };
            let conf = partition_archive_audit_ilp_http_conf(&cfg);
            assert!(conf.contains("http::addr=127.0.0.1:19001;"), "{conf}");
            assert!(conf.contains("protocol_version=1;"), "{conf}");
            assert!(conf.contains("retry_timeout=0;"), "{conf}");
            assert!(conf.contains("request_timeout=5000;"), "{conf}");
        }

        #[tokio::test]
        async fn test_archive_and_drop_old_partitions_skips_when_pass_lock_held() {
            let _held = ARCHIVE_PASS_LOCK.lock().await;
            let s3_conf = aws_sdk_s3::config::Builder::new()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .region(aws_sdk_s3::config::Region::new("ap-south-1"))
                .build();
            let s3 = aws_sdk_s3::Client::from_conf(s3_conf);
            let audit = PartitionArchiveAuditWriter::with_conf(
                "http::addr=127.0.0.1:1;protocol_version=1;retry_timeout=0;request_timeout=1000;",
            );
            let mut archiver = PartitionArchiver::from_parts(
                "http://127.0.0.1:1/exec".to_string(),
                "http://127.0.0.1:1/exp".to_string(),
                s3,
                "tv-test-cold".to_string(),
                std::env::temp_dir(),
                PartitionRetentionConfig::default(),
                audit,
            )
            .expect("build test archiver");
            let summary = archiver.archive_and_drop_old_partitions().await;
            assert_eq!(summary.tables_scanned, 0);
            assert_eq!(summary.partitions_considered, 0);
            assert_eq!(summary.verified, 0);
            assert_eq!(summary.dropped, 0);
            assert_eq!(summary.failed, 0);
        }
    }

    #[tokio::test]
    async fn test_wave45_partition_archive_rejects_http_200_error_envelope_and_symlink_temp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = s.read(&mut buf).await;
                    let body = r#"{"error":"query failed inside 200 envelope","position":0}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });

        let temp_dir = std::env::temp_dir().join(format!("tv-w45-pa-temp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("mkdir temp_dir");
        let regular_tmp = temp_dir.join("stale.csv.gz");
        std::fs::write(&regular_tmp, b"stale").expect("write stale");

        let s3_conf = aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("ap-south-1"))
            .build();
        let s3 = aws_sdk_s3::Client::from_conf(s3_conf);
        let audit = PartitionArchiveAuditWriter::with_conf(
            "http::addr=127.0.0.1:1;protocol_version=1;retry_timeout=0;request_timeout=1000;",
        );
        let archiver = PartitionArchiver::from_parts(
            format!("http://{addr}/exec"),
            format!("http://{addr}/exp"),
            s3,
            "tv-test-cold".to_string(),
            temp_dir.clone(),
            PartitionRetentionConfig::default(),
            audit,
        )
        .expect("build archiver");

        // 1. HTTP 200 JSON error envelope fails closed on partition_sizes_within and recount_rows.
        assert!(
            archiver
                .partition_sizes_within("ticks", None)
                .await
                .is_err(),
            "HTTP 200 error envelope must fail partition_sizes_within"
        );
        assert!(
            archiver
                .recount_rows(
                    "ticks",
                    "2026-04-01T09:00:00.000000Z",
                    "2026-04-01T10:00:00.000000Z"
                )
                .await
                .is_none(),
            "HTTP 200 error envelope must fail recount_rows"
        );
        // ensure_audit_table handles HTTP 200 error envelopes without panicking.
        archiver.ensure_audit_table().await;

        // 2. clean_temp_dir removes regular stale files but does NOT remove symlinks.
        #[cfg(unix)]
        {
            let victim =
                std::env::temp_dir().join(format!("tv-w45-pa-victim-{}", std::process::id()));
            std::fs::write(&victim, b"keep").expect("write victim");
            let link = temp_dir.join("sym.csv.gz");
            std::os::unix::fs::symlink(&victim, &link).expect("symlink");
            archiver.clean_temp_dir();
            assert!(
                !regular_tmp.exists(),
                "regular stale temp file must be removed"
            );
            assert!(
                link.symlink_metadata().is_ok(),
                "symlink must not be unlinked as regular file"
            );
            assert_eq!(std::fs::read(&victim).expect("victim intact"), b"keep");
            let _ = std::fs::remove_file(&victim);
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
