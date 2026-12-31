# Implementation Plan: 2026-10-20 seven-agent code audit fixes

## November 25 follow-up on the Stocks dashboard

Reuse a decoded, validated published Stocks universe in the Lambda for two seconds across filters. Bound the combined wait and fetch by the existing read timeout. Recheck the trading day, session and source timestamp on every hit. Keep historical reads on the box. Check concurrent readers, source expiry, an outage after cache expiry, and recovery. Use the existing captured timestamp, source and elapsed-time log for observations.

Select only the requested page after filtering the eligible universe. Compare replies against full sorting, including tied values, missing prices and empty pages. Bound both ends of the database time window before taking each stock's latest row. Parse fractional timestamps before deciding whether a row belongs to the window. Verify both stock endpoints using the same data.

Display index prices only for verified instruments with a recorded quote time. Present unavailable disk telemetry explicitly and show the configured disk warning thresholds. Preserve the existing authentication boundary, operator controls and paper trading settings. Revert each reader change independently through Git.

For daily receipts, check current QuestDB catalog and WAL state before using an existing table. Keep the journal until successful delivery and retain the schema repair path. Exercise missing tables, changed keys and delayed WAL application against the supported database. Audit the independent fuzz and workspace lockfiles separately.

## November 24 follow-up on evidence of persistence and performance

The app should record a count match only when QuestDB returns the positive
number of tick rows the full-session process accepted. A shortfall within
process-wide spill, failure or deferral counters is inconclusive. Keep both
counts and the existing reason in the daily audit, and allow the bounded
readback retries to see a delayed write. The API must also interpret historical
rows with the former verdict. No schema migration or per-tick work is needed.

Test equality, extra database rows, missing counts, partial sessions, bounded
shortfalls and catch-up during a retry. Exercise the dashboard with old and new
rows and unknown values. Check that missing benchmark results are visible and
cannot replace the comparison baseline. Exercise the existing benchmark gate
with absent, empty, good and regressing inputs. Reduce app-test binary debug
symbols on hosted CI after the disk exhaustion in #2289.

The normal release path can revert these code and workflow changes without a
database rewrite. Keep the recorded reason, counts, run identity and coverage
denominator available when reviewing results.

## Preserved #2152 continuation — 2026-10-31

The user authorized resuming the preserved speed/health dashboard on green
#2158, with honest strict-target UNKNOWN/failure states. Its scoped design,
edge cases, failure modes, tests, rollback and observability are maintained in
[`speed-2152-resume.md`](speed-2152-resume.md). This child plan belongs to this
active audit plan; no unrelated active plan is archived to make room for it.
The continuation preserves original #2152 history and proceeds only to a
reviewed, native-gated draft PR; it does not merge, deploy, publish environment
configuration, or repeat withheld probe/fuzz work. Runtime/coverage/session
limitations remain explicit. The child plan cross-references the mandatory
15-row and 7-row matrices and records scope-specific validation, not guarantees.

**Status:** IN_PROGRESS
**Date:** 2026-10-20
**Approved by:** Parthiban, 2026-10-20: "Dee fic everything dude I need zero defects zero errors dude"

Source: the seven parallel read-only audits of 2026-10-20 (Rust-only sweep, hot
path, storage and audit, hostile review of the last 8 commits, zero-tick-loss and
reconnect paths, build run, branch check). One PR per lettered group, serially
(pr-completion-protocol.md).

Crates touched across the plan: `tickvault-app` (crates/app), `tickvault-core` (crates/core), `tickvault-storage`
(crates/storage), `tickvault-common` (crates/common/tests guards), `tickvault-trading`
(crates/trading, risk only; indicator/ and strategy/ need their own §28 approval).

## 2026-10-31: resumed security and order telemetry integration

**Scope status:** IN_PROGRESS — local workspace checks passed; publication and merge pending.
**Authorization:** the user's renewed instruction to resume paused work, relayed
by the coordinator on 2026-10-31, explicitly names these three previously tested
patches. This records existing session authorization; it does not invent a new
exception, authorize a live recovery, or approve a deployment.

Base: `0fd844582cbdac209f54e4394459b799f2ba797a`. Isolated independent checkout:
`/tmp/tickvault-integrate-security`, branch `security/recovery-scanner-order-gauge`.
The original checkout, original branches and saved component patches stay intact.
This scope uses the existing active plan because the repository already has five
active plans; no unrelated plan is archived and no plan ceiling is increased.

### Design

MOV1: `compute_for_list` no longer returns early when closed. Closed → window `closed_session_window(now)` and an upper bound `ts <=` in the SQL; open → unchanged 15-minute live read. The wire validators accept `closed` with priced rows.

Integrate exactly the reviewed FORCE_DISK normalization, secret-scanner output
redaction and order-update active-gauge lifetime fixes. Normalize the workflow's
remote-template value to literal yes/no while preserving every existing market
and Muhurat gate. Report scanner category/path/line while omitting matched source;
retain every detection/filter/exit policy. Make a private Rust scope guard own the
connected order socket's existing gauge through login/read and every future drop.
Use the small borrowed session struct and generic in-memory transport boundary
already validated in the component proposal; add no new lint exemption.

Guarantee matrix: cross-reference the full 15-row and 7-row matrix in
`.claude/rules/project/per-wave-guarantee-matrix.md`. For this scope, security is
the three behavioral boundaries above; performance is constant work at connection
entry/drop, not a per-frame addition; schemas, financial arithmetic, persistence,
dependency pins, runtime ownership and alarm policy are unchanged. No universal
coverage, losslessness, strict latency or future production guarantee is claimed.

### Edge Cases

MOV1: before 09:15, weekend or holiday → empty `closed`; a stock with no trade that day is simply absent (counted as unpriced); a query failure after the close reads `unreachable` / `query_failed`, never `closed`.


Only exact lowercase yes opts into FORCE_DISK; empty, malformed and shell/sed
metacharacter inputs become no. A scanner detection still blocks even if its
matching line begins with a credential, contains colons or is short. Clean input
still succeeds. The order gauge must clear after login-write error, dropping a
pending login at the test deadline, task abort, unwind and sequential sessions. It stays one during
a live connected session. Release panic=abort cannot execute destructors; process
termination and overlapping independent sockets are outside the tested contract.

### Failure Modes

MOV1: the whole-session read is slower than the 15-minute live read; it gets its own 8 s timeout (measured ~4 s round trip incl. portal on 2026-11-03, 743 NSE_EQ stocks), under the helper's 12 s capture bound.


Patch drift must be resolved without copying an older workflow over the newer
Muhurat logic. The scanner must not weaken a regex, exclusion or blocking exit to
hide output. The gauge fix must not alter login, authentication, reconnect,
watchdog or message handling. Missing external build resources leave validation
pending; earlier component tests are evidence for those snapshots, not a pass on
this integration. Source preparation runs no recovery, service, broker or AWS call.

### Test Plan

MOV1: api unit tests for the window, the SQL upper bound, closed-with-rows, closed-empty and closed-failure; portal content pin re-pinned for the message text.


- [x] S1. Normalize the actual workflow substitution and retain a Rust behavioral guard.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. On origin/main (history is shallow, present at graft 1d430a1fb #2229 or earlier): .github/workflows/emergency-fs-recover.yml passes FORCE_DISK via env and substitutes __FORCE_DISK__ compared to exact "yes"; crates/common/tests/github_workflow_guard.rs::emergen
  - Files: .github/workflows/emergency-fs-recover.yml, crates/common/tests/github_workflow_guard.rs
  - Tests: emergency_fs_recover_normalises_force_disk_input
- [x] S2. Omit source snippets from scanner reports while preserving detection.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/common/tests/secret_scanner_redaction.rs::secret_scanner_blocks_credentials_without_printing_source and ::secret_scanner_still_accepts_clean_input (line 85) on origin/main (present at shallow graft 1d430a1fb #2229)
  - Files: .claude/hooks/secret-scanner.sh, crates/common/tests/secret_scanner_redaction.rs
  - Tests: secret_scanner_blocks_credentials_without_printing_source, secret_scanner_still_accepts_clean_input
- [x] S3. Own the active gauge for the complete connected order session.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/core/src/websocket/order_update_connection.rs:812 struct OrderUpdateActiveGuard(metrics::Gauge); all 5 test_regression_order_update_active_gauge_* tests in order_update_connection/tests.rs on origin/main (present at graft 1d430a1fb #2229)
  - Files: crates/core/src/websocket/order_update_connection.rs, crates/core/src/websocket/order_update_connection/tests.rs
  - Tests: test_regression_order_update_active_gauge_login_send_error, test_regression_order_update_active_gauge_login_timeout, test_regression_order_update_active_gauge_task_abort, test_regression_order_update_active_gauge_unwind, test_regression_order_update_active_gauge_sequential_sessions

Local validation on this exact base: eight focused positives; seven intended
original-behavior regression failures, followed by restored positives; 100 common
guards, 27 lifecycle guards and 118 order-connection tests; all-target workspace
Clippy with warnings denied; full workspace 15,441 passed, zero failed, 33 existing
ignores; 11 dedicated Loom tests. That full-workspace run precedes the final
test-module packaging below; production source is byte-identical. Commands used
Rust 1.95.0, offline/locked, one build job and one test thread.
The first workspace attempt could not bind sandbox loopback sockets. The permitted
rerun exposed the production-panic guard's classification of the external fixture
filename. The fixture moved to canonical `tests.rs`. The native banned-pattern
scanner then required the real test boundary to be visible inside that file, so
the fixture now also sits in an explicit `#[cfg(test)] mod tests`. Its body is
byte-identical after removing indentation and adjusting the parent-import depth;
all assertions and production logic are unchanged. No guard or allowlist changed.
After the final wrapper, all five lifecycle tests pass, original behavior fails
all five, and restored behavior passes all five again; 63 panic/Rust-only/shell/
source-size guard tests and workspace all-targets Clippy pass. The actual banned
scanner now passes too. Earlier failures remain recorded in external artifacts.

Independent source review found no blocker, including the canonical test-layout
follow-up. Normal commit/push gates precede publication;
record their actual results and any optional-tool skips in the PR. Keep logs
bounded and never print matched secret source. S1–S3 remain open as merge-completion
items; their local implementation and tests are complete. The draft targets `main`
for required CI, explicitly depends on unmerged #2158, and gives reviewers the
focused `0fd844582..HEAD` range. Do not bypass hooks, merge, auto-merge or deploy.

### Rollback

MOV1: revert the PR; the page goes back to a blank table after the close. No data, schema or AWS change.


Each component can be reverted through ordinary reviewed Git changes if needed;
reverting any one reintroduces its documented bug, so assess that consequence.
There is no infrastructure, deployment, credential rotation or live rollback in
this task. The original saved component patches remain available outside Git.

### Observability

MOV1: no new metric; the page meta line shows the newest stored tick time and its age.


No new metric or alarm is added. `tv_order_update_ws_active` now returns to zero
when its connected future exits or is dropped. Scanner findings retain their
category, path, line and blocking status without source content. Workflow recovery
behavior is only reviewed/tested on inert templates; no real recovery is run.

## Plan Items

### PR A — depth rows the WAL refused never wait past 500 ms, plus backup-dedup allocation proof (app)

- [x] A1. Hand off unbacked depth rows from the frame arm when they have waited
  `FLUSH_INTERVAL`, so a saturated ring (biased select, timer arm not polled)
  cannot hold them in RAM for seconds. O(1) per frame.
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/unbacked_depth.rs
  - Tests: test_unbacked_clock_never_due_without_unbacked_rows,
    test_unbacked_clock_due_once_the_limit_has_passed,
    test_unbacked_clock_restarts_after_it_fires,
    test_unbacked_clock_resets_when_the_rows_leave,
    test_unbacked_clock_due_reads_the_wall_only_while_unbacked,
    proptest_unbacked_clock_fires_at_most_once_per_limit_and_never_late,
    the_late_depth_paths_use_the_late_trigger_and_the_live_drain_does_not
- [x] A2. DHAT test that installs a backup set and runs two-socket duplicate
  traffic through every dedup arm under the production recorder.
  - Files: crates/app/tests/dhat_main_feed_backup_dedup.rs
  - Tests: dhat_backup_dedup_admits_and_drops_without_allocating

### PR B — frame ring allocation under backlog (app, hot path)

- [x] B1. (merged #2110) Replace the frame ring's growable block list with a pre-allocated
  bounded queue plus a wake, so a backlog never allocates on the socket reader.
  Design reviewed by hot-path, security and hostile agents before code.
  - Files: crates/core/src/websocket/frame_ring.rs (new), crates/core/src/websocket/mod.rs,
    crates/core/Cargo.toml, crates/core/src/websocket/pool_supervisor.rs,
    crates/app/src/dhan_feed_stack.rs
  - Design (agent-reviewed 2026-10-20): `crossbeam_channel::bounded` storage
    (already a pinned workspace dep; all slots allocated at boot) plus a
    `tokio::sync::Notify` wake; strong-sender count for the close, so the
    drain still ends when every socket is gone; `recv` wrapped in
    `tokio::task::coop::cooperative` so a backlog still yields like tokio's
    channel; register (`Notified::enable`) before checking the queue, so no
    wake is lost.
  - Tests: test_frame_ring_delivers_in_order_then_none_after_the_last_sender,
    test_frame_ring_try_send_refuses_past_capacity_and_hands_the_item_back,
    test_frame_ring_try_send_after_the_receiver_is_dropped_is_closed,
    test_frame_ring_zero_capacity_is_raised_to_one,
    test_frame_ring_downgrade_gives_a_weak_sender_that_does_not_keep_the_ring_open,
    test_frame_ring_upgrade_succeeds_while_a_strong_sender_lives,
    test_frame_ring_try_recv_len_and_is_empty_track_the_queue,
    test_frame_ring_a_cloned_sender_keeps_the_ring_open,
    test_frame_ring_cross_thread_wake_never_loses_an_item,
    test_frame_ring_recv_dropped_inside_select_loses_nothing,
    test_frame_ring_a_full_backlog_yields_to_other_tasks,
    dhat_wal_ring_sink_accept_allocates_nothing_in_steady_state_backlog_or_shed

### PR C0 — WAL apply-lag latch releases on a staircase drain (storage) — live disk risk

Found by the 2026-10-20 live AWS check (read-only): on 14, 15 and 16 Oct the
after-close depth pass wrote 0 rows and cleared 0 buckets (stop: Deadline)
while pinned WAL depth segments grew 74.6 → 118.1 GB against an 80.5 GB
ceiling. The pass pauses on the apply-lag latch; `market_depth` drained its
backlog 12 txn at a time with flat polls between, and the latch reset its
fall count on every flat poll, so it never released from late morning to
17:15. Operator chose "Pass ignores steady lag (Recommended)" on 2026-10-20.

- [x] C0. A flat poll neither counts as a fall nor resets the fall count; only a
  rise does. Jitter still never releases; a table stuck flat still latches.
  - Files: crates/storage/src/wal_suspension_watcher.rs
  - Tests: a_staircase_drain_with_flat_polls_releases_the_latch,
    a_re_arm_after_a_release_needs_two_fresh_falls,
    falls_before_the_latch_fires_do_not_count_toward_its_release,
    two_falls_an_hour_apart_do_not_release_the_latch,
    a_slow_staircase_stays_latched_instead_of_sawtoothing,
    a_rise_between_two_falls_keeps_the_latch_even_with_flat_polls,
    one_falling_poll_does_not_release_the_latch_but_two_do,
    a_lag_pinned_perfectly_flat_above_the_floor_still_latches,
    an_uneven_staircase_re_arms_but_pages_at_most_once_an_hour,
    a_new_episode_after_the_floor_pages_at_once,
    test_untrusted_count_holds_a_staircase_release_for_the_watermark
  - Proof: the two staircase tests FAIL on the old rule; the four hostile-review
    tests FAIL on the first version of this change (a fall count left stale
    after a fire or release, and no expiry for an old fall); all pass now.
    A second review found re-arm pages every 8-11 polls on uneven steps and the
    watermark trusting a staircase release: pages now wait an hour inside one
    episode, and the watermark keeps the old two-falls-in-a-row rule.

### PR W — bounded WAL unapplied ranges (stops the shed-overflow WAL growth on sessions that end with clean probes) (storage, app)

Found by the 2026-10-20 live check: the catch-up backlog guard marked a
3,176-bucket span into the 128-slot unapplied table, which overflowed; the
overflow was persisted as one bit with no height and reloaded at `u64::MAX`,
so every later segment read as unapplied and the prune could delete nothing.
Converged design (three judges).

- [x] W1. Bounded unapplied ranges: at most 32 disjoint ranges (merge the two
  closest when full, coverage only grows) in a CRC-checked sidecar beside
  `applied.tvaw`; `applied.tvaw` stays version 1, keeps its overflow bit set
  while any range exists and names the sidecar generation in its pad bytes; an
  overflow carries a height in RAM. Boot fold once per process before the WAL
  threads spawn: inherited overflow to `[oldest waiting, own_floor]`, earlier
  buckets to exact ranges, boot tail `[boot_applied_floor + 1, own_floor]`.
  The backlog guard writes one range; ranges trim below the oldest waiting
  segment after the boot refold and each catch-up round; the drained reset
  clears them. The catch-up summary names an early stop (`frame_cap`,
  `memory`, `disk`, `deferred`, `ack_timeout`, `replay_failed`), never
  `drained`. NOT changed: the prune gate, deferred-depth pins, the per-frame
  shed and drain paths, catch-up caps and pacing, alarms, EMF names and
  filters. **This stops new growth; it does not shrink the backlog already on
  disk**, which stays protected until a catch-up drain reads it.
  **⚠ CHANGED 2026-10-20 (review):** the overflow bit is no longer kept set
  while any range exists (an older binary seeds it at `u64::MAX` for ever, so
  a rollback would have stopped every prune on a clean box): each range is
  also written into the version-1 bucket table (less the boot's frameless
  gap) when it fits, and the bit is set only for an in-RAM overflow, a
  migrated overflow, or a range that does not fit. The migrated range and the
  guard start a reorder slack below the oldest waiting segment; a folder that
  cannot be listed fails closed (fold from 1, guard from the boot floor, trim
  refuses); the trim clips ranges to the waiting segments' spans instead of
  only cutting below the oldest; the suspension probe and the settle recovery
  write ranges, not buckets, and the fold uses the overflow's low end when
  known.
  **⚠ CHANGED 2026-10-20 (review round 3):** the fold wrapper rounds
  `own_floor` up to a frame base and ratchets the frame counter to it, so
  no frame of this process lands in the span treated as frameless, and the
  drained reset uses the safer boundary below `own_floor`; the boot floor
  is `min(hwm_ticks, hwm_depth)` less the slack whatever the depth flag
  says; a full range set merges across the lowest gap with nothing waiting
  (else the lowest pair), the fold gets the waiting spans, and the guard
  is clamped to the boot frame high; the migrated overflow carries its span
  (sidecar version 2, version 1 still read) and clears once no range
  meets it; the trim cuts below the lowest readable span when the only
  unreadable segments sit in `settling/unreadable/`, and counts every
  refusal (local metric only); the boot tail starts no lower than the
  oldest waiting segment; the overflow low end is removed; the probe's
  range writes and an immediate persist run off the runtime worker; the
  tail probe caps a record read at 4 MiB. A backlog that never drains still
  keeps one segment per boot until it drains (stated, pinned by a
  property test over 40 to 55 boots); a full disk and a crash between the
  two file writes still fail toward replaying more (stated, not fixed).
  **⚠ CHANGED 2026-10-20 (review round 3, second pass):** the range written
  when a suspension episode ends, and the in-session overflow bound, carry
  one reorder slack on their tops, so they reach the first record of any
  segment a reordered frame of theirs can sit in (a lower margin in the
  segment check was tried and rejected: the lifetime property tests showed
  it pins the segment above every range end); the replay skip and the prune
  share one rule, `AppliedSnapshot::segment_is_applied`; the in-session
  overflow bound resets the overflow bounds after each bound (compare-and-
  swap, flag cleared first, at most four passes), so a later overflow of the
  session is bounded on its own instead of from the first one's low end; the
  overflow arms lower the low end before raising the height; the tail probe
  returns an I/O error as an error, so a segment it cannot read is never
  taken for empty. **Scope of the growth claim:** the WAL stops growing only
  on sessions that end with clean QuestDB probes. While apply lag keeps a
  table latched as untrusted, every ack parks, the episode ranges and the
  next boot's tail cover the whole unconfirmed stretch, the catch-up drain
  stops on growing lag and the settle step cannot archive, so such a
  session still adds its WAL to the pinned set (Assumed common on the live
  box: apply lag measured 11,503 to 27,089 on 2026-09-08). **⚠ CORRECTED
  2026-10-21 (round 6):** "adds its WAL to the pinned set" understates it.
  ONE suspicion episode between the catch-up drain's first acked batch and
  its promotion to `archive/` (the drain's own apply-lag pause starts one:
  reported tables are a subset of untrusted ones; a failed probe does too)
  holds the whole process's settled output for the next boot to read again,
  so that boot's drain progress is undone and the migrated backlog does not
  shrink at all; pinned bytes stay flat. See (E) in the round-6 section and
  plan item W3. Verify after
  deploy over several sessions: the suspicion episodes per session
  (`AppliedWatermark::suspect_episode_count`, not published as a metric;
  `tv_questdb_wal_apply_lag_max` is the published proxy; **⚠ CORRECTED
  2026-10-20 (round 5): superseded by round 4 (C) below, which publishes
  `tv_wal_suspect_episodes_total` and `tv_wal_suspect_seconds_total`**) and
  `tv_wal_unapplied_pinned_bytes` / `tv_wal_unapplied_pinned_segments`;
  pinned bytes rising every day means the live box still grows. The
  structural fix (confirm parked live acks once a full durability lag and
  two clean probes follow them, as `settling/` already does for replays) is
  NOT in this PR and needs its own plan item (see "Follow-up" below).
  **⚠ CHANGED 2026-10-20 (PR W review round 4).** (A) Per-frame shed
  BUCKET marks (`note_unapplied`, bucket = `seq >> 38`) carry no reorder
  slack, so a frame shed just below a `2^38` boundary inside a segment whose
  first record is just above it made that segment read applied (skipped by
  replay, prunable). `segment_is_applied` now reads the bucket table and the
  in-RAM overflow height from `reorder_reach_lo(first)` (one slack lower,
  never below 1); the range lookup stays at `[first, hi]`, so checks G and
  M3 are unchanged except that G no longer expects a segment starting
  within one slack above the boot's shared bucket to read applied (the
  stated cost). The boot fold gives each folded bucket one slack on its
  top; the deferred-depth prune lookup and `segments_for_bucket` (the
  after-close pass) reach one slack below a segment's first record. The
  lifetime property test starts one new segment in ten just above a bucket
  boundary with a record half a slack below its first; seed
  `16702864118144502203` (pinned as a plain test) fails Z on the old rule.
  Rollback limit: an older binary still reads bucket marks from the first
  record (check O exempts exactly that shape; **⚠ CORRECTED round 5:** the
  filter exempted every frame outside the segment's buckets, whatever
  protected it; now only a shed frame, on either side). (B) Honest limit: WAL growth
  can also continue through the deferred-depth table, whose overflow is
  still sticky and height-blind (W2 below). (C) The suspect state is now
  published, local `/metrics` only, registered at 0 at boot:
  `tv_wal_suspect_episodes_total` and `tv_wal_suspect_seconds_total` (whole
  seconds, remainder carried; O(1) once per watcher poll, never per frame).
  **Post-deploy verify list (replaces the one above):**
  `tv_wal_unapplied_pinned_bytes` and `tv_wal_unapplied_pinned_segments`,
  read together with `tv_wal_suspect_seconds_total` and
  `tv_wal_suspect_episodes_total` per session;
  `tv_wal_deferred_depth_kept_segments`; and the deferred table's overflow
  flag (`overflowed` on the after-close pass's start log line, or the
  overflow flag of `deferred_depth.tvdd`). The claim "growth stopped" is
  made ONLY after pinned bytes stay flat across several sessions measured
  together with the suspect time of each; pinned bytes that rise on
  sessions with suspect time and stay flat on sessions without it mean the
  follow-up below is what remains.
  **⚠ CHANGED 2026-10-20 (PR W review round 5).** (A) The upper side of a
  segment: a segment's last record can sit up to one slack ABOVE the next
  segment's first record, so a bucket mark on it sat above the segment's
  range and the segment read applied (replay skip, prune; for shed depth the
  after-close pass never re-read it). `segment_is_applied` reads the bucket
  table up to `reorder_reach_hi(hi)`; the boot-folded buckets and the
  in-session overflow bound get one slack on their bottom too; the
  deferred-depth prune uses `segment_is_deferred` and `segments_for_bucket`
  reaches one slack above a range end. Cost: a segment ending within one
  second below a marked bucket's start is held. The property generator
  rotates one segment in ten across a boundary the other way when `mirror`
  is on; four seeds that fail Z under the old rules are pinned. (B) The
  never-draining bound, corrected: each session keeps its tail, PLUS every
  segment overlapping one of its per-frame unapplied bucket marks (ring
  shed, append failure, rescue failure), PLUS, for a session with ANY
  suspicion episode (closed or open at the stop), the episode's stretch;
  "everything else prunes" holds only for a session with no shed bucket and
  no suspicion episode. The tail starts at the depth watermark, which stops
  at the 15:40 IST depth window, so it covers every segment from the last
  in-window depth ack to the stop (count per day to be read after deploy).
  The stuck property test now sheds and closes episodes and checks that
  bound. (C) `tv_wal_unapplied_trim_refused_total{reason}` is registered
  at 0 at boot; the pinned gauges deliberately are not (0 would read
  "nothing pinned" before any trim ran).
  **Post-deploy verify list (round 5, adds to the round-4 list):** beside
  pinned bytes and suspect seconds, read the ring-shed counters
  (`tv_dhan_ws_ring_full_total{endpoint}`, of which
  `tv_dhan_ws_ring_bytes_full_total` is the byte-budget subset) and the
  append-failure counters (`tv_ticks_dropped_total{feed}`,
  `tv_depth_rows_dropped_total`) per session, so a rise in pinned bytes on a day with no suspect
  time can be put down to shed buckets; an ABSENT
  `tv_wal_unapplied_pinned_*` gauge means the trim did not run or was
  refused, read `tv_wal_unapplied_trim_refused_total{reason}` with it.
  **Limit (round 5), recorded:** during round 4, `git checkout --` on
  `crates/storage/tests/wal_unapplied_ranges_properties.proptest-regressions`
  discarded two unstaged seed lines that cannot be recovered. They are
  PROBABLY the two seeds `test_regression_round4_bucket_boundary_reorder_seeds`
  pins (Assumed; not confirmed). To regain coverage a one-off sweep of 1,024
  lifetime cases (start state, stuck and mirror drawn per seed) and 1,024
  stuck-backlog cases (40 to 55 boots) was run on the round-5 code before
  merge: 0 failures in 2,048 cases. The four seeds still in the
  regressions file are now also pinned as plain tests
  (`test_regression_saved_proptest_seeds_replay_as_plain_cases`). Pinned
  `run_case` tests, not the regressions file, are the durable form.
  **⚠ CHANGED 2026-10-20 (PR W review round 4, pass 2).** (A) The pinned
  gauges are published after the boot fold and after the backlog guard
  too, whether or not a replayed batch is acknowledged; "nothing waiting"
  publishes 0. Before, only a trim set them and a trim runs only after an
  acknowledged batch, so a box under the replay disk floor never set them
  and read the same as a clean box. **Honest limit (disk floor):** the
  migrated backlog drains only while the WAL volume stays above the replay
  disk floor (`wal_replay_disk_floor_bytes`, 40 GiB on the 600 GB box,
  unchanged), and the drain itself uses QuestDB disk (25–75 GB per
  session's backlog, measured 2026-09-03). Below the floor every pass is
  refused, nothing is trimmed, and the backlog plus every later session's
  leftovers stay pinned until space is freed. (B) Both suspension ranges
  start two reorder slacks below their watermark: a frame acked after the
  last clean probe can be the last record of a segment whose successor's
  first record sits up to one more slack below it, and that segment's
  judged range ended under a one-slack range (replay skip, prunable).
  Ranges derived from an ack watermark need two slacks on the bottom.
  (C) The trim's spans are built in write order (segment names), each
  starting at the highest first written so far less the slack; in
  first-sequence order a long segment written after a tiny one, with its
  first record just below the tiny one's, lost its middle from every span
  and a frame shed there was skipped uncounted. (D) The orphaned comment
  block in `ws_frame_spill.rs`'s tests is deleted (16 lines under the pin).
  The lifetime generator gains `extra` (rotation across `H − slack` at a
  suspicion, inverted segment pairs); seeds that fail Z under each old rule
  are pinned (`test_regression_round4_pass2_extra_generator_seeds`).
  **Post-deploy verify list (pass 2, corrects the round-5 line above):**
  read `tv_wal_unapplied_pinned_bytes` and `tv_wal_unapplied_pinned_segments`
  after each boot (they are now set every boot); allow a tolerance of one
  segment per session when judging "flat across sessions" (the gauge
  measures with the trim's spans, the prune with `[first, next first − 1]`,
  so the boundary segment can be counted on one side and not the other).
  Read with them `tv_wal_replay_disk_floor_stops_total` and the catch-up
  summary line's `stop_reason` (`disk`, `frame_cap`, `ack_timeout`,
  `apply_lag`): a rising pinned set with disk-floor stops is the deadlock
  above, not new growth. An ABSENT gauge now means only that no scan could
  read the waiting set (a folder that cannot be listed, or an unboundable
  unreadable first record outside `settling/unreadable/`); read
  `tv_wal_unapplied_trim_refused_total{reason}` for which. After a drained
  reset the gauges keep the value published before it until the next boot
  (reads high, never low).
  **⚠ CHANGED 2026-10-21 (PR W review round 6).** (A) The whole-segment
  rule (`AppliedSnapshot::segment_is_applied`) needs the segment's end
  plus one slack strictly below `skip_below` for both sinks, and the boot
  tail and the backlog guard start at `AppliedWatermark::boot_range_floor`
  (`boot_applied_floor` less one more slack, at a frame base): an unacked
  frame just above `skip_below`, the last record of a segment whose
  successor starts up to a slack below it, made that segment read applied
  with no suspicion at all (replay skip, prunable). The lifetime test gains
  `straddle` (the plain-watermark straddle, then an in-session prune and a
  crash or a clean stop); three seeds fail Z with either old rule and are
  pinned; G and M3 allow two slacks. (B) `ack_gate` (a `Mutex<()>`) around
  the suspect-flag check and the update in both ack functions and around
  the flip and reads at both probe transitions. (C) The write-order check
  compares each first with the running maximum
  (`firsts_within_slack_of_running_max`), in `order_by_name` and
  `bound_unreadable`. (D) The boot fold's summary and a failed fold
  persist's warning are written by `log_boot_fold_summary`, called from
  `main.rs` right after the subscriber's `init`. (E) Honest limit: the
  migrated backlog (and every per-session leftover behind it) shrinks only
  on a boot whose catch-up batches are promoted to `archive/`; one episode
  before the promotion holds the process's whole settled output, so a boot
  that pauses even once makes zero net progress. (F) `waiting_spans` is
  documented as the test seam it is. (G) The pinned gauges' staleness
  limit is corrected: within a session they can read low or high, and a
  present gauge can be stale.
  **Post-deploy verify list (round 6, adds to the lists above):** per boot,
  read `tv_wal_replay_confirmed_segments_total` (must be above 0 for the
  backlog to shrink), `tv_wal_replay_settle_held_segments_total` and
  `tv_wal_replay_settle_recovered_segments_total`, with the catch-up
  summary's `stop_reason=apply_lag` and `tv_wal_catchup_lag_pause_total`.
  FLAT pinned bytes with held above 0 and confirmed at 0 means the backlog
  is NOT draining, not that growth stopped. Read the pinned gauges right
  after a boot, with `tv_wal_unapplied_trim_refused_total`. The boot log
  now carries the fold's summary line ("WAL unapplied record folded at
  boot") and, on a failing disk, `source=unapplied_ranges_persist_failed_at_boot`.
  - Files: crates/storage/src/wal_unapplied_ranges.rs,
    crates/storage/src/wal_applied_watermark.rs,
    crates/storage/src/ws_frame_spill.rs, crates/storage/src/wal_replay_settle.rs,
    crates/storage/src/lib.rs, crates/storage/tests/error_level_meta_guard.rs,
    crates/storage/tests/wal_unapplied_ranges_properties.rs,
    crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/catchup_stop.rs,
    crates/storage/src/wal_deferred_depth.rs (doc only in round 4;
    `segment_is_deferred` in round 5),
    crates/storage/src/ws_frame_spill/tests/frame_base_tests.rs,
    crates/app/src/main.rs (counter registration, rounds 4 and 5; the
    boot fold log call, round 6),
    CLAUDE.md
  - Tests: overflow_taints_only_ranges_starting_at_or_below_its_height,
    test_regression_reloaded_overflow_clears_after_a_drain_past_its_height,
    test_v1_overflow_bit_migrates_to_range_bounded_by_own_floor,
    test_migrated_range_covers_replaying_segments,
    test_rollback_older_binary_decode_keeps_overflow_bit_while_migrated_ranges_exist,
    test_rollback_old_decoder_on_a_clean_box_sees_buckets_not_overflow,
    test_range_buckets_without_a_trusted_sidecar_fold_back_into_their_spans,
    test_migrated_range_keeps_a_record_below_its_segment_s_first_sequence,
    test_fold_migrates_a_known_overflow_up_to_its_height,
    test_waiting_segments_fail_closed_when_a_folder_cannot_be_listed,
    test_waiting_spans_clip_a_gap_to_the_segment_s_last_record,
    test_trim_to_waiting_clips_a_range_over_a_stretch_with_no_waiting_segment,
    test_unapplied_ranges_clip_to_splits_keeps_and_drops,
    test_clip_unapplied_ranges_to_clears_migrated_when_empty,
    test_suspicion_across_an_overnight_gap_is_a_range_not_an_overflow,
    test_regression_da13c_boot_rereads_segments_left_settling_by_a_crash,
    test_sidecar_to_bytes_from_bytes_round_trip,
    test_sidecar_bad_crc_magic_short_or_malformed_is_refused,
    test_corrupt_or_missing_sidecar_falls_back_to_buckets_or_an_unbounded_overflow,
    test_regression_next_day_shed_no_longer_overflows_after_boot_fold,
    test_unapplied_ranges_full_merges_lowest_pair_and_never_shrinks_coverage,
    test_trim_below_drops_and_cuts,
    test_boot_applied_floor_frozen_at_bind_and_ignores_later_acks,
    test_boot_tail_registered_before_writer_spawn,
    test_regression_multi_day_backlog_never_overflows_the_bucket_table,
    test_guard_never_calls_note_unapplied_range,
    test_regression_leftover_backlog_is_replayed_after_live_acks_pass_it,
    test_guard_pending_backlog_ignores_segments_at_or_above_the_ceiling,
    test_per_record_skip_honours_ranges_after_live_acks_pass_them,
    test_prune_never_deletes_a_segment_under_a_range_or_an_unbounded_overflow,
    test_regression_20_oct_shape,
    test_catchup_stop_reason_frame_cap_is_not_drained,
    proptest_wal_lifetimes_never_skip_or_prune_an_unapplied_frame,
    test_add_range_avoiding_merges_across_a_gap_no_span_intersects,
    test_fold_at_boot_with_spans_merges_across_a_free_gap,
    test_fold_wrapper_ratchets_the_frame_counter_past_own_floor,
    test_ratchet_frame_seq_to_makes_every_later_mint_greater,
    test_round_up_to_frame_base_rounds_up_and_saturates,
    test_drained_reset_keeps_a_suspension_range_above_the_ceiling,
    test_regression_depth_untracked_file_keeps_depth_frames_between_the_watermarks,
    test_guard_pending_backlog_is_clamped_to_the_boot_frame_high,
    test_boot_tail_starts_at_the_oldest_waiting_segment_without_a_file,
    test_migrated_flag_clears_once_no_range_intersects_the_migrated_span,
    test_sidecar_from_bytes_reads_a_version_1_file,
    test_trim_to_waiting_cuts_below_a_segment_set_apart_as_unreadable,
    test_note_questdb_probe_writes_ranges_off_the_runtime_worker,
    test_record_at_capped_refuses_a_length_past_the_cap,
    proptest_stuck_backlog_keeps_later_sessions_prunable,
    test_regression_episode_end_range_keeps_a_segment_holding_a_reordered_frame,
    test_segment_is_applied_is_the_range_check_on_both_sinks,
    test_bound_known_overflow_locked_bounds_a_known_height_only,
    test_regression_a_second_overflow_after_a_persist_is_bounded_on_its_own,
    proptest_repeated_in_session_overflows_are_bounded_one_by_one,
    test_regression_a_segment_that_cannot_be_read_is_never_taken_for_empty,
    test_overflow_arms_lower_the_low_end_before_raising_the_height,
    test_regression_bucket_mark_holds_a_segment_starting_just_above_the_boundary,
    test_regression_overflow_height_holds_a_segment_starting_just_above_it,
    test_regression_prune_keeps_a_segment_holding_a_frame_shed_below_the_boundary,
    test_regression_deferred_mark_reaches_a_segment_starting_above_the_boundary,
    test_regression_round4_bucket_boundary_reorder_seeds,
    test_reorder_reach_lo_is_one_slack_lower_and_keeps_zero,
    test_note_questdb_probe_counts_suspect_episodes_and_seconds,
    test_regression_bucket_mark_holds_a_segment_ending_just_below_the_boundary,
    test_regression_overflow_bound_holds_a_segment_ending_just_below_its_low,
    test_reorder_reach_hi_is_one_slack_higher_and_saturates,
    test_segment_is_deferred_reaches_one_slack_each_side,
    test_regression_prune_keeps_a_segment_whose_last_record_is_shed_above_the_boundary,
    test_regression_deferred_mark_reaches_a_segment_ending_below_the_boundary,
    test_segments_for_bucket_places_an_unreadable_segment_with_the_reach,
    test_regression_round5_mirror_boundary_rotation_seeds,
    test_regression_saved_proptest_seeds_replay_as_plain_cases,
    test_fold_at_boot_and_guard_pending_backlog_publish_pinned_without_an_acked_batch,
    test_regression_trim_keeps_a_range_over_a_long_segment_written_after_a_tiny_one,
    test_order_by_name_sorts_by_write_order_and_refuses_an_unknown_order,
    test_regression_suspension_range_holds_a_segment_whose_last_record_was_acked_late,
    test_suspension_range_lo_is_two_slacks_lower_at_a_frame_base,
    test_regression_round4_pass2_extra_generator_seeds,
    test_regression_plain_watermark_straddle_keeps_a_segment_whose_last_record_was_never_acked,
    test_regression_round6_plain_watermark_straddle_seeds,
    test_ack_gate_serialises_the_flag_check_with_the_update,
    test_acks_racing_probe_transitions_are_always_in_an_episode_range,
    test_order_by_name_refuses_falls_that_add_up_past_the_slack,
    test_regression_waiting_spans_cover_every_first_after_falls_that_add_up,
    test_log_boot_fold_summary_writes_the_recorded_fold_once_after_logging_starts,
    test_module_header_names_the_drain_progress_counters

- [x] W2. (done: `wal_deferred_depth.rs` `kinds_in_range` + `deferred_depth_pass.rs`, branch claude/assurance-fix-w2) The deferred-depth table honours its overflow height (found by the
  PR W review round 4; NOT in PR W). `wal_deferred_depth` has the
  sticky-overflow shape PR W removed from the unapplied table:
  `DeferredDepthSnapshot::kinds_in_range` returns `SHED_DEPTH_ALL` for EVERY
  range while `overflowed`, ignoring `overflow_high_seq`, so one collision
  pins every later segment until an after-close pass completes a sweep at
  or below the height. A trading-hours shed collides with a mark about 13
  days old (2 × 2048 × 2^38 ns = 13 d 0 h 45 min; one step of 6 d 12 h
  22 min moves the time of day outside the session). Fix: a range whose low
  end is above `overflow_high_seq` is not tainted by the overflow (an
  unknown height, `0` or `u64::MAX`, still taints everything); a known
  height is persisted in the file header that already carries it, and the
  after-close pass sweeps only up to it. Keeps more, never less: every
  range at or below the height still reads `SHED_DEPTH_ALL`.
  - Files: crates/storage/src/wal_deferred_depth.rs,
    crates/app/src/dhan_feed_stack/deferred_depth_pass.rs (if the sweep
    bound moves), CLAUDE.md (the `DeferredDepth` row)
  - Tests (to write): test_overflow_taints_only_ranges_at_or_below_its_height,
    test_unknown_overflow_height_still_taints_every_range,
    test_reloaded_overflow_height_round_trips_through_the_file,
    test_prune_deletes_an_applied_uploaded_segment_above_the_overflow_height,
    a property test that a collision never lets a prune drop a marked frame

- [x] W3. (done: `wal_replay_settle.rs` `SettleBatch`, branch claude/assurance-fix-w3) The replay settle step promotes batch by batch (found by the PR
  W review round 6; NOT in PR W). `SettleState` keeps ONE mark for every
  settled segment of the process, and `promote` holds the whole set (and,
  once `held`, every later batch) when any suspicion episode began after
  the mark. The catch-up drain's own apply-lag pause starts such an episode
  (reported tables are a subset of untrusted ones), so a boot whose drain
  pauses once makes zero net progress on the migrated backlog: the next
  boot recovers those segments, reads them first, causes lag, and holds
  again. Fix: a mark per settled batch (its own ack instant, clean-probe
  count and episode count), promote each batch whose own durability lag
  and two clean probes passed before an episode began, and hold only the
  batches whose ack came before an episode's start; `held` no longer
  sticks for the rest of the process. Keeps more, never less: a batch acked
  inside or before an episode is still held for the next boot.
  - Files: crates/storage/src/wal_replay_settle.rs, crates/storage/src/ws_frame_spill.rs
    (callers, if the API changes), CLAUDE.md (the settle row)
  - Tests (to write): test_a_batch_promoted_before_an_episode_stays_archived,
    test_an_episode_holds_only_batches_acked_before_its_start,
    test_held_no_longer_sticks_for_the_rest_of_the_process,
    a property test over interleaved batches, probes and episodes that no
    batch acked before an episode's start reaches `archive/`
### PR H — no data-silence redial on a weekend or NSE holiday (core, app) — live finding

Found by the 2026-10-20 live AWS check (read-only): on the Dussehra holiday the
frame-silence watchdog redialled every socket 569 times between 09:15 and 15:30
IST, because its gate checked the time of day only.

- [x] H1. The silence gate reads the trading calendar (`tickvault-core`
  `silence_calendar`); a weekend or NSE holiday keeps the data-silence redials
  and the 805 probe window shut, unless at least 3 sockets delivered data in
  the last 10 s (hostile review HIGH: a wrong calendar on an open market).
  - Files: crates/core/src/websocket/silence_calendar.rs, crates/core/src/websocket/mod.rs,
    crates/core/src/websocket/pool_supervisor.rs, crates/app/src/dhan_feed_stack.rs
  - Tests: test_holiday_suppresses_the_silence_redial_but_not_the_ping_watchdog,
    test_holiday_leaves_close_code_handling_unchanged,
    test_market_is_streaming_needs_three_fresh_sockets,
    test_override_on_evidence_opens_a_holiday_only_when_streaming,
    test_session_secs_of_day_now_overrules_a_holiday_while_streaming

### PR I — depth-200 10-minute minimum hold (app) — live finding

Found by the 2026-10-20 live log read (read-only, 14, 15, 16 and 19 Oct):
depth-200 swapped about 1,200 times a day, about 2 frames per swap. Owner
tapped "Hold 10 min (Recommended)" on 2026-10-20; rule recorded in
`websocket-connection-scope-lock.md` "2026-10-20 — DEPTH-200 HOLDS A SWAPPED-IN
CONTRACT FOR AT LEAST 10 MINUTES".

- [x] I1. A contract the steering loop swaps onto a depth-200 socket is not
  swapped off for 600 s (`DEPTH200_MIN_HOLD_SECS`, a constant: the rule REJECTs
  any other value). `Depth200HoldBook` keeps each socket's swap-in instant
  (monotonic, stamped after `apply_decision` returns; compared against a
  reading taken after the probe block) and the one before it, so a refused,
  reverted swap gets its original time back. `locked_mask` gives the planner
  the locked socket's underlying, so a same-underlying candidate is never put
  on a second socket (the 2026-09-24 "top 5 distinct underlyings" rule).
  Candidates the hold keeps waiting are `held_back` (logged), never
  `unplaced` / `socket_empty`. An empty socket, a dial-placed contract and a
  contract gone from the eligible set (not a stock option in today's
  contract-to-underlying map) are never held. Caps, `ROTATION_HALTED`, 805
  handling, the silent-swap resubscribe, depth-20 and the main feed unchanged;
  no new alarm, page, filter or EMF name (`min_hold` is a local `/metrics`
  label value on the existing counter).
  - Files: crates/app/src/depth200_min_hold.rs, crates/app/src/depth200_ranked_steer.rs,
    crates/app/src/depth_rebalance.rs, crates/app/src/lib.rs, CLAUDE.md
  - Tests: test_depth200_min_hold_keeps_a_contract_for_600s,
    test_depth200_min_hold_releases_after_600s,
    test_depth200_min_hold_never_blocks_an_empty_socket,
    test_depth200_min_hold_drops_an_ineligible_contract,
    test_depth200_held_underlying_needs_a_stock_option_in_todays_map,
    test_depth200_hold_book_observe_restores_the_prior_swap_in_on_a_revert,
    test_depth200_hold_book_revert_restores_the_original_swap_in_inside_the_hold,
    test_depth200_hold_book_note_sent_swaps_skips_a_swap_that_was_not_queued,
    test_depth200_hold_book_locked_mask_is_false_for_a_mismatched_or_short_book,
    proptest_depth200_min_hold_no_socket_changes_twice_within_600s,
    plan_ranked_minute_skips_a_min_hold_socket_and_funds_the_next,
    a_held_contract_keeps_its_underlying_so_a_same_name_candidate_is_not_placed_elsewhere,
    the_planner_peeks_then_caps_then_consumes
  - Rollback: revert the PR. There is deliberately NO runtime switch: the
    2026-10-20 REJECT list bars a hold other than 600 s without a fresh dated
    quote, and a switch that turns it off is such a hold.


### PR C — top_volume spill replay window (storage)

- [x] C1. A spilled hour is set aside by the age of its END and gets a second
  evening; an unparseable spill name no longer holds every partition's archive.
  - Files: crates/storage/src/tick_spill_replay.rs, crates/storage/src/partition_archive.rs
  - Tests: test_spill_file_older_than_counts_from_the_hour_end_and_saturates,
    test_unparseable_spill_name_does_not_hold_every_partition,
    test_undated_top_volume_spill_file_is_set_aside

### PR D — guards and docs (common tests, trading risk, docs)

- [x] D1. Shell budget covers compose CMD-SHELL healthchecks and systemd units outside deploy/systemd.
  - Files: crates/common/tests/shell_budget_guard.rs
  - Tests: compose_healthchecks_are_budgeted, every_systemd_unit_is_scanned
- [x] D2. Coded error on the tick-gap tracker emit; the code guard flags every production `error!` without `code =` (frozen §28 files allowlisted until their own approval).
  - Files: crates/trading/src/risk/tick_gap_tracker.rs, crates/common/tests/error_code_tag_guard.rs
  - Tests: every_production_error_carries_a_code
- [x] D3. CLAUDE.md: O(1) table rows for the frame ring backlog and the silent-swap register; stale benchmark rows; `variables.tf` IOPS text.
  - Files: CLAUDE.md, deploy/aws/terraform/variables.tf
  - Tests: claude_md_codebase_map_guard
  - Done: merged to main in #2117 (frame ring and silent-swap rows, IOPS text, struck bench rows); ticked 2026-10-27.

### PR W4 — confirm parked live acks once they are durable (storage, app) — 2026-10-27 wave

- [x] W4. Parked live acks under latched apply lag (the "Follow-up" below,
  now its own item, owner: "go ahead with next wave ... fix and resolve and
  implement everything", 2026-10-27). While any table is latched untrusted,
  every QuestDB probe is unclean, live acks park, and a session pins its whole
  stretch of WAL until a later replay reaches it. Fix, keep-more only: a
  parked live ack is confirmed (its range trimmed from the unapplied ranges)
  only after a full `WATERMARK_DURABILITY_LAG_SECS` AND two clean probes
  follow it with no suspicion episode beginning in between, the same rule
  `settling/` uses for replays; an episode that begins first keeps the range.
  First measure live (read-only, the `/tickvault/prod/metrics` scrapes):
  `tv_wal_unapplied_pinned_bytes`, `tv_wal_suspect_seconds_total`,
  `tv_wal_suspect_episodes_total` per session, and state whether any session
  had clean probes at all; if none did, say so and confirm only what the rule
  allows (no relaxation of the probe rule).
  - Files: crates/storage/src/wal_applied_watermark.rs, crates/storage/src/wal_unapplied_ranges.rs, CLAUDE.md (the unapplied-ranges row)
  - Tests: test_parked_ack_is_confirmed_after_lag_and_two_clean_probes,
    test_episode_before_confirmation_keeps_the_range,
    proptest_w4_no_frame_is_trimmed_outside_the_rule (all in
    `wal_applied_watermark.rs::w4_parked_confirm_tests`)
  - Done (ticked 2026-11-06): the code is already on main, ported in #2187
    (2026-11-03) as the newer lineage inside `wal_applied_watermark.rs`
    (`ParkedConfirm`, `confirm_parked_if_due`, `ProbeVerdict`,
    `UnappliedRanges::remove_span`, `tv_wal_parked_confirm_total{outcome}`),
    wired from `wal_suspension_watcher.rs` (`note_questdb_probe_verdict`).
    The never-opened `claude/assurance-fix-w4` commit (78087502e, separate
    `wal_parked_confirm.rs` module) is SUPERSEDED and was not cherry-picked:
    it would add a second, conflicting implementation of the same rule
    (two `ProbeVerdict` types, two counter families). Re-reviewed against
    current code; the missing CLAUDE.md O(1) row is added. The live
    measurement in the branch commit (26 Oct: 0 suspicion episodes, 0
    suspect seconds, 225 GB pinned flat) shows W4 does not shrink that
    backlog; what pins it there is Unknown (candidates, not measured: boot
    tails, shed buckets, a migrated backlog that is not draining).

### Follow-up (own plan item, not in this plan)

- PR W growth under latched apply lag: confirm parked live acks once a full
  durability lag (`WATERMARK_DURABILITY_LAG_SECS`) and two clean probes follow
  them, as `settling/` does for replays, so a session that ends while a table
  is latched untrusted stops pinning its whole WAL. Needs its own design (it
  changes what an ack under suspicion is trusted for) and the live
  measurement named in W1 first: `tv_wal_unapplied_pinned_bytes` read
  together with `tv_wal_suspect_seconds_total` and
  `tv_wal_suspect_episodes_total` over several sessions (2026-10-20, PR W
  review round 4). While any table is latched, every probe is unclean, acks
  park, and on a box whose backlog does not drain that is about one session
  of WAL per lag-latched day.
### PR G — holiday gate enabled on deploy, weekday-holiday-only (app, aws-lambdas, common tests, storage tests, deploy workflows, terraform)

Root cause, **Assumed** until `systemctl is-enabled tickvault-holiday-gate` is
read on the box: the deploy copied `tickvault-holiday-gate.service` on every run
but enabled only `tickvault` and `tickvault-host-tuning`; only first-boot
user-data enabled the gate, terraform ignores `user_data` changes, so the live
box ran on the 2026-10-02 and 2026-10-20 NSE holidays. Enabling it as-is would
have stopped every non-trading boot, weekends included (`--check-trading-day`
exit 75 = weekend or holiday): the post-merge catch-up deploy (every 30 minutes,
all seven days), a console start, filesystem recovery, downsize, and a manual
Sunday Muhurat start on 2026-11-08, each with a false "NSE holiday" page.

- [x] G1. The deploy enables all three units in one `systemctl enable` element
  after `systemctl daemon-reload`; the gate unit's copy is unconditional, so a
  missing file fails the deploy instead of silently failing the combined enable.
  The guard helper counts a later `systemctl disable|mask` as removing a unit.
  - Files: .github/workflows/deploy-aws.yml, crates/app/tests/host_tuning_boot_wiring_guard.rs,
    crates/common/tests/shell_budget_guard.rs (deploy-aws 95 / 11,980 → 94 / 11,907,
    run lines 643 → 642 → 640 with G3, shrink only)
  - Tests: deploy_enables_the_holiday_gate_after_daemon_reload,
    holiday_gate_enable_check_bites, ssm_workflow_shell_never_grows,
    workflow_run_lines_never_grow
  - Honest limits: the combined enable keeps `|| true`, so a failed enable is
    not reported by the deploy. A `systemctl is-enabled tickvault-holiday-gate`
    echo in an existing verify element was considered (review, 2026-10-20) and
    NOT added: the deploy-aws.yml SSM payload budget (94 elements / 11,907
    bytes) was measured exactly with no slack, so any echo grows it, and the
    budget only shrinks. The enabled state stays unverified by the deploy; read
    it on the box (the root-cause check above).
- [x] G2. The gate stops the box ONLY on a Monday-to-Friday NSE holiday with no
  Muhurat or mock session, at a boot inside 08:25 to 09:15 IST (the 08:30 IST
  EventBridge start); every other boot (weekend, Muhurat, trading day, outside
  the window, unreadable config) starts the app with one log line saying why.
  Marker and SNS page unchanged for the stop. `--check-trading-day` unchanged.
  The window START is `shutdown_class::HOLIDAY_GATE_STOP_WINDOW_START_SECS_OF_DAY_IST`
  itself (08:25, no copy), which is also the `market_open_readiness` Lambda's
  holiday self-stop floor (`HOLIDAY_SELF_STOP_EARLIEST_IST_MINUTES`, pinned by a
  source-scan test). `shutdown_class`'s quiet window END moves 09:00 → 09:25 =
  the gate's 09:15 end + `HOLIDAY_GATE_STOP_LAG_SECS` (600 s: the gate unit's
  300 s outer bound + 300 s **Assumed** for EC2 to signal the app), so every gate
  stop classifies `ScheduledStop`; a compile-time assert holds gate window ⊆
  quiet window with equal starts. (Review fix 2026-10-20: the first draft started
  the gate at 08:00, so a gate stop 08:00–08:25 paged as an external stop and the
  readiness Lambda read it as "box not running".)
  - Files: crates/app/src/holiday_gate.rs, crates/app/src/shutdown_class.rs,
    crates/app/src/main.rs, crates/app/src/boot_helpers.rs,
    crates/aws-lambdas/src/market_open_readiness.rs (doc pin only),
    crates/storage/tests/aws_deploy_safety_guard.rs
  - Tests: test_weekday_holiday_inside_the_scheduled_start_window_stops,
    test_weekday_holiday_outside_the_window_starts, test_weekend_boots_start_at_any_hour,
    test_sunday_muhurat_starts, test_trading_day_starts_inside_and_outside_the_window,
    test_unreadable_calendar_fails_open_even_at_the_scheduled_start,
    test_classify_calendar_day, test_scheduled_start_window_is_0825_to_0915_ist_around_the_0830_start,
    holiday_gate_window_start_matches_the_readiness_lambdas_floor,
    holiday_gate_unit_timeout_covers_the_marker_retries,
    test_classify_shutdown_at_the_holiday_gates_latest_stop_is_scheduled,
    test_classify_shutdown_holiday_gate_window_consts_are_0825_and_0925_ist,
    test_classify_shutdown_holiday_gate_self_stop_window_only,
    test_trading_day_gate_reads_the_same_layered_config_as_the_boot,
    holiday_gate_is_wired_and_fail_open,
    test_decide_second_start_lets_only_a_same_day_restart_through,
    test_marker_put_is_tried_twice_and_bounded, test_names_match_the_script
  - Review fixes (2026-10-20, second round): (a) a deliberate restart inside
    08:25 to 09:15 IST on a holiday-stop day was stopped again and paged again.
    Before it stops, the gate now reads its own `/tickvault/<env>/holiday-stop-date`
    (`read_holiday_marker`, 30 s ceiling, `ParameterNotFound` = absent) and the
    pure `decide_second_start` lets the boot start with one log line when the
    marker is today's IST date; absent, an older date, empty, or a FAILED read
    stop as before (reviewer's choice: a failed read cannot tell the first boot
    from the second, and the first is the common case). The page now says a
    second start today stays on, and says so only when today's stop was
    recorded. (b) The marker put is retried once after 2 s
    (`MARKER_PUT_ATTEMPTS` = 2); with the read, the stop path grows by at most
    62 s, inside the unit's 300 s `TimeoutStartSec`. (c) The readiness Lambda's
    08:25 floor doc now says "launched at or after about 08:25" and names the
    few-seconds skew between the EC2 launch time it reads and the gate's own
    clock.
  - Honest limits: a deploy or manual start that lands inside 08:25 to 09:15 IST
    on a weekday holiday, BEFORE the gate stopped the box that day, is stopped
    like the scheduled start; the `/opt/tickvault/ALLOW_HOLIDAY_RUN` marker
    overrides it. A manual or budget stop on a non-trading day between 08:25 and
    09:25 IST now renders quiet (was 08:25–09:00). A same-day reboot of a box
    whose stop CALL failed now starts the app instead of trying the stop again.
    After a second start the marker still reads today, so the start-watchdog,
    the deploy-watchdog and the market-hours alarm gate treat the running box as
    holiday-stopped for the rest of the day (no self-start, no automatic
    redeploy, no liveness page; `deploy-aws.yml` run by hand still deploys a
    running box, and will not start it again if it stops). When both marker puts fail, a second start
    the same day is stopped again (errs toward the stop). A launch in the last
    seconds before 08:25 whose gate runs after 08:25 is stopped but read by the
    readiness Lambda as launched before its floor, so it pages "box not
    running".
- [x] G3. The deploy chain never restarts a box the gate stopped. The
  deploy-watchdog Lambda (instance-start event, 08:50 / 15:51 IST crons) reads
  `/tickvault/<env>/holiday-stop-date` through the start-watchdog's
  `holiday_stop_is_today` (same parameter, IST date, fail-open) after a stale
  verdict and does not dispatch when it is today: one `info!` line, result
  `"skipped": "holiday_stop"`, no page (it has no counters; the mismatch metric
  is still published). Terraform grants it `ssm:GetParameter` on exactly that
  parameter and sets `HOLIDAY_STOP_PARAM`. `deploy-aws.yml` reads the same
  marker beside the budget-stop latch, before `start-instances`, and skips green
  (`DEPLOY_SKIP_REASON=holiday_stop`); `deploy-aws-after-close.yml` and
  `postmerge-catchup.yml` both end in that check (comments only there). The 4
  new run lines are paid by merging two 4-line state branches (run lines
  642 → 640; SSM payload and awk/jq budgets untouched).
  - Files: crates/aws-lambdas/src/deploy_watchdog.rs,
    crates/aws-lambdas/src/start_watchdog.rs (`SdkSsm.client` `pub(crate)`),
    deploy/aws/terraform/deploy-watchdog-lambda.tf, .github/workflows/deploy-aws.yml,
    .github/workflows/deploy-aws-after-close.yml, .github/workflows/postmerge-catchup.yml,
    crates/common/tests/shell_budget_guard.rs, crates/storage/tests/aws_deploy_safety_guard.rs
  - Tests: handle_reads_the_holiday_stop_marker_before_it_dispatches,
    holiday_marker_blocks_only_on_todays_ist_date (in start_watchdog.rs since
    the second review round, next to the `run`-driven holiday-marker checks; it
    tests `start_watchdog::holiday_stop_is_today`),
    deploy_chain_does_not_restart_a_box_the_holiday_gate_stopped (its
    deploy-watchdog check is scoped to `handle`'s body, so the Lambda's own test
    module literal cannot satisfy it),
    deploy_watchdog_handle_scope_bites_on_a_test_module_literal,
    workflow_run_lines_never_grow
  - The `deploy-aws.yml` skip notice now says: start the box from the console
    (a second start the same day is let through), then re-run with
    `confirm_market_hours=yes` (09:00-15:45 IST) or after 15:45 IST. Same line,
    run-line budget unchanged.
  - Honest limits: on the instance-start event the watchdog can fire before the
    gate writes the marker in that same boot, so that one firing can still
    dispatch; the deploy it starts skips at the marker once the box is stopped,
    or meets the stop during its verify (reported as an external stop, not a
    crash). A holiday-skip run counts as covering its SHA for
    `postmerge-catchup`, so that SHA's redeploy is the watchdog's on the next
    weekday boot. An unreadable marker deploys (fail-open, as the budget latch).
    The terraform grant needs an apply before the Lambda can read the marker;
    until then the read fails open and the watchdog dispatches as before.
    A merge on a holiday-stop day is NOT deployed that day: the next weekday
    08:30 boot runs the stale binary, the deploy-watchdog (instance-start
    event, 08:50 IST cron) reports it stale (`binary-sha-stale` metric) and
    dispatches the redeploy inside the 08:30-09:00 prep window. The watchdog's
    skip ignores box state: it reads only the marker, so after a manual start
    on a holiday-stop day (let through by the gate's second-start rule, or
    after 09:15 IST) a stale binary is not auto-deployed that day; re-run
    `deploy-aws.yml` by hand (a running box deploys).

### PR J — 2026-10-26 assurance-audit fixes (storage, app, core, api, common tests)

Approved by Parthiban, 2026-10-26: "go ahead fix everything fully parallel dude".
Source: the 2026-10-26 seven-dimension audit plus the WebSocket-continuity
attack (adversarially verified). Implemented in parallel on sub-branches
`claude/assurance-fix-g1..g5`, merged into one draft PR.

- [x] J1 (storage) Tick and depth rescue deferral checks the WAL flushed-through
  sequence (`wal_frame_fate::flushed_high_seq`) before trusting the WAL; a frame
  the WAL has not flushed goes to the inline spill instead. Correct the
  `no_segment` comment in `ws_frame_spill.rs`. Contract labels sanitised once at
  publish, not per tick row. Hot-path telemetry slots cache-line padded.
  - Files: crates/storage/src/tick_persistence.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/hot_path_telemetry.rs
  - Tests: storage unit tests for the deferral decision; dhat_flush_buffer_recycle unchanged
- [x] J2 (app) The frame drain's shutdown arm drains the ring and counts the
  frames still queued (WAL-backed as deferred, unbacked as lost, coded
  WS-SPILL-02); rescue/offload shutdown abandonment counts ROWS on
  `tv_ticks_lost_total{source="rescue_abandoned"}`.
  - Files: crates/app/src/dhan_feed_stack.rs
  - Tests: app unit tests for the shutdown drain count
- [x] J3 (app, storage tests) `instrument_lifecycle` is ensured in production
  beside its audit twin and the write is held when the ensure is refused;
  order-side audit ensures retry until keyed; AUDIT-WS-01 drop warn carries a
  code and is latched once per episode; a guard requires DEDUP UPSERT KEYS on
  every CREATE TABLE literal (dated allowlist for the two scratch tables).
  - Files: crates/app/src/order_observability.rs, crates/app/src/dhan_rest_stack.rs, crates/storage/tests/
  - Note (2026-10-28): the J3 lifecycle half lived in the app lifecycle writer module, DELETED by owner Quote 44 with the daily lifecycle write (PR N below); the J3 ensure-and-hold pin was replaced by the no-writer guard.
  - Tests: ensure-wiring source guard; every_create_table_carries_a_dedup_key guard
- [x] J4 (core, api) Order-update WebSocket connects with explicit bounded
  limits; the connect-config guard scans every `connect_async*` site; the error
  summary writer streams and bounds its read; the ping/pong counter uses
  pre-resolved handles; `/api/debug/logs/jsonl/latest` is size-capped.
  - Files: crates/core/src/websocket/order_update_connection.rs, crates/core/src/websocket/connection.rs, crates/core/src/notification/summary_writer.rs, crates/api/src/handlers/debug.rs
  - Tests: config limit unit test; guard extension; summary writer bounded-read test; debug cap test
- [x] J5 (common tests, scripts, CI) Rust-only guard holes closed: interpreter
  aliases, case-insensitive `<script`, JS byte ceiling, `javascript:` URLs,
  banned frontend extensions and SVG script scan, Rust SSM-sender discovery,
  workflow line-continuation join; `brew install` removed; unversioned
  `cargo install` / `tool:` rejected and pinned.
  - Files: crates/common/tests/rust_only_guard.rs, crates/common/tests/shell_budget_guard.rs, crates/common/tests/browser_surface_and_toolchain_guard.rs, scripts/setup-observability.sh, .github/workflows/ci.yml
  - Tests: a self-test row per new token / extension / discovery rule
- [x] J6 (core) Dhan's documented `expiryTime` shape with milliseconds
  ("2026-01-01T00:00:00.000") is parsed instead of silently falling back to
  now + 24 h.
  - Files: crates/core/src/auth/types.rs
  - Tests: test_parse_expiry_time_documented_millisecond_string_is_parsed_exactly
- [x] J8 (aws-lambdas, terraform) Capture the NSE Muhurat session on its date
  (owner, 2026-10-26: "yes capture muhurat"; 2026: Sunday 2026-11-08). The box
  runs Mon-Fri only, so on a weekend Muhurat nothing starts it and the hourly
  curfew and hard-stop guard would stop a manual start. New pure module
  `muhurat_window` (box up from session start - 60 min to session end + 60
  min); terraform `var.muhurat_sessions` (dates must equal
  `[[trading.muhurat_trading_dates]]`, times "HH:MM" IST, EMPTY until the owner
  fills them from NSE's circular) rendered to `MUHURAT_SESSIONS` on the start
  watchdog and the hard-stop guard; one DATED EventBridge rule per date
  (`cron(0/15 0-18 D M ? YYYY)`, never a weekly weekend cron) running the new
  `muhurat_check` mode: start the box inside the window (budget-stop latch and
  holiday marker honoured, one page on a failed first attempt), stop the box it
  started after the window (keep-alive and drain hold honoured), and with empty
  or unreadable times log `LAMBDA-CONFIG-01` and never start (fail closed). The
  curfew and the hard-stop guard treat the window as in-hours (the guard still
  runs its in-window budget check). Budget kill line unchanged.
  - Files: crates/aws-lambdas/src/muhurat_window.rs, crates/aws-lambdas/src/start_watchdog.rs, crates/aws-lambdas/src/hard_stop_guard.rs, crates/aws-lambdas/src/lib.rs, crates/aws-lambdas/tests/muhurat_window_wiring_guard.rs, crates/aws-lambdas/tests/drain_hold_wiring_guard.rs, deploy/aws/terraform/variables.tf, deploy/aws/terraform/start-watchdog-lambda.tf, deploy/aws/terraform/budget-guards.tf
  - Tests: muhurat_window::tests (14), start_watchdog test_muhurat_check_* (8) + test_muhurat_after_window_should_stop_table + test_curfew_never_stops_the_box_inside_a_muhurat_window, hard_stop_guard test_muhurat_window_is_in_window_and_never_schedule_stops + test_muhurat_timing_unset_keeps_the_out_of_window_stop, muhurat_window_wiring_guard (5)
  - Not in J8 (Risk, follow-ups): the candle fold accepts 09:15-15:40 only, so an
    EVENING session gets ticks and depth rows but no candles (an afternoon
    session inside that range is folded); the post-merge and catch-up deploys
    can restart the app on a weekend (deploy-aws.yml blocks Mon-Fri 09:00-15:45
    only), so no merge should land during the session; the data-silence redial
    stays off on a non-trading day unless 3+ sockets are streaming.

### PR K — 2026-10-26 wave-2 audit fixes (storage spill + WAL, app drain hold, core silence spacing)

Approved under the same session quotes as PR J ("go ahead fix everything fully
parallel dude", "fix and reosleve and implement evrythign dude ... im ggiving you
all teh permissiosn"). Each item closes a gap the wave-1 slice audits and the
WebSocket-continuity attack confirmed in source; none changes an operator-locked
rule (808 park, $75 stop, token self-heal and frame-silence `act` stay as they are).

- [x] K1 (storage, app) Spill replay and spill files: only HTTP 400/413/422 count
  as a bad payload (other 4xx are retried like a 5xx); a round stops after 3 files
  in a row are quarantined with the same status; the bisection POST cap follows
  the 64-line cap; a whole framed depth record that QuestDB refuses increments the
  paged rejected-lines counter; a spill append first writes a newline when the
  file's last byte is not one; the shared QuestDB client ignores proxy variables;
  at shutdown the parked rescue hand-off uses a deadline, then spills inline or
  counts the rest abandoned; the drain hold also counts depth framed spill files.
  - Files: crates/storage/src/tick_spill_replay.rs, crates/storage/src/depth_spill_frame.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/http_client.rs, crates/app/src/drain_hold.rs
  - Tests: one regression test per change (status classification, quarantine streak stop, POST cap, set-aside counter, newline guard, park deadline, depth folder counted)
- [x] K2 (storage) WAL core: a failed segment sync raises the lost mark so the
  rescue stops deferring to it, logged `error!` with its code; a shutdown that
  abandons a stuck writer is counted and never logged "complete"; a segment that
  cannot be read (I/O error) stays in place with a retry cap instead of being
  archived unread; a failed listing of `replaying/` refuses the pass; staging
  failures are coded and counted; a discarded segment is synced and cleared from
  the open registry; the queue byte cap is resolved at construction, not on the
  first frame; the stale re-capture comment is corrected.
  - Files: crates/storage/src/ws_frame_spill.rs, crates/storage/src/wal_replay_settle.rs
  - Tests: one regression test per change
- [x] K3 (core, app) The 300 s silence fallback redials at most one socket per
  kind per `CONFIRMED_REDIAL_SPACING_SECS`, so a market-wide silence no longer
  redials every main-feed socket in the same second; the tick-gap detector's
  LTT-backward and volume-jump verdicts are counted (pre-resolved counters, local
  `/metrics` only) instead of discarded.
  - Files: crates/core/src/websocket/pool_supervisor.rs, crates/core/src/pipeline/tick_gap_detector.rs, crates/app/src/dhan_feed_stack.rs
  - Tests: five silent sockets for 1,800 s never redial two inside one spacing; verdict counters move on a crafted backward LTT and volume jump; DHAT on the observe path unchanged

- [x] K4 (app, storage) Daily tick conservation and crash gaps: after the
  session, compare the packets the drain folded today (per feed) with the rows
  in `ticks` for today minus counted losses and deferrals, and write one
  `tick_conservation_audit` row (DEDUP `ts, trading_date_ist, feed`); a
  mismatch logs a coded `error!` (log only: no alarm, filter or page); an
  unreadable count is `unverified`, never a false mismatch. At boot inside the
  session window, the downtime since the previous process's last WAL receipt
  is written as one `feed_gap_audit` row (`kind = process_down`).
  - Files: crates/app/src/tick_conservation.rs (new), crates/app/src/main.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/ws_frame_spill.rs
  - Tests: verdict unit tests (match, mismatch, unverified), DDL carries DEDUP with feed, boot gap row only inside the window

- [x] K5 (storage, app) Real p99 per hot-path stage (audit J7, owner "Always
  achieve O(1) even with p99 everywhere"): from the existing fixed atomic stage
  histograms, compute p50/p99/p99.9 once a second on the `tv-telemetry` thread
  (O(stages x buckets), never on the frame path), publish
  `tv_hot_path_stage_p99_ns{stage}` (and p50, p999) on local `/metrics` only,
  and log one coded `warn!` per episode when a stage's p99 passes its budget;
  plus a Criterion bench reading p99 from samples for the drain stage.
  - Files: crates/storage/src/hot_path_telemetry.rs, crates/app/benches/ (existing bench file for the drain)
  - Tests: quantile maths against a known distribution (empty, one bucket, top bucket), DHAT on record_stage_nanos unchanged, episode latch once

- [x] K6 (app, storage, quality) Drain p99 tail (owner, 2026-10-26: "Always
  achieve O(1) even with p99 everywhere"). K5 measured the main-feed drain
  bench at p50 0.9 us/tick, p99 3.2 us/tick (budget 2.5), p99.9 14.5 us/tick,
  max 0.48 ms on this container. Find where the tail comes from (profile the
  bench; Assumed lead: a writer row buffer growing inside a timed frame) and
  remove it at its source (pre-size or move off the timed path), keeping
  per-tick O(1) and zero allocation (DHAT gates stay green). Add one
  hot-path stage for the drain's per-frame work (decode + fold + append),
  recorded with `record_stage_nanos` (O(1), no allocation) so the live p99
  covers it; a p99 over budget fails the bench run as well as a median
  (checked in Rust; shell lines do not grow, rust-only lock).
  - Files: crates/app/src/dhan_feed_stack.rs, crates/storage/src/hot_path_telemetry.rs, crates/storage/src/tick_persistence.rs, crates/app/benches/feed_drain.rs, quality/benchmark-budgets.toml
  - Tests: DHAT on the drain unchanged with the new stage; stage recorded once per frame; the p99 check fails on a synthetic over-budget sample (self-test); before/after p99 numbers in the PR body
  - Done 2026-10-26: the tick writer's row buffer is pre-sized (2 MiB), a `drain_main_frame` stage (1 ms budget) times decode + fold + append, and the feed_drain bench fails on a p99 over budget (self-tested). Bench p99 per frame 9,035 -> 6,940 ns (-23%), p99.9 35,095 -> 28,448 ns; drain-seam DHAT 11 blocks -> 0. Most of the remaining tail is the test VM's scheduling noise (a no-op loop shows the same p99/p50 ratio). The CI runner's p99 is not measured yet (Assumed headroom 6,250 ns/tick).

### PR L — 2026-10-26 wave-3 audit fixes (core socket, storage seal chain, trading fold, app lane, aws-lambdas, workflows, terraform)

Approved under the same session quotes as PR J/K ("fix and reosleve and implement
evrythign dude ... im ggiving you all teh permissiosn", "dude ensure to fox
reosleve and impelment evryhtign dude okay?"). Each item closes a finding the
wave-3 slice audits (W2-a socket, W2-b stop/restart/token, W2-c candle chain)
confirmed in source. No operator-locked rule changes: 805/808 policy, the $75
line, the frame-silence `act` default and the shell budget stay as they are.

- [x] L1 (core) Socket read path: a write that fails with no socket decision
  first takes any owed disconnect code (`pending_close`) and classifies it, and
  the close drain returns the first disconnect code it reads (lone or stacked)
  to `classify_disconnect`; a close whose send stalls still drains the frames
  already readable without waiting; a closed ring is counted under its own
  reason, not `ring_full`; the main-feed packet-cap check matches the depth walk
  (`>`); the boot token probe mints only on a real auth failure (network, 429,
  5xx and parse errors go through `classify_failure_reason`).
  - Files: crates/core/src/websocket/connection.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/src/parser/dispatcher.rs, crates/core/src/auth/token_manager.rs
  - Tests: scripted socket where the write ticket fails while a stacked 805 is owed (805 parks); stalled-close drain keeps buffered frames; closed-ring label; 70,000-packet cap; probe error classes
- [x] L2 (storage, app) Seal chain at shutdown and on disk: the candle sender
  sets `request_min_throughput` so one failed flush cycle fits the shutdown
  budget; after the first failed flush the final drain spills the rest without
  flushing again; a shutdown timeout keeps the crash marker not-clean with the
  real unwritten count; the producer-side escalation honours the 4 GiB seal disk
  floor (counted refusal); a replayed copy no fuller than the committed one is
  skipped (`<=`) and a pinned ledger overflow clears; a spill handle closed by
  staging or a day switch is synced or parked, never dropped unsynced.
  - Files: crates/storage/src/shadow_candle_writer.rs, crates/storage/src/seal_writer_loop.rs, crates/storage/src/seal_writer_runner.rs, crates/storage/src/seal_spill_ledger.rs, crates/storage/src/seal_spill.rs, crates/app/src/main.rs
  - Tests: one regression test per change (hung-QuestDB final drain bound, marker not-clean on timeout, floor refusal counted, equal-fullness replay skipped, rotated handle synced)
- [x] L3 (trading, app) Candle fold and live lane: a packet the fold calls stale
  can widen high/low but never moves close, close time, OI or quantities; on a
  Muhurat day the fold's session gate follows the same Muhurat window the tick
  writer uses; the seal-accounting `debug_assert` counts rescued seals; the
  connected-but-silent check (RISK-GAP-03) runs on a Muhurat day; a lane refused
  for a missing token manager or an unheld instance lock retries on a bounded
  backoff instead of returning for the rest of the process.
  - Files: crates/trading/src/candles/multi_tf_aggregator.rs, crates/trading/src/candles/aggregator_cell.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_rest_stack.rs
  - Tests: stale packet keeps close; Muhurat-day tick at 18:05 folds into a 1m bar; rescued seal does not trip the assert; lane retries then dials; restart differential unchanged
  - Done 2026-10-26 except one part: the REST stack still PARKS after its 300 s lock patience. A 60 s re-try was written and reverted, because the dual-instance lock (§3.5) parks on purpose so a second box cannot take the lock when the owner restarts; changing it needs the owner's dated quote in that file first.
- [x] L4 (aws-lambdas, app, workflows, terraform) Stop paths in the capture
  window: every workflow market-hours guard uses 09:00–15:40 IST (aws-control,
  downsize-instance) and is pinned by a test; the deploy failure auto-stop and
  `terraform apply` re-check IST right before acting; the holiday gate's stop
  arm ends at 09:00; October's spend is distrusted for the first 48 h of a UTC
  month; a Muhurat date with unset or malformed times is a Lambda error (the
  existing Errors alarm fires) and terraform checks the time range and start <
  end; the daily stop and stop check skip a Muhurat window; the liveness alarm
  disarms at 15:40 and is armed on a Muhurat date; the stale "recover manually"
  unit comment is corrected. Workflow shell lines do not grow (shell budget).
  - Files: .github/workflows/aws-control.yml, .github/workflows/downsize-instance.yml, .github/workflows/deploy-aws.yml, .github/workflows/terraform-apply.yml, crates/app/src/holiday_gate.rs, crates/aws-lambdas/src/budget_spend.rs, crates/aws-lambdas/src/start_watchdog.rs, deploy/aws/terraform/variables.tf, deploy/aws/terraform/market-hours-liveness-alarm.tf, deploy/systemd/tickvault.service
  - Tests: window pins for every guarded workflow; budget day-2 stale reading untrusted; Muhurat config error returns Err; daily stop skips the window; holiday gate at 09:05 starts
  - Done 2026-10-26 except arming the liveness alarm on the Muhurat date: before the first tick its no-ticks alarm reads the app's uptime, so arming at the configured session start (13:30, before the reported 14:05 pre-open) would page at once; needs NSE's official times and a start offset. `terraform fmt` not run (not installed).

### PR M — 2026-10-26 live-session findings (storage, app, core, trading, terraform)

From a read-only check of the live AWS account for the 2026-10-26 session
(CloudWatch metrics scrapes, app logs, EBS and EC2 metrics). Approved under
the same session quotes as PR J/K/L plus "do the slonwess test directl yfrom
liv e aws" and "do a live aws check ... live access evryhtign" (2026-10-26).
Measured: 0 ticks lost and 0 socket disconnects all day; every hot-path stage
inside its budget at p99; but the root disk sat at its 125 MiB/s ceiling from
09:30 to 15:40 IST (CPU about 5%), the tick writer fell behind for about 6 h
(9.2M rows rescued to spill, all replayed, 0 failed), the WAL backlog held
225 GB flat, the 1-minute cross-check read `diverged` (16.6% of price
fields, 10,186 live minutes missing, 45 traded) and the timeframe check found
48,581 mismatches and 27,680 missing rows.

- [x] M1 (storage, app) Disk write amplification: the box writes about
  110-190 MiB/s in session (500 MiB/s days) against about 1 MB/s of tick
  rows. Measure which writer it is (QuestDB out-of-order merges from spill
  replay or WAL catch-up, the frame WAL, candle tables, uploads) from the
  live metrics, and remove the amplification at its source so a session
  fits well under 125 MiB/s. Report before/after bytes per tick.
  - Files: crates/storage/src/tick_spill_replay.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/ws_frame_spill.rs, crates/app/src/dhan_feed_stack.rs
  - Tests: one regression test per change; a measured bytes-written figure in the PR body
  - Done 2026-10-26 in part: tick spill replay now waits until after 15:40 IST unless the spill volume runs low (no row dropped; the evening drain hold covers it), and every `ticks` row is counted by where its timestamp lands (`tv_ticks_ts_placement_total`). Measured 51 KB of disk writes per tick (116 MiB/s for about 2,390 ticks/s). Main cause found and NOT fixed: `ticks` is partitioned on the exchange trade time and 70-75% of rows are repeat quotes carrying an old trade time, so about 5% land in an already closed hour partition and most commits force QuestDB to rewrite partitions (QuestDB internals Assumed). The fix changes the data-integrity rule for `ts`, so it is listed for the owner below.
- [x] M2 (storage) WAL backlog never drains: 1,696 pinned segments (225 GB)
  flat all day, boot catch-up defers 1,759 segments every day on its RAM
  budget. Find why no catch-up makes net progress and make each boot or
  evening drain shrink the backlog (plan item W3 shape: settle per batch),
  bounded and O(1) per frame.
  - Files: crates/storage/src/wal_unapplied_ranges.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/wal_replay_settle.rs, crates/app/src/evening_drain.rs
  - Tests: lifetime property test where the backlog shrinks across boots; regression tests per change
  - Done (cd658ed): three causes fixed. (1) The replay pacer read a row count `flush_ticks` zeroes even when a full queue gives rows back, so it never waited (`pace_waits = 0` on all 8 boot replays 19-26 Oct); it now reads the writer's retained rows (`replay_rows_held`, O(1)). (2) A catch-up round settled all or nothing; it now folds, acks and settles one segment at a time (`WalReplayBatch::segment_ends`, `SettleState::settle_named`, `dhan_feed_stack/replay_chunks.rs`). (3) `evening_step` gave up at 15:40 and latched; it now waits 12:00-15:50. Tests: `test_regression_m2_replay_pacer_sees_rows_a_full_queue_gave_back`, `test_regression_m2_lifetime_backlog_shrinks_to_zero_and_never_retires_unlanded` (12 seeds; a segment is archived only if its rows landed in that process with no suspicion episode after), `test_regression_evening_step_waits_before_the_window_instead_of_latching_give_up`; each checked to fail without its fix. Except: the boot pass still settles whole (falls back to per-segment at catch-up); the per-boot frame cap (3,000,000) is unchanged, so the 225 GB drains in about 50 trading days with the evening restarts (Assumed), over a year without them; not yet seen on the live box.
- [x] M3 (app, trading) Data checks failed: find whether the 16.6% 1-minute
  divergence, the 10,186 missing live minutes and the 48,581 timeframe
  mismatches come from rows not yet applied when the check read (writer lag)
  or from the fold, and fix the cause (the check must not read before the
  rows it judges are applied; a fold bug gets its regression test).
  - Files: crates/app/src/dhan_live_crossverify_boot.rs, crates/app/src/dhan_live_crossverify.rs, crates/app/src/tf_consistency_boot.rs, crates/trading/src/candles/multi_tf_aggregator.rs
  - Tests: regression test per cause found; readiness barrier covers the spill/replay backlog
  - Done 2026-10-26: the timeframe check waits (until 15:55 IST at most) for sealed, saved and applied candles and counts a bar still unsealed as `unsealed_at_read`, not missing; the two shapes the fold makes by design (a day extreme moving across a minute boundary, the 09:15 bar's first volume) are counted apart and no longer logged as TF-VERIFY-01 (the code was never paged). The 1-minute check's 15-17% divergence is the vendor's full trade tape against our sampled feed (same every day, 13-26 Oct); its summary now logs the split per field. No paging threshold changed.
- [x] M4 (core, app, terraform) Smaller live findings: the socket hand-off
  stage went over its 100 us budget 8,843 times (p99.9 262 us at the open)
  — find and remove the tail at its source, O(1), zero allocation; the
  planned-connections gauge stays at 1 after five sockets come up; the
  contract-to-underlying map refuses 60,988 of 85,988 legs at its 25,000 cap
  every attempt until 09:30 (find whether any subscribed or ranked contract
  loses its underlying, fix if so); two QuestDB console Lambda log groups
  keep logs forever (set retention).
  - Files: crates/core/src/websocket/pool_supervisor.rs, crates/storage/src/ws_frame_spill.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/contract_underlying_map.rs, deploy/aws/terraform/
  - Tests: DHAT on the socket path unchanged; regression test per change
  - Done 2026-10-26: the WAL writer polls for 50 ms after its last record (1 ms sleep) before its blocking wait, so the reader no longer pays a futex wake per frame (harness: WAL hand-off max 4.0 ms -> 22 us, 0 over budget; frames reach the WAL file up to about 1 ms later); the reserved-connections gauge follows the widen; contract-map refusals are counted only for subscribed contracts (none lose their underlying); the two QuestDB console log groups get 14-day retention in terraform (not applied, not validated locally). Live confirmation waits for the next session.

- [x] M5 (done: `tick_quote_route.rs`, `tick_quotes_persistence.rs`, branch claude/assurance-fix-m5) (storage, app) Repeat quotes to `tick_quotes` (owner Quote 41,
  2026-10-27; scope-lock section "2026-10-27 — REPEAT QUOTES GET THEIR OWN
  TABLE"). Route a main-feed packet with no new trade to a new `tick_quotes`
  table stamped with arrival time (IST), keeping the vendor trade time in
  `exchange_timestamp`; `ticks` unchanged for every other packet. Same writer,
  WAL, rescue, spill, replay (a replayed packet reaches the same table), DEDUP
  `(ts, security_id, segment, capture_seq, feed)`, self-heal ensure, retention,
  partition archive and S3 copy; readers of `ticks` that need quotes (quote
  endpoint, tick conservation K4, cross-checks) read both or are named. O(1)
  per packet (the no-new-trade test reuses the fold's existing per-key state;
  no extra lookup), zero allocation (DHAT). `tv_ticks_ts_placement_total`
  should show the late share of `ticks` rows fall to near 0.
  - Files: crates/storage/src/tick_persistence.rs, crates/app/src/dhan_feed_stack.rs,
    crates/storage/src/partition_manager.rs / partition_archive.rs (retention),
    crates/storage/src/tick_conservation_ledger.rs, crates/app/src/tick_conservation.rs,
    crates/api/src/handlers/quote.rs, CLAUDE.md, docs (table list)
  - Tests (to write): test_regression_repeat_quote_goes_to_tick_quotes_with_arrival_ts,
    test_new_trade_stays_in_ticks_with_exchange_ts, test_replay_routes_like_live,
    test_tick_quotes_dedup_key_includes_feed_and_segment, DHAT on the drain unchanged
- [x] M6 (app) Evening drain restarts replay up to 5 × `WAL_REPLAY_MAX_FRAMES_PER_BOOT`
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Built as PR RD (CLAUDE.md wal_replay_frame_cap row): crates/storage/src/wal_replay_frame_cap.rs EVENING_DRAIN_REPLAY_FRAME_CAP + raise_replay_frame_cap_for_planned_drain; crates/app/src/evening_drain.rs:674 allowance_or / claim_planned_boot. The three plan tes
  (owner Quote 41): only a boot `evening_drain` recorded as its own planned
  restart; morning and every other boot keep 3,000,000; disk floor, 15-minute
  clock, 3 restarts and 40-minute spacing unchanged.
  - Files: crates/app/src/evening_drain.rs, crates/app/src/main.rs or the
    catch-up budget site, crates/storage/src/ws_frame_spill.rs (if the cap is a const there)
  - Tests (to write): test_regression_evening_restart_gets_five_times_the_frame_cap,
    test_morning_boot_keeps_the_frame_cap, test_unreadable_state_keeps_the_frame_cap

- [x] X1 (done: `wipe_2026_10_31.rs`, `wipe-2026-10-31.tf`, PR #2128 + branch claude/assurance-fix-x1b) (app, terraform) Quote 42: the wipe runs tonight. `wipe_2026_10_31`:
  apply window opens 2026-10-27 18:00 IST (end unchanged), data cutoff
  2026-10-28, S3 scope adds the market-data tables under
  `rebuild-2026-10-22/` (keep-list tables there kept) and the three
  quarantine prefixes, old-root snapshot delete refused before 2026-10-28
  16:30 IST. Terraform role `tv-prod-wipe-2026-10-31`: deletes from
  2026-10-27T12:30Z, dated-key conditions before 2026-10-28, the new
  prefixes, snapshot delete from 2026-10-28T11:00Z, expiry unchanged.
  - Files: (originally crates/app/src/wipe_2026_10_31.rs and crates/app/src/bin/wipe_2026_10_31.rs; both deleted 2026-10-29 after the 28 Oct run, commit 72f55c66b, with the role file and workflow below)
    crates/app/src/wipe_box.rs (cutoff), deploy/aws/terraform/wipe-2026-10-31.tf,
    .github/workflows/wipe-2026-10-31.yml (text only, budgets unchanged)
  - Tests: the tool's date and verdict tests moved to the new dates, plus
    test_regression_wipe_never_touches_data_dated_2026_10_28_or_later,
    test_snapshot_delete_refused_before_wednesday_close,
    test_rebuild_prefix_keeps_keep_list_tables, and the terraform cross-check

### PR N — owner Quote 44: stop the daily instrument_lifecycle write; daily instrument snapshots to the cold bucket (app, storage, docs) — 2026-10-28

Approved by: owner Quote 44 (2026-10-28), recorded in the daily-universe rule file (full text) before any code.

- [x] N1 (app, storage) Stop the daily `instrument_lifecycle` /
  `instrument_lifecycle_audit` write; delete the writer and the storage
  helpers only it used; both tables stay on every keep list, frozen.
  - Files: crates/app/src/dhan_universe.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/storage/src/instrument_lifecycle_persistence.rs, crates/storage/src/lib.rs, crates/storage/src/lifecycle_reconciler.rs
  - Tests: no_production_code_writes_the_frozen_lifecycle_tables, no_production_code_in_app_or_storage_names_a_route_into_the_frozen_tables, strip_cfg_test_items_keeps_code_after_a_test_module, no_questdb_write_runs_before_the_mapping_artifact
- [x] N2 (app) Copy each morning's dated artifact files to
  `instrument-snapshots/<date>/` in the cold bucket, verified, off the boot
  path, one bounded pass at a time with a queued rerun; the 7-day sweep deletes
  a file (and a `.json.tmp` leftover) only after a verified copy exists.
  - Files: crates/app/src/instrument_snapshot_upload.rs, crates/app/src/dhan_universe.rs, crates/app/src/main.rs, crates/app/tests/universe_boot_race_guard.rs
  - Tests: test_run_snapshot_pass_copies_verifies_and_marks_then_skips_without_network, test_run_snapshot_pass_sends_different_bytes_to_a_sidecar_never_over_the_first, test_run_bounded_snapshot_pass_ends_a_hung_pass_as_a_counted_failure, test_run_snapshot_pass_stops_after_three_s3_timeouts_in_a_row, test_drive_snapshot_passes_runs_once_more_for_a_request_during_a_pass, test_claim_or_queue_pass_queues_a_rerun_and_counts_the_skip, test_sweep_stale_artifacts_in_keeps_an_old_artifact_with_no_verified_copy, test_sweep_artifacts_after_verified_copies_counts_the_held_files, the_snapshot_copy_uses_the_configured_cold_bucket
- [x] N3 (app) The 31 Oct wipe keeps every object under `instrument-snapshots/`.
  - Files: (crates/app/src/wipe_2026_10_31.rs, deleted 2026-10-29 after the 28 Oct run, commit 72f55c66b)
  - Tests: (test_classify_s3_key_keeps_every_instrument_snapshot, deleted 2026-10-29 with the tool)

### PR EX — owner 2026-10-28: the daily expiry check (app, storage, common, aws-lambdas, docs)

Approved by: owner 2026-10-28, "go ahead and add the daily expiry check" (a guarantee, with daily proof, that only the CURRENT expiry of each underlying is subscribed).

- [x] EX1 (app, storage, common) Two layers. Subscribe time: after
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/app/src/expiry_scope_check.rs::enforce_subscribe_expiry_scope (called from dhan_contract_universe.rs), option_labels_from in dhan_contract_universe.rs, expiry_scope_audit table + crates/app/src/expiry_scope_check_tests.rs on origin/main (present at graf
  `select_contract_universe`, `enforce_subscribe_expiry_scope` recomputes each
  underlying's nearest real expiry from the day's contract file (a pass
  separate from the selector) and REFUSES any selected contract that is
  expired, on another expiry, or unknown, with one coded `EXPIRY-SCOPE-01`
  line. Daily at 15:50 IST: today's distinct option contracts in `candles_1m`
  judged against the same table, one `expiry_scope_audit` row (`clean` /
  `violation` / `partial`), at once when the process starts after 15:50 on a
  trading day. "Current" is judged per selector bucket (segment, index or
  stock option, underlying as the file spells it), so the check cannot refuse
  a contract the selector rightly picked. Also fixes the 2026-10-28 naming gap
  (HAVELLS-23Nov2026-1260-CE, security_id 114816, NULL `contract`): the attach
  replaced the boot's full candle-name table with the 25,000-capped ranking
  table, so a contract an earlier attach subscribed (the socket keeps it) lost
  its name; the attach now names every option row of the day's file
  (`option_labels_from`), as the boot does. Review fixes (same day): the
  daily read first waits (≤ 300 s) for the cross-check's three live-final
  barriers (`dhan_live_crossverify_boot::live_side_readiness`) and is never
  `clean` when they did not hold; a stored candle with no name makes the day
  `partial` (`unlabelled_rows`); an id the file lists on two different
  contracts is refused at subscribe time and unjudged daily; the name is
  compared on underlying, expiry, strike and leg; legs are counted exactly as
  the selector counts them (id 0 included); the subscribe refusal logs once
  per day per refused set; the audit row is written up to 3 times with the
  DDL re-run first; the attach's O(rows) passes run through `off_worker`.
  - Files: crates/app/src/expiry_scope_check.rs, crates/app/src/expiry_scope_check_tests.rs, crates/app/src/dhan_contract_universe.rs, crates/app/src/dhan_live_crossverify_boot.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/storage/src/expiry_scope_audit_persistence.rs, crates/storage/src/lib.rs, crates/storage/src/partition_manager.rs, crates/storage/tests/ilp_overflow_bound_guard.rs, crates/common/src/error_code.rs, crates/common/tests/error_code_alarm_coverage_guard.rs, crates/common/tests/error_code_paging_decision_guard.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, docs/error-runbooks/expiry-scope-error-codes.md, .claude/triage/error-rules.yaml, CLAUDE.md
  - Tests: test_parse_contract_label_keeps_a_hyphenated_underlying_whole, proptest_parse_contract_label_round_trips_the_renderer, test_build_expiry_index_skips_a_thin_stub_and_picks_the_real_chain, test_build_expiry_index_counts_the_expiry_day_itself_as_current, test_build_expiry_index_on_yesterdays_file_finds_nothing_current, test_check_selected_expiries_refuses_off_expiry_expired_unknown_and_the_stub, test_enforce_subscribe_expiry_scope_removes_and_counts, proptest_selector_output_always_passes_the_expiry_scope_check, test_classify_candle_contracts_the_havells_unlabelled_candle_counts_once, test_classify_expiry_scope_every_combination, test_main_wires_spawn_expiry_scope_check, test_the_daily_check_runs_on_its_own_task_never_the_frame_drain, test_the_attach_refuses_before_it_names_or_dials, test_expiry_scope_audit_ddl_statements_self_heal_every_column_and_never_drop, test_build_expiry_index_marks_a_duplicate_key_on_two_expiries_ambiguous, test_build_expiry_index_a_duplicate_key_on_one_contract_is_not_ambiguous, test_build_expiry_index_counts_an_id_zero_leg_like_the_selector, test_classify_candle_contracts_a_name_with_the_wrong_strike_or_leg_is_a_mismatch, test_refusal_fingerprint_dedupes_one_set_per_day, test_readiness_reason_is_clean_only_when_final_and_applied, test_classify_expiry_scope_a_live_side_not_final_is_partial_but_a_violation_still_wins, test_live_side_readiness_is_never_ready_without_a_drained_seal_writer, test_build_expiry_index_keeps_index_and_stock_buckets_apart, test_build_expiry_index_uses_the_underlying_as_the_file_spells_it, test_expiry_index_current_expiry_of_and_current_expiry_by_name, test_classify_candle_contracts_a_malformed_second_name_is_never_clean, test_classify_candle_contracts_hyphenated_underlying_name_only_is_judged, test_secs_until_expiry_scope_check, test_ymd_of_edges, test_option_labels_from_keys_exactly_as_a_candle_row_probes, test_regression_attach_publishes_every_option_name_uncapped

- [x] S1 (core, app) Silence detector out of slots (live 2026-10-28,
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/app/src/dhan_feed_stack.rs:3216 self.detector.observe_tracked(obs) on replay; tests tick_gap_detector.rs::test_observe_tracked_never_assigns_a_slot_and_never_counts_a_refusal and dhan_feed_stack.rs:28071 a_wal_replay_cannot_use_up_the_silence_detector_s
  RISK-GAP-03 "ran out of slots"): the WAL replay folds frames from earlier
  sessions through `TickGapDetector::observe` before the contracts attach,
  every replayed contract takes a slot for the rest of the process, and the
  live contracts seeded afterwards are refused. A replay now calls
  `observe_tracked` (refreshes a key that already holds a slot, never
  assigns one, a skip is not a refusal); the live path is unchanged.
  - Files: crates/core/src/pipeline/tick_gap_detector.rs,
    crates/app/src/dhan_feed_stack.rs
  - Tests: test_observe_tracked_never_assigns_a_slot_and_never_counts_a_refusal,
    test_observe_tracked_replay_cannot_starve_the_live_universe_of_20519,
    a_wal_replay_cannot_use_up_the_silence_detector_slots_of_the_live_universe

- [x] OE1 (done: `order_update.rs`, `order_update_connection.rs`, branch order-evt-hollow) (core) ORDER-EVT-02 "hollow order updates", 18 live lines.
  Assumed cause (not Verified, no live excerpt available): the parser read the other casing
  of only seven fields, so a frame with camelCase order keys (`orderNo`, `status`,
  `securityId`) decoded with every identity field empty. The 2026-08-25 rows had `mkt_type`
  filled, which the old parser read only from PascalCase, so they do not fully fit this
  cause; ORDER-EVT-02 stays open until a captured excerpt confirms it. Fix: both casings of
  every field and of the wrapper; null field = absent except a fill field (null or empty
  quantity / filled quantity / price still fails loud); exact number/string coercion, ids
  integral only; every unreadable frame (hollow, or no order number with a foreign `Type`)
  stays ORDER-EVT-02 at ERROR with `msg_type` and is still broadcast and audited.
  - Files: crates/core/src/parser/order_update.rs, crates/core/src/parser/mod.rs,
    crates/core/src/websocket/order_update_connection.rs,
    docs/error-runbooks/order-update-events-error-codes.md, CLAUDE.md (O(1) row)
  - Tests: test_field_table_covers_every_order_update_field,
    test_parse_order_update_all_camel_case_frame_decodes_like_pascal,
    test_every_single_field_missing_or_null_still_parses,
    test_traded_update_with_blank_fill_fields_fails_loud,
    test_is_hollow_order_update_all_identity_permutations,
    test_unreadable_order_frame_type_verdicts, test_fix_for_field_coercions,
    prop_any_field_subset_and_casing_decodes,
    test_unreadable_order_frame_type_verdict_pages_and_still_broadcasts,
    test_live_hollow_shapes_parse_or_page

### PR DT-small — 2026-10-28 three drain waits over 1 ms (app, storage, trading)

- [x] DT-small (app, storage, trading) Three confirmed causes of a frame waiting
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/app/src/dhan_feed_stack.rs SEED_STEP_INSTRUMENTS + seed_step_tests.rs; crates/storage/src/depth_persistence.rs DepthLayout::row_buffer_presize_bytes; LiveIngest::with_fold_capacity in dhan_feed_stack.rs / multi_tf_aggregator.rs on origin/main. Book-row 
  more than 1 ms on the frame drain (hostile review, 2026-10-28):
  DT-A1 the late-attach seed arm seeded a ~22,000-contract batch in one arm;
  now it queues the batch (a move) and the idle arm seeds
  `SEED_STEP_INSTRUMENTS` (512) per step, queue pre-sized to
  `SEED_QUEUE_BATCHES` (8), arm gated on room. DT-A2 the depth row buffer had
  no pre-size; now `DepthLayout::row_buffer_presize_bytes` (4 MiB level,
  9 MiB book) at construction and after a spare-less hand-off (the flush arm,
  or the depth size trigger inside the frame arm, so one allocation per
  spare-less hand-off can land on the frame path), like the tick writer's K6. DT-A6 the live fold was sized at the
  boot-time spot count, so the ~866th instrument moved the slot table and
  rehashed the index inside a frame; now `LiveIngest::with_fold_capacity(AGGREGATOR_MAX_SLOTS)`
  at the boot site (67.1 MiB of address space measured, committed as slots
  are written; the grow-once path already reserved the same ceiling).
  - Files: crates/app/src/dhan_feed_stack.rs, crates/storage/src/depth_persistence.rs,
    crates/trading/src/candles/multi_tf_aggregator.rs, CLAUDE.md
  - Tests: test_queue_seed_batch_and_step_seed_are_bounded_per_call,
    test_seed_queue_has_room_refuses_past_the_bound_and_never_grows,
    the_drain_has_a_seed_arm_that_does_not_outrank_frames (extended),
    test_with_fold_capacity_and_fold_slot_capacity_at_the_ceiling,
    test_slot_capacity_at_the_ceiling_never_reallocates_while_the_universe_fills,
    test_regression_depth_row_buffer_is_presized_and_never_regrows_on_append,
    test_row_buffer_presize_bytes_per_layout,
    test_step_idle_work_seeds_before_the_catch_up_sweep_then_finishes_it,
    a_depth_spare_of_another_protocol_is_never_installed (strengthened)

### Not in this plan (blocked by a rule, need their own dated quote)

- Shipping `tv_dhan_token_publish_total` / `tv_dhan_shared_token_adoption_total`
  to CloudWatch with an alarm: a new page needs a dated noise-lock row first.
- Skipping the 06:05 Lambda mint while a drain hold is fresh: changes the sole
  minter's schedule contract (token-minter §10), owner decision.
- Raising the root disk throughput back above 125 MiB/s: Quote 31 REJECTs it
  without a fresh dated quote (live: disk at the 125 MiB/s ceiling all
  session since the 21 Oct cut; Quote 32 step 2's "after one depth-off session
  peaks under 100 MiB/s" was not met: 21 Oct averaged 191 MiB/s).
- The REST stack re-trying after its lock patience (L3 5b, reverted).
- The `ticks` designated timestamp (M1 root cause): repeat quotes keep their old trade time, so most commits insert behind newer rows and QuestDB rewrites partitions (about 51 KB written per tick). Stamping repeat quotes with their receipt time, or moving them to a receipt-stamped table, changes the data-integrity rule for `ts` and needs the owner's dated quote first.

- Frame-silence fast path to `act`: the scope lock REJECTs defaulting to `act`
  without a dated measured row (websocket-connection-scope-lock.md 2026-10-10).
- Uncoded `error!` in `indicator/engine.rs` and `strategy/hot_reload.rs`: §28 frozen area.

### ITEM SC — brutex strategy consumer side (owner brief 2026-10-29, "WHAT TO DO NOW" A–D; no live change)

Approved by: Parthiban, 2026-10-29, the brief "MY DECISIONS (29 Oct 2026). They are final" (rule `brutex-strategy-host-2026-10-29.md`). Design, edge cases, failure modes, tests, rollback and observability for this item are in `docs/architecture/brutex-strategy-contract.md` §2–§5 and in the module headers; summary: pure logic in `crates/trading/src/brutex_host/` (no I/O), a read-only S3 lister/downloader in `crates/storage/src/strategy_recipe_fetch.rs` (List + Get only), the `StrategyEngine` trait with a test double, replay harness naming the first differing bar and field, pre-open swap decision, NDJSON audit; nothing is wired into the live trading path and no order is placed. Rollback: delete the modules (no caller on the live path).

- [x] SC1. Rules + docs (rule file, readonly-lock §1.3, contract doc with crate API and formats, build-access table + ls-remote check)
  - Files: .claude/rules/project/brutex-strategy-host-2026-10-29.md, .claude/rules/project/brutex-readonly-lock-2026-07-18.md, docs/architecture/brutex-strategy-contract.md
  - Tests: (docs only)
- [x] SC2. Recipe/manifest parse + sha256 verify + version/snapshot selection + gates + replay harness + swap decision + audit, pure, in crates/trading
  - Files: crates/trading/src/brutex_host/mod.rs, crates/trading/src/brutex_host/*.rs, crates/trading/Cargo.toml
  - Tests: test_manifest_hash_mismatch_refuses_and_keeps_previous, test_missing_file_refuses, test_version_gap_picks_newest_and_logs_gap, test_empty_candle_file_refuses, test_one_bar_file_replays, test_signal_mismatch_on_last_bar_names_bar_and_field, test_two_faults_at_once_report_the_first_check_that_fails, test_may_swap_and_apply_only_before_the_open_on_a_trading_day
- [x] SC3. Read-only S3 fetch (List + Get) into a local staging folder, in crates/storage
  - Files: crates/storage/src/strategy_recipe_fetch.rs, crates/storage/src/lib.rs
  - Tests: test_fetch_strategy_never_calls_a_write_api (source scan), test_plan_download_picks_newest_version_params_history_and_newest_universe
- [x] SC4. Dry run on a fixture recipe (a `strategy-dry-run --dir` app subcommand that loads, verifies, gates and replays a fixture with the test double, printing the audit lines)
  - Files: crates/app/src/strategy_dry_run.rs, crates/app/src/main.rs, crates/trading/src/brutex_host/fixture.rs
  - Tests: test_dry_run_on_fixture_accepts, test_dry_run_on_tampered_fixture_refuses

### ITEM SP — the sealed-candle path under 1 µs per seal (owner directive 2026-10-30; storage)

Approved by: Parthiban, 2026-10-30 ("every in-memory step must take under 1 microsecond at p99, proven by benches that fail the build if it slips, with identical output; use only max"). Scope: what happens to a sealed candle after the fold produces it, in `crates/storage` only (the fold, `crates/trading/src/candles`, belongs to another session). Design: measure each per-seal step with a new Criterion bench, fix what is over 1,000 ns or allocates, keep the ILP bytes identical. Edge cases: a ring that already holds seals is never prefaulted; a refused row still rewinds to its marker; the `contract` name is looked up once per row by the caller. Failure modes: an invalid constant column name would reach QuestDB unchecked (test runs the library check over every name and a source scan refuses a literal); the reused drain buffer is cleared on every return path. Rollback: revert the commit (no schema, config or wire change). Observability: the bench prints p50/p99/p99.9/max per step; no new metric.

- [x] SP1. `seal_path` Criterion bench for the hand-off, take + ring push, row build, ILP append (with and without contract names), ring pop + append, ledger probe hit and miss, with its own p99 gate against the new `seal_path` budget (1,000 ns) for the sub-µs steps and `seal_ilp` (2,500 ns, measured ceiling, NOT the 1 µs target) for the three ILP-append steps
  - Files: crates/storage/benches/seal_path.rs, crates/storage/Cargo.toml, quality/benchmark-budgets.toml, CLAUDE.md
  - Tests: every_latency_budget_reaches_at_least_one_benchmark, claude_md_states_the_real_budget_key_count
- [x] SP2. The live drain reuses one rescue buffer (`drain_once_reusing`, runner `drain_scratch`)
  - Files: crates/storage/src/seal_writer_task.rs, crates/storage/src/seal_writer_runner.rs
  - Tests: test_drain_once_reusing_keeps_its_scratch_capacity_across_cycles
- [x] SP3. The production ring is prefaulted at construction (`prefault_ring`)
  - Files: crates/storage/src/seal_absorption.rs
  - Tests: test_prefault_ring_writes_every_slot_and_leaves_the_ring_empty, test_production_pipeline_is_prefaulted_at_construction
- [x] SP4. Constant column names skip the per-call questdb-rs check; the delay text skips `fmt`; bytes identical
  - Files: crates/storage/src/shadow_candle_writer.rs, crates/storage/src/delay_render.rs
  - Tests: proptest_write_row_is_byte_identical_to_the_validated_form, test_every_candle_ilp_column_name_passes_the_questdb_check, test_write_row_passes_only_named_constants_to_the_unchecked_names, proptest_render_delay_into_matches_the_fmt_version_byte_for_byte, test_render_delay_into_matches_the_fmt_version_at_every_edge
- [x] SP5. DHAT: the whole per-seal path allocates nothing
  - Files: crates/storage/tests/dhat_seal_per_seal_path.rs
  - Tests: dhat_the_per_seal_path_after_the_fold_never_allocates
- [x] SP6. Review fixes: the candle ILP buffer is presized and written once at construction (no regrowth on the append); a p99 tail miss defers to a step after the Criterion baseline save
  - Files: crates/storage/src/shadow_candle_writer.rs, crates/storage/benches/seal_path.rs, crates/app/benches/feed_drain.rs, .github/workflows/bench.yml, crates/common/tests/shell_budget_guard.rs, crates/storage/tests/bench_tail_gate_defer_guard.rs
  - Tests: test_candle_ilp_buffer_presize_covers_a_full_drain_of_full_rows, test_presized_buffer_keeps_capacity_through_clear_and_writes_no_rows, both_benches_print_the_marker_and_exit_unless_deferred, bench_yml_defers_and_fails_after_the_baseline_save, workflow_run_lines_never_grow
- [x] SP7. The candle row through #2163's own ILP encoder, behind `[tick_storage] own_ilp_encoder` (default off): `IlpLine` gains `column_str` (the library's quoted escape), the candle writer's buffer and sender become `TickRowBuffer` / `TickIlpSender`, byte-identical to the validated library form, zero allocation; own-encoder steps held to `seal_path` = 1,000 ns at p99 (measured p99 780 to 825 ns)
  - Files: crates/storage/src/tick_ilp.rs, crates/storage/src/tick_ilp_tests.rs, crates/storage/src/shadow_candle_writer.rs, crates/storage/src/seal_writer_runner.rs, crates/app/src/main.rs, crates/storage/benches/seal_path.rs, crates/storage/tests/dhat_seal_per_seal_path.rs
  - Tests: proptest_own_encoder_candle_rows_are_byte_identical_to_the_validated_form, test_own_encoder_writer_appends_the_same_bytes_as_the_library_writer, test_flush_error_is_connection_matches_each_encoder, test_own_encoder_test_writer_flush_fails_and_keeps_rows, test_column_str_matches_the_library, test_column_str_before_table_is_refused_like_the_library, dhat_the_per_seal_path_after_the_fold_never_allocates

### Muhurat 2026-11-08 (Sunday) — the weekday-only protections

Approved by: Parthiban, 2026-10-30 ~12:00 IST, "go ahead and fix the muhurat risk dude" (recorded as `daily-universe-scope-expansion-2026-05-27.md` Quote 49 and noise lock §2.15). Design: `[[trading.muhurat_trading_dates]]` in `config/base.toml` gains the session times and becomes the one source (calendar `is_session_day`, `muhurat_session_secs`); terraform's copy is pinned equal; the workflow guards read the date from the same file; the liveness gate gets dated open/close rules. Edge cases: an ordinary Sunday and a weekday holiday stay closed; times empty = box not started (unchanged); an evening session must fit 18:00–19:30 (build check); the did-it-run alarms are never armed on a weekend. Failure modes: config file missing in a guard job reads "not Muhurat" (fail-open), so every guard job checks the file out and a ratchet pins it; reported times wrong: the box still runs from start − 60 min and the arming offset absorbs a later first tick. Rollback: revert the PR (no data or schema change). Observability: no new page; the gate Lambda logs its armed list.

- [x] MU1. Calendar session times + session-day check + capture-window build check (crates/common)
  - Files: config/base.toml, crates/common/src/config.rs, crates/common/src/trading_calendar.rs, crates/common/src/muhurat.rs, crates/common/tests/muhurat_session_calendar.rs, crates/common/tests/config_round_trip.rs, crates/common/benches/calendar.rs, crates/app/tests/pipeline_smoke.rs
  - Tests: test_is_session_day_sunday_muhurat_with_its_times, test_muhurat_session_secs_ordinary_sunday_and_weekday_holiday_stay_closed, test_muhurat_on_a_weekday_holiday_is_a_session_day, test_malformed_session_times_refuse_the_calendar, every_configured_muhurat_session_is_inside_the_capture_windows, session_capture_windows_accept_afternoon_and_evening_sessions
- [x] MU2. Terraform times pinned to the config; liveness gate armed on the Muhurat date without the weekday did-it-run alarms (crates/aws-lambdas, terraform)
  - Files: deploy/aws/terraform/variables.tf, deploy/aws/terraform/market-hours-liveness-alarm.tf, crates/aws-lambdas/src/market_hours_gate.rs, crates/aws-lambdas/tests/muhurat_window_wiring_guard.rs
  - Tests: terraform_session_times_equal_the_app_calendars_times, each_muhurat_date_arms_and_disarms_the_liveness_gate, test_alarms_to_open_muhurat_event_leaves_the_skipped_alarms_disarmed, test_alarms_to_open_never_widens_the_list
- [x] MU3. Every workflow market-hours guard refuses the whole Muhurat date (workflows)
  - Files: .github/workflows/deploy-aws.yml, .github/workflows/terraform-apply.yml, .github/workflows/aws-control.yml, .github/workflows/downsize-instance.yml, .github/workflows/emergency-fs-recover.yml, .github/workflows/wipe-log-streams.yml, crates/common/tests/muhurat_workflow_freeze_guard.rs, crates/common/tests/aws_infra_wiring.rs
  - Tests: every_weekday_market_check_also_closes_on_a_muhurat_date, every_guard_job_has_the_calendar_file

### ITEM DASH — F&O stocks price movers on the dashboard (api; 2026-10-30)

Requested: owner brief relayed to this session on 2026-10-30 ("yes add the fno stocks page to dashboard dude"). The brief reached the session as an automated notification, so the owner's approval of the item and of the dashboard script growth is to be confirmed on the PR. Design: one read-only endpoint `GET /api/fno-stocks` (bearer-gated, on the shared public rate limiter, 2 s single-slot cache) runs ONE bounded QuestDB query in session only (`LATEST ON ts PARTITION BY security_id, segment` over the last 15 min of `ticks`, `segment = 'NSE_EQ'`, `feed = 'dhan'`, ids from today's F&O underlying list); the list file is read once per IST date. Change is against `ticks.close` (the previous session's close on Quote/Full packets); value is an estimate (volume x avg price). The dashboard gets one section in its existing script (no new tag, no new page). Edge cases: market closed, list missing, empty result, NULL/zero/NaN previous close, an id in two segments, QuestDB timeout or error, stale newest row. Failure modes: every failure is a named status, never an empty "no movers"; only `live` is shown as live. Rollback: revert the PR (no config, no table, no alarm). Observability: `tv_api_cache_hits_total{endpoint="fno_stocks"}`; the status field.

- [x] DASH1. Endpoint, cache, route, page section, writer/reader pin
  - Files: crates/api/src/handlers/fno_stocks.rs, crates/api/src/handlers/mod.rs, crates/api/src/state.rs, crates/api/src/lib.rs, crates/api/src/handlers/dashboard_page.rs, crates/app/src/dhan_universe.rs
  - Tests: test_build_fno_stocks_sql_is_bounded_keyed_and_constant, test_empty_result_is_no_data_not_live, test_one_row_is_live_with_change_and_value, test_zero_and_nan_prev_close_give_no_change, test_rows_sort_by_change_pct_with_no_change_last, test_same_security_id_in_two_segments_keeps_only_nse_eq, test_questdb_timeout_is_unreachable, test_fno_stocks_route_requires_the_bearer_token, test_get_fno_stocks_cache_hit_skips_the_query, test_dashboard_page_has_the_fno_stocks_movers_section, test_fno_list_path_tag_and_shape_match_the_dashboard_reader
- [x] DASH2. Raise the dashboard's JS budgets in `browser_surface_and_toolchain_guard.rs` (235 → 301 lines, 8,781 → 12,194 bytes) after the owner's dated note is recorded in `rust-only-forever-lock-2026-07-19.md` (that guard requires the note first). Note recorded as §0.15 by the coordinator session (commit b06c382); numbers raised to the measured sizes.
  - Files: crates/common/tests/browser_surface_and_toolchain_guard.rs, docs/claude-rules-full/project/rust-only-forever-lock-2026-07-19.md, .claude/rules/project/rust-only-forever-lock-2026-07-19.md
  - Tests: javascript_volume_inside_script_tags_only_shrinks, javascript_bytes_inside_script_tags_stay_under_the_ceiling

### ITEM O1S — per-event O(1) / allocation sweep outside the owned files (storage, core, api; 2026-10-30)

Requested: owner, 2026-10-30, relayed by the coordinator session ("O(1) at p99 everywhere", "use only max"). Scope: find every per-event path (tick, frame, seal, order, request, alert) that is not O(1) or allocates and is not in CLAUDE.md's non-O(1) table; fix it in files no other session owns with byte-identical output, else add an honest row. No new page, alarm, EMF name, config switch or cost change. Design, failure modes, rollback and observability for these edits follow the plan sections below: each fix is local, keeps every outcome and written byte unchanged, and reverts with one commit.

Reconciliation 2026-10-31: the current base already keeps the rescue scratch buffer through `drain_once_reusing` / `drain_scratch` and prefaults the production ring. Preserve those canonical paths and their existing tests, add this branch's episode accounting and comparison assertions, and retain the original branch history. Validation on 2026-10-31: 319 distinct focused storage/core/API/common cases passed, including the seal and Telegram DHAT ratchets; each of five isolated negative controls failed its intended assertion and passed after exact restoration. The restored absorption/coalescer modules then passed 70 repeated cases, and workspace all-targets Clippy passed with warnings denied. These repeated cases are not added to the distinct total. The live-flush rearm requires a nonzero pending-row count before a successful synchronous HTTP send: refused-only empty flushes and failed nonempty flushes leave the episode open. HTTP acceptance does not prove WAL application, power-loss durability or recovery of the failed disk tier. No new timing measurement was performed; committed-head full tests, normal publication gates and CI remain pending.

- [x] O1S1. Seal escalation fault path: constant record length for the floor, per-episode spill/DLQ failure lines (`FailureEpisode`), literal blind-probe label; seal writer keeps its rescue buffer across cycles (`drain_once_reusing`)
  - Files: crates/storage/src/seal_absorption.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/seal_writer_runner.rs
  - Tests: test_failure_episode_opens_once_and_closes_with_its_count, test_repeated_spill_failures_keep_every_outcome_and_latch_one_episode, test_floor_payload_constant_equals_the_serialised_record_length, test_blind_probe_tier_label_literal_matches_the_const, test_drain_once_reusing_matches_drain_once_and_reuses_its_buffer, test_note_clean_flush_ends_an_episode_so_the_next_failure_logs_again, test_live_clean_flush_rearms_failure_episodes_through_the_production_drain, test_refused_only_live_flush_keeps_failure_episodes_open, test_failed_nonempty_live_flush_keeps_failure_episodes_open, test_spill_recovery_ends_the_dlq_episode_so_a_later_double_failure_logs
- [x] O1S2. Telegram coalescer renders a body only when the bucket keeps it, one entry match instead of clone-per-fold (crates/core)
  - Files: crates/core/src/notification/coalescer.rs
  - Tests: test_payload_rendered_only_while_the_bucket_keeps_samples, test_sample_cap_at_10
- [x] O1S3. `require_bearer_auth` borrows the request path; `classify_auth_response` comment corrected (crates/api, crates/core)
  - Files: crates/api/src/middleware.rs, crates/core/src/websocket/order_update_connection.rs
  - Tests: test_classify_auth_response_dhan_error_code, test_classify_auth_response_error_code_without_message
- [x] O1S4. CLAUDE.md O(1) table: nine new rows plus the `active_order_count` correction; owned-file findings recorded as proposals
  - Files: CLAUDE.md
  - Tests: every_rs_file_named_in_claude_md_table_exists

### ITEM MOV1 — Stocks movers show the ended session's stored prices after the close (2026-11-03)

Requested: owner, 2026-11-03 ("in top movers we should always see the data ... which ever data is completely available in live AWS server should be at least allowed to be displayed"), design approved on the decision card "Approve, build it". This PR is step 1 (server on). Step 2 (a daily S3 file so the page works while the server is off, plus a date/time picker) is a later PR under the same approval.

- [x] MOV1a. After the close, `/api/fno-stocks` and `/api/stock-movers` read the session that just ended (`[09:15, min(now, 15:40)]` IST) instead of returning an empty `closed`; status stays `closed`, `market_open` false; before 09:15 or on a day with no rows it stays empty `closed`; query failures keep their own status
  - Files: crates/api/src/handlers/fno_stocks.rs, crates/api/src/handlers/stock_movers.rs, crates/common/src/operator_stock_movers_wire.rs, crates/common/src/operator_movers_wire.rs, crates/aws-lambdas/src/operator_control_console.html, crates/aws-lambdas/src/operator_control.rs
  - Tests: test_closed_market_shows_the_ended_sessions_stored_prices, test_closed_market_with_no_rows_reads_closed_not_no_data, test_closed_market_failure_stays_a_failure_and_never_reads_open, test_closed_session_window_bounds, test_closed_sql_carries_the_upper_bound_and_live_sql_does_not, closed_stale_partial_empty_and_query_failure_remain_distinct, console_html_content_pin
- [x] MOV1b. Date and IST time selection on Stocks → Price Movers (owner 2026-11-03: "existing data … with available dates and times for selection"): the movers filter gains optional `as_of` (`YYYY-MM-DDTHH:MM`, shape-checked on the wire, calendar-parsed by the API, 400 when not a real minute); a chosen minute is always a stored-session read (`closed`, `market_open` false, window `[that day 09:15, min(at, that day 15:40)]`, that day's lists); the page adds a date input (min 2026-11-02) and a time input (empty = 15:30); JS bytes 34,530 → 34,714 under rust-only lock §0.18
  - Files: crates/common/src/operator_stock_movers_wire.rs, crates/api/src/handlers/fno_stocks.rs, crates/api/src/handlers/stock_movers.rs, crates/aws-lambdas/src/operator_control_console.html, crates/aws-lambdas/src/operator_control.rs, crates/common/tests/browser_surface_and_toolchain_guard.rs, docs/claude-rules-full/project/rust-only-forever-lock-2026-07-19.md, .claude/rules/project/rust-only-forever-lock-2026-07-19.md
  - Tests: test_valid_as_of_shape_accepts_only_a_full_ist_minute, chosen_minute_reads_the_stored_session_even_while_the_market_is_open, console_html_content_pin, javascript_bytes_inside_script_tags_stay_under_the_ceiling

### ITEM ILP1 — cold-path ILP writers pin the protocol so a slow QuestDB at boot cannot leave them dead all day (2026-11-03)

Found live 2026-11-03: `ws_event_audit` (19:19 IST) and `feed_gap_audit` (17:21 IST) logged "QuestDB unreachable — buffering locally" at construction. Their conf had no `protocol_version`, so `Sender::from_conf` read QuestDB's `/settings` while building; it timed out, the writer kept `sender: None`, and `flush` bails for the rest of the process. Design: pin `protocol_version=1;` in the seven storage confs that lack it (the tick, depth, order and latency writers already pin it), so building makes no network call and a slow QuestDB is a retried flush error with rows retained (bounded by `ilp_overflow`). Edge cases: the disconnected buffer was already V1, so a pinned V1 sender never mismatches it; these tables hold no array columns, so V1 text doubles carry the same values. Failure modes: QuestDB down keeps flush failing and retrying, never a silent drop beyond the existing overflow bound. Rollback: revert; behaviour returns to probe-at-build. Observability: unchanged (existing flush-error logs and `ilp_overflow` counters).

- [x] ILP1. Pin `protocol_version=1;` in the seven storage ILP confs without it, plus a source-scan guard and a no-network build test
  - Files: crates/storage/src/ws_event_audit_persistence.rs, crates/storage/src/feed_gap_audit_persistence.rs, crates/storage/src/feed_episode_audit_persistence.rs, crates/storage/src/feed_scoreboard_persistence.rs, crates/storage/src/ws_connection_daily_persistence.rs, crates/storage/src/tick_conservation_audit_persistence.rs, crates/storage/src/table_storage_probe.rs, crates/storage/tests/ilp_conf_pins_protocol_guard.rs
  - Tests: every_ilp_http_conf_in_storage_pins_the_protocol_version, a_pinned_conf_builds_a_sender_without_reaching_questdb

## Design

PR A: a tiny clock (`UnbackedDepthClock`, Option<tokio Instant>) owned by the
drain. Each frame arm pass reads `has_unbacked_pending()` (one bool). While false
the clock is cleared; while true it starts once, and when `FLUSH_INTERVAL` has
passed the frame arm calls `flush_depth` and restarts it. The timer arm keeps its
own 500 ms check, so whichever arm runs first hands the rows on. No new task, no
lock, no allocation.

PR J: each fix keeps the existing tiers and only closes a gap: the rescue deferral asks the WAL fate table (one atomic load) before trusting replay; the shutdown drain is a bounded try_recv loop; ensures reuse spawn_ensure_until_keyed; core limits reuse websocket_config; guards are source scans.

PR K: each fix keeps the existing tiers: replay classification and streak stop are pure functions; the WAL sync failure reuses the existing lost mark; the silence spacing reuses the existing per-kind CAS; verdict counters are pre-resolved handles.

PR M: every item starts from a live measurement and ends with a before/after number; fixes reuse existing tiers.

PR DT-small: each fix moves work off a frame, never adds any: the seed batch rides the existing idle arm (`consume_budget`, last in the biased select) as a bounded step before the catch-up seal step; the depth buffer reuses the K6 reserve-at-hand-off shape (for depth the hand-off can run inside the frame arm, after the frame that tripped the size trigger: one allocation per spare-less hand-off there, never per row); the fold is built at the ceiling the grow-once path already reserved, with the same builder shape as `with_detector_capacity`.

PR L: each fix reuses an existing mechanism: the owed close code is already stored in `pending_close`; the seal floor reuses `classify_spill_floor`; the Muhurat gate reuses the writers' Muhurat flag; workflow guards reuse the deploy-aws IST check; budget distrust widens an existing day-1 rule.

PR N (Quote 44): the rider asks for a snapshot pass on its own task after each successful build; the pass lists data/instrument-cache, uploads every dated .json with no matching marker through raw_frame_upload::upload_file (gzip, conditional put, HeadObject verify, marker), and the 7-day sweep inside build_once deletes only marked files. The lifecycle writer and its storage helpers are deleted.

PR EX (design): two layers. The attach refuses an off-expiry contract before it is named, mapped or dialled (fail-closed: a wrong-expiry contract looks healthy and mixes two chains); the 15:50 IST task reads today's distinct option contracts from `candles_1m` (bounded, 100,001 rows, 60 s timeout, 3 reads 120 s apart), judges each contract once on its composite key, and writes one `expiry_scope_audit` row (DEDUP `ts, trading_date_ist, feed`). "Current expiry" is recomputed by its own pass with the selector's rule (smallest expiry >= today with at least 4 legs), so the two can disagree only if one of them is wrong. The bucket mirrors the selector's exactly (index and stock options apart, the underlying untrimmed), because the subscribe-time layer refuses: a looser key would merge two chains and drop a correct contract. A stored name the file does not list carries no class, so it is judged by trimmed name only when every bucket of that name agrees. A process that starts after 15:50 IST on a trading day runs the check at once (one row per run, `ts` in the key). Candle names at the attach come from every option row of the day's file, uncapped, as at boot.

S1: the detector stays sized once at the authorized ceiling
(`AGGREGATOR_MAX_SLOTS`, 25,000, `with_detector_capacity`), which covers the
whole main-feed universe (5 sockets × 5,000). Only the slot ASSIGNMENT moves:
`ingest_tick_at` reads the existing `replaying_wal` flag and calls
`observe_tracked` during a replay, `observe` otherwise. Slots are therefore
taken only by the subscribe set (boot seed + `seed_rx`) and live ticks.

OE1 (ORDER-EVT-02): the order-update parse reads both casings of every `OrderUpdate` field from one table (`ORDER_UPDATE_FIELDS`) pinned to the struct's serialized keys, and of the `Data` / `Type` wrapper; a null field reads as absent, except a fill field (`FILL_CRITICAL_FIELDS`: quantity, filled quantity, remaining quantity, prices), where a null or empty value in either casing still fails the parse loudly so a TRADED update never decodes with a defaulted 0; a value in the wrong JSON type is converted only when it converts exactly, and an order or security id only from an integral number. `unreadable_order_frame_type` decides the ORDER-EVT-02 line: a hollow frame (no order number, status or security id) or a frame with no order number whose `Type` names something other than `order_alert`; it never filters, every frame is still broadcast and audited. All on the order-update read task, cold; one table walk per frame, one extra parse only for a frame with no order number.

## Edge Cases

- No depth sink: `is_some_and` gives false; nothing changes.
- Flush fails or the offload queue is full: the writer keeps the flag; the clock
  restarts, so the next attempt is 500 ms later, never once per frame.
- Rows marked unbacked between flushes keep the oldest start.
- tokio Instant is monotonic; `saturating_duration_since` guards anyway.
- Ring idle: the timer arm still flushes at 500 ms as before.

- PR J: a WAL that has not flushed through a batch (disk full) sends the batch to the inline spill instead of trusting replay; a shutdown ring backlog larger than the budget is counted, never silently dropped.

- PR K: a QuestDB that refuses every line (schema drift) stops the round after 3 quarantines instead of emptying the backlog; a 401/403 is retried, never quarantined; all main-feed sockets silent at once are staggered, one redial per spacing.

- PR M: a session that saturates the disk; a backlog larger than one boot's replay budget; a check that reads rows still in spill.

- PR DT-small: more than 8 seed batches waiting (the arm stops receiving and the 8-deep channel holds the rest; a call anyway seeds inline, never drops); a drain whose catch-up sweep never finishes (seed steps run first, so seeding still ends in at most ceil(n/512) idle steps); a book batch past 8 MiB plus one frame (grows by doubling as before); more than 25,000 instruments (refused and counted as before).

- PR L: a disconnect code stacked behind data at a failed write; a QuestDB that accepts TCP and never answers at exit; a Muhurat session in the evening; Monday 2 November with October's total still showing; a deploy failing at 09:10.

PR N: a file replaced mid-copy (marker no longer matches, copied again next pass); a same-day rebuild with different bytes (sidecar key, warning); an orphan .json.tmp (kept, counted); no bucket resolves (no_bucket counted, nothing swept); a request during a running pass (skipped_busy counted, rerun queued).

PR EX: a hyphenated underlying (`BAJAJ-AUTO`, parsed from the right); a decimal strike; a capped name (malformed, judged from the file); a thin earlier expiry (skipped, as the selector does); the expiry day itself (current); yesterday's file (every contract expired, never clean); one contract stored with and without a name (counted once, unlabelled); two names for one contract (label_mismatch); one good and one malformed name (malformed, never clean); a BSE contract (judged on BSE_FNO); a composite key listed twice on two different contracts (refused at subscribe time, unresolved daily, never clean); the same row listed twice (one contract, judged); a name on the wrong strike or leg (label_mismatch); a 4-leg expiry with an id-0 leg (real, as for the selector); the same refused set on every attach retry (one error line a day); an index and a stock option sharing an underlying name (separate buckets); an underlying spelled with a trailing space (its own bucket, as in the selector); a restart after 15:50 (checks at once); a restart mid-day (the subscribe count reads -1 only if this process never attached that day).

- S1: a replayed tick for a seeded spot still refreshes it (no boot page
  storm, the 2026-08-28 reason for the replay clock); a replayed tick for a
  contract not yet seeded is skipped, so that contract starts NeverTicked at
  its seed, the same as on a boot with no backlog; a live universe above the
  ceiling is still refused and counted (fail-closed kept).

OE1: a frame with both casings keeps the accepted key (as since 2026-07-14); `Type` null, a number or an object is dropped so it never costs the event; a null `TradedQty` / `tradedQty` / `AvgTradedPrice` or an empty one fails loud, a missing one is still a partial update; a value that does not convert exactly (`1.5` for a quantity, `12.5` for an order number, `"ten"`, a bool) still fails loud as `typed_parse_failed`; an oversized or unparseable frame logs an empty `msg_type` and still pages if hollow.

## Failure Modes

- Extra flushes under load: at most one per 500 ms from the frame arm.
- A crash still loses unbacked rows inside the 500 ms window (unchanged, stated).

- PR J: an inline spill that also fails is counted lost (unchanged accounting, now honest).

- PR K: a retried 4xx that never heals keeps the file waiting (counted, not quarantined); a staggered silence redial recovers the pool more slowly (at most 5 × spacing).

- PR M: a fix that moves writes rather than removing them shows up in the next session's EBS bytes.

- PR DT-small: an instrument attached while its batch waits is not yet in the silence detector, so its silence is judged up to ceil(n/512) idle steps later (milliseconds), and the 30 s silence scan, an arm above the idle arm, can run on a part-seeded batch and under-count never-ticked instruments for at most one scan per attach batch; the pre-sized buffers and fold take address space at boot whether or not the session fills them.

- PR L: a lane retry that never gets the lock keeps retrying on a capped backoff (logged per episode); a budget reading distrusted on day 2 pages instead of stopping.

PR N: S3 down or hung (counted failure, pass bounded at 30 min, stops after 3 time-outs in a row, files kept); marker write fails (verified copy held in memory, shared marker counter); a folder entry unreadable (skipped, counted); the console wipes still remove instrument-cache (documented limit, not changed).

PR EX: the contract file is missing (partial, artifact_missing); the read fails three times (partial, read_failed); more rows than the cap (partial, row_cap_hit unless a violation is already proven); the live side not sealed, drained or applied by 15:55 (partial with the barrier's reason; a violation found is still reported); a stored candle with no name (partial, unlabelled_rows); the audit write fails (retried 3 times 60 s apart with the DDL re-run first, then a coded STORAGE-GAP-03 line, the verdict stays in the log); the selector picks a stub or a later expiry (refused, coded line, the rest dials).

- S1: a contract that attaches after a mid-session restart reads NeverTicked
  until its first live tick (before, the replay pre-registered it); the
  K3 verdict counters no longer count replayed ticks of untracked keys.

- OE1: if the camelCase cause is wrong, ORDER-EVT-02 keeps firing at the same rate, now with `msg_type` and the excerpt to write the real fix against. An undocumented frame with no order number is logged and broadcast, never dropped (the order book ignores an unknown order at debug). No frame is kept from the order book or the audit tables.

## Test Plan

Unit and property tests on the clock; the existing source assertion extended to
pin the frame-arm call; the new DHAT test; `cargo test -p tickvault-app --lib`,
`dhat_live_ingest_seam`, source size and scan budget guards, clippy, fmt.

PR J: per-crate `cargo test -p` for storage, app, core, api, common; new self-test rows for every guard; clippy and fmt.

PR K: per-crate `cargo test -p` for storage, app, core; one regression test per item; clippy and fmt.

PR M: per-crate tests plus the next live session's EBS throughput, spill count and cross-check verdict read back read-only.

PR DT-small: `cargo test -p tickvault-trading`, `-p tickvault-storage`, `-p tickvault-app --lib` plus the DHAT drain tests (`dhat_live_ingest_seam`, `dhat_depth_drain`); one test per fix; the next live session read back: `ring_dwell` (max and buckets, 09:00 to 09:15) for A1, which runs in its own select arms outside the `drain_main_frame` timing, and `drain_main_frame` for A2 and A6.

PR L: per-crate `cargo test -p` for core, storage, trading, app, aws-lambdas; restart differential; workflow window pins; clippy and fmt.

PR N: cargo test -p tickvault-app --lib -- instrument_snapshot dhan_universe; the ensure_ddl_boot_wiring_guard and universe_boot_race_guard test binaries; cargo test -p tickvault-storage --lib instrument_lifecycle; cargo test -p tickvault-app --lib wipe_2026_10_31.

PR EX: unit tests for the name parser, the nearest-expiry table, the subscribe check and its mutation, the daily classifier and every verdict combination; proptests (renderer round trip, parser never panics, the real selector's output always passes the check); DDL self-heal and DEDUP-with-feed tests; source scans that main.rs spawns the task, the frame drain never calls it, and the attach refuses before it names. Commands: cargo test -p tickvault-app --lib, cargo test -p tickvault-storage, the changed guard binaries, crates/common tests.

S1: `cargo test -p tickvault-core --lib tick_gap_detector`, the app regression
(replay 25,000 prior-day keys, then seed 20,519, none refused), the existing
detector capacity tests and `dhat_live_ingest_seam`, clippy, fmt.

OE1: `cargo test -p tickvault-core --lib order_update` (parser + connection), the three order-update guard tests in `crates/core/tests/`; every field missing and null one at a time (fill fields must fail), all 8 identity-field permutations, blank fill fields on a TRADED frame, a proptest over random subsets and casings, the verdict over hollow, foreign-typed and readable frames.

## Rollback

Revert the PR: the frame arm loses the extra check; the timer arm's 500 ms flush
still runs whenever it is polled (the pre-PR behaviour).

PR I: revert the PR (no runtime switch, per the 2026-10-20 REJECT row); the
planner then swaps every minute as before.

PR J: revert the merge commit of each sub-branch; no config flag or schema change.

PR K: revert the merge commit of each sub-branch; no config flag or schema change.

PR M: revert the merge commit of each sub-branch.

PR L: revert the merge commit of each sub-branch; no schema change.

PR N: revert the PR. Reverting does NOT restart the lifecycle write lawfully: Quote 44 REJECTs a restart without a fresh dated quote. The snapshot objects already copied stay in S3 (kept forever).

PR EX: revert the commit. The table stays (nothing drops it); with the code gone nothing writes it. The candle names at the attach revert to the capped ranking table, which restores the 2026-10-28 naming gap only.

S1: revert the commit; no config flag or schema change.

OE1: revert the change; no schema, table, config or alarm change.

PR DT-small: revert the commit; no config flag, schema or metric change.

## Observability

No new metric: depth flushes and drops are already counted by the writer and
`depth_dropped`. The fix shortens a window and adds no failure path.

PR W (2026-10-20, PR W review round 4): local `/metrics` only, no CloudWatch
filter, no EMF name, no alarm: `tv_wal_unapplied_pinned_segments` and
`tv_wal_unapplied_pinned_bytes` (after every trim, and since pass 2 after
the boot fold and the backlog guard), `tv_wal_replay_disk_floor_stops_total`
(existing, read with them),
`tv_wal_unapplied_trim_refused_total{reason}`, and, registered at 0 at boot,
`tv_wal_suspect_episodes_total` and `tv_wal_suspect_seconds_total`.
PR I: one new label value, `outcome="min_hold"`, on the existing local
`tv_depth200_ranked_swaps_total` (pre-registered at 0; no EMF name, filter or
alarm); `held_back` and `min_hold` in the existing per-minute steering `info!`.

PR J: `tv_ticks_lost_total{source="rescue_abandoned"}` and `{source="shutdown_ring_unbacked"}`, registered at 0 at boot, local `/metrics` only (they ride the existing loss-group filter only after a dated noise-lock row).

PR K: tick-gap verdict counters and WAL staging-failure counters, local `/metrics` only, no EMF name, filter or alarm.

PR M: no new alarm or page; local `/metrics` only for any new counter.

PR DT-small: no new metric, alarm or page; the seed line keeps its wording (now once per finished batch), one boot `info!` names the fold's slot capacity, and the existing `tv_hot_path_stage_max_ns` shows the effect: `stage="ring_dwell"` for A1 (seeding runs in its own arms, outside the `drain_main_frame` timing), `stage="drain_main_frame"` for A2 and A6.

PR L: new reason labels and refusal counters only, local `/metrics` only; no new alarm or page (the liveness alarm's schedule moves, the page is unchanged).

PR N: tv_instrument_snapshot_upload_total{outcome=uploaded|reused|failed|no_bucket|skipped_busy|entry_unreadable} and tv_instrument_snapshot_sweep_held_total, registered at 0 at rider start, local /metrics only; failures log a coded STORAGE-GAP-04 error. No new alarm or page (needs a dated noise-lock row first).

PR EX: `tv_expiry_scope_subscribe_refused_total`, `tv_expiry_scope_subscribe_checked`, `tv_expiry_scope_daily_runs_total{verdict}`, `tv_expiry_scope_{off_expiry,expired,unlabelled}_contracts` (local `/metrics` only, registered at 0 when the task spawns); `expiry_scope_audit` rows; coded `EXPIRY-SCOPE-01` (log only, no filter, alarm, EMF name or page: Dhan noise lock §3): `error!` on a refusal (once per day per refused set) or a daily violation, `warn!` with `verdict = "partial"` and its reason when the day cannot be vouched for; `refused_off_expiry` on the attach's `contract universe resolved` line.

S1: no new metric, alarm or page. The existing `tv_dhan_feed_silence_detector_refused`
gauge and the edge-latched RISK-GAP-03 "ran out of slots" line read 0 / stay
quiet once the fix is live; `tracked` in the scan lines should equal the
subscribed count.

OE1: no new counter or alarm; new `kind` labels on `tv_order_update_decode_quirks_total` (local only); ORDER-EVT-02 gains a `msg_type` field and also fires for a frame with no order number and a foreign `Type`. After a live session, check whether `tv_order_update_hollow_decode_total` stays at 0.

## Guarantee matrix

Carries the 15-row + 7-row matrix by reference to
`.claude/rules/project/per-wave-guarantee-matrix.md`; per-PR specifics are in each
PR body.


### Public operator portal Top Movers — 2026-10-31 continuation

Requested by the owner in the Codex continuation: add Top Movers to the supplied
API Gateway dashboard and verify the actual page. The prepared implementation
is undergoing validation; full validation and live deployment are separate steps.

Design: the existing operator authentication gate dispatches one fixed standalone
Rust reader through the existing SSM sender. The reader fetches the same server-side
API credential as app startup and calls only the fixed loopback F&O endpoint. It
preserves canonical prices and selects at most 20 gainers and 20 losers. The input,
transport, request time and per-container cache are bounded; this cold control path
does not claim constant time or submicrosecond latency.

Edge Cases / Failure Modes: missing helper, stopped instance, invalid credentials,
database failures, malformed or truncated responses, incomplete stock coverage,
stale data, redirect attempts, oversized streaming bodies, overlapping requests,
late replies after locking and background-tab expiry produce explicit states.
Conservative browser age includes request duration and two seconds for integer
timestamp precision. An upper estimate beyond the freshness limit is unconfirmed,
not proof that the source is stale; the newest trade may be outside displayed movers.
The canonical API now carries the UTC epoch of the same original observation used
to compute its row age. Both serialized API caching and the helper/Lambda bridge
must preserve that anchor: stamping helper completion could hide original query
time on a later cache hit. Missing or invalid legacy anchors fail closed. The
naive IST source clock must have its IST offset removed before becoming Unix time.

Rollback: revert the app helper packaging and operator Lambda together through the
existing deployment process. Missing or incompatible helper output fails closed.
The three-file swap is not atomic and existing automatic rollback restores only
the main app; no stronger rollback guarantee is introduced.

Observability: show captured time, conservative age, source state, priced/universe
counts and selected/total counts. Errors are typed codes; helper output never
contains credentials or raw SDK diagnostics. Actual live browser verification is
read-only and distinct from intercepted browser fixtures.

- [x] Connect the authenticated operator action to one standalone Rust read-only
  helper, with canonical app prices, bounded top20 selections, explicit errors,
  timeout, age and per-container cache.
  - Files: crates/app/src/operator_movers.rs, crates/app/src/bin/tickvault_operator_read.rs,
    crates/common/src/operator_movers_wire.rs, crates/aws-lambdas/src/operator_movers.rs,
    crates/aws-lambdas/src/operator_control.rs
  - Tests: canonical_large_universe_selects_complete_top_twenty_each_way,
    closed_is_preserved_with_no_invented_prices,
    malformed_or_inconsistent_source_is_refused_as_a_whole,
    movers_authentication_and_stopped_state_precede_any_private_request,
    movers_fixed_command_cache_expires_and_never_forwards_user_input,
    movers_concurrent_refresh_is_bounded_and_does_not_dispatch_twice
- [x] Add the accessible portal table with explicit closed/stale/expired/error
  states and package the helper through the existing deployment workflow.
  - Files: crates/aws-lambdas/src/operator_control_console.html,
    crates/aws-lambdas/src/operator_control_action_commands.rs,
    .github/workflows/deploy-aws.yml, crates/app/Cargo.toml,
    crates/common/tests/browser_surface_and_toolchain_guard.rs
  - Tests: console_embedded_shell_never_grows, ssm_workflow_shell_never_grows,
    workflow_run_lines_never_grow, javascript_bytes_inside_script_tags_stay_under_the_ceiling
  - Browser: real Chromium fixtures for rows, closed, errors, malicious symbol text,
    expiry, refresh in flight, lock, visibility and mobile layout; actual live
    portal re-check only after an explicitly reviewed deployment.
- [x] Validate the corrected source timestamp through API and Lambda caches.
  - Files: crates/api/src/handlers/fno_stocks.rs,
    crates/app/src/operator_movers.rs
  - Tests: test_one_row_is_live_with_change_and_value,
    test_get_fno_stocks_cache_hit_skips_the_query,
    cached_source_keeps_original_clock_instead_of_helper_completion_time,
    source_clock_missing_malformed_future_or_expired_is_not_replaced_with_now
  - Controls: re-anchoring at helper completion and omitting the IST conversion
    must fail their intended assertions; restore exact source afterward.
  - The former c5 workspace compile was deliberately interrupted before any
    tests after an independent cache-age counterexample; it is not a passed suite.
  - Corrected source: ten helper and twenty API tests passed before and after
    both effective fault controls. All fixed source hashes were restored;
    23 browser fixtures and 46 pure verifier checks passed. Full workspace,
    all-target lint, native publication and live deployment remain separate.
- [x] Reconcile existing deployment, crate-root and HTML guards with the new helper
  and requested tab; retain the exact content hash, ordered tabs and smoke-before-
  promotion-before-host-install assertions. Preserve the helper's production and
  test lint denials. No deployment or helper runtime behavior changes here.
  - Files: crates/app/tests/host_tuning_boot_wiring_guard.rs,
    crates/app/src/bin/tickvault_operator_read.rs,
    crates/aws-lambdas/src/operator_control.rs
  - Tests: boot_units_never_run_the_rollback_restored_binary,
    production_crate_roots_keep_the_deny_blanket,
    every_crate_root_decides_about_silent_panics,
    every_crate_root_denies_unsafe_code, console_html_content_pin,
    test_html_has_exactly_four_ordered_tabs
  - The unchanged bcf8dc7 diagnostic completed 15,445 passed / 6 failed / 33
    ignored across 460 harnesses. These six failures are preserved as failed
    evidence; the corrected candidate still requires its own validation.


### 2026-10-31: isolate the idle-seed and depth pre-size allocation gates

- [x] Complete exact-source validation of the allocation-test isolation below.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/app/tests/dhat_idle_seed_step.rs, dhat_depth_level_row_presize.rs, dhat_depth_book_row_presize.rs exist; .github/dhat-app-targets.txt read by .github/workflows/ci.yml:840 with drift refusal; merged to main and run in the All Green DHAT lane (now 14 app 
  Source is prepared; this checkbox does not claim a passed suite or publication.
  - The 12f9632 full run completed 15,450 passed / 1 failed / 33 ignored across
    460 harnesses. The book pre-size case reached 16,000 levels, 1,600 ticks and
    966,368 book bytes, but process-global DHAT measured 6 blocks / 389 bytes
    against the unchanged 0-block / 0-byte ceiling. Preserve this failed result.
  - The test file is byte-identical on main, bcf8 and 12f. Pinned DHAT 0.3.3
    documents that a lock between test bodies does not exclude allocations by
    parallel libtest bookkeeping. The original failure has no saved stacks, so
    its specific allocation source remains unproven. Passing later nocapture
    diagnostics do not erase the captured full-suite failure.
  - Keep each of the three original heap cases in its own integration-test
    binary: dhat_idle_seed_step, dhat_depth_level_row_presize and
    dhat_depth_book_row_presize. Retain all original function names, bodies,
    warm-up, nonvacuity and zero-allocation assertions; no feature gating/skips.
  - Keep explicit CI commands, exact app target count 11, the zero-test refusal
    and sorted expected/actual target equality. Extract only the fixed app
    expected inventory into .github/dhat-app-targets.txt, with missing/invalid
    inventory refusal. Do not derive expected names from discovered files or
    raise the existing shell ceiling. Other crate lists/counts are unchanged.
  - Before final validation, run the predeclared five captured parallel
    stack-attribution diagnostics with temporary DHAT-aware assertions and
    retained profiles; restore exact source. If they all pass, attribution
    remains unknown. They are diagnostics, not replacement acceptance evidence.
  - Then run all three isolated positive targets, the book-reserve removal
    control (which must fail the allocation assertion after meaningful appends),
    exact restoration and final positives. Static/canonical guards, all-target
    lint, exact-commit full/native/CI gates remain required and pending.


### 2026-10-31: retain scanner verdicts within the existing native deadline

- [x] Complete committed-head workspace/lint and native/CI validation after
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. .claude/hooks/pub-fn-test-guard.sh:131 verdict cache ("Cache verdicts, not declarations"); crates/common/tests/pub_fn_test_guard_behavior.rs real-hook fixtures (incl. hook_child_cannot_false_pass_through_a_poison_selected_clean_index:614) on origin/main, valid
  importing the independently reviewed shared scanner correction.
  - The portal ab5 workspace completed 15,451 passed / 0 failed / 33 ignored
    across 462 harnesses. Keep its source and result attribution intact.
  - Cache the existing test-file inventory per crate and use equivalent Bash
    name/prefix extraction. Preserve all matching expressions, exclusions,
    exemptions, baseline values, verdicts and existing 300/120-second deadlines.
  - Import the reviewed 14 real-hook Rust fixtures, including contained Git
    configuration/selector handling and the truthful assert-prefixed helper.
    Prior author/peer fixture and control evidence is not a new portal run.
  - Existing product Rust is byte-identical to ab5; the added common-crate
    fixture still requires the new committed-head workspace validation.
  - The 83.342-second full scan belongs to the earlier bd source observation.
    Do not relabel it as a portal timing or bypass any normal publication gate.

### 2026-11-01: diagnose and repair Portal #2178's actual coverage failures

The operator-authorized recovery coordinator requested this isolated successor on
`c2032ce28eb3c6c9be2fb2bbc742c37f246373da`; recovered-portal remains unchanged.
This item carries the existing 15-row + 7-row guarantee matrix by reference to
`.claude/rules/project/per-wave-guarantee-matrix.md`. The composed source retains
both independently reviewed corrections and their separately attributed evidence;
changed-head full/lint/native/CI validation remains pending at source freeze.

| Observed failure | Cause and preserved safety check |
|---|---|
| External Git sentinel changed in both coverage attempts | Detached fixture maintenance removed its own lock; keep every snapshot entry and the full equality assertion |
| WAL lifetime property overflowed on attempt two | Retained bucket ids collided after clock steps; require replay protection and retain strict no-overflow inside the collision-free envelope |

- [x] Complete the Git fixture correction and changed-head validation without
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. crates/common/tests/pub_fn_test_guard_behavior.rs sets maintenance.autoDetach and has fixture_git_children_cannot_mutate_a_poison_selected_external_repository; crates/storage/tests/wal_unapplied_ranges_properties.rs test_regression_portal_2178_in_session_overf
  weakening external-repository isolation or the existing child deadline.
  - Files: crates/common/tests/pub_fn_test_guard_behavior.rs
  - Tests: fixture_git_children_cannot_mutate_a_poison_selected_external_repository,
    hook_child_cannot_false_pass_through_a_poison_selected_clean_index
  - Actual Git 2.56.0 with two libtest workers reproduced the original equality
    failure: the sentinel's empty `.git/objects/maintenance.lock` disappeared
    between snapshots. The fixed 20-run diagnostic matrix passed 19 runs and
    failed one; a separate matrix also caught disappearance during a read.
  - Keep complete snapshot equality, fatal read diagnostics, all Git-selector
    isolation and the existing ten-second child limit. Set only the synthetic
    fixture command's `maintenance.autoDetach=false` so automatic maintenance
    completes before snapshots. Do not exclude the changing lock file.
  - The exact corrected common source passed all 23 predeclared runs of the
    same 19 fixtures: Git 2.56.0/two workers for 20 runs, plus Git 2.52.0 with
    two/four workers and Git 2.56.0 with four workers. These are 23 repeated
    passing runs, not 437 distinct tests or a combined workspace/CI result.
- [x] Complete the WAL property's retained-bucket envelope correction and
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. 43f03f14c (#2187, merged 2026-11-03 under All Green) touched crates/storage/tests/wal_unapplied_ranges_properties.rs; on origin/main: test_regression_portal_2178_in_session_overflow_seed (:1847), test_regression_portal_2178_exact_ring_wrap_replays_before_and_a
  changed-head validation with unchanged safety assertions and property bounds.
  - Files: crates/storage/tests/wal_unapplied_ranges_properties.rs
  - Tests: test_regression_portal_2178_in_session_overflow_seed,
    test_regression_portal_2178_exact_ring_wrap_replays_before_and_after_persist,
    proptest_wal_lifetimes_never_skip_or_prune_an_unapplied_frame
  - Exact input: seed 11217553172582376467, start 1, stuck false, mirror true,
    extra false, straddle false. Retain the original 256 property cases and
    all no-skip/no-prune assertions; no seed ignore or arbitrary bound change.
  - The isolated diagnostic reproduced the original assertion at lifetime 12,
    frame 0: retained id 6479807 and new id 6479935 share slot 63, exactly
    128 buckets apart. Production intentionally fails towards replay here;
    the production watermark implementation remains byte-identical to c203.
  - The R envelope uses actual retained ids and newly shed frame ids, including
    mirror and inverted records. Collision-free steps retain strict no-overflow;
    real collisions require finite known bounds and independent database-model
    no-skip/no-prune decisions in RAM and after persist/reload. Probes may
    legitimately persist an existing overflow into a protected range.
  - Preserve all six inputs, RNG draws, persist timing, 256 cases and existing
    Z/G/B/S/O/M3 assertions. The focused wrap fixture advances both sink HWMs
    beyond both pending marks so low watermarks cannot conceal lost protection.
  - The exact copied WAL source passed its complete ten-test property harness.
    Separately omitting the collision flag and bounded-range insertion each
    failed the intended replay assertion. Both exact restorations passed the
    focused regression again. These scoped results belong to the preserved WAL
    candidate; identical source justifies retaining them without new mutations.

Preserve run 41266407564 / job 124730630660 raw evidence. The first built-in
attempt failed the Git sentinel test; the second failed it again and the WAL
seed. Coverage threshold enforcement did not run. No resource-cause attribution
or blind rerun replaces these actual assertion failures. Original failure logs,
input packets, independent reviews and positive/control results remain retained.

Think of two alarms: keep both alarms working, record what set them off, then
check that each correction addresses its cause. The composed repair now requires
ordinary plan/common/property guards, a normal gated commit, exact new-head
workspace and all-target lint, then coordinated fast/native/pre-PR and CI checks.
No merge, deployment, coverage percentage or production latency result is claimed.


### 2026-11-02: preserve recovery and finish the requested Stocks surface

The user authorized continuation and parallel repairs, supplied the Stocks
reference screenshots, and asked that other fixes continue. Original unpublished
refs, missing-a9b0e89c evidence and prior validation records remain preserved.
Depth20, Depth200 and live order activation stay off.

- [x] Implement the existing portal Stocks view with F&O/index selection,
  watchlist, Gainers/Losers, full-universe backend sorting before paging,
  bounded search and truthful unavailable/stale/error displays.
  - Files: crates/aws-lambdas/src/operator_control_console.html,
    crates/aws-lambdas/src/operator_control.rs,
    crates/api/src/handlers/stock_movers.rs,
    crates/common/src/operator_stock_movers_wire.rs
  - Browser evidence: 28 passing Chromium controls on HTML SHA256
    4a86b97f90df048caf75f85470a9bdc8a630d9cf5c1efe4faf9aa642d78f270a;
    synthetic intercepted data only. Existing CSV functions remain preserved.
  - Exact portal byte measurement and bounded frontend scope are recorded in
    rust-only-forever-lock-2026-07-19.md §0.17; other allowances remain unchanged.
- [x] Correct the failures found by the combined native run without discarding
  their evidence or weakening the existing safety assertions.
  - Files: crates/common/src/source_scan.rs,
    crates/common/tests/production_panic_macro_guard.rs,
    crates/core/tests/order_update_choke_point_guard.rs,
    crates/core/tests/ws_telegram_visibility_guard.rs,
    crates/app/tests/cov_xvs_crossverify_spawn.rs,
    crates/app/src/dhan_live_crossverify_boot.rs,
    crates/app/src/daily_task_marker.rs,
    crates/app/src/holiday_gate.rs, crates/app/src/main.rs,
    crates/api/src/handlers/fno_stocks.rs,
    crates/common/tests/scanner_behavior_guard.rs,
    crates/common/tests/doctor_read_only_guard.rs,
    .claude/hooks/secret-scanner.sh
  - Tests: test_regression_production_region_cannot_borrow_another_items_test_gate,
    test_regression_panic_guard_requires_compiler_enforced_test_file_boundary,
    test_regression_choke_point_guard_sees_bypass_after_test_only_field,
    test_dhan_live_crossverify_boot_spawn_closed_calendar_never_pages_and_can_be_cancelled,
    test_missing_token_weekday_pages_once_with_test_write_marker_in_and_test_marker_exists_in,
    secret_scanner_preserves_all_families_and_comment_boundaries
  - The prior full run is 16,312 passed / 13 failed / 32 ignored; these are
    implementation corrections pending fresh combined native validation.
- [x] Complete fresh combined workspace, all-target lint and required native
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Validation step for work that landed in 43f03f14c (#2187); main requires All Green (fmt, clippy all-targets, all crate tests, Coverage & Perf) before merge. Stocks code on main: crates/api/src/handlers/stock_movers.rs, crates/common/src/operator_stock_movers_w
  guard/coverage validation; record exact scope and unresolved results.
  - Real owned QuestDB execution at f521fb09: five round-trip tests passed,
    then one restart readback passed using the same saved test binary.
    This establishes neither production durability nor power-loss safety.

Scenarios include long Unicode names at 320/390px, late/error/expired responses,
full-universe sorting, unknown fields, duplicate scanner inputs, test-only
fields before production code, fake cfg mentions, UTF-8 source boundaries and
paused Tokio timers with unchanged wall time. Native regression assertions stay
active. Rollback uses preserved refs/patches; no production deployment is part
of this local implementation checkpoint.


### 2026-11-02: close native publication-check and Rust-header gaps

The combined Stocks checkpoint 545d27149 completed 16,330 passing tests,
2 failing Rust-header classification guards and 32 ignored tests. Preserve that
failed result. The earlier 13 failures passed in both the focused and combined
runs; they are not the two failures in this checkpoint.

- [x] Distinguish compiler-defined Rust inner attributes from interpreter
  shebangs while retaining renamed-script detection, BOM handling and every
  existing runtime/scan allowance and non-vacuity assertion.
  - Files: crates/common/tests/rust_only_guard.rs
  - Tests: test_regression_rust_inner_attributes_are_not_interpreter_headers,
    test_regression_real_shebangs_remain_visible_when_scripts_are_renamed_rust,
    test_regression_only_rust_trivia_can_precede_an_attribute_bracket
- [x] Remove unproven shared fast receipts from the native pre-push decision.
  Every normal and FULL_QA invocation executes format, all-target Clippy,
  workspace tests, banned-pattern and test-count checks. Retain remaining
  checks and blocking failure/timeout outcomes; add --locked to build/tests.
  - Files: scripts/git-hooks/pre-push,
    crates/common/tests/native_pre_push_policy_guard.rs,
    crates/common/tests/shell_budget_guard.rs
  - Tests: default_and_full_qa_never_trust_shared_receipts_to_hide_failure_or_timeout,
    format_clippy_banned_and_count_failures_still_block_native_push,
    successful_native_push_runs_all_checks_and_only_then_writes_its_receipt,
    inherited_shell_startup_and_exported_functions_cannot_escape_the_owned_stubs
  - The workspace-test timeout is a fixed 1,800 seconds, based on the recorded
    1,288.604-second compile/test run; the old 300 seconds is below its
    529.85 seconds of harness runtime alone. This changes waiting capacity,
    not assertions, cases or passing criteria. Other timeouts are unchanged.
    Removal of receipt parsing removes its obsolete two-awk allowance.
  - Controlled fixture checks are not real native QA. Existing advisory-network
    and missing-tool skip policies remain explicit; actual audit and deny were
    separately executed successfully at 545d27149 with the pinned tools.
- [x] Address all-target lint findings in the new v2 Stocks response: box the
  large successful snapshot, retaining the identical serde wire schema and
  validation, and use an array in the three-row sort fixture.
  - Files: crates/common/src/operator_stock_movers_wire.rs,
    crates/api/src/handlers/stock_movers.rs
  - A successful snapshot adds one boxed allocation on the bounded control
    read path; no zero-allocation or submicrosecond claim is made.
- [x] Execute the corrected native fixtures, all-target lint and full native
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Covered by #2187 (43f03f14c) merging through All Green; rust_only_guard.rs and native pre-push changes are in that commit (crates/common/tests/rust_only_guard.rs +403 lines). Local native-run logs themselves are not in git
  publication checks at the new source checkpoint, followed by fresh coverage
  within measured resources. Preserve all earlier failed logs and compare
  source hashes rather than relabelling old evidence as a new full pass.

### 2026-11-02: preserve deployment artifacts and close publication blockers

The normal native push at77a3e1ac9 passed the full workspace, formatting,
all-target Clippy, advisory/dependency, Loom and integrity gates, then failed
the unchanged public-function test-recognition ratchet (322 versus307).
That push did not publish source. Its failed log remains retained.

- [x] Repair test discovery with meaningful function-name references and three
  new behavioral tests; leave the scanner and307 baseline unchanged.
  - Files: crates/api/src/handlers/stock_movers.rs,
    crates/app/src/operator_movers.rs, crates/app/src/subscribe_reconcile.rs,
    crates/app/tests/bin_subprocess_reports.rs,
    crates/app/tests/evening_state_recovery_boundaries.rs,
    crates/aws-lambdas/src/operator_control.rs,
    crates/common/src/operator_movers_wire.rs,
    crates/common/src/operator_stock_movers_wire.rs,
    crates/core/src/network/ip_verifier.rs,
    crates/core/src/test_support.rs, crates/core/src/test_support/ssm.rs.
  - Tests: test_matches_price_combines_case_insensitive_search_with_direction_and_missing_change,
    test_assert_requests_rejects_incomplete_misdirected_or_unencrypted_records,
    test_run_filtered_cli_rejects_bad_arguments_with_a_complete_v2_envelope.
    Each new test passed natively with unchanged source during its command.
- [x] Make the stopped-instance deployment fences fail closed on unknown,
  denied, timed-out or malformed reads; pin binary and checkout to one verified
  revision. Preserve prior fixed artifacts privately before overwrite and
  refuse dirty/untracked source or hidden index flags.
  - Files: .github/workflows/deploy-aws.yml,
    crates/app/src/bin/smoke_test.rs,
    crates/app/src/bin/smoke_test/deploy_backup.rs,
    crates/common/tests/aws_deploy_safety_guard.rs,
    crates/common/tests/aws_infra_wiring.rs,
    crates/app/tests/host_tuning_boot_wiring_guard.rs.
  - Edge cases: absent/past/current stop markers; denied, invalid calendar,
    oversized and timeout responses; bad revision and failed fetch/reset;
    source symlinks, replaced files, dirty indexes, hidden flags, collisions,
    bounded files/bytes/tool output, inherited Git repository selectors.
  - Test Plan:20 standalone behavioral tests and three planted regressions
    passed review; native smoke, deployment, infrastructure, host-tuning,
    shell-budget, Rust-only and budget-latch targets remain required.
  - Rollback: selected private prior artifacts and old Git ref are preserved;
    full automatic/atomic rollback is not claimed. Independently verify the
    temporary instance returns to its observed stopped baseline.
  - Observability: fixed failure categories and private checksum manifest;
    never emit marker secrets or file contents. Verify deployed provenance,
    effective activation settings and fresh read-only health after release.
- [x] Include both directly imported common mover-wire modules in the Lambda
  source digest, with executable-digest and omission controls. Trigger paths
  stay unchanged; actual deployed ZIP identity remains a separate check.
  - Files: .github/workflows/terraform-apply.yml,
    crates/common/tests/lambda_zip_bins_lockstep_guard.rs.
- [x] Archive #2169's historical handoff with byte-identical original payload
  and explicit historical provenance in docs/recovery/handoff-2026-10-31.md.
  Ratchet the static test-attribute count from15598 to16456. This is neither
  an executed-test total nor a coverage percentage.
- [ ] Run the final combined native gates, publish one reviewed integration
  PR, inspect exact-source CI and a real plan-only infrastructure run, use
  repository automatic merge, deploy both app and portal, and verify actual
  live behavior. Retain all earlier failures and separate old/new identities.

Live disk investigation also identified a unit error in the network alarm's
description. Correct only its wording and comments in
deploy/aws/terraform/alarms.tf: the configured Average NetworkOut is a byte
count per60-second period, with a50MiB threshold for five periods, not50MB/s.
Threshold, statistic, periods, actions and missing-data behavior are unchanged.
Current disk-use observations and earlier growth-rate alerts are distinct;
neither justifies deleting stored market data or suppressing the alarm.

The actual combined overlay checks passed117 common deployment/source guards,
30 smoke/host-tuning tests and8 Lambda budget-latch tests, each with unchanged
source during its command. The full public-function recognition guard now
passes at the unchanged307 baseline. Final committed-source native push and
CI remain required; these focused totals are not whole-workspace coverage.

- [x] Correct two demonstrated Stocks interaction faults in
  crates/aws-lambdas/src/operator_control_console.html: let the inactive native
  direction button own the entire visible switch hit area, and retain invalid
  UTF-8 search feedback using the existing typed error state during the1s
  repaint. Normal validation and lock clear that state; no invalid request or
  stale quote becomes usable.
  - Final HTML SHA2566226059a333a70a726bf4a34da7d4dc5c57818efd95951244bea42efab4d88da.
    JavaScript34,480bytes/308lines remains under the existing34,530/350 ceiling.
  - Exact-source Chromium:28 page scenarios,54 pointer/touch/keyboard switch
    scenarios and8 Data/CSV scenarios passed with intercepted synthetic data.
    The old source's timer defect and the first narrow hit-area edge failure
    remain recorded. Existing layout crops remain byte-identical.
- [x] Reconcile newly discovered paused branch work beyond the24-PR inventory.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. The follow-on section '2026-11-02: reconcile remaining branch work against the current runtime' has every item ticked, and they landed in #2187 (43f03f14c, sub-commit 'fix(recovery): reconcile remaining branch safeguards and memory checks'); e.g. crates/core/s
  Preserve all refs; current-source review has found additional AWS-control,
  token-cache, special-session and observability/storage proposals. Historical
  WIP is not accepted blindly: lagging rows refute an applied/queryable-row
  claim, but do not alone refute the documented acknowledged-WAL contract.

Depth20, Depth200 and live-order activation remain off throughout. Final
validation must not bypass gates, broaden runtime exceptions or relabel
after-close observations as open-market throughput/latency/loss proof.

### 2026-11-02: reconcile remaining branch work against the current runtime

Preserved all original branch refs and fetched the newer handoff2a4a916 under
a separate recovery ref. The full955-ref inventory and later remote-head
reconciliation distinguish represented changes, explicit retirements, unbuilt
proposals and ports requiring validation. Literal old branch tips are not
claimed merged merely because their behavior has a later equivalent.

- [x] Port private token-cache creation and safe stale-link replacement;
  protect QuestDB restart during capture and parse UTC08/09 as decimal.
  Files: token_cache.rs, aws-control.yml, aws_control_capture_guard.rs.
- [x] Use one IST session date and TradingCalendar::is_session_day for
  live-universe wait/widen eligibility, with executable regression controls.
  Files: main.rs, live_universe_session_day_guard.rs. This changes day
  eligibility, not the existing time windows or late-attach cutoff.
- [x] Report retained refused-spill bytes and actual overflow episodes;
  port the newer W4 parked-ack lineage including forgotten-table taint,
  persisted pending-state recovery and failed sidecar-write controls.
  Files: seal_spill.rs, wal_applied_watermark.rs, wal_suspension_watcher.rs,
  wal_unapplied_ranges.rs and the retained proptest regression seed.
  Contract: accepted QuestDB WAL acknowledgements plus the existing60-second
  writeback/settle and two clean probes. This is not proof of applied rows,
  an empty WAL backlog, fsync, power-loss durability or zero data loss.
- [x] Start existing telemetry after tracing and before watched supervisors;
  classify a failed thread spawn as HOT-PATH-04, Medium/log-only.
  Files: main.rs, error_code.rs, error-rules.yaml, runbook and wiring guards.
  Registered gauges alone do not prove the telemetry thread is running.
  Correct the stale options-store boot log: boot rehydrate was removed.
- [x] Port bounded local TCP/rmem pressure sampling, with a guard against
  broad CloudWatch export patterns. Files: kernel_rx_queue_sampler.rs,
  kernel_tcp_ext_local_only_guard.rs. Namespace counters do not prove
  per-connection delivery, loss or network latency.
- [x] Restore the observed enabled/disabled/enabled-runtime service state
  after filesystem recovery without starting it; reject unknown states and
  make restoration failure terminal across the outer SSH retry loop.
  Narrow scheduler PassRole to the actual scheduler role and retain the
  SSM service condition. Strengthen direct control-secret alias checks.
  Files: emergency-fs-recover.yml, main.tf, emergency_recovery_state_guard.rs,
  aws_infra_wiring.rs, github_workflow_guard.rs.
  Limits: SIGKILL/host loss and ambiguous SSH outcomes are not atomic rollback.
- [x] Port the production reader-memory allocation ratchet with cancellable,
  bounded fixture I/O, full payload/order checks and writer-task completion.
  Files: dhat_ws_reader_memory.rs and ci.yml. CI now explicitly executes10
  core DHAT targets. Preserve the48KiB idle,400blocks/MiB and4x held-payload
  ceilings, the existing293-line workflow budget and the existing coverage
  exclusion for dhat_ allocation tests. No new ignored tests or exemptions.
  Plain synthetic loopback excludes TLS/vendor behavior and latency claims.
- [x] Correct the full-console digest/length pin to the reviewed6226059a
  HTML84,855bytes. The prior6cf push was interrupted during tests after this
  mismatch was identified; no successful push is claimed for that attempt.
- [x] Ratchet the measured static test-attribute baseline16456 to16521.
  This is not an executed-test count, scenario completeness or coverage.
- [x] Test Plan: full native publication gates and exact-source CI; explicit
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. #2187 (43f03f14c) added crates/core/tests/dhat_ws_reader_memory.rs and CI runs it explicitly (.github/workflows/ci.yml:857, :930 '--test dhat_ws_reader_memory'); merged under All Green
  ten-target core DHAT run; storage failure/restart, auth inode, special-day,
  telemetry, workflow, source-budget and console-pin controls. Preserve all
  failed/interrupted attempts and report the actual final source identity.
- [ ] Review a real plan-only Terraform run, then automatic merge and deploy
  both EC2 binaries and operator Lambda. Verify full deployed SHA/ZIP/HTML
  identities, actual hosted Stocks selections and effective safety settings.
  Restore the observed stopped server baseline after temporary checks.

Current reviewed patches and standalone controls are saved under the
20261102T071741Z recovery evidence root. Native validation of this combined
port is still pending. Depth20, Depth200 and live orders stay off.

The first combined all-target Clippy run atab08101cb rejected the new
reader test's nested production-socket type. Name that existing type through
a private alias; do not suppress the lint or change its runtime behavior.
Retain the failed run and repeat the unchanged full lint gate before pushing.

### 2026-11-02: repair the two observed final-suite failures

The ordinary ff1cf12cf push failed its workspace test gate; all other native
gates passed. A complete no-fail-fast diagnostic run then recorded16,428
passed,2 failed,32 ignored with unchanged source. The failed targets were the
spawn-tool guard and the newly recovered reader-memory fixture. No push,
merge or deployment is claimed from that run.

- [x] Recognize GNU coreutils timeout only in the reviewed deployment backup
  module: at most7 literal sites, the same2 production deadlines and5 owned
  fixture children. Use the canonical production-region scanner and reject
  outside paths, lookalikes, extra sites, removed deadlines and trailing
  production. Runtime bans, backup code and its20/30s plus5s kill bounds are
  unchanged. Three new guard tests ratchet the static test floor to16524.
- [x] Initialize the reader fixture's explicit AWS-LC provider before DHAT.
  Warm each endpoint's distinct shared connector profile before the warmed
  per-socket comparison. Separately record first endpoint dials in process
  order and retained process state; Depth20 shares MainFeed's ALPN cache.
  The original127,312-byte Depth200 observation remains retained, not erased.
- [x] Replace positive net heap growth as a false proxy for FIFO ownership.
  Observe retained count, bytes and final marker/header/payload after the
  DHAT end sample, before releasing frames. A zero-growth positive control
  and missing-count/wrong-byte negatives pin this distinction. Preserve48KiB
  warmed idle,400blocks/MiB and4x incremental net-heap/payload ceilings and
  raw128KiB negative control. This is not total backing storage or RSS proof.
  A context-only diagnostic passed with the old assertion; the earlier
  failing client remains unattributed, so no raw-only cause is claimed.
- [x] The corrected two-target native run passed22 tests with0 failures and
  unchanged source. Two independent reviews bind the reader correction to
  SHA25624cb14efd8cbf7518deed0cfd4ef813805066d16c4cfbfa2d086a2ef9a202b2c.
- [x] Re-run final committed-source native publication, exact-source CI and
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. #2187 (43f03f14c) merged through All Green; the reader-memory fix (crates/core/tests/dhat_ws_reader_memory.rs) and spawn-tool guard are on main; the commit message records the plan-only terraform dispatch and its fence fix
  the real infrastructure plan before automatic merge and live deployment.

All changes in this correction are tests or records. Keep both depth feeds
and live orders off. Earlier failures and every unpublished checkpoint remain
preserved; finite checks do not establish universal reliability or latency.


### 2026-11-03: complete publication and close the dated budget/fence defects

The user continues to authorize fixing, building, merging and deploying the
recovered work. Keep every original ref and unpublished patch. Both depth
feeds and live-order activation remain off. The November 2 native push at192
passed the full workspace, lint, audit/deny, both Loom suites, integrity and
financial checks, but the public-function scanner exceeded its120-second
native limit. An isolated original scan took168.532 seconds and counted306
against baseline307. The first proposed optimization also timed out; retain
that failed record and do not claim publication or change the deadline.

- [x] Apply the documented November standing native budget of75USD. Quotes37
  and45 already limit185USD to October. Actual AWS still read185USD onNov2.
  Preserve historical185 defaults and the existing UTC-month runtime clamp;
  compare native budget with effective November-onward values in six guards.
- [x] Make both Terraform stop-marker reads refuse unknown/malformed values.
  Accept absence only from classified ParameterNotFound, preserve provider
  status and bytes, bound response/time and keep raw output private. Preserve
  the held-current-month false override and known absent/nonmatching default.
- [x] Apply the same byte-preserving capture to the deployment start fence.
  Extra/oversized trailing newlines and multibyte errors cannot normalize to
  a valid marker. Keep20+5second/4097byte bounds, parameters and shell budgets.
  Earlier V1 counterexamples are saved; independent reviewers passed corrected
  controls. These are infrastructure controls, with no new runtime language.
- [x] Combined native budget, deployment, infrastructure, workflow and shell
  guards passed137 tests,0failed,0ignored on the applied three-patch source.
- [x] Finish a semantic-preserving public-function scanner optimization.
  Retain the legacy declaration/test regex, line boundaries, duplicate counts,
  crate scope, exemption adjacency, unusual-file fallback and missing-state
  refusal. Retain Bash3-compatible syntax and native120 seconds. Final hook
  SHAe12b5307 passed34 equivalence cases and independent binary/error controls.
  Saved-source scan completed21.378s; actual combined-tree scan completed33.255s
  with unchanged source/count306. Ratchet the measured untested floor307 to306
  and the static test-attribute count16524 to16543; these are not coverage.
  - Files: .claude/hooks/pub-fn-test-guard.sh, crates/common/tests/pub_fn_test_guard_behavior.rs
  - Tests: indexed_exemptions_preserve_adjacent_markers_and_unterminated_last_line,
    indexed_test_lines_keep_utf8_and_separate_file_boundaries,
    indexed_test_corpus_falls_back_for_early_late_and_mixed_binary_text,
    large_binary_inventory_preserves_matches_when_zero_check_stops_early
- [x] Add the missed15Jan2026 holiday from official NSE/CMTR/72260 and
  NSE/FAOP/72262. Exercise the shipped calendar: Jan15 closes while Jan14/16
  stay open. All other configuration is unchanged. The60-day expiry reminder
  remains active; no authoritative2027 circular was verified or invented.
  - Files: config/base.toml, crates/common/tests/nse_holiday_calendar_guard.rs
  - Tests: test_2026_election_addendum_closes_shipped_calendar
- [x] Combined native scanner/calendar, Rust-only, browser/toolchain, shell
  and ignored-test guards passed111 tests,0failed,0ignored at03:41UTC.
  Preserve the earlier18pass/1fail forbidden grep-spawn and110pass/1fail
  filesystem-order runs. The fixture now uses Rust filesystem enumeration and
  places its binary match in the observed first entry, with order checked
  again after overwrite. No spawn allowance or deadline was increased.
- [x] Run final native guards, measured static-count ratchets, committed-source
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. PR #2187 created and merged 2026-11-03 (43f03f14c) with .claude/hooks/pub-fn-test-guard.sh optimization and crates/common/tests/pub_fn_test_guard_behavior.rs (+861) on main
  all-target lint and ordinary publication. Preserve every failed attempt.
  Create and attach the draft PR only after the actual fresh pre-PR gate.
- [x] Accept exact-source CI, dedicated allocation checks, raw coverage report
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. #2187 (43f03f14c) merged under All Green (includes DHAT and Coverage & Perf); commit message records the plan-only terraform run on 46de95a9d, the ParameterNotFound CLI v2 fix and the released-marker fix in .github/workflows/terraform-apply.yml and deploy-aws.
  and a real plan-only Terraform run before the repository merge flow. Review
  daily-start state, native75 budget, IAM and all Lambda changes. Keep plan/apply
  stop-marker refusal active; do not infer absence from permission errors.
- [ ] Verify deployed app/helper and portal identities, real Stocks behavior
  and effective activation settings. Use today's observed instance baseline
  and market/capture window, never yesterday's stopped assumption. Preserve
  private deployment backups and live data; app rollback must not restore the
  expired October native budget or undo a valid budget/holiday stop marker.

Package all recovered Codex work and compatible pending PR changes in one
combined PR, as explicitly requested onNov3. Map all24 original PRs, preserve
their original refs, and resolve covered PRs only after verified combined
landing. The incompatible parking_lot0.13 upgrade remains explicit. The exact
GitHub-token SSM parameter is absent in current metadata; the ancestry repair
does not provision credentials. No speculative IAM permission change is made.

Observability: keep source hashes, command outcomes, actual workflow heads,
plan actions, selected live safety fields and actual screenshots. Error paths
report typed failure without provider bodies. No finite test set establishes
zero bugs/loss, exhaustive coverage or universal O(1)/submicrosecond latency.

### PR MV — 2026-11-06 live incident: portal Stocks movers fast path (common, api, app, aws-lambdas, terraform, portal)

**Approved by:** Parthiban, 2026-11-06: "go ahead fix everything dude approved" / "go ahead fix everything dude dont stop".

**Measured (live, 2026-11-06 10:59 IST):** the movers SQL takes 0.11–0.37 s and the box-side `tv-movers` helper 0.12–0.33 s, but every portal click goes portal → Lambda → EC2 DescribeInstances → SSM SendCommand → agent → helper → SSM poll every 400 ms, and the operator-control Lambda ran 2.6–8.0 s per call (CloudWatch REPORT lines). The Lambda cache holds one filter for 20 s, so a sort, page or filter click pays the whole trip; the page blanks its table while it waits; a second click while one is in flight returns Busy.

#### Design
- Shared pure selection: the per-filter selection (`finish` and the list/status branching in `compute`) moves into a common module as `select(universe, filter) -> Reply`, and `/api/stock-movers` itself becomes `build_universe` (one QuestDB query over the union of the F&O list and the index-membership list) then `select`, so the API and the portal answer from one code path.
- The app publishes the universe ON DEMAND (review 2026-11-06: no standing QuestDB load): every 5 s it reads the Lambda's viewer heartbeat `movers/viewer.json` and builds + publishes only while it is unexpired (written on a live movers call, at most once per 30 s per container, valid 120 s); after the close the rows are queried once per (IST date, window end) and re-stamped; no query while QuestDB reports a suspended table or a growing apply backlog; failures back off 5 s × 2^n up to 120 s; every request names the expected bucket owner. Destination `s3://tv-<env>-live-view/movers/universe.json` (new bucket: no versioning, public access blocked, SSE-S3, objects expire after 2 days; the cold bucket is not used because it is versioned and may never expire noncurrent versions).
- The Lambda reads that object (2 s timeout) for a live-view filter and selects in memory; a missing, unreadable or stale object (older than 20 s, open or closed, or built in the other session state than the Lambda's own clock), or any `as_of` filter, falls back to the existing SSM path unchanged.
- The portal keeps the previous rows visible while a refresh runs.

#### Edge Cases
Empty or partial membership/F&O lists; index filter naming an index absent today; `fno_only` with no F&O list; market closed before 09:15; a publish in flight across 15:30/15:40; clock skew between box and Lambda; object larger than the wire bound; a universe from a previous IST day; duplicate security ids; NaN/zero prices; offsets past the end.

#### Failure Modes
S3 unreachable from the box (publish counted and skipped, portal falls back to SSM); S3 unreachable from the Lambda (fallback); corrupt object (rejected, fallback); stale object (fallback); QuestDB slow (publish times out, previous object ages out, fallback). Nothing on the tick path changes.

#### Test Plan
Property test: for random universes and random filters, `select` over the published universe equals the reply the old per-filter `compute` produced (old code kept under `#[cfg(test)]` as the oracle). Unit tests for staleness, day rollover, fallback, oversize. Lambda tests with a fake S3 shell. Terraform shape guard for the bucket (no versioning, PAB, lifecycle, IAM scoped to one key).

#### Rollback
`[operator_movers] publish_enabled = false` stops the publisher; the Lambda then always falls back (object ages out). Reverting the PR restores the old path.

#### Observability
`tv_movers_universe_publish_total{outcome}` and `tv_movers_universe_publish_duration_ms` (local /metrics only, no page); the Lambda logs `source=s3|ssm` and the elapsed ms per movers call.

- [x] MV-1 shared `select` in common + API refactor (identity proptest)
  - Files: crates/common/src/operator_movers_universe.rs, crates/api/src/handlers/stock_movers.rs, crates/api/src/handlers/fno_stocks.rs
  - Tests: proptest_select_equals_the_per_filter_path, test_select_equals_the_per_filter_path_on_named_edge_cases, test_select_filters_sorts_and_pages_one_universe_for_every_filter, test_universe_constants_match_the_common_constants
  - Review fixes (2026-11-06): one clock reading (`LiveClock`), security-id tie-break in both sorts, two-slot list caches, file loads and body parse on the blocking pool, constants pinned in the api crate. Tests: test_live_clock_takes_session_state_and_time_from_one_instant, test_is_trading_session_at_reads_the_given_second_and_its_ist_date, test_file_cache_keeps_today_and_one_other_date, test_universe_constants_equal_the_fno_stocks_constants, test_usable_at_refuses_other_day_stale_future_and_session_changed_universes, test_weekday_session_open_at_follows_the_ist_clock_and_weekday
- [x] MV-2 app publisher task + config switch + counters
  - Files: crates/app/src/movers_universe_publisher.rs, crates/app/src/main.rs, crates/common/src/config.rs, config/base.toml
  - Tests: test_encode_refuses_failed_queries_and_invalid_universes, test_failure_episode_warns_once_and_reports_the_recovery, test_operator_movers_publish_defaults_on_and_parses_overrides
  - Review fixes (2026-11-06): on-demand publishing on the viewer heartbeat, backoff, closed-read reuse, QuestDB health hold, expected bucket owner, bucket-name validation, failure reason on the warn. Tests: test_no_active_viewer_builds_nothing_and_never_queries, test_an_active_viewer_builds_and_publishes_unless_questdb_is_busy, test_after_the_close_one_query_serves_the_evening_until_the_key_changes, test_next_interval_doubles_from_five_seconds_to_a_two_minute_ceiling, test_failures_reset_on_success_and_no_viewer_and_hold_on_questdb_busy, test_questdb_quiet_needs_a_measured_healthy_reading, test_publisher_target_validates_the_bucket_name_and_fails_closed, test_account_id_is_read_from_the_identity_document_and_validated, test_read_bounded_refuses_an_oversize_body_without_a_length, test_closed_read_key_names_the_date_and_window_end_of_a_closed_read_only, test_restamped_moves_only_the_observation_and_only_for_the_same_closed_read, test_viewer_heartbeat_written_at_parse_and_active_at, test_valid_live_view_bucket_name_and_valid_account_id
- [x] MV-3 terraform live-view bucket + two scoped IAM grants
  - Files: deploy/aws/terraform/live-view-bucket.tf, deploy/aws/terraform/main.tf, deploy/aws/terraform/operator-control-lambda.tf
  - Tests: test_live_view_bucket_is_unversioned_expiring_private_encrypted_and_tls_only, test_live_view_grants_name_one_object_per_action_only (review: heartbeat grants, BucketOwnerEnforced, abort incomplete multipart uploads)
- [x] MV-4 Lambda S3 read + fallback + timing log
  - Files: crates/aws-lambdas/src/operator_stock_movers.rs, crates/aws-lambdas/src/operator_control.rs, .github/workflows/terraform-apply.yml
  - Tests: test_stock_movers_answer_from_a_fresh_published_universe_without_ssm, test_from_published_refuses_every_unusable_universe_and_the_box_answers, test_from_published_times_out_and_the_box_answers
  - Review fixes (2026-11-06): heartbeat write, session-state refusal, bounded body read returned as Bytes, expected bucket owner. Tests: test_a_live_movers_call_writes_the_viewer_heartbeat_once_per_interval, test_claim_heartbeat_once_per_interval_and_after_a_clock_step, test_live_view_target_refuses_a_bad_bucket_or_owner, test_read_body_bounded_refuses_over_the_limit_and_keeps_one_chunk_whole
- [x] MV-5 portal keeps rows while refreshing
  - Files: crates/aws-lambdas/src/operator_control_console.html
  - Tests: console_html_content_pin
  - Review fix (2026-11-06): the table is inert and dimmed and Previous, Next and Refresh are disabled while a refresh is in flight.

### PR DP — 2026-11-06 live incident: the disk-pressure archiver starved QuestDB 08:31–09:13 IST (app, storage, deploy)

**Approved by:** Parthiban, 2026-11-06 ("go ahead fix everything dude approved").

**Verified root cause (live logs, QuestDB SHOW PARAMETERS, errors.jsonl):** the box booted at 95% disk used; the disk-pressure leg exported 41 partitions back to back 08:31:05–09:13:11 (nine market_depth hours of 95–115M rows, 4–5 min each) through QuestDB HTTP /exp. QuestDB runs one shared network worker (`shared.network.worker.count=1`, `http.worker.count=0`) on one core, so each export held the thread every ILP /write and /exec needs: 14 BOOT-01, 30 reconnects, 2,935,971 tick rows and 2,331,360 depth levels rescued to spill, WAL probe blind x4. Underneath: `market_depth_book` exists with designated timestamp `timestamp` and 0 rows, so array rows are refused and inline depth writes 10 level rows per Full packet (~7 GiB/h); the Nov 5 pressure episode spent its 3 re-arms by 11:37 and held all night at 92%; the after-close depth pass stopped ~700 times at its 8% free floor while the drain hold kept the box up to 07:30. Same pattern Nov 4 and Nov 5. Ruled out: boot WAL replay (refused), evening restart (none), #2191, CPU quota throttling.

#### Design
- QuestDB gets its own HTTP worker pool (`QDB_HTTP_WORKER_COUNT=3`, review M6: export limit 4 → 2, workers = export limit + 1) so an /exp stream cannot hold the thread ILP /write and /exec use; host tuning stops forcing the network pool to 1.
- The pressure pass is gated: inside 08:45–15:40 IST it exports no market_depth partition unless used ≥ 90%, and exports at most one partition per in-session pass; a pass started before the open stops at its next partition boundary after 09:00.
- The pressure episode re-arm budget resets when the IST trading date changes or the session closes, and (review M3) after the 15:40 gate and on no-session days an escalated episode re-arms every poll with no cap and refunds passes that drop partitions, so 15:40 to the 16:30 stop reclaims back to back; the box is NOT kept up for it (cost lock).
- The after-close depth pass that stops at its disk floor requests a reclaim, and the drain hold no longer counts floor-blocked depth buckets (a floor-blocked hold is capped at one hour and counted).
- Boot self-heal: when `market_depth_book` exists with the wrong designated timestamp AND `count()` is 0 AND its WAL is applied AND `sequencerTxn` is unchanged around the count AND the depth spill replay is held (08:00–15:40 IST), RENAME it to `market_depth_book_lh01_<yyyymmdd>` (nothing ever deleted) and re-create it with `ts`; anything else keeps today's refusal (review fix: the first draft DROPPED it, racing the depth replay).

#### Edge Cases
Pressure at ≥ 90% inside the session; a partition export already running at 09:00; trading-date change while an episode is open; holiday and weekend; non-empty wrong-ts book table; QuestDB unreachable during the self-heal; HTTP worker count on a 1-core cpuset.

#### Failure Modes
Disk fills inside the session below 90%: the ingest shed steps (85%/92%) take their trigger from an escalated episode, and a gated in-session episode now escalates after five refunded passes with used% not falling (review M1; before, every gated pass was refunded and the shed lost its trigger), alarms unchanged; export refused (counted, retried next pass); self-heal rename fails (falls back to level rows exactly as today, coded warn).

#### Test Plan
Unit tests for the gate (time × used% × table), the re-arm reset on date change, the drain-hold exclusion, the self-heal guard (0 rows only), a compose/host-tuning guard that the HTTP pool is separate. Scoped `cargo test -p` for app and storage.

#### Rollback
Revert the PR; the compose line is one deletion.

#### Observability
`tv_disk_pressure_pass_gated_total{reason}`, `tv_disk_pressure_rearm_reset_total`, `tv_depth_book_self_heal_total{outcome}`, `tv_drain_hold_floor_blocked_buckets` (local /metrics only, no new page).

- [x] DP-1 QuestDB HTTP worker pool + host tuning
- [x] DP-2 in-session gate + one partition per pass + pre-open deadline
- [x] DP-3 re-arm reset on date change / session close
- [x] DP-4 after-close floor → reclaim request; drain-hold exclusion and cap
- [x] DP-5 market_depth_book zero-row self-heal: RENAMED aside (`market_depth_book_lh01_<yyyymmdd>`), never dropped, only inside the depth replay hold with an unchanged `sequencerTxn` around the count (review fix)
- [x] DP-7 after-close depth pass floor: 8% (12.9 GB on the 150 GB box, where the disk sat all night: 795 early stops 15:45 Nov 5 → 05:35 Nov 6) replaced by one point above the 5% pinned-delete floor plus a 2 GiB byte floor, after asking for a reclaim and waiting up to 3 minutes; stale 644 GB comment fixed (floor value superseded by review M5 below)
- [x] DP-8 spill replay retires the LAST spill file too once its hour has closed and it has been quiet (`spill_file_may_still_be_appended`); before, `depth-dhan-498258.dspl` (2.6 GB, 3 Nov) was replayed every evening
- [x] DP-9 the pressure-episode log text and the `pressure_hot_days` config comment say that market_depth HOURS (yesterday's included) are eligible; only DAY partitions keep the today+yesterday floor
- [x] DP-10 the re-arm budget also refills when a session depth hour passes its hot window (`rearm_window_key`), not only at the date change and the close; config comment carries the measured ~45 GB/day DB + ~20 GB WAL on 150 GB
- Implemented 2026-11-06 on branch `dp-2026-11-06`: `disk_pressure::{pressure_pass_limits, rearm_window_key, refresh_rearm_budget}`, `partition_archive::{ArchivePassLimits, apply_pass_limits, pass_deadline_reached}`, `disk_pressure_boot` (gate, refill, GatedProgress), `depth_persistence::self_heal_empty_market_depth_book`, `tick_spill_replay::spill_file_may_still_be_appended`, `deferred_depth_pass::disk_stays_low`, `drain_hold::DayWork::deferred_floor_blocked`, `hot_path_telemetry::record_stage_nanos_weighted`, `host_capacity_minute::record_process_core_count`, `ensure_questdb::QUESTDB_ENV`, `questdb_compose_env_guard.rs`. Deviation: the pre-open pass stops at its next partition boundary after **08:45** IST (the gate start, per the coordinator brief), not 09:00 as the Design line says.
- [x] DP-6 telemetry: `HostSampler` reads the core count before the background pin (it read 1 on a 2-core box, so `process_cpu_pct` is a share of one core); `hot_path_latency_minute` gets a per-tick figure for `drain_main_frame` (an eighth, never-paged stage `drain_main_tick`: each main-feed frame's drain time divided by its tick packets, recorded with weight = tick packets through the O(1) `record_stage_nanos_weighted`, DHAT-gated; a per-tick AVERAGE within a frame, and since 1,024 ns is a bucket edge, `p99_ns <= 1024` means under 1 µs) and writes NULL for `samples_over_1024ns` on the lag, dwell and receipt stages, where it is 100% by construction; runbook note that `ts` is IST written as Z (compare with `dateadd('m', 330, now())`)

##### PR DP review fixes, 2026-11-06 (three reviewers: hot-path, security, hostile)

- [x] H1 a gated (capped) pressure pass drops every table the run-start `wal_tables()` probe found behind BEFORE its cap, the cap counts partitions actually EXPORTED, and a gated pass whose only problem is `wal_not_applied` classifies StoodAside (before: the cap took a ticks day still being written, read Dropped(0) and paged a false STORAGE-GAP-05) — `partition_archive::{wal_lagging_tables, drop_wal_lagging, ArchiveRunSummary::pass_gated}`, `disk_pressure_boot::classify_pressure_pass`
- [x] M1 refunded passes (gated progress, or an in-session stand-aside at 90%+) that do not lower used% five times in a row set `EpisodeState::gated_stalled`, which escalates — `disk_pressure::{GatedStallTracker, GATED_STALL_PASSES}`
- [x] M2 a floor stop by a pass that wrote rows or cleared a bucket restarts `FLOOR_BLOCKED_SINCE_UNIX` — `deferred_depth_pass::next_floor_blocked_since`
- [x] M3 after the 15:40 gate and on no-session days: no re-arm cap (`lift_rearm_limit`), passes that drop partitions are refunded (`refund_off_session_progress`); box NOT kept up longer; base.toml comment corrected
- [x] M4 the 3-minute floor wait runs BEFORE the depth-partition hold and only inside the window; under the hold the floor is read without waiting — `deferred_depth_pass::run_after_close_pass`, `wait_for_run`
- [x] M5 after-close floor = `max(5% line + 7 GiB rewrite + 2 GiB, 10 GiB)` (`after_close_floor_bytes`, ~16 GiB on 150 GB); the reclaim is woken only above the 5% line (`space_request_safe`)
- [x] M6 `QDB_HTTP_EXPORT_CONNECTION_LIMIT` 4 → 2, `QDB_HTTP_WORKER_COUNT` 2 → 3; guard pins workers > export limit; `ensure_questdb` mirror follows
- [x] M7 a stood-aside in-session pass reruns only when the re-arm key moves or used% crosses 90 (`in_session_rerun_skippable`); the raw uploader is woken in session only at 90%+ (`raw_upload_wanted`)
- [x] L1 the gate reads the calendar (`pressure_session_day`: `is_session_day`, Muhurat window from `muhurat_session_secs`), and a pass started after the gate or on a no-session day stops at the next session day's gate (`OffSessionDeadline`)
- [x] L2 the fallback `docker run` passes a cpuset only when `TV_QDB_CPUSET` is set; an IPv6 bind is bracketed in the `-p` spec
- [x] L5 `drain_main_tick` docs: the frame time includes non-tick packets, and a green tile is the 1,024 ns bucket, not ≤1,000 ns; frame duration computed once; `PROCESS_CORE_COUNT` read before `available_parallelism`; stale "seven a minute" and spill-replay comments fixed

### PR AL — 2026-11-06 live incident: alarm truth and retries (app, storage)

**Approved by:** Parthiban, 2026-11-06 ("go ahead fix everything dude approved").

**Verified:** `tv_dhan_ws_lag_max_ms{class="fno"}` read 4,038,655 ms (67 min) while `{class="index_spot"}` read 1,923 ms and steady hand-off timings are microseconds: an illiquid option's old last-trade time is counted as delivery lag, so `dhan-feed-delay-high` stays in ALARM all session. SCOREBOARD-01 fires daily because the boot DDL and the 15:45 rollup make one 10 s attempt against a stalled QuestDB and never retry (5 Nov `ws_connection_daily` / `feed_scoreboard_daily` rows missing).

#### Design
- Feed-delay worst-lag recorder counts a packet only when that contract's trade time moved forward since its last packet (a new trade), and never the first packet after a subscribe.
- Scoreboard and ws-connection rollups retry every 5 min until success or 16:20 IST; boot DDL for the scoreboard and episode tables retries with backoff instead of one 10 s attempt.
- Backfill 5 Nov with the existing `TICKVAULT_SCOREBOARD_DATE` re-run after deploy (operator step, idempotent).

#### Edge Cases
A contract whose first packet carries a trade newer than subscribe; counter restarts; repeat quotes routed to tick_quotes; rollup succeeding on the last retry; process stop during a retry.

#### Failure Modes
QuestDB down all evening: rollup gives up at 16:20 with one coded error (as today), nothing worse.

#### Test Plan
Unit tests: lag recorder ignores non-advancing trade times and first packets; retry schedule; DHAT unchanged on the drain.

#### Rollback
Revert the PR.

#### Observability
`tv_scoreboard_rollup_attempts_total{outcome}` local only; no new page.

- [x] AL-1 feed-delay recorder counts new trades only
- [x] AL-2 scoreboard / ws-connection rollup + boot DDL retries
- [x] AL-3 (needs a dated noise-lock row first) questdb-disconnected 3-of-5 datapoints; risk-gap-03 period 300 s

#### Owner decisions, 2026-11-06 (decision card, recorded verbatim)
- Feed-delay page: **"Index feed only (Recommended)"** — page only when the index/spot class is over 60 s late; stock options keep a dashboard-only number; count only real new trades. (Noise-lock §2.6 row edited in the same PR, rule-file-first.)
- Noisy alarms: **"Yes, quieter (Recommended)"** — questdb-disconnected fires on 3 bad minutes out of 5; RISK-GAP-03 clears 5 minutes after the condition ends (period 300 s). (Noise-lock dated row in the same PR.)
- Main-feed depth data: **"Keep, compact form (Recommended)"** — keep saving it, as 2 book rows per packet (DP-5).
- 1 µs gate: **"Honest 2.5 µs for now (Recommended)"** — Full-packet frames get their own measured 2.5 µs key; Quote frames keep 1 µs; lower it as the code improves.

- [x] AL-4 feed-delay alarm re-pointed to the index/spot class gauge (EMF selector + live-lane-alarms.tf), noise-lock §2.6 dated row
- [x] AL-5 RISK-GAP-03 late-attach noise: the live lane's silence detector (`DetectorConfig::live_lane`, crates/core tick_gap_detector + crates/app dhan_feed_stack) gives a seeded `NSE_FNO` contract a 10-minute warmup and floors its judged cadence at 60 s; indices and cash stocks are judged exactly as before (dead-class rollup not delayed). Tests: `test_regression_a_late_attached_sparse_option_is_not_judged_for_ten_minutes`, `test_in_attach_warmup_never_applies_to_an_index_or_a_cash_stock`, `test_index_and_cash_stocks_are_judged_as_before_from_the_first_scan`
  - Verified (2026-11-06 live, measured on the box, NSE_FNO, 10:00-11:00 IST, about 10,329 contracts, ticks plus tick_quotes): median 207 packets an hour (about 17 s apart), p10 107 an hour (about 34 s), and the quietest contracts sent 1 to 3 packets in the whole hour (minimum 2 an hour, 3 contracts). So the Dhan "every ~30 s" assumption is false for the quietest contracts. In the live lane a stock option that has ticked never counts toward RISK-GAP-03 through silence (judged sparse on the 60 s floored cadence); a contract that only sent its subscribe snapshot never counts; only a seeded option that sends nothing at all past the warmup still counts. Tests: `test_a_one_packet_per_40_minutes_contract_never_counts_toward_risk_gap_03`, `test_a_contract_that_only_sent_its_subscribe_snapshot_never_counts`
- [x] AL-6 holiday-calendar reminder noise: `HolidayCalendarCoverageLow` pages at most once per ISO week while more than 14 days of coverage remain (week persisted in `data/state/calendar-staleness-week`, temp file + rename), every boot at 14 or fewer, run out or empty; gauge every check (crates/app calendar_staleness). Tests: `test_more_than_14_days_left_pages_once_per_iso_week`, `test_14_or_fewer_days_run_out_or_empty_page_every_boot`, `test_last_paged_week_round_trips_through_the_file`, `test_a_damaged_week_file_reads_as_not_paged`
- Note (AL-2): only the same-day run retries (`is_same_day_run`); a past-day `TICKVAULT_SCOREBOARD_DATE` backfill makes one attempt. DDL retries stop after one statement exhausts its budget (later statements one attempt each). Tests: `test_run_scoreboard_ddl_statements_*`, `test_exec_scoreboard_ddl_with_retry_*`, `test_rollup_retry_delay_secs_*`
- Review fixes (2026-11-06, three reviewers): AL-2 retries the WHOLE attempt (DDL, reads, build, write); every QuestDB failure before the final attempt logs `info!` with no code and returns before anything else is written; at most 8 attempts and none after 16:20 IST (`rollup_attempt_is_final`); zero appended rows is never counted `ok`. AL-1 `advanced` also excludes the replay hand-over gap packet; its exclusions count under reason `not_new_trade`. AL-5 keeps the detector verdict RAW (subscribe reconcile and the dead-class rollup read it) and gates only the page through `SilenceReport::warming_up` and `alarm_sparse`; the warmup starts at the first of seed or first packet. AL-6 week file: regular-file check, 2 s read timeout, exclusive 0o600 temp file. RISK-GAP-03 honest limit recorded in noise lock §2.16. Tests: `every_questdb_failure_in_the_attempt_is_quiet_until_the_final_attempt`, `test_rollup_attempt_is_final_caps_at_eight_attempts_and_the_deadline`, `test_regression_advanced_is_false_on_the_packet_that_ends_the_hand_over_gap`, `test_warmup_never_rewrites_the_raw_verdict_for_reconcile_and_the_class_rollup`, `test_a_warming_up_never_ticked_contract_still_reads_missing`, `test_regression_a_contract_that_ticks_before_its_seed_still_gets_the_warmup`

### PR CI — 2026-11-06: nightly CI truth (workflows, benches)

**Verified:** full-test-nightly fails on "No space left on device" while linking ~159 app test binaries with full debuginfo (no test assertion failed; 8 nights red); the aarch64 job is killed by runner shutdown; the bench gate fails Full-packet frames at 1.5–4.6 µs/tick against a 1 µs key that was set from Quote frames; `order_path_oms_order_update_fill` failed +8.3% (10 ns on 128 ns) with no code change since its baseline.

- [x] CI-1 nightly test jobs build with `CARGO_PROFILE_DEV_DEBUG=0` / `CARGO_PROFILE_TEST_DEBUG=0`, docker prune and a `df -h` before/after (x86 and aarch64) — `.github/workflows/full-test-nightly.yml` (job env, prune + `df -h /` trap, duplicate `cargo check` step removed), `github_workflow_guard.rs::nightly_builds_without_debug_info_and_keeps_one_issue`, `shell_budget_guard.rs` ceiling 83 → 60
- [x] CI-2 nightly updates one open issue instead of opening a new one each night, and prints the failing test names — one step "Report regression on the one open issue" (search, comment, else create; `grep -m 60` of FAILED/panicked/error[/No space left first)
- [x] CI-3 `feed_drain_main_feed_full` = 2,500 ns key for Full-packet frames (owner card above); Quote frames keep `feed_drain_main_feed` = 1,000 ns; CLAUDE.md key count updated — `quality/benchmark-budgets.toml` (key above `feed_drain_main_feed`; Full ids renamed `feed_drain/main_feed_full_frame_4[_own]`), `drain_tail_gate::MAIN_FEED_FULL_DRAIN_BUDGET_KEY` + `test_real_budget_file_routes_full_and_quote_ids_to_their_own_keys`, `benches/feed_drain.rs::full_feed_drain_tail_gates`, `feed_drain_full_frame_evidence.rs::test_full_and_quote_tail_gates_read_their_own_budget_keys`, CLAUDE.md 37 → 38 keys
- [x] CI-4 finish and ship the never-opened `claude/assurance-fix-w4` (confirm parked live acks, W4) as its own PR after these
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Sub-bullet: the W4 code is on main in #2187, and what remained was the W4 tick plus the CLAUDE.md row. Both are in 1a53c319f (#2194): plan line 701 has '- [x] W4' and CLAUDE.md has the 'ParkedConfirm, confirm_parked_if_due' row. The code is in crates/storage/s
  - 2026-11-06: the W4 code is already on main (#2187); the branch is superseded, not cherry-picked (see W4). What is left to ship is the W4 tick and its CLAUDE.md O(1) row (branch `w4-2026-11-06`); tick this once that merges.

### PR TG — 2026-11-06: tests for the incident's worst-case combinations (storage, app)
- [x] TG-1 slow-QuestDB boot: the six audit/rollup ensures retry, DEDUP keys reach the table before the first ILP row (`cov_audit_ddl_slow_boot.rs`)
  - Files: crates/app/tests/cov_audit_ddl_slow_boot.rs (local stand-in QuestDB; no production change)
  - Tests: `test_regression_tg1_audit_ensures_retry_until_all_six_tables_are_keyed` (two refused attempts, then all six DEDUP keys accepted, each carrying `feed`), `test_regression_tg1_spill_drain_writes_nothing_while_the_dedup_key_is_refused`, `test_regression_tg1_spill_drain_keys_the_table_before_the_first_write`
  - Honest limit (unchanged, recorded at `DdlTables::AuditTables`): only the spill-replay path is gated on the key; a live consumer row written before the background re-run lands can still auto-create its table unkeyed.
- [x] TG-2 WAL catch-up against a stalling QuestDB (ack timeout, lag pause, clock run-out) (`chaos_catchup_slow_questdb.rs`)
  - Files: crates/app/tests/chaos_catchup_slow_questdb.rs (decision logic: `AppliedWatermark` ack accounting, `wal_catchup_lag_step`, `wal_catchup_budget_secs`; the pause-loop model is source-pinned to the loop in `dhan_feed_stack.rs`)
  - Tests: `test_regression_tg2_ack_wait_times_out_on_a_writer_stalled_by_questdb`, `test_regression_tg2_ack_wait_refuses_when_only_the_depth_writer_is_stalled`, `test_regression_tg2_ack_wait_succeeds_when_questdb_recovers_inside_the_bound`, `test_regression_tg2_ack_wait_refuses_a_batch_that_landed_nowhere_without_waiting_out_the_bound`, `test_regression_tg2_acks_during_a_questdb_stall_do_not_raise_the_skip_watermark`, `test_regression_tg2_lag_pause_against_a_stalled_questdb_ends_within_its_bounds_all_day`, `test_regression_tg2_lag_pause_resumes_on_the_first_poll_after_questdb_recovers`, `test_regression_tg2_pause_model_matches_the_catch_up_loop_source`
- [x] TG-3 archiver /exp 429 and slow export keep the partition and stop within a bound
  - Files: crates/storage/src/partition_archive.rs (one `mod` line), crates/storage/src/partition_archive/stub_integration_tests/tg_export_regressions_tests.rs (reuses the stub QuestDB + S3 harness)
  - Tests: `test_regression_tg3_export_429_keeps_every_partition_and_uploads_nothing` (429 body is a valid 3-row CSV; bite-checked: removing the `/exp` status check fails it), `test_regression_tg3_a_partition_kept_by_429_is_archived_once_exp_answers`, `test_regression_tg3_stalled_export_keeps_partition_and_pass_ends_within_bound`, `test_regression_tg3_trickling_export_keeps_partition_and_pass_ends_within_bound`
  - Bound tested here: per-run cap + one `/exp` per partition per pass + the export client timeout. The in-session time cap (`ArchivePassLimits`, PR DP #2196, merged after these tests were written) is covered by DP's own tests (`test_stub_with_pass_limits_skip_depth_cap_and_deadline`, `test_regression_deadline_only_pass_is_not_gated_on_wal_lag`, `test_pass_deadline_reached_boundaries`), not here.
- [x] TG-4 nightly contention test: production compose limits, one hour of depth, archiver export concurrent with ILP writes and /exec probes
  - Files: crates/storage/src/partition_archive.rs (one `mod` line), crates/storage/src/partition_archive/stub_integration_tests/tg4_export_contention_tests.rs (real QuestDB for `/exec`, `/exp` and ILP; the parent module's stub S3), crates/common/tests/ignored_test_guard.rs (allowlist entry), .github/workflows/chaos-nightly.yml (one step after the chaos step against the lane's compose stack, `TV_QDB_REAL_REQUIRED=1`; the build step folded to one line so the run-line budget stays 64; timeout 60 → 80 min), docs/error-runbooks/wave-2-error-codes.md (STORAGE-GAP-05 note)
  - Tests: tg4_archiver_export_contention_against_real_questdb
  - Reproduce with the isolated QuestDB compose fixture: `TV_QDB_REAL_HTTP=127.0.0.1:9000 TV_QDB_REAL_REQUIRED=1 cargo test -p tickvault-storage --lib tg4_archiver_export_contention_against_real_questdb -- --ignored --nocapture`. This ignored test seeds one `market_depth` hour ten days back (`TV_TG4_DEPTH_ROWS`, default 5,000,000, about 5% of a live hour), then runs the real `archive_and_drop_old_partitions` while a `TickWriter` flushes `TV_TG4_TICK_ROWS_PER_SEC` (default 5,000) rows every 500 ms, `/exec` `SELECT 1` runs once a second and a second `/exp` stream of the same hour fills the export limit of 2. Fails when any flush or probe fails, a flush started in the pass takes over `ILP_REQUEST_TIMEOUT_SECS` (5 s), or a probe over `PROBE_REQUEST_TIMEOUT_SECS` (2 s); also fails unless the hour was exported and dropped, at least 5 flushes and 5 probes started inside the pass, and every tick row landed.
  - Not run against a real QuestDB in this session (no Docker daemon in the build container): compiled, and its skip path checked. The first scheduled chaos-lane run is its first real run; until then its pass/fail and its run time are Unknown. Concurrent writes go to `ticks`, not `market_depth` (a write to the exported table makes the pre-export WAL gate skip it).

### PR PF — 2026-11-06: per-tick in-memory path toward under 1 µs with live proof (storage, app, config)
**Approved by:** Parthiban, 2026-11-06 ("i need always less than one microsecodn across the entore codebase workspace woth a real tiem proof"; "go ahead fix everything dude approved"). Honest scope: in-memory per-tick steps only; network, disk and database steps cannot be under 1 µs.
- [x] PF-1 turn on `[tick_storage] own_ilp_encoder` in production config (byte-identical proof exists, bench p99 ~0.8 µs vs library 1.8–2.4 µs), with a one-session live read of `hot_path_latency_minute` per-tick figures before/after — `config/production.toml` `[tick_storage] own_ilp_encoder = true`, `production_config_wiring.rs::test_production_turns_on_the_own_ilp_encoder`; base.toml stays OFF. Live read: the before figures are the 2026-11-06 session (library encoder); the after read is the first session after deploy
- [ ] PF-2 measure core placement (QuestDB cpuset 0 vs main runtime workers) with `tv_hot_thread_run_delay_ns_total` and decide; no change without numbers
- [ ] PF-3 profile the drain's per-packet cost on the live shape (cold 25k-instrument maps) and cut the largest step
- PF measurement 2026-11-06 (x86, loaded host, 25,000 instruments, 1 packet/frame, DRAM-cold mode): production shape (Full, library encoder, 10 level rows) p50 7.5 µs / p99 22–30 µs per tick; with book rows 4.1 / 10.7 µs; plus own encoder 3.2 / 8.3 µs. Under 1 µs is not reachable while the drain encodes ILP text (~1.5 µs per Full tick alone). Ranked cuts, each with an old-vs-new proof:
- [x] PF-4 move ILP encoding off the drain: drain pushes a fixed ~200 B binary record per tick into a pre-allocated per-flush buffer; the writer thread encodes with the same write functions (byte-identical proptest over random tick streams; rescue/spill/watermark tests)
  - 2026-11-06 design panel (3 designs, 2 judges, read-only; `.claude/plans/research/pf4-design-2026-11-06.md`): corrections to this line: the staged record is 80 B (a copy of the persisted `ParsedTick` fields) or ~290 B (the existing `TickRow`), not ~200 B; the buffer is per batch and recycled; tick_quotes and feed_aux rows are included; three places encode (writer thread, rescue thread, the drain's cold inline fallback); depth book rows need a PF-4b of the same shape. Must-fix before code: per-batch contract-label pins (byte identity when labels republish mid-batch), encode-failure accounting on the writer before the ack, text bounds restated as row/RAM bounds plus a writer-side 32 MiB ceiling, golden fixtures recorded on today's code in an earlier commit. Owner decisions pending (see plan PF-4 open questions). Not measured: every ns figure is Assumed.
  - Owner decisions 2026-11-06 (decision card, verbatim labels): build it, **"Build it, existing row"** (the drain stages today's `TickRow` / `AuxPacketRow`, ~290 B; the text step moves to the writer and rescue threads; the 80 B record (PF-4c) is not built); encode failures **"Yes, count on writer (Recommended)"** (same drop counter, not-landed total and WAL replay; `IngestOutcome::WriteFailed` keeps `TickRowError` only); contract names **"Cap at 64 characters (Recommended)"** (longer names cut to 64 at publish with a counter, so the row size bound is a constant). Base design: the panel winner (risk-first, per-batch label pins).
  - Built 2026-11-06 (branch `pf4-on-main`; not deployed, not measured live). Files: `crates/storage/src/tick_stage.rs` (new: `StagedRow`, `StagedBatch`, pins, `encode_into` / `encode_counted`, the writer-side encode-failure backstop, `MAX_ILP_LINE_BYTES`, `MAX_PRODUCER_ROWS`, `TICK_STAGED_ROWS_PRESIZE`), `tick_persistence.rs` (drain stages; `pin_after_cut`; `FlushBatch` / `RescueBatch` carry staged rows; writer, rescue and cold paths encode; row bounds `PARKED_RESCUE_MAX_ROWS`; 32 MiB writer ceiling), `feed_aux_persistence.rs` (`append_aux_row_with_labels`), `candle_contract_labels.rs` (64-character cap, its own commit). Tests: golden fixtures recorded on the old code first (`tick_stage_golden_tests.rs`, `tests/fixtures/pf4_golden/`), pre-PF-4 append path kept verbatim as a proptest oracle (`tick_stage_oracle_tests.rs`: `proptest_pf4_staged_bytes_equal_the_legacy_append_{library,own}`, 1,024 cases each; pin-cut, writer-thread mock-server and rescue-thread tests), `tick_stage_tests.rs` (incl. `test_max_ilp_line_bytes_covers_a_maximal_row`), source-scan ratchet `tests/pf4_drain_never_encodes_guard.rs`, DHAT `tests/dhat_tick_row_append.rs` (zero per tick, also across a republish); every rescue/park/deferral/shutdown test ported, none deleted. Bench `tick_row_append` (x86 dev container, per row, median): full 1,111 → 123 ns (library) / 521 → 131 ns (own); own-encoder p99 1,165 → 332 ns. The text cost moved to the writer thread (not timed). Depth rows still encode on the drain (PF-4b).
- [x] PF-4b the same for the inline depth BOOK rows (`market_depth_book`, 2 per Full packet, live in production with `[depth_storage] array_rows` on): the drain stages a typed row, the depth writer thread, the depth rescue thread and the drain's cold `off_worker` paths write the text with the unchanged line writer
  - 2026-11-06 measured first (x86 dev container, release, Criterion median; same machine, same session; noisy host, the Full tail gate failed before and after): `depth_row_append/book_row_5` 402 → 63.3 ns per book row (p50 401 → 105 ns, p99 728 → 197 ns); `feed_drain/main_feed_full_frame_4_own` (4 Full packets, inline book rows, own tick encoder) 8.09 → 3.86 µs per frame (2.02 → 0.97 µs per tick); `feed_drain/main_feed_full_frame_4` (library encoder) 7.99 → 3.93 µs; new `feed_drain/main_feed_full_frame_4_own_nodepth` (same frames, no inline depth) 2.43 → 2.36 µs, so the depth share of the Full drain fell from 5.66 to 1.51 µs per frame (1.41 → 0.38 µs per tick). Full frame p99 (one `Instant` pair per frame): own 18.9 → 13.0 µs, library 18.5 → 10.5 µs; the amortized Full tail gate (2.5 µs per tick) still fails on this host (own 3.25, library 2.63 µs per tick, from 4.74 / 4.62). Not measured on the production host; not measured live.
  - Built 2026-11-06 (branch `pf4b-on-main`, local commits only; not pushed, not deployed). Files: `crates/storage/src/depth_stage.rs` (new: `StagedBookRow`, `DepthStagedBatch` with a value arena, pins, `book_line_len` / `escaped_symbol_len` (exact text size), `encode_into` / `encode_counted`, the writer-side encode-failure backstop), `crates/storage/src/depth_persistence.rs` (`write_book_line_into` moved out unchanged; `append_book_row_inner` stages; `stage_pin_after_cut`; run-table carry across a direct discard; `DepthFlushBatch` / `DepthRescueBatch` carry staged rows; writer-thread `encode_staged` into a reused scratch; rescue `spill_payloads` / `staged_text` / `recycle`; `park_bytes` by capacity; `spill_batch_on_drain`; spare staged lane), `crates/storage/src/lib.rs`, `crates/app/src/dhan_feed_stack.rs` (rescue thread recycles; `pending_book_bytes` returns the staged rows' text), `crates/app/benches/feed_drain.rs` (`_nodepth` target), `crates/storage/benches/depth_row_append.rs` (doc), CLAUDE.md (new `depth_stage.rs` row plus dated notes on the park, inline-depth, DT-small and tick_stage rows).
  - Tests: golden fixtures recorded on the OLD code in the earlier commit (`depth_stage_golden_tests.rs`, `tests/fixtures/pf4b_golden/`: three light streams compared batch by batch, flush and rescue queues, one heavy-publish stream compared whole), the old append kept as an oracle (`depth_stage_oracle_tests.rs`: `proptest_pf4b_ordered_bytes_equal_the_legacy_append` and `proptest_pf4b_stress_lines_equal_the_legacy_append`, 256 cases each, plus park-at-shutdown, rescue-thread, writer-thread, mid-run republish across a discard and ninth-table cut tests), `depth_stage_tests.rs` (`proptest_book_line_len_is_exact`, 512 cases; encode failure counted once; pins; pre-size; `test_pf4b_drain_book_append_never_writes_ilp_text` source ratchet). Existing DHAT gates cover the drain (`dhat_depth_book_row_presize` 0 blocks, `dhat_live_ingest_seam`), so no new DHAT target.
  - Review round 1 (2026-11-06, 6 lenses, 2 refuters per finding), fixed in one new commit: (1) a book writer's grown text buffer is dropped on the writer thread, never parked in the buffer lane it does not read (`test_book_writer_thread_drops_a_grown_text_buffer_instead_of_parking_it`); (2) `MAX_DEPTH_STAGED_SPARE_RAM_BYTES` derived from the 9 MiB text bound (`MIN_BOOK_LINE_BYTES` 128), about 29 MiB of address space per batch at the worst, so a batch grown only up to the flush trigger (depth-20/200 rows) is still recycled; the depth-200 arena growth is NEW on the drain vs the old text buffer, wording corrected (`test_a_batch_grown_to_the_flush_trigger_is_still_recycled`, `test_min_book_line_bytes_is_a_floor_for_every_label`); (3)/(5) the book regrow and crossing-frame tests now assert on the staged batch (capacities and pointers); (4) the v2 one-record spill test spills the real staged bytes; (6) book twin of the spare-boundary tests (`test_book_hand_off_installs_a_staged_spare_at_the_presize_boundary`); (a) new DHAT `crates/storage/tests/dhat_depth_book_hand_off.rs` (0 blocks for flush and rescue cycles with recycled batches and a mid-run name republish), listed in ci.yml (storage DHAT 12 -> 13); (b) the stress proptest no longer claims parks or inline spills; deterministic `test_inline_spill_of_staged_rows_writes_the_legacy_bytes` added beside the park test. The `_own_nodepth` bench id is gated by the existing `feed_drain_main_feed_full` budget and `feed_drain_main_feed_full_frame_4` divisor (substring; no new key).
- [x] PF-5 batch the seal hand-off per frame (same `BufferedSeal` sequence, escalation path tested)
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): closed as obsolete. Measured, then deliberately NOT built (2026-11-06 sub-bullet). The harness is crates/storage/tests/seal_handoff_burst_harness.rs:seal_handoff_burst_cost_per_seal_vs_batched; it was allowlisted in the #2201 work and reached main via d12856fed #2269. Batching is
  - 2026-11-06 measured, NOT built (no change without numbers; the numbers argue against it). Harness `crates/storage/tests/seal_handoff_burst_harness.rs::seal_handoff_burst_cost_per_seal_vs_batched` (`#[ignore]`d, release, x86 dev container, load ~2.3, 200,000 bursts per shape, each figure includes one ~29 ns `Instant` pair divided by the burst size). Production shape (writer empties the queue every 100 ms, one burst per 5 µs frame), per-seal `try_send` vs a batched prototype (one crossbeam item holding up to 8 seals), ns per seal:

    | Seals per frame | per-seal p50 / p99 | batched p50 / p99 |
    |---|---|---|
    | 1 | 50 / 227 | 96 / 564 |
    | 2 | 38.5 / 260 | 67.5 / 314 |
    | 4 | 29.2 / 171 | 28.5 / 154 |
    | 8 | 34.5 / 130 | 17.5 / 79 |
    | 16 | 36.2 / 76 | 21.9 / 53 |
    | 64 | 15.3 / 64 | 8.3 / 41 |

    Batching is slower for 1 to 2 seals per frame (Assumed the common frame: one tick sealing its 1 s bar, plus 1 m at a boundary) and saves 10 to 20 ns p50 per seal only at 8 or more; every shape is already well under 1 µs per seal. A fixed-size batch item (the queue must not allocate) also costs 8× capacity at the same 46 MB (about 31,250 items, a 1-seal frame filling an 8-seal slot) or about 356 MB to keep 250,000 slots, and changes the hand-off type for every producer and the writer's take loop. Batching wins clearly only against a consumer spinning on `try_recv` (p50 165 → 17 ns at 64 seals), which production does not run. Recorded in the CLAUDE.md `SealSender` row. Reopen only if a live per-frame seal-count histogram shows bursts of 8 or more are common.
- [x] PF-6 one shared instrument index (gap detector, backup dedup, spot store keyed by the aggregator slot; identical verdicts under proptest)
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): closed as obsolete. Measured, then deliberately NOT built. The decision is recorded in 4189e98a8 (#2203, 'record why PF-6 (shared index) ... measured and not built') and in the CLAUDE.md tick_gap_detector row ('CHANGED 2026-11-06 (plan item PF-6) — measured, not built; nothing ch
  - 2026-11-06 measured, NOT built (no change without numbers; the numbers show no gain). What the drain probes per tick today: (1) backup dedup: one bit test in an 8 KiB filter for every tick outside the backup set, a hash probe only for the backup set (≤ 1,000 by default) and filter false positives; it runs BEFORE the fold to drop second copies, so there is no fold slot to share and its common case is cheaper than any slot lookup. (2) spot price store: spot segments only (~4% of ticks), and the attach tasks read it by composite key from their own tasks, so its concurrent index has to stay. (3) gap detector: one composite-key probe of its own index on every tick, the only candidate.
  - Detector alone (x86 dev container, release, random keys over 25,000 per table, every figure includes one ~28 ns `Instant` pair): one table: `observe` p50 110–113 / p99 293–312 ns, its index probe alone p50 54 / p99 90, the update given the slot p50 75 / p99 182–193; 160 tables (~528 MB, out of cache): `observe` p50 648–663 / p99 1,118–1,148, probe alone p50 287–304 / p99 635–662, update given the slot p50 321 / p99 644–717. In isolation the probe is about half the detector's cost.
  - Prototype (not committed): `TickGapDetector::observe_hinted` / `observe_tracked_hinted` take a slot hint only when that slot is in use and holds the key, which is exactly when the index maps the key to it (proptest against `observe` with kept, stale, wrong and out-of-range hints, resets and refusals: 70 detector tests passed); the drain probes the fold's index first (`MultiTfAggregator::lookup`) and keeps one detector slot per fold slot (100 KB). End-to-end harness, detector + `consume_tick` per tick, in-bucket shape, alternating passes, 3 runs × 4 rounds: cold (6 tables × 25,000 per shape, ~0.5 GB) today p50 920–1,006 / p99 1,518–2,202 ns, prototype p50 906–991 (one outlier round 1,366) / p99 1,508–2,523 (outlier 4,743); warm (1 table each) today p50 515–613 / p99 1,118–1,421, prototype p50 535–682 / p99 1,172–1,305. No measurable gain in either shape; warm leans slightly worse.
  - Why (Assumed, consistent with the numbers): today the detector's probe and the fold's probe are independent loads, so the CPU overlaps their cache misses; the prototype makes the detector's state wait on the fold's probe and the hint read (one dependent chain), so the miss it removes was already hidden behind the fold's. Not measured on the r8g host (Assumed the same; its cores also overlap independent misses). Reopen only if a live profile (PF-3) shows the detector probe on the critical path.
- [x] PF-7 candle slot layout split (per-tick vs seal-only fields) + prefetch after the index lookup (restart_differential + consume_tick equality proptest) — shipped as the cache warm-up only; the layout split was measured and NOT built (note below)
  - Files: crates/trading/src/candles/fold_warm_up.rs (new), crates/trading/src/candles/aggregator_cell.rs (`AggregatorCell::warm_for_tick`), crates/trading/src/candles/multi_tf_aggregator.rs (call after `slot_index`, `#[path]` test module), crates/trading/src/candles/multi_tf_aggregator_pf7_tests.rs (new), crates/trading/benches/candle_fold_cold.rs (new), quality/benchmark-budgets.toml (`candles_cold_consume_tick`)
  - Tests: `proptest_warm_up_never_changes_a_bar` (256 cases; old fold = warm-up off on the thread; compares every emitted bar, every outcome and the whole slot state; bite-checked: a one-field write on the old path fails it at step 4), `test_warm_for_tick_runs_on_a_rolling_stream_and_matches_the_old_fold`, `fold_warm_up::tests::*` (incl. the compile-time line-coverage check `covers_every_line`); restart_differential, fold_golden_digest, dhat_multi_tf_fold unchanged and passing
  - 2026-11-06 measurement (x86 dev container, `candle_fold_cold`, twelve 25,000-slot tables walked at random, interleaved A/B, 4 rounds, per-tick Instant pair included): rolling shape p50 1.28–1.31 → 0.98–0.99 µs, p99 2.0–2.5 → 1.5–1.7 µs; in-bucket shape p50 1.13–1.18 → 0.89–0.94 µs, p99 2.0–3.8 → 1.4–1.6 µs; fully cache-hot `consume_tick_hit_500` +~25 ns per tick. Why no prefetch instruction: the trading crate denies `unsafe`, `_mm_prefetch` needs an `unsafe` block, and the aarch64 intrinsic is unstable in 1.95; plain loads run on both targets. Why no layout split: an `unsafe` whole-slot `prefetcht0` experiment (never committed), which is the most a hot/cold split can buy, measured cold-roll p50 0.91–1.05 µs, within the noise of the loads; the slot stays 2,864 B. Under 1 µs is still not met at p99 with the slot out of cache. Not measured on the r8g host (Assumed: a 36 MB L3 against 72 MB of slots behaves like the cold shape).
  - Review round 1 (2026-11-06): the bench now checks the shape it times (`ShapeCount::check` on the untimed settling pass, on the Criterion ticks and on every report pass: no refusal, no seal for Hit, a seal on more than half the ticks for Roll; `shape_check_self_test` proves it fails a Roll run labelled Hit, a Hit run labelled Roll and a refusal). Header states that the indexes (~1 MB per table) stay in the dev L3 so the slot is what misses, and that every figure includes one `Instant` pair (measured p50 29–39 ns, p99 39–48 ns over two runs). Criterion medians for the gate ids (one run each, not interleaved): `candles_cold/consume_tick_hit_25k` 1,011 ns and `consume_tick_roll_25k` 1,124 ns with the warm-up, 1,309 / 1,424 ns without it. `bench-gate.sh` reads Criterion's median, the median of the 30 per-sample MEANS, not the per-tick p50 above, so it reads higher than the report.
- [x] PF-8 per-frame batching of per-tick atomic counters (ingest_ticks, conservation ledger, tick_ts_placement, tick_quotes count, repeat_quote)
  - Measured 2026-11-06, NOT shipped (no gain on the measured live shape). x86 dev container, release bench profile, production metrics recorder installed (`PrometheusBuilder::build_recorder`), `feed_drain` Full fixture with the own encoder and inline depth book rows; a temporary harness, not committed. The per-tick counters on the drain path are five: `tv_dhan_feed_ingest_ticks_total`, the conservation ledger (`note_row_appended`: load + `fetch_add`), the placement mark and counter (`fetch_max` + add), the `tick_quotes` counter, and one delivery-lag exclusion counter (repeat / not-new-trade / not-a-trade). Micro, the five per tick with a recorder: 4-tick frame p50 361 ns (about 80 ns per tick after the clock pair), one add per frame batched 81 ns. Drain, per-tick p50 (12 unbatched runs, 6 per batched build, interleaved): 4-packet frames 1,637-1,698 ns unbatched (median 1,648), 1,607-1,630 ns batched (median 1,614) and 1,615-1,650 ns with the batch only on stacked frames (median 1,619): about 30 ns per tick, 2%. 1-packet frames 1,665-1,761 ns unbatched (median 1,675), 1,690-1,769 ns batched (median 1,699) and 1,697-1,709 ns with the batch skipped for one-packet frames (median 1,703, one 2,331 outlier left out): about 25 ns slower in both builds, so the cause there is not the batch bookkeeping (Assumed: code layout between builds; not isolated). Without a recorder the drain read 1,581-1,640 ns, so every recorder-backed counter on the drain together is about 55 ns per tick. Built and tested before the decision: storage `tick_frame_counts` (`FrameCounts` held per frame, published on every way out; proptest against the row-by-row oracle, 1,024 cases, with ledger day-slot resets and the placement mark), app `begin_frame_counts` / `end_frame_counts` around the frame walk with the lag exclusions in `FrameTally`. Storage subset tests passed (30); the app tests were written but not run. Not shipped because the PF measurement's production shape is one packet per frame (live frames-per-tick ratio Unknown: `hot_path_latency_minute` `drain_main_frame` vs `drain_main_tick` samples would give it). Revisit only if that ratio shows stacked frames are common; the gain cap is about 55 ns per tick.
  - Closed 2026-11-23 (measured live, not built): the frames-per-tick ratio the line above left Unknown was read from the production `/tickvault/prod/metrics` log group, `tv_hot_path_stage_ns_count` per scrape, 09:42 to 09:45 IST on Mon 23 Nov: `drain_main_frame` 121,784 / 128,194 / 125,969 against `drain_main_tick` 122,889 / 128,136 / 126,104, so about 1.00 tick packet per main-feed frame. Stacked frames are not common, so per-frame batching has nothing to batch and the gain is about 0; the 2026-11-06 decision stands and nothing is built. Revisit only if that ratio moves well above 1.

### PR AA — 2026-11-07: the box copies to S3 and deletes by itself (storage, app, config)

**Approved by:** Parthiban, 2026-11-07 (Quote 51: cards "Copy 6 Nov to S3, then delete" and "Approve both (Recommended)"; "ensure to cover al these cases before copying and deleting").

**Verified root cause (CloudWatch 3–7 Nov, S3 listing, code read):** the archiver dropped 201 partitions with verified copies but (1) deletes by age only (~24.5 h; `MIN_HOT_DAYS = 2` under pressure; hour path for `market_depth` only), (2) skips a whole table when `writerTxn != sequencerTxn` (233 skips, 15 pressure episodes freeing 0 bytes at 75–93%), (3) the daily leg latches done at ~15:47 while hours become eligible later, (4) runs ~50 min before the 16:30 stop and the drain hold does not count copy work, (5) a non-empty spill folder turns the `market_depth` hour path off for the daily leg.

#### Design
- AA-1 snapshot WAL gate: for a table with an old partition to copy, read `sequencerTxn` S, wait (bounded) until `writerTxn >= S`, while a process-wide archive quiesce lock holds every writer that can post into an old hour (WAL catch-up replay, spill replay, after-close depth pass); export, recount, verify, audit, re-check recount, drop. Live writers only post into the current hour.
- AA-2 hour path for `ticks`, `tick_quotes`, `market_depth_book`, `feed_aux_packets` (each table's `ts` meaning checked; IST correction as `market_depth`), 4 h floor, oldest hour first, never an hour with deferred-depth marks; the spill-folder switch-off of the hour path removed where the quiesce lock covers the spill replay.
- AA-3 projected-fill trigger: pressure also starts when hours-to-full (`DiskFillWindow`) is under hours-to-stop + 1; in session one depth partition per pass allowed then.
- AA-4 daily leg stays open until no eligible partition remains, re-runs every poll after the close until free space reaches max(1.5 × p95 session bytes, 30% of disk).
- AA-5 drain hold counts bytes still waiting to be copied; never past 07:30 IST.
- AA-6 local `/metrics` counters only; no new page.

#### Edge Cases
WAL never catches up inside the wait (skip, counted); S3 down or checksum mismatch (keep, counted); crash between upload and drop, between audit and drop, mid-export; replay writing an old hour during the copy (quiesce lock; recount mismatch keeps the partition and deletes this run's upload only); partition re-created after drop (copied again to a sidecar key); open (current) partition never selected; IST/UTC boundary at midnight; holiday, weekend, Muhurat; 6 Nov-sized day (10× volume); export over 600 s; upload over 5 GB; disk at 98% with the gzip temp file on the same disk; QuestDB restart mid-pass; deploy mid-pass; two passes racing (daily and pressure).

#### Failure Modes
Every failure keeps the partition (no drop without verified copy); the disk can still fill if S3 is down longer than the headroom or one session writes more than the free space (STORAGE-GAP-05 pages as today).

#### Test Plan
Unit tests for each gate; randomized 30-day simulation (volumes 0.5–10×, WAL lag, S3/verify failures, restarts, replays, crashes at every step) checking: no drop without verified copy, no drop of unapplied rows, SEBI/audit/candles untouched, deferred-depth hours kept, disk below the line except the stated cases; bite tests showing the old exact-equality gate fails the disk check; scoped `cargo test -p tickvault-storage -p tickvault-app`.

#### Rollback
Revert the PR; config switches restore the old windows.

#### Observability
`tv_partition_archive_wal_snapshot_wait_secs`, `tv_archive_backlog_bytes`, `tv_partition_archive_quiesce_held_total` (local `/metrics` only, no page).

- [x] AA-1a quiesce lock + config keys (step 1): `crates/storage/src/archive_quiesce.rs` (`ArchiveQuiesce`, `hold_writers_for_archive`, `archive_quiesce_shared`, `try_archive_quiesce_shared`, `archive_quiesce_shared_blocking`, `archive_quiesce_for_replay`); writers wired: boot refold and catch-up chunks (`dhan_feed_stack.rs`, stop reason `archive_quiesce`), `replay_spill_dir`, `replay_framed_spill_dir`, the after-close depth pass per bucket; the eleven `[partition_retention]` keys with their defaults (`config.rs`, `base.toml`). Tests: `test_quiesce_writer_waits_behind_queued_archiver`, `test_archiver_write_times_out_against_held_reader`, `test_boot_refold_in_session_never_waits_on_quiesce`, `test_catchup_stops_with_archive_quiesce_reason`, `test_spill_round_ends_when_quiesce_busy_files_kept`, `test_framed_spill_round_ends_when_quiesce_busy_files_kept`, `test_partition_retention_pr_aa_keys_default_and_parse`. Nothing takes the archiver side yet, so no writer waits in production until step 2.
- [x] AA-1b snapshot WAL gate (step 2; the archiver takes `hold_writers_for_archive`): `crates/storage/src/partition_archive/snapshot_gate.rs` (`archive_with_snapshot_gate`, `wait_for_snapshot`, `wal_snapshot_verdict`, `snapshot_target`, `hour_frame_seq_span`, `hour_in_flight_verdict`, `process_in_flight_verdict`, `trait ArchiveIo`, `recheck_and_drop`); `PartitionArchiver` implements `ArchiveIo` (`copy_and_verify_partition`, `drop_copied_partition` extracted from `process_one`, which keeps the exact gate for every other table); `wal_applied_watermark.rs` (`rescue_floor_lowest`, `is_bound`); the DA-13d all-night `DEPTH_REWRITE_GATE` deleted, replaced by the per-hour after-close mark check (`deferred_depth_pass.rs`); `wal_lagging_tables` never lists a depth table; `ArchiveRunSummary` gained `held_quiesce_busy` (daily leg: `quiesce_busy`, refunded; pressure leg: stand-aside) and `held_in_flight` (neither); `disk_pressure_boot::depth_marks_hold_busy`. Snapshot-gate tables in step 2: `market_depth`, `market_depth_book` (both receipt-stamped; the depth pass writes both). Tests: `test_wal_snapshot_verdict_truth_table`, `test_hour_frame_seq_span_maps_ist_hours_to_utc_frame_sequences`, `test_in_flight_holds_an_hour_with_after_close_depth_marks` (+ one per reason), `test_s_read_before_lock_is_rejected`, `test_non_hour_tables_keep_exact_gate`, `test_pre_drop_recount_mismatch_keeps_and_deletes_own_upload`, `test_regression_da13d_depth_hour_with_after_close_marks_is_held_until_cleared`, `test_stub_depth_hour_archived_while_the_live_writer_keeps_committing`, `test_regression_da13d_marks_stay_set_through_the_settle_and_no_all_night_hold`, `test_quiesce_busy_refunds_and_in_flight_does_not_hold_the_day`, `test_quiesce_busy_stands_aside_but_in_flight_holds_escalate`, `test_depth_marks_hold_busy_only_after_close_with_marks`.
- [x] AA-2 hour path for the four tables (step 3): `crates/storage/src/partition_archive/hour_path.rs` (`HOUR_PATH_TABLES`, a closed list of the five Quote 51 tables checked at compile time against candles, SEBI, audit and retention-exempt names; `PRESSURE_HOUR_TABLES` = `market_depth_book`, `tick_quotes`, `feed_aux_packets`, on the hour path only while the pass carries pressure and `pressure_hour_tables_enabled`; `ticks` only under pressure and `ticks_hour_path_enabled`, which ships `false`; `hour_window_for`, `hot_hour_floor` (0 = off, floor 4 h), `may_force_with_spill_pending` (`market_depth` only, behind `market_depth_force_with_spill_pending`), `uses_snapshot_gate`); `partition_manager::build_closed_hour_list_sql` replaces the start-based hour builder and judges an hour by its END (`minTimestamp < now_ist − (N+1) h`, so `market_depth` keeps one more hour); `spill_dirs_for_table` is per table (depth folder for the depth tables, tick folder for `ticks`, `tick_quotes`, `feed_aux_packets`); `hour_window_decision` takes `may_force` (a pending spill defers every other table); the run lists each table through `PartitionArchiver::hour_window`, every table listed by the hour goes through the WAL snapshot gate and is never taken out of a gated pass for a lagging WAL. Owner decision 2 stays open: `#[ignore]`d probe `crates/storage/tests/questdb_dropped_partition_probe.rs` (`dropped_wal_partition_recreated_on_insert`, needs a scratch QuestDB, not run here). Tests: `test_hour_window_never_candles_sebi_audit`, `test_hour_path_list_check_bites_on_a_bad_name`, `test_hour_floor_end_based_at_least_4h`, `test_ticks_off_by_default`, `test_pressure_tables_only_under_pressure_and_switch`, `test_new_tables_not_forced_with_own_spill_pending`, `test_own_folder_only`, `test_snapshot_gate_follows_the_hour_path`, `test_spill_dirs_for_table_is_own_folder_for_hour_tables`, the 16-row `hour_window_decision_truth_table_is_exhaustive`.
- [x] AA-3 projected-fill trigger (step 4): `crates/storage/src/disk_health_watcher.rs` publishes its hours-to-full projection once a minute into one packed `AtomicU64` (Unix second + hundredths of an hour, so a reader never pairs a new figure with an old time); `published_hours_left` reads it only when fresh (at most `PROJECTION_MAX_AGE_SECS` = 300 s old, never stamped ahead of the clock), else unknown, and unknown is never short. `crates/storage/src/disk_pressure.rs`: `hours_to_stop` (07:30 IST before 07:30; on a session day the later of 16:30 IST and the gate end; otherwise the next 07:30, the drain hold's cap), `projected_short` (projection < hours-to-stop + `PROJECTED_FILL_MARGIN_HOURS` = 1 h), `PressureProbe::with_projected_short`; `decide_pressure_action` starts an episode when the projection is short and used is at least `pressure_projected_min_used_pct` (cooldown unchanged) and keeps it open below low water while still short; `EpisodeState::projected_only` (kept by `note_episode_level`, called after the decision and after the fold) means an episode the projection opened below high water never escalates: stuck below low water or projected-only, it ends quietly (no new STORAGE-GAP-05 firing) and the cooldown spaces the retry; `PressureGateReason::InSessionProjected` (in `ALL`, so registered at 0) and `projected_session_limits`: in session below 90% a short projection allows one depth partition a pass. `pressure_projected_fill_enabled = false` gives today's decisions at every used percentage (tested). Wired in `crates/app/src/disk_pressure_boot.rs` (`PROJECTION_STOP_CEILING_SECS_IST` from `DRAIN_HOLD_CEILING_SECS_IST`, stop from `SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST`; the stood-aside rerun key is now "depth allowed"). Honest limits: the projection is the watcher's last-hour slope (an archive drop reads "not filling" until it leaves the window; the opening burst can over-read, which is why a projected-only episode never pages); the Muhurat stop is approximated as the gate end. Tests: `test_projected_short_around_1630_and_0730`, `test_stale_projection_is_unknown`, `test_published_hours_left_round_trips_through_the_atomic`, `test_projected_episode_not_ended_first_poll`, `test_projected_start_needs_min_used_pct_and_the_switch`, `test_projected_only_episode_ends_quietly_never_escalates`, `test_note_episode_level_marks_and_clears_projected_only`, `test_projection_off_keeps_todays_decisions`, `test_in_session_projected_allows_one_depth_partition`, `test_in_session_projected_registered_at_zero`, `test_projected_fill_is_wired_into_the_loop`.
- [x] AA-4 daily leg until done (step 5): `crates/app/src/daily_archive_boot.rs` (`archive_session_day`: a clock before 07:30 IST (`ARCHIVE_WINDOW_END_SECS_IST`, the drain hold's cap) belongs to the previous session day, so the loop no longer stops at midnight; `daily_latch_decision`: latches only on a clean pass that dropped nothing with free space known and at or above the target, a pass that dropped something or a clean pass below the target (or with free space unknown) gives its attempt back, a pass that fails without progress still spends one, so the six-attempt cap and the 07:30 end bound the loop; `should_measure_session`: the session day's size is read once after 15:40, the same calendar day, before this process drops any of its partitions; `daily_pass_config`: below the target the daily pass carries the hour-path marker (owner decision 3) but keeps every day window and never forces `market_depth` past a pending spill file; the loop probes the data volume before and after each pass, logs one "daily archive pass judged" line with free bytes and target); `crates/app/src/archive_free_target.rs` (`SessionBytesRing`, last 20 session days in `data/state/archive_session_bytes.json`, temp file + fsync + rename + folder fsync, a malformed file refused whole; `free_target_bytes` = max(`daily_free_target_session_multiplier_pct` × p95, `daily_free_target_pct` × disk), fallback session 40 GiB under 5 measured days, saturating; a 0-byte day is not recorded); `crates/storage`: `PartitionArchiver::session_bytes_on` (sum of `diskSize` over the day's partitions of the five Quote 51 tables, absent table 0, any unreadable table an error), `partition_manager::{build_partition_size_sql, parse_partition_sizes, sum_partition_bytes_on_day}`; `spawn_supervised_daily_archive_loop` takes the data dir (`main.rs` passes `data`, the pressure loop's path). Honest limits: hours the pressure leg dropped during the session are not in that day's size (a pressure day reads low); the target is not capped at the disk size (an unreachable target only keeps the leg polling until 07:30); no new metric (AA-6). Also raised `source_scan_budget_guard` `disk_pressure_boot.rs` 7 → 8 for step 4's `test_projected_fill_is_wired_into_the_loop`, which had left that guard red. Tests: `test_loop_continues_past_midnight_until_0730`, `test_no_latch_while_eligible_or_below_target`, `test_drop_refunds_attempt_and_attempts_cap_bounds`, `test_should_measure_session_once_after_1540_by_a_process_that_saw_it`, `test_daily_pass_config_below_target_uses_hour_path_only`, `test_free_target_p95_and_empty_ring_fallback`, `test_record_replaces_the_same_day_and_keeps_the_newest_twenty`, `test_ring_file_atomic_write_and_corrupt_refused`, `test_disk_size_column_parsed`, `test_parse_partition_sizes_refuses_partial_answers`, `test_sum_partition_bytes_on_day_matches_day_and_hour_names_only`, `test_build_partition_size_sql_lists_name_and_disk_size`, `test_stub_session_bytes_on_sums_the_days_partitions_of_the_five_tables`.
- [x] AA-5 drain hold counts copy backlog (step 6): `crates/storage/src/partition_archive.rs` (`ArchiveRunSummary::archive_backlog_bytes`: the bytes, by `diskSize`, of the worklist after the cross-verification hold, less the partitions the pass dropped and those it held in flight or for after-close depth marks; measured only with `PartitionArchiver::with_backlog_measure`, one size listing per table with work, before any cap, so an unreached partition still counts; `None` if any listing fails; `add_worklist_sizes`, `backlog_bytes_left`; `session_bytes_on` now shares `partition_sizes`); `crates/app/src/archive_backlog.rs` (`ARCHIVE_BACKLOG` cell, `backlog_holds`: holds only while the reading is fresh (under 15 min, or a daily pass running that started under 2 h ago), above 0 and measured with free space below the target; `held_backlog_bytes`); `crates/app/src/daily_archive_boot.rs` (the daily leg measures when `drain_hold_counts_archive`, notes the pass start, publishes after a pass that ran, keeps the old reading ageing after one that did not); `crates/app/src/drain_hold.rs` (`DayWork::archive_backlog_bytes`: in `is_done`, in the parameter text as `archive_bytes=`, and the 6th `ProgressTracker` anchor, so a backlog that stops falling releases after the hour's stall rule; never past 07:30). Honest limits: a pass that runs longer than 2 h without returning stops holding; the reading is published per pass (5 min apart), not live; nothing counts while `drain_hold_counts_archive = false`. Tests: `test_hold_released_when_backlog_stale_or_zero_or_target_met`, `test_running_pass_keeps_the_reading_fresh_but_bounded`, `test_publish_note_and_reading_round_trip`, `test_held_backlog_bytes_reads_the_process_cell`, `test_archive_backlog_holds_and_its_fall_is_progress`, `test_never_past_0730`, `test_add_worklist_sizes_keeps_only_worklist_partitions_of_the_table`, `test_backlog_bytes_left_skips_settled_and_saturates`, `test_stub_pass_measures_the_backlog_it_leaves`.
- [x] AA-6 metrics (step 6): `tv_archive_backlog_bytes` (`archive_backlog::ARCHIVE_BACKLOG_GAUGE`, set per published pass) and `tv_partition_archive_wal_snapshot_wait_secs` (`partition_archive::WAL_SNAPSHOT_WAIT_GAUGE`, the last snapshot wait in seconds, set in `wait_for_snapshot`), both registered at 0 when the daily loop starts; `tv_partition_archive_quiesce_held_total{writer}` was step 1. Local `/metrics` only: no page, alarm, metric filter or EMF name. Test: `test_register_archive_snapshot_wait_gauge_names_the_series`.
- [x] AA-7 randomized proof + bite tests (step 6): `crates/storage/src/partition_archive/archive_lifecycle_sim_tests.rs` (test-only). Runs the REAL `archive_with_snapshot_gate`, `recheck_and_drop`, `hour_in_flight_verdict` (over a real `DeferredDepth` mark table, overflow included), `hour_frame_seq_span`, `hour_window_for` / `hot_hour_floor` and the hour offset read from `build_closed_hour_list_sql`, against a modelled QuestDB WAL, S3 (sidecar key, never an overwrite), old-hour writers (spill replay on a later evening, after-close depth pass, post-stall rescue), sink acknowledgements and the worst-case drop (committed unapplied rows lost). 30 days × 256 cases (`proptest_archive_lifecycle_keeps_every_invariant`): day volumes 0.5–10×, WAL lag 0–5,000, S3 put and checksum failures and whole-night outages, crashes at a random call (after upload, before drop), sink stalls, spills, deferred marks with overflow, a 2 h backward clock step, holidays, weekends, Muhurat, in-session capped passes, flaky QuestDB probes, uploads over the size limit. Invariants: no drop without the copy, no row lost, no unapplied row dropped, no in-flight or marked hour dropped, the 4 h floor, candles and audit never dropped, and on a clean night every old hour gone except the stated cases. Bite tests (each finds a seed where the variant breaks its invariant and the real protocol on the same seed is clean): exact-equality gate (DISK), no quiesce lock (LOSS), S read before the lock (LOSS), no acked-watermark check (INFLIGHT_DROP), all-night depth hold (DISK), start-based hour SQL (FLOOR); `test_sim_exercises_drops_sidecars_and_holds` proves it drops and re-copies to sidecars. Honest limits: QuestDB, S3 and the writers are a model, not the real services; racing passes are not exercised (passes run one after another, as `ARCHIVE_PASS_LOCK` enforces); the real `place_archive` and `process_one` are not driven; the rescue floor and unapplied ranges inputs are fixed (empty) in the model.
- [x] PR AA-F (follow-ups to #2213: LOW findings 8, 9, 11, 12 and the query_activity check), 2026-11-09, under the PR AA approval above (Quote 51); findings 10, 17 and 19 untouched.
  - [x] AA-F8 the 30-day simulation never stamps a row after its own clock: the pass instant is drawn first, the hour's batches land before and after it, and a future stamp is a `SIM future_stamp` violation.
    - Files: crates/storage/src/partition_archive/archive_lifecycle_sim_tests.rs
    - Tests: proptest_archive_lifecycle_keeps_every_invariant, test_sim_exercises_drops_sidecars_and_holds, test_sim_drops_in_session_without_a_false_clock_ahead
  - [x] AA-F9 the process in-flight reader runs over borrowed state (`ProcessInFlightState`, `process_in_flight_verdict_on`), so a test drives each input; the wrapper is pinned to the process globals by a source scan.
    - Files: crates/storage/src/partition_archive/snapshot_gate.rs
    - Tests: test_process_in_flight_verdict_on_reads_each_process_input, test_process_in_flight_verdict_wrapper_passes_the_process_globals
  - [x] AA-F11 session bytes count hour-path partitions any leg already dropped that day (RAM tally; a still-listed recorded partition counts at the larger of its listed and recorded size; fail-closed, permanently for the process, on a gone partition of unknown size or more than 160 records in a day; the daily leg reads only a session its process saw from the 09:00 IST open and retries a failed listing after drops). Review of the fix (2026-11-09): the tally's size listing runs before the last-moment recount (5 s cap), never between the recount and the DROP; the pass-start size listing runs after the depth skip, the WAL-lag removal and the per-run cap.
    - Files: crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/drop_tally.rs, crates/storage/src/partition_archive/snapshot_gate.rs, crates/storage/src/partition_archive/archive_lifecycle_sim_tests.rs, crates/app/src/daily_archive_boot.rs
    - Tests: test_stub_session_bytes_on_counts_partitions_a_pressure_pass_dropped, test_session_bytes_on_refuses_a_day_with_an_unknown_dropped_size, test_hour_path_dropped_tally_keeps_four_days, test_session_bytes_with_drops_counts_a_still_listed_drop_once, test_session_bytes_with_drops_refuses_only_a_gone_unknown_partition, test_session_bytes_with_drops_keeps_the_dropped_bytes_of_a_recreated_hour, proptest_listing_plus_tally_is_the_day, test_regression_recount_is_the_last_query_before_the_drop, test_regression_unknown_dropped_size_is_a_permanent_refusal, test_regression_pass_start_size_listing_skips_tables_the_pass_cannot_drop, test_regression_process_saw_whole_session_only_when_armed_before_the_open, test_regression_refused_session_reading_is_left_out_and_unread_is_retried
  - [x] AA-F12 the drain-hold backlog leaves out a depth hour whose acknowledgement cannot arrive tonight (the highest ack any depth row can still carry, from the graced end of the day's arrival window, Muhurat-aware, reads NotAcked at the gate's own line; never with a recorded clock step).
    - Files: crates/storage/src/partition_archive/snapshot_gate.rs, crates/storage/src/partition_archive.rs, crates/app/src/archive_backlog.rs
    - Tests: test_last_depth_arrival_ist_and_depth_hour_cannot_clear_tonight_boundaries, proptest_cannot_clear_tonight_agrees_with_the_gate, test_retain_copyable_tonight_and_add_pending_hour_sizes_leave_out_a_depth_hour_that_cannot_clear_tonight, test_stub_busy_pass_leaves_out_a_depth_hour_that_cannot_clear_tonight
  - [x] AA-F13 query_activity column and CANCEL QUERY syntax checked against the QuestDB 9.3.5 source: matches, doc comment only.
    - Files: crates/storage/src/contract_name_repair.rs
    - Tests: test_parse_query_ids_and_the_activity_and_cancel_statements
    - Reproduce the SQL construction and parser assertions with `cargo test -p tickvault-storage --lib test_parse_query_ids_and_the_activity_and_cancel_statements`. The documentation change cites the QuestDB 9.3.5 source. This unit test checks the emitted SQL and parsed IDs, without executing a live cancellation.
- [x] PR AA-G (last #2213 leftovers: 10, 17, 19), 2026-11-09, under the PR AA approval above (Quote 51). No page, alarm, filter, EMF name, config, disk, IOPS or instance change.
  - [x] AA-G10 an accepted archive DROP is drain-hold progress: the backlog reading moves only at the END of a pass, so a pass longer than an hour that kept dropping was judged stalled (and one that rose, then fell above its old level, never counted); a running pass's reading also went stale 2 h after the pass STARTED. Now `partition_archive::archive_drops_total` (raised only on a DROP QuestDB accepted, never on a failed drop, a verify, an upload or a reused copy) feeds `ProgressTracker::observe_with_archive`, and `backlog_holds` keeps a running pass fresh while it dropped a partition in the last 2 h (`last_archive_drop_unix`, only a drop at or after the pass start). Still bounded: 07:30 IST window and expiry unchanged; no drop and nothing else moving for an hour still releases (a stuck backlog re-verifying one partition every pass); a running pass with no drop for 2 h goes stale.
    - Files: crates/storage/src/partition_archive.rs, crates/app/src/drain_hold.rs, crates/app/src/archive_backlog.rs, crates/app/tests/cov_drain_hold.rs, CLAUDE.md
    - Tests: test_archive_drops_total_and_last_archive_drop_unix_count_a_drop, test_archive_drops_total_is_raised_only_on_an_accepted_drop, test_stub_full_flow_verifies_audits_then_drops, test_regression_archive_drop_mid_pass_is_progress, test_regression_backlog_rise_then_drops_is_progress, test_observe_with_archive_stuck_backlog_without_drops_still_releases_after_an_hour, proptest_observe_with_archive_stalls_exactly_an_hour_after_the_last_drop, test_observe_with_archive_is_wired_to_archive_drops_total (crates/app/tests/cov_drain_hold.rs), test_regression_running_pass_that_keeps_dropping_stays_fresh_past_two_hours
  - [x] AA-G17 the after-close depth pass holds the archive quiesce lock for each FLUSH only (`flush_quiesced`), not for a whole bucket of segment reads, staging and flushes, so a queued archiver waits for at most one flush instead of a whole bucket (⚠ CORRECTED 2026-11-11, review: one flush can itself take about 87 s book / 169 s level at the library's minimum throughput, so the 120 s wait can still run out on a slow QuestDB; Risk, unmeasured). Safe: the pass writer is synchronous, so a flush is the only step that commits rows (⚠ CORRECTED 2026-11-11: plus the book writer's in-append pin-cut commit, now under the same lock, see the review fixes below); marked hours stay protected by the after-close marks (cleared only after the whole pass and the settle); unmarked hours get the same per-transaction exclusion as before.
    - Files: crates/app/src/dhan_feed_stack/deferred_depth_pass.rs, crates/app/src/dhan_feed_stack.rs, crates/storage/src/archive_quiesce.rs, CLAUDE.md
    - Tests: test_regression_item17_only_flushes_hold_the_archive_quiesce_lock, test_flush_quiesced_with_holds_the_lock_only_for_the_flush, test_flush_quiesced_with_returns_the_flush_error, test_regression_m4_floor_wait_runs_before_the_first_bucket, the_late_depth_paths_use_the_late_trigger_and_the_live_drain_does_not
  - [x] AA-G19 NOT A DEFECT, no code change: a `market_depth` hour archived while one of its spill files is pending (`market_depth_force_with_spill_pending = true`) loses no rows when the spill replays into the dropped hour. Verified in the QuestDB 9.3.5 source: DROP removes the partition from the transaction table (TableWriter.java:5471-5537), the O3/WAL apply starts an empty partition for a missing hour (TableWriter.java:7568-7584, version txn-1) and adds it back at commit (TxWriter.java:530-535), the read-only skip applies only to an existing partition (:7587), and the table has no TTL (depth_persistence.rs CREATE). Our archiver lists the re-created hour again and copies it to a content-addressed sidecar key, never overwriting or deleting the first copy (`place_archive`, `sidecar_archive_key`; tests below). Risk (Assumed): rows of an ambiguous flush can sit in both the main and the sidecar copy, so S3 readers de-duplicate on the DEDUP key. Unknown: the `#[ignore]`d probe `questdb_dropped_partition_probe.rs` has never run on a real QuestDB (it also writes through /exec, not ILP); re-check on any QuestDB upgrade.
    - Files: crates/storage/src/partition_archive.rs (read, unchanged: `place_archive`, `sidecar_archive_key`), crates/storage/tests/questdb_dropped_partition_probe.rs (read, unchanged)
    - Tests: a_sidecar_key_can_never_collide_with_the_canonical_key, the_conflict_arm_never_uploads_to_the_canonical_key, test_stub_f1_conflict_different_length_never_overwrites, test_sim_exercises_drops_sidecars_and_holds
  - [x] AA-G review fixes (2026-11-11, 15 findings confirmed by 2 of 3 refuters, merged into 8 fixes): (1) the book writer's in-append pin-cut commit (`stage_pin_after_cut`) now holds the archive quiesce lock too (`DepthWriter::hold_archive_quiesce_on_pin_cut`, set by `DepthIngest::new_book_only`), and the item-17 source scan checks more spellings of a lock take (⚠ CORRECTED 2026-11-11, review 2: "every spelling" overclaimed; it is a substring list, now including the point-free `::shared_blocking` and `archive_quiesce_for_replay`, and it cannot see a lock taken inside a helper the pass calls); (2) `flush_quiesced` skips the lock when nothing is pending and re-reads the disk floor under the lock (`QuiescedFlush::DiskLow`); (3) the wait is stated honestly (Risk, unmeasured: archiver up to about 87 s book / 169 s level per flush, so its 120 s can still run out on a slow QuestDB; the pass waits once per committing flush behind one archived partition) and the pass logs its total `quiesce_wait_ms`; (4) a drop counts as progress only while the archive backlog holds, and never re-anchors the other parts; (5) per-archiver `ArchiveDropLedger` so the stub test asserts an exact count; (6) the latest drop instant is stored, not max'ed, and a future stamp reads as now; (7) the vacuous start-filter case and the weak source pin are replaced with tests that bite; (8) the per-bucket docs in `partition_archive.rs`, `archive_quiesce.rs` and the CLAUDE.md snapshot_gate row carry dated notes. The helper test was renamed to what it proves (`test_flush_quiesced_with_holds_the_lock_only_for_the_flush`).
    - Files: crates/storage/src/depth_persistence.rs, crates/storage/src/depth_stage_oracle_tests.rs, crates/storage/src/partition_archive.rs, crates/storage/src/archive_quiesce.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/deferred_depth_pass.rs, crates/app/src/drain_hold.rs, crates/app/src/archive_backlog.rs, CLAUDE.md
    - Tests: test_hold_archive_quiesce_on_pin_cut_holds_the_in_append_commit, test_hold_archive_quiesce_on_pin_cut_uses_the_process_lock, test_regression_item17_only_flushes_hold_the_archive_quiesce_lock, test_flush_quiesced_with_holds_the_lock_only_for_the_flush, test_flush_quiesced_with_skips_the_lock_when_nothing_is_pending, test_flush_quiesced_with_reads_the_floor_under_the_lock, test_flush_quiesced_with_returns_the_flush_error, test_regression_drop_counts_only_while_the_archive_backlog_holds, test_regression_drop_does_not_reanchor_a_swinging_part, proptest_observe_with_archive_stalls_exactly_an_hour_after_the_last_drop, test_archive_drops_total_and_last_archive_drop_unix_count_a_drop, test_regression_drop_ledger_keeps_the_latest_drop_not_the_largest_stamp, test_archive_drops_total_is_raised_only_on_an_accepted_drop, test_stub_full_flow_verifies_audits_then_drops, test_regression_backlog_holds_reads_a_future_drop_stamp_as_now, test_regression_running_pass_that_keeps_dropping_stays_fresh_past_two_hours
  - [x] AA-G20 (2026-11-11, noise lock §2.17 note, owner card "Quiet on planned restarts (Recommended)"; Verified live 2026-11-09: every planned evening-drain restart at 3:54, 4:34 and 5:14 PM IST paged twice on the replay DEFERRAL lines; nothing is lost, deferred segments stay `*.wal`). On the planned evening-drain boot (`wal_replay_frame_cap::planned_evening_drain_boot`: the evening cap, or the claim recorded by `claim_planned_boot` through `note_planned_evening_drain_claim`, since STAGE-C runs before the cap is raised) both lines are coded `warn!`: `WS-SPILL-01` `replay_deferred_planned` (`report_catchup_replay_deferred`) and `WS-SPILL-02` `replay_budget_deferred_planned` (`report_replay_budget_deferred`); every other boot keeps the ERROR byte for byte; every counter kept; no page, alarm, filter or EMF name. ⚠ CORRECTED 2026-11-11 (review 2): "byte for byte" was false; same fields and text, but the log `target` moved to `tickvault_storage::wal_replay_frame_cap` (no filter keys on it). A WS-SPILL-02 MEMORY-guard stop now keeps the ERROR on the planned boot too (`test_regression_memory_guard_deferral_pages_even_on_the_planned_boot`). The claim arm is pinned in its own test process (`crates/storage/tests/planned_evening_drain_claim_process.rs`). Owner confirmed 2026-11-11 on the card "Yes, quiet them too (Recommended)".
    - Files: docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md, .claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md, crates/storage/src/wal_replay_frame_cap.rs, crates/storage/src/ws_frame_spill.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/evening_drain.rs, CLAUDE.md
    - Tests: test_regression_report_catchup_replay_deferred_warns_only_on_the_planned_boot, test_regression_report_replay_budget_deferred_warns_only_on_the_planned_boot, test_note_planned_evening_drain_claim_and_planned_evening_drain_boot, test_replay_budget_deferral_is_reported_with_the_planned_verdict, test_claim_planned_boot_records_the_verdict_for_the_replay_deferral_lines
- [x] AA review fixes (2026-11-08, ten confirmed findings): (1) the snapshot gate re-reads the table's own spill folder under the quiesce lock for every table listed by the hour and not forced (`InFlightVerdict::SpillPending`, `PartitionArchiver::spill_recheck_tables`); (2) the drain-hold backlog also counts hours that have ended but become old enough later tonight (`add_pending_hour_sizes`, cross-verification holds excluded); (3) a pass that only waited on a WAL QuestDB had not applied gives its attempt back, and `pass_verdict` names a list or partition failure before WAL lag; (4) the Quote 31 evening restart reads `DayWork::data_in_database`, not the archive copy work; (5) a replay registers `intend_old_hour_replay` for the boot refold and catch-up (the archiver starts no new partition meanwhile) and each catch-up chunk waits to the drain's own deadline (`archive_quiesce_for_replay_until`); (6) the pressure leg waits for depth marks only after a pass that stood aside solely for them (`stood_aside_only_for_depth_marks`); (7) the daily pass stops at 07:30 IST (`daily_pass_stop_unix_secs`); (8) the dropped-partition probe fails on accepted-and-lost (`probe_outcome_is_safe`); (9) the sim reports every table's WAL, bite `HourPathOnEveryTable` → EXEMPT_TABLE; (10) the sim's DISK horizon is anchored to the floor with a 7 h margin, bite `LateHourSql` → DISK. Tests: `test_regression_spill_file_written_after_the_listing_holds_the_hour`, `test_add_pending_hour_sizes_counts_hours_eligible_later_tonight`, `test_regression_wal_lag_passes_never_exhaust_the_night`, `test_regression_archive_backlog_never_blocks_the_evening_restart`, `test_regression_archiver_stands_aside_while_a_replay_is_registered`, `test_catchup_wait_runs_to_its_own_deadline_outside_the_window`, `test_catchup_chunk_outlasts_a_long_archive_partition`, `test_regression_quiesce_busy_stand_aside_never_waits_for_depth_marks`, `test_daily_pass_stops_at_the_window_end`, `test_probe_outcome_judge_fails_accepted_and_lost`, `test_bite_hour_path_on_every_table_drops_candles_or_audit`, `test_bite_late_hour_sql_fails_the_disk_invariant`. Honest limits: a pending hour that only becomes old enough after 07:30 still counts (the hold stops at 07:30 anyway); while a replay is registered the pressure leg stands aside too (bounded by the catch-up budget).

### PR RD — 2026-11-08: the WAL replay backlog drains more than one batch per boot (storage, app, docs)

**Approved by:** the 5x evening frame cap is Quote 41 (2026-10-27, card "5x for evenings (Recommended)", recorded in `daily-universe-scope-expansion-2026-05-27.md`), never built until now; the log and page change is the owner's 2026-11-08 decision card "Quiet on planned restarts (Recommended)", recorded first as §2.17 of `dhan-rest-only-noise-lock-2026-07-14.md`. The depth-deferral change (RD-3) reuses the existing item 45a deferred-depth mechanism and adds no page, table or setting.

**Verified root cause (CloudWatch `/tickvault/prod/app` 7–8 Nov 2026, code at `origin/main` 7205ad002):** (1) every boot replays ONE 512 MiB batch (about 3.5 million frames, 5 segments) and `WAL_REPLAY_MAX_FRAMES_PER_BOOT` (3,000,000, `crates/storage/src/ws_frame_spill.rs`) is checked only before a pass, so every catch-up round is refused at round 0 (`rounds 0, frames 0`); (2) `evening_drain::catchup_budget_for` (`crates/app/src/evening_drain.rs`) lengthens only the clock, so Quote 41's 15,000,000 is not in the code; (3) `wait_for_offload_drained` (`crates/storage/src/wal_applied_watermark.rs`) returns false the moment any row landed nowhere, and depth rows lost to a full depth spill (`crates/storage/src/depth_persistence.rs`) count, so the same 5 segments were re-offered on 7 Nov and at the 8 Nov Muhurat boot; the line said `replay_ack_wait_timeout`, `wait_secs 30`, although no wait ran (`crates/app/src/dhan_feed_stack.rs`). Backlog 298 → 290 segments over four boots; at 5 segments per planned restart, about 19 evenings.

#### Design
- RD-1 per-boot frame cap (storage): `EVENING_DRAIN_REPLAY_FRAME_CAP = 5 × WAL_REPLAY_MAX_FRAMES_PER_BOOT`; a process-wide atomic cap for this boot, default 3,000,000, raised once (never lowered, never past 15,000,000) by `raise_replay_frame_cap_for_planned_drain`; the replay pass takes the cap as an argument (pure, testable) and the production wrapper loads the atomic; the refusal line reports the cap used. New code goes in a new module so `ws_frame_spill.rs` and `main.rs` stay at or under their size ceilings.
- RD-2 evening allowance (app): `catchup_budget_for` returns seconds AND frame cap from one pure decision; `budget_or` stays one read-and-clear under the existing `STATE_IO` lock (one boot only); the catch-up caller raises the cap before its first round; the boot pass does not need it.
- RD-3 lost depth rows stop holding tick segments (storage, app): split the not-landed count into ticks and depth; a depth range lost after its spill also failed is marked in the deferred-depth table (`note_shed` per bucket, both depth kinds) and counted deferred only if no bucket was refused or overflowed; the ack wait returns `Landed`, `LandedDepthDeferred`, `TicksLost` or `TimedOut`; `LandedDepthDeferred` only when every depth loss was deferred and the marks were persisted, else hold as today. The segment can then be archived for its ticks while the deferred mark keeps it from being pruned until the after-close pass rewrites the depth rows.
- RD-4 log lines (§2.17): `replay_frame_cap` on a planned evening restart is a coded `warn!` `source = "replay_frame_cap_planned"` (counter kept); every other boot keeps the ERROR; a row lost after the ack is `error!` `source = "replay_rows_lost"`; a real timeout keeps `replay_ack_wait_timeout`; `LandedDepthDeferred` logs a coded `warn!` `source = "replay_depth_deferred"` with the row count.
- RD-5 docs: dated note at Quote 41 (the 5x cap is built, naming `EVENING_DRAIN_REPLAY_FRAME_CAP`); CLAUDE.md complexity-table row for the per-boot cap atomic and the depth-deferral arm, and a correction of the PR M row's "the per-boot cap still bounds each boot".

#### Edge Cases
Pending flag stale (older than the evening window) or state file unreadable (3,000,000, not planned); two processes in one evening (the flag is cleared by the first read); a boot pass that alone exceeds 15,000,000 frames (the boot pass reads one batch whatever the cap; catch-up refused as today); a planned restart inside 09:00–15:40 (outside the evening window: not planned); a deferred-depth table overflow or a bucket refused (counts as tick loss: hold); a marks persist that fails (hold); tick and depth rows both lost in one batch (hold); a depth range straddling a 2^38 bucket boundary (every bucket in the range marked); SIGTERM mid-replay (unchanged: the batch stays unconfirmed); disk under the replay floor (each pass still refused on its own).

#### Failure Modes
A wrong "planned" mark quiets one boot's cap line only (counter and `warn!` remain; next boot fails closed). If the depth marks are lost after archive (marks file rejected on boot), the after-close pass cannot find the rows: the marks file is persisted before `LandedDepthDeferred` is returned, and a rejected marks file reads as an unknown overflow, which keeps every segment (keep more). Below the 5% disk floor, pinned segments are still deleted last and each delete is a counted WS-SPILL-02 loss (unchanged limit). Each extra replay pass uses QuestDB disk; the replay disk floor still refuses each pass (whether the floor suits the 150 GB root is Unknown).

#### Test Plan
Pure tests for the allowance (15,000,000 only with a fresh pending flag inside the evening window; 3,000,000 otherwise) and for the cap (`frames_so_far` 3.5M refuses at 3M, reads at 15M); extend `budget_or_applies_to_one_boot_and_fails_closed_on_a_bad_file` so the second boot is back at 3,000,000; ack-outcome unit tests (tick loss → `TicksLost`, marked depth loss → `LandedDepthDeferred`, overflowed table → `TicksLost`, failed persist → `TicksLost`); update `unlanded_total_and_note_unlanded_fail_the_ack_wait…` for the split counts; an integration test replaying a batch with depth sends forced to fail (segment reaches `archive/`, `segment_is_deferred` true, the archive prune keeps it); bite tests (revert the wrapper to the constant: the 15M case fails; drop the `note_shed` call: the prune-keeps-it assertion fails); a test that the planned path logs `warn!` and the unplanned path `error!`; scoped `cargo test -p tickvault-storage -p tickvault-app`; `error_level_meta_guard`, `error_code_tag_guard`, `source_size_ratchet_guard`, `assertion_free_test_ratchet`, `source_scan_budget_guard`, banned-pattern scanner, pub-fn-test guard.

#### Rollback
Revert the PR: the cap returns to the constant, the ack returns to all-or-nothing and the lines to their old sources. Deferred-depth marks written by RD-3 are honoured by the old code too (item 45a), so nothing is lost on a revert.

#### Observability
`tv_wal_replay_frame_cap_stops_total` unchanged (counted on both paths); the cap used is in the refusal line and the catch-up summary; the depth deferral is visible on the existing deferred-depth gauges and the `replay_depth_deferred` `warn!`. Local `/metrics` and logs only: no new page, alarm, metric filter or EMF name (§2.17). Read after deploy: segments archived per planned restart (expected about 21 instead of 5) and `tv_wal_unapplied_pinned_segments` falling night over night.

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] RD-0 rule-file-first: §2.17 in `docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md` and its stub bullet; this plan item.
- [x] RD-1 per-boot frame cap (storage): `crates/storage/src/wal_replay_frame_cap.rs` (`EVENING_DRAIN_REPLAY_FRAME_CAP`, `raise_replay_frame_cap_for_planned_drain`, `replay_frame_cap_this_boot`, `refuse_past_frame_cap`, the refusal line now names the cap used); `ws_frame_spill::replay_all_with_report_at` takes `frame_cap`, `replay_all_with_report_fenced` passes the atomic. Tests: `replay_refuses_past_the_per_boot_frame_cap` (3.5M: 3M refuses, 15M reads), `test_regression_fenced_replay_runs_under_the_raised_cap_not_the_constant`, `test_raise_cap_in_raises_once_never_lowers_never_passes_the_evening_cap`, `test_clamp_replay_frame_cap_holds_the_two_quote_41_bounds`, `test_refuse_past_frame_cap_uses_the_cap_it_is_given`, `test_raise_replay_frame_cap_for_planned_drain_keeps_replay_frame_cap_this_boot_in_bounds`.
- [x] RD-2 evening allowance (app): `evening_drain::catchup_budget_for` / `budget_or` renamed `catchup_allowance_for` / `allowance_or`, returning `CatchupAllowance { budget_secs, frame_cap }` (one read-and-clear under `STATE_IO`); the lane raises the cap before its first catch-up round and logs `frame_cap` on the start and finish lines. Tests: `test_catchup_allowance_for_only_a_fresh_evening_pending_flag`, `a_kill_before_the_pending_flag_is_cleared_ages_out_in_fifteen_minutes`, `allowance_or_applies_to_one_boot_and_fails_closed_on_a_bad_file` (second boot back at 3,000,000).
- [x] RD-3 depth losses deferred, not holding tick segments (storage, app): `wal_deferred_depth::DeferredDepth::defer_lost_range` (every bucket of a lost range, both kinds; `false` on no start, inverted, wider than the table, or a slot collision, which still records an overflow) and `persist_checked` (waits for an in-flight persist, writes, reports the result); `wal_applied_watermark`: the not-landed count split into ticks (`note_unlanded`), depth (`note_unlanded_depth(deferred)`) and deferred depth, `UnlandedSnapshot` / `unlanded_snapshot`, `AckOutcome { Landed, LandedDepthDeferred, TicksLost, TimedOut }` from `wait_for_replay_ack` (losses re-read after the completion is seen; `LandedDepthDeferred` only when every depth loss was deferred and the marks persisted); `unlanded_total` is the tick + depth sum for the pacing wait; `depth_persistence::note_rescue_outcome_depth` marks the range before counting it, in `wal_deferred_depth::lost_depth_marks()` (the process table in production; a separate table under storage's own unit tests so their deliberate rescue failures do not pollute other tests' prunes); `dhan_feed_stack::wal_replay_acked` confirms on `LandedDepthDeferred` with a coded `warn!` `replay_depth_deferred` (depth batches), and logs `replay_rows_lost` (ERROR, pages) apart from `replay_ack_wait_timeout` (the §2.17 source split; `tv_wal_replay_ack_wait_timeouts_total` still counts every refused confirm). Tests: `test_defer_lost_range_marks_every_bucket_both_kinds`, `test_defer_lost_range_refuses_what_it_cannot_hold`, `test_persist_checked_reports_whether_the_marks_reached_the_file`, `test_note_unlanded_depth_and_unlanded_snapshot_count_apart`, the six `test_wait_for_replay_ack_*`, `test_regression_rd3_a_lost_depth_range_keeps_its_archived_segment_and_reaches_the_pass` (bite: drop `defer_lost_range` and the prune deletes the segment), `test_rd3_note_rescue_outcome_depth_does_not_defer_a_sequence_less_loss`, `test_regression_rd3_pass_rewrites_a_lost_depth_range_from_an_archived_segment`, `test_regression_rd3_replay_confirm_maps_every_ack_outcome`, `test_lost_depth_marks_is_the_process_table_in_production`, `test_lost_depth_marks_is_not_the_process_table_under_unit_tests`.
- [x] RD-4 log lines per §2.17 (storage): `wal_replay_frame_cap::cap_is_planned_evening_drain` (a cap above 3,000,000 exists only on the planned evening-drain boot; one process, fails closed) and `refuse_past_frame_cap` logs a coded `warn!` `source = "replay_frame_cap_planned"` on that boot, the coded `error!` `source = "replay_frame_cap"` on every other boot, counter on both. `ws-spill-01` alarm unchanged (its filter matches ERROR only; §2.17 keeps its description unchanged). Runbook rows in `docs/error-runbooks/ws-frame-spill-error-codes.md`. (The `replay_rows_lost` / `replay_ack_wait_timeout` split landed with RD-3.) Tests: `test_regression_rd4_planned_cap_refusal_warns_and_unplanned_errors` (JSON lines as the shipped layer writes them, checked against the deployed filter pattern; bite: always-error fails the planned case, always-warn fails the unplanned case), `test_cap_is_planned_evening_drain_only_above_the_standard_cap`.
- [x] RD-5 docs: dated 2026-11-08 note under Quote 41 in `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` (`EVENING_DRAIN_REPLAY_FRAME_CAP`); CLAUDE.md new complexity row (`wal_replay_frame_cap.rs` + the depth-deferral arm), a correction of the PR M row's "about 5 to 8 segments", and a dated note on the drain-hold row (`budget_or` → `allowance_or`, `claim_planned_boot`).

### PR RD review — 2026-11-08: four confirmed review findings on PR RD (app, docs)

**Approved by:** the owner's 2026-11-08 decision card "Quiet on planned restarts (Recommended)" ("Any other start that hits the limit still pages you, and a real data problem always pages."), §2.17 of `dhan-rest-only-noise-lock-2026-07-14.md`, which this item now satisfies; no new quote is needed and no page, alarm, filter or EMF name is added.

#### Design
- RDR-1 (after-close pass): an uncertain bucket older than `UNCERTAIN_CARRY_MAX_DAYS` whose readable segments still hold it is written back from them first; only the unreadable neighbour's share is released (same `deferred_depth_uncertain_expired` line and counter, after the write). A bucket with no readable segment is released as before.
- RDR-2 (disk floor): kept by design (item 45a, ticks over depth below the 5% floor); recorded honestly in §2.17's addendum and the runbook row; no behaviour change.
- RDR-3 (planned mark): `evening_drain::claim_planned_boot` claims the mark in `main` before the WAL is locked and replayed and keeps the verdict in memory; `allowance_or` uses it (or claims itself when no early claim ran). A failed clearing write hands out nothing.
- RDR-4 (paging): the `LandedDepthDeferred` arm logs `error!` `source = "replay_rows_lost"` with `confirmed = true` (pages through `ws-spill-01`, as §2.17 requires); the refused arm carries `confirmed = false`.

#### Edge Cases
A planned boot killed before the claim (seconds after start, before any replay): the mark survives up to 15 minutes, as before. A stale flag is cleared, never claimed. An expired uncertain bucket whose readable read fails or whose flush fails is carried, never released. Two `replay_rows_lost` lines on one boot (one per batch) page once per alarm episode.

#### Failure Modes
The early claim cannot write the state file: standard allowance, coded `DRAIN-HOLD-01` error (fail closed). The after-close sink cannot flush an expired bucket: carried to the next pass (keeps the mark). A deferred depth loss now pages: expected only when the depth spill is full, which is itself a real data problem.

#### Test Plan
`test_regression_expired_uncertain_bucket_is_written_back_from_its_readable_segment` (bite: the old first-visit release writes 0 rows and clears the mark); `test_regression_claim_applies_to_the_one_planned_boot_only`, `test_regression_claim_refuses_the_allowance_when_the_clear_fails` (bite: drop the `return None` on a failed clear); `the_lane_and_main_are_wired_to_the_evening_drain` (claim precedes `lock_wal_dir`); `test_regression_rd3_replay_confirm_maps_every_ack_outcome` (deferred arm is `error!` `replay_rows_lost`, no `replay_depth_deferred`).

#### Rollback
Revert the commit: the pass releases expired uncertain buckets unread again, the allowance is decided after the boot replay, and the deferred-depth line is a `warn!` again. No data format changes.

#### Observability
Unchanged counters (`tv_wal_deferred_depth_pass_total{outcome="uncertain_expired"}`, `tv_wal_replay_frame_cap_stops_total`); `replay_rows_lost` now carries `confirmed`. No new page, alarm, metric filter or EMF name.

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] RDR-1 `crates/app/src/dhan_feed_stack/deferred_depth_pass.rs::run_after_close_pass` reads readable segments of an expired uncertain bucket before releasing it.
- [x] RDR-2 §2.17 addendum + runbook row (disk-floor trade-off recorded).
- [x] RDR-3 `crates/app/src/evening_drain.rs::{claim_planned_boot, claim_planned_boot_at, allowance_or}` + the `main.rs` call before `lock_wal_dir`.
- [x] RDR-4 `crates/app/src/dhan_feed_stack.rs::wal_replay_acked` deferred arm pages as `replay_rows_lost` (`confirmed = true`); guard updated.

### PR Q53 — 2026-11-11: fewer alarms, fewer shipped metrics, no CloudWatch dashboard, raw frames to Glacier Instant Retrieval (terraform, aws-lambdas, common, app, storage tests, docs)

**Approved by:** operator Quote 53 (2026-11-11), recorded first in `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` and its summary stub: the owner ticked "Cut alarms 93 → ~30 (Recommended)", "Trim CloudWatch metrics (Recommended)", "Cheaper S3 class for old raw frames (Recommended)" and "Delete the CloudWatch dashboard", and kept the $75 stop. Noise-lock §2.21 records the removed pages per family before the code.

#### Design
- Q53-1 alarm review: one row per alarm in `docs/audits/2026-11-alarm-review.md` (what it watches, KEEP/REMOVE, what still covers it). REMOVE only alarms outside the KEPT list (data loss, loss groups, lane-down / socket-parked / ticks-dropped, tokens, budget, disk-full / QuestDB-down, cross-verification); also kept: the two EC2 status checks (self-heal actions), every Severity::Critical coded page, the money-path order pages, the page-delivery and gate watchers. Result: 39 removed, 80 kept in prod (the first draft removed 44; its review put back `errcode-stream-silent` with its two schema filters, `live-universe-fallback`, `tick-spill-quarantined`, `wal-suspension-probe-blind` and `deploy-provenance-blind`, each the only page for a KEPT failure). Removed resources are replaced by a dated tombstone comment; references (outputs, the market-hours `ALARM_NAMES` list, the Muhurat skip list) go with them.
- Q53-2 shipped metrics: the EMF selector keeps only names a kept alarm reads (109 → 46); the `class` declaration and the memory/CPU host metrics go; filters whose only reader is removed go. Local `/metrics` unchanged.
- Q53-3 dashboard: `dashboard.tf` and the `dashboard_url` output deleted; dated notes reverse Quote 37's "dashboard KEPT".
- Q53-4 S3: the `raw-frames/` rule moves current and noncurrent versions to `GLACIER_IR` after 30 days (was `DEEP_ARCHIVE`); no expiration; no new rule for `questdb-partitions/`, `deploys/`, `instrument-snapshots/`, `logs/`.
- Q53-5 aws-lambdas (src): `telegram_webhook::ALARM_PHRASES` loses the rows of removed alarms (the phrase guard requires both directions); the two `DEGRADE_NOT_EMERGENCY` entries stay with a dated note.
- Q53-6 date gate: `terraform_data.quote53_not_before_december` (main.tf) with a `plantimestamp()` precondition refuses any plan before 2026-12-01 00:00 IST unless `var.quote53_early_apply_approved` (default false) is set true with a dated owner go-ahead; deleted in the first change after 2026-12-01.

#### Edge Cases
A removed alarm referenced from another file (ALARM_NAMES, outputs, Muhurat skip list): every reference removed, checked by grep. A did-it-run alarm removed while the Muhurat open skipped it: its skip entry goes with it; the kept `boot-heartbeat-gate-not-invoked` stays skipped, and a guard requires every `_not_invoked` alarm in `ALARM_NAMES` to be in the skip list (second review). A shipped metric read by a metric-math alarm: kept (the selector is derived from every `metric_name =` in terraform). Count-gated depth-minter alarms: kept (count 0, no cost). An object already in Deep Archive: stays there (lifecycle cannot move it up).

#### Failure Modes
A removed alarm whose failure is not in fact covered: each REMOVE row names the cover; the owner reviews the table. Found in review and fixed: five removals had no real cover (see the review's "Corrections" section); `quote53_alarm_review_cover_guard.rs` now fails the build if any of the five, or the date gate, goes. While the date gate holds, every terraform apply fails, not only this change (Risk; merge on or after 1 December). `plantimestamp()` in a precondition is Assumed to evaluate at plan time on Terraform 1.9.8 (documented since 1.5; not run here). Terraform not installed here, so no `terraform validate` ran (Risk); a dangling reference would fail the plan at apply. Glacier Instant Retrieval costs more per GB than Deep Archive (Risk, recorded for the owner).

#### Test Plan
`cargo test -p tickvault-aws-lambdas` (lib + all guards), `cargo test -p tickvault-common --tests`, the storage guards that read `deploy/aws` (`--test` each), the app guards that read `deploy/aws` or the phrase table (`--test` each), `tickvault-core --test telegram_lambda_house_style_guard`, `tickvault-trading --test daily_pnl_emit_wiring_guard`, `cargo fmt --all -- --check`. Plus `cargo test -p tickvault-common --test quote53_alarm_review_cover_guard`. Guards changed only as Quote 53 requires (each change dated in the file).

#### Rollback
Revert the PR: terraform recreates the alarms, filters and dashboard, the selector and host metrics come back, and the lifecycle rule returns to Deep Archive. Objects already moved to Glacier Instant Retrieval stay there (readable at once).

#### Observability
No new page, alarm, filter or EMF name. Every removed alarm's coded log lines, counters and local `/metrics` are unchanged. Read after apply: the alarm count (82 in prod), the December bill.

Second review (2026-11-11, same day), added to this item: Q53-7 the metric trim has no terraform in its path (`deploy-aws.yml` and the morning boot copy `cloudwatch-agent.json`), so test 9 of `crates/common/tests/quote53_alarm_review_cover_guard.rs` fails the build while the trimmed config is in the tree before 2026-12-01 00:00 IST (same `quote53_early_apply_approved` switch); the change merges on or after 1 December. Q53-8 `boot-heartbeat-gate-errors` and `-not-invoked` are KEPT (they watch the gate that arms the kept `boot-heartbeat-missing`): back in terraform, the gate `ALARM_NAMES`, the Muhurat `skip_alarms`, `telegram_webhook::ALARM_PHRASES` (82 to 84 rows, aws-lambdas src), and the two Lambda exemptions removed. Q53-9 the `wal-replay-restore-failed` review row names its real cover (`errcode-ws-spill-02`), pinned by test 10. Crates: aws-lambdas (src and tests), common (tests). Rollback, failure modes and observability as above; test plan adds `cargo test -p tickvault-common --test quote53_alarm_review_cover_guard` (test 9 fails until 1 December by design).

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] Q53-0 rule-file-first: Quote 53 (owner) in the daily-universe file; noise-lock §2.21 (full + summary); dated Quote 37 dashboard notes; aws-budget COST NOTE 2026-11-11.
- [x] Q53-1 alarm review doc + terraform removals.
- [x] Q53-2 EMF selector / host metrics / filters trimmed.
- [x] Q53-3 dashboard and its output deleted.
- [x] Q53-4 raw-frames lifecycle to GLACIER_IR.
- [x] Q53-5 `crates/aws-lambdas/src/telegram_webhook.rs` phrase table and its tests.

### WC — 2026-11-11: daily read-only AWS waste check (aws-lambdas, terraform)

**Approved by:** the owner's 2026-11-11 card "Yes, daily waste check (Recommended)", recorded as noise lock §2.18 in `docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md` (rule file first). Crate changed: `tickvault-aws-lambdas` (crates/aws-lambdas) only; plus terraform, the lambda build list, the workspace `Cargo.toml` / `Cargo.lock` (one re-added crate).

#### Design
A Rust Lambda `aws-waste-check` (`crates/aws-lambdas/src/waste_check.rs`, thin bin `src/bin/aws_waste_check.rs`) runs at 18:07 IST every day. It reads volumes (`available`), owned snapshots older than 30 days, Elastic IPs with no association, and the previous state, one S3 object `waste-check/state.json` in the cold bucket (every finding id, no size cap, plus the IST date each unattached volume was first seen; found with a one-key list and read with one get). A volume is reported once seen unattached in runs 2 IST days apart. At most one Cost Explorer query a day (month-to-date by service, top 5, context only), claimed first with a create-only S3 object `waste-check/claims/<date>-cost-query`; the client has SDK retries off (`clients::cost_explorer_from`). Pure functions decide (`decide`): one message through the alerts topic only when the set gains an id; at most one message per IST day. Before sending, the day is claimed (`waste-check/claims/<date>-message`, create-only) and the state is written as "sent today"; if the send fails the previous state is put back. Names are cut to ASCII letters, digits, spaces and a few punctuation marks; the message stays under the relay's 3,500-character cap. Every run writes `s3://tv-<env>-cold/cost-audit/<IST date>.json`. The AWS surface is a trait (`WasteAws`) so the whole run is tested against a fake.

#### Edge Cases
First run and an unreadable state: every current finding is new, once; unattached volumes are first seen that day and reported two IST days later. Same set, a shrinking set, or no findings: nothing sent. Mixed new and resolved: only the new are named. A second run the same IST day: new items wait for tomorrow (not recorded); no second cost query. Two deliveries at once: the second loses the message claim and writes nothing. A snapshot with no timestamp is reported (age unknown). An address with neither allocation id nor IP is skipped; an id that is not short printable ASCII is skipped. Over 15 new items, or items that would pass the character budget: the rest are counted. Cost amounts that are not numbers are skipped and counted in the audit; a next-page token marks the top-5 list partial (no second paid call). A state of any size keeps every id.

#### Failure Modes
An EC2 or state read fails: coded `LAMBDA-AWS-01`, the run errors, nothing is written, the old state stays. The cost claim or query fails: coded `warn!`, the run carries on without the top-5 line. The message claim fails: coded `LAMBDA-AWS-02`, nothing sent or written. The "sent" state write fails: nothing sent, tomorrow retries. The send is refused by SNS (a 4xx, or never sent): the old state is put back (tomorrow retries); if that also fails the message is missed, never repeated, and the ids are logged and in the audit file. The send's outcome is unknown (timeout, network error, 5xx, lost reply; SNS may have delivered it): the "sent" state is kept, so a miss is possible and a repeat is not. The SNS client and the claim client make one attempt each (SDK retries off), so a delivered publish is never re-sent inside a run and a claim is never retried into its own 412. Audit or plain state write fails: both attempted, the run errors. Missing setting: coded `LAMBDA-CONFIG-01`. Retries are 0. The schedule dropped: the did-it-run alarm fires after 2 missed days. A failed run has no alarm of its own (§2.18 allows none): it shows in the log group and as a missing audit file.

#### Test Plan
In `waste_check.rs`: every finding filter and boundary (first-seen days, 30 days, archive tier, association shapes, dedup, unstorable ids), `unattached_since_map`, `top_services`, `cost_period`, `claim_key`, `claim_already_taken`, `CostOutcome`, `parse_state` (every shape), `state_from` (5,000 ids round trip), `decide` for none / first run / new / same / resolved / mixed / corrupt / already sent today / a 200-id set, `clean` (bidi and zero-width characters), message rendering (the 20-item worst case under the cap with its tail kept), audit, settings, SDK mapping, and the full run against a fake (send then silent, first run waits two days, same-day rerun, already sent today, no findings, read errors write nothing, cost failure still reports, one cost query a day, two deliveries send once, state written before the send, state write failure never repeats, send failure puts the state back, send plus put-back failure misses not repeats, message claim failure, audit failure, corrupt state, resolved item). `clients.rs`: `test_cost_explorer_from_makes_exactly_one_attempt`. `crates/aws-lambdas/tests/waste_check_wiring_guard.rs`: per-statement role parse (no mutating, bare `*`, `NotAction`, or star resource beyond the reads), scoped S3 grants, no second policy on the role in any terraform file, a daily cron outside market hours read from the expression, retries 0, exactly the one did-it-run alarm, with fixtures that show each check bites. Existing guards: alarm phrase coverage, lambda zip list lockstep, log export, log group retention.

#### Rollback
Revert the commit: the Lambda, its role, schedule, alarm, log group and invoke config leave terraform on the next apply; the state object, claim objects and audit files stay in the cold bucket (harmless, never read by anything else); `aws-sdk-costexplorer` leaves the lock.

#### Observability
Lambda logs (coded `LAMBDA-AWS-01/02`, `LAMBDA-CONFIG-01`, one `info!` per run with the cost query outcome), the daily audit file in S3 (decision, send error, cost query outcome and error, first-seen dates), and the did-it-run alarm with a plain-English phrase in the Telegram relay. No metric filter, EMF name or per-resource alarm (§2.18).

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] WC-1 `crates/aws-lambdas/src/waste_check.rs` + bin `aws-waste-check` + `clients::cost_explorer_us_east_1`.
- [x] WC-2 `deploy/aws/terraform/waste-check-lambda.tf` (read-only role, schedule, retries 0), log export entry, build list in `terraform-apply.yml`, alarm phrase.
- [x] WC-3 `crates/aws-lambdas/tests/waste_check_wiring_guard.rs`; CLAUDE.md complexity row; §2.18 implementation note.
- [x] WC-4 review fixes (2026-11-11): state in S3 (no digest), first-seen dates for unattached volumes, day claims for the message and the cost query, `clients::cost_explorer_from` (retries off), state before send with put-back, cost failure non-fatal, errors alarm removed, ASCII-only names, message character budget, guard hardening (statements, attachments, cron parse).
- [x] WC-5 second review fixes (2026-11-11, §2.18 notes (9)-(12)), crates changed: `tickvault-aws-lambdas` (src) and `tickvault-common` (tests only). `clients::{sns_single_attempt, s3_single_attempt}` and `SdkWasteAws::new` (one attempt for the publish and the day claims); `PublishError` + `publish_refused` (put the old state back only on a certain refusal; keep the sent state on an unknown outcome); `clean` drops `: / . @ #` (no link in a tag); the role's logs grant is its own log group only (no `CreateLogGroup`), pinned by `waste_check_wiring_guard.rs` (`OWN_LOG_GROUP`, three new biting fixtures); `aws_waste_check` added to `LAMBDA_ERRORS_ALARM_EXEMPT` in `crates/common/tests/cloudwatch_app_alarms_wiring.rs` with the §2.18 reason. Tests: `test_regression_a_lost_publish_reply_keeps_the_sent_state_and_never_repeats`, `test_publish_refused_only_when_certainly_not_delivered`, `test_publish_error_display_names_the_kind`, `test_regression_sdk_waste_aws_new_sends_and_claims_in_one_attempt`, `test_regression_clean_cannot_form_a_link`, `test_sns_single_attempt_makes_exactly_one_attempt`, `test_s3_single_attempt_makes_exactly_one_attempt`.

### PR RS — 2026-11-11: the WAL replay limit and deferral lines page only when the backlog is stuck (storage, app, docs)

**Approved by:** the owner's 2026-11-11 decision card "Page only if stuck (Recommended)", answered after the 8:33 AM IST SOS "safety capture hit a limit", recorded first as §2.20 of `dhan-rest-only-noise-lock-2026-07-14.md` (full file and stub). No new page, alarm, filter or EMF name.

#### Design
- RS-1 (storage, new module `crates/storage/src/wal_backlog_trend.rs`): a one-line record `v1 <IST date> <count|unknown>` (⚠ 2026-11-11 review fix: `v2 <IST date> <count|unknown> <crc32 hex>`, a checksum mismatch reads unreadable) in `data/state/wal-backlog-trend.state` (temp file, `sync_all`, rename, folder sync); a strict parser (`Absent`, `Unreadable`, `Valid`); a pure verdict `backlog_trend_verdict(previous, today, current)` that is `Shrinking` only when both counts are known, the record is not dated after today and the current count is strictly lower; every other case names its reason. `judge_at_boot(wal_dir)` runs once per process (a `OnceLock`), counts, decides, overwrites the record (removes it when the write fails) and sets one process `AtomicBool`; `judge_at_boot_in` takes the paths and the slot for tests. ⚠ CORRECTED 2026-11-11 (review): the verdict is kept in a `OnceLock<BootJudgement>`; the only `AtomicBool` is the log-once latch; there is no injectable slot (`boot_backlog_trend()` is process-global, and the storage lib tests rely on none of them calling `judge_at_boot`). `judge_at_boot_in(wal_dir, state_path, today_ist_day, planned_evening_restart)` takes the paths, the day and the planned flag. Review fixes: the planned evening-drain restart saves no count (`judge_at_boot` reads `wal_replay_frame_cap::planned_evening_drain_boot()`, whose claim `main` records before this call), so other starts compare with the previous non-planned start; a failed save makes the verdict `BacklogTrend::StateNotSaved` (pages) via the pure `trend_after_save(compared, saved)`.
- RS-2 (storage, `wal_unapplied_ranges`): `waiting_unreplayed_segments(wal_dir)` counts the waiting segments (the same span scan as `backlog_segments`) the watermark saved on disk does not cover (`AppliedSnapshot::segment_is_applied`); with no loadable watermark every waiting segment counts; `None` when the waiting set cannot be read. `AppliedSnapshot::load_quiet` becomes `pub(crate)` so the boot count does not report a rejected watermark twice. ⚠ 2026-11-11 second review fix: while segments wait, a watermark that is absent, rejected, or overflowed with no known height gives `None` (saved as `unknown`), never an inflated count; `wal_backlog_trend` logs which record a failed save removed (`removed_record`, `removal_synced`) and runs `judge_at_boot` through `off_worker`; the stated cost now includes the span scan's gap tail reads (64 KiB, at most 4 MiB per gap segment). Tests: `test_regression_untrusted_watermark_gives_an_unknown_backlog_count`, `test_watermark_bounds_the_count_only_for_a_known_height`, `test_regression_an_untrusted_watermark_saves_unknown_not_an_inflated_count`, `test_regression_a_failed_folder_sync_reports_this_starts_record_removed`, `test_removed_record_label_names_the_record`.
- RS-3 (storage, `wal_replay_frame_cap`): a `ReplayLimitVerdict { Page, PlannedRestart, BacklogShrinking }` from `replay_limit_verdict(planned, shrinking)` (⚠ CORRECTED 2026-11-11: the signature is `replay_limit_verdict(planned: bool, trend: Option<BacklogTrend>)`) (planned wins); the three reporters take it; `_shrinking` sources; the memory-guard stop keeps the ERROR on every start; `replay_limit_verdict_this_boot()` reads both process flags.
- RS-4 (app): `main.rs` calls `judge_at_boot` after `lock_wal_dir` and before `replay_all_fenced` (one line, the K4 comment shortened so `main.rs` stays at its ceiling); the catch-up drain passes `replay_limit_verdict_this_boot()`.
- RS-5 docs: runbook rows in `docs/error-runbooks/ws-frame-spill-error-codes.md`; dated note on CLAUDE.md's `wal_replay_frame_cap` row.

#### Edge Cases
First start ever (no record: pages); record unreadable, wrong version, garbage, negative or too-long count, trailing junk (pages); record dated after today, e.g. a clock step back (pages); current count unknown (unlistable folder: pages and records `unknown`); previous `unknown` (pages); equal count (pages); higher count (pages); count 0 now and 1 before (quiet; nothing left is fine); planned evening start (planned wins, `*_planned`); memory-guard stop (always ERROR); two starts the same day (compared normally); the state write fails (record removed so the next start pages); `data/state` missing (created).

#### Failure Modes
A wrong "shrinking" verdict quiets one start's lines only (counters and `warn!` remain; the next start compares again). A failed write that also cannot remove the old record leaves the older count, which can read as shrinking on the next start: Risk, logged once as a coded `warn!` (`source = "wal_backlog_trend_state"`). ⚠ CORRECTED 2026-11-11 (review): that was not "the next start" only; with the folder unwritable EVERY later start compared against the frozen count. Fixed: a start whose save fails pages (`state_not_saved`), so an unwritable folder pages on every start; after it recovers, at most one start can compare against a left-behind record. Also fixed: the planned evening restart's count hid day-over-day growth (it no longer saves), and a corrupted digit could read as a valid higher count (CRC-32 added). The count reads segment headers (O(waiting segments), cold, once per start) before the boot replay.

#### Test Plan
Pure verdict permutations (first start, unreadable, future date, unknown now, unknown before, shrink, equal, grow, zero); record round trip and every corruption form; `judge_at_boot_in` end to end in a temp folder (first start pages and records; second start lower is quiet; equal pages; unlistable folder records `unknown`; unwritable record path removes the old one); review regressions `test_regression_planned_evening_restart_does_not_hide_day_over_day_growth`, `test_regression_an_unwritable_state_folder_pages_on_every_start`, `test_regression_a_flipped_digit_in_the_record_reads_unreadable_not_higher`, `test_trend_after_save_pages_on_a_failed_save`; the 8:33 AM regression (morning start lower than the last evening start: quiet `_shrinking`, not matched by the `ws-spill-01` filter read from Terraform); reporters under the JSON subscriber for every verdict, memory guard included; `waiting_unreplayed_segments` with and without a watermark and on an unlistable folder; wiring assertions in `the_lane_and_main_are_wired_to_the_evening_drain`. Scoped `cargo test -p tickvault-storage --lib`, `cargo test -p tickvault-app --lib`, clippy, fmt, `source_scan_budget_guard`, `alarmed_counters_are_seeded_guard`, `source_size_ratchet_guard`.

#### Rollback
Revert the commit: the lines page on every unplanned start again (§2.17). The state file is ignored by the old code and harmless.

#### Observability
Every counter unchanged on both paths; the boot logs one `info!` line with the previous and current counts and the verdict reason; the quiet lines carry `previous_backlog_segments` and `backlog_segments`. Local logs and `/metrics` only.

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] RS-0 rule-file-first: §2.20 in the noise lock (full file and stub bullet); this plan item.
- [x] RS-1 `crates/storage/src/wal_backlog_trend.rs`.
- [x] RS-2 `crates/storage/src/wal_unapplied_ranges.rs::waiting_unreplayed_segments`.
- [x] RS-3 `crates/storage/src/wal_replay_frame_cap.rs` verdict and reporters; `crates/storage/src/ws_frame_spill.rs` call site.
- [x] RS-4 `crates/app/src/main.rs` boot call; `crates/app/src/dhan_feed_stack.rs` catch-up call site; `crates/app/src/evening_drain.rs` wiring test.
- [x] RS-5 runbook and CLAUDE.md notes.

### DD — 2026-11-11: one-off delete of the four Quote 52 leftovers (app, terraform, one workflow)

**Approved by:** the owner's 2026-11-11 card "One-off, these 4 only (Recommended)", recorded as Quote 56 in `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` and §0.19 in `docs/claude-rules-full/project/rust-only-forever-lock-2026-07-19.md` (rule files first). Crate changed: `tickvault-app` (crates/app) src; `tickvault-common` tests only (the workflow budget row).

#### Design
`crates/app/src/disk_delete_2026_11_11.rs` holds the four ids as constants (`VOLUME_IDS`, `SNAPSHOT_IDS`) and `run(aws, mode, now)`: first reads the live root `vol-07a6586a56466ea83` and refuses unless it is visible and attached (a wrong account or region would read every leftover as gone); per volume, read it; delete only when `available` with no attachment; per snapshot, delete when this account still owns it; `dry` sends `DryRun` (proves the permission, deletes nothing); `apply` deletes then reads every deleted id again up to 10 times, 3 s apart, and fails unless each is gone (`deleting` counts as gone). Refused at and after 2026-11-14 00:00 UTC. The AWS surface is a trait (`DiskAws`) with the EC2 client behind `SdkDiskAws`. Thin bin `tv-disk-delete-2026-11-11`. `deploy/aws/terraform/disk-delete-2026-11-11.tf`: role `tv-prod-disk-delete-2026-11-11`, trusted only by the GitHub environment `disk-delete-2026-11-11`, delete actions on the four exact ARNs, describe on `*`, every statement and the trust expire at 2026-11-14 00:00 UTC. `.github/workflows/disk-delete-2026-11-11.yml`: dispatch-only, `dry` or `apply`, two `run:` lines (build before credentials, then run).

#### Edge Cases
Already deleted (the owner may still delete in the console): reported "already gone", success. A volume found attached or `in-use`: not deleted, run fails. Past the deadline: refused before any AWS call. A second `apply`: every id already gone, success. AWS returns `deleting` after the delete: counts as gone.

#### Failure Modes
Role not applied yet: the credentials step fails, nothing runs. Permission refused: the run fails naming AWS's code. A read fails: that id fails, nothing deleted for it. A snapshot that still exists after 10 reads: verify fails. The live root is never in the lists (test). The role cannot delete anything else (exact ARNs).

#### Test Plan
In the module: ids exactly the four and never the live root; deadline instant; mode parsing; deletable and gone predicates; full runs against a fake: wrong account or region refused (live root not visible), live root not attached refused, a re-run finding `deleting`/`deleted` succeeds with no call, a volume that never disappears fails verify, dry deletes nothing, apply deletes all four and never touches the live root, second apply, attached volume refused in three shapes, past-deadline refusal with no call, permission refusal in both modes, unreadable volume, `deleting` read, a snapshot that never disappears, mode mismatch, `SdkDiskAws::new`. Guards: `shell_budget_guard` (the two-line row), workflow guards (pinned actions, no dispatch input in `run:`).

#### Rollback
Revert the commit before the run: the role leaves terraform on the next apply. After the run the deletes cannot be undone (owner-approved, Quote 56).

#### Observability
The workflow log prints one line per id and `result: OK` or `FAILED`; a read-only describe afterwards confirms; the daily waste check reports any leftover at 6:07 PM.

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] DD-0 rule-file-first: Quote 56 (full + summary), rust-only §0.19 (full + summary).
- [x] DD-1 `crates/app/src/disk_delete_2026_11_11.rs` + bin `tv-disk-delete-2026-11-11`.
- [x] DD-2 `deploy/aws/terraform/disk-delete-2026-11-11.tf` + `.github/workflows/disk-delete-2026-11-11.yml` + budget row.
- [x] DD-2b fix (2026-11-11): the role tag `Purpose` held brackets, which IAM refuses at apply (run 43046930995, nothing else applied); now `... leftovers - Quote 56`. New guard `crates/common/tests/terraform_tag_value_guard.rs` checks every literal tag value in `deploy/aws/terraform/*.tf` against the AWS tag character set, with a fixture that bites on the old value.
- [x] DD-3 after merge: terraform apply (run 43062788421), `dry` (43068890684) then `apply` (43069827741), all four deleted and confirmed by a read-only describe; this PR deletes the role, workflow, tool and row and records Quote 56 ENDED.

### LF — 2026-11-12: live signal timing, paper order path, per-order event log and daily calibration report (trading, storage, app, deploy)

**Approved by:** the owner on 2026-11-12, "go ahead build everything dude", after the four decision cards recorded as Quote 57 in `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` and §2.22 of the noise lock (rule files first). PAPER ONLY: no real order, probe order, modify or cancel; no `dry_run` / `[exit_orders]` / live switch flipped; no strategy logic of tickvault's own; strategy logic stays brutex's pinned crate behind `brutex_host::engine::StrategyEngine`. Crates changed: `tickvault-trading` (new modules under `crates/trading/src/brutex_host/`), `tickvault-storage` (one new table writer), `tickvault-app` (paper wiring, clock and handshake samplers, daily report), `tickvault-common` (tests only), `deploy/aws/terraform` (one PutObject grant on `live-fill-logs/`).

**Measured basis (2026-11-12, recorded in the session):** F&O cash stocks, every November trading day: a new price reaches the server p50 0.75 s, p90 1.27 s, p99 1.70 s after the start of its exchange second; 22–26% after the second ends; the fastest stock per second p50 0.04 s. Network to Dhan 3.5 ms TCP round trip, TCP+TLS 13–22 ms. Clock 0.6 µs off Amazon time (±81 µs), no `/dev/ptp` on r8g.large. Exchange trade time is whole seconds.

#### Design
- **LF-1 `brutex_host::live_candles`** (pure): per `(InstrumentKey, frame)` one open bar in a pre-sized dense table (index map built at configure). Frame boundaries aligned to IST midnight (5 s: `:00.000–:04.999`). A tick belongs to bucket `floor(exchange_secs / size)`. Close triggers: (a) the clock: `on_clock(now_ns)` closes every open bar of a frame whose boundary has passed (all instruments share the boundary, so this is O(open bars of that frame) once per boundary, flagged, not O(1)); (b) a tick stamped at or after the boundary closes that instrument's bar first (O(1)). Each closed bar carries `close_by` (Clock | Tick), `clock_close_ns`, `first_next_tick_receipt_ns`, `last_tick_exchange_secs`, `last_tick_receipt_ns`. A tick stamped before the current open bucket (late) never enters a closed bar; counted. Zero allocation after configure; O(1) per tick.
- **LF-2 `brutex_host::worst_fill`** (pure): the Brutex worst-case fill model. Inputs: decision second, side, quantity, per-second `{high, low, volume}` for the decision second and later seconds, best bid/ask with quantities at the decision, tick size, the 25% participation cap. Per fill second price = worst of (that second's high for buy / low for sell, the next second's, the decision second's, the best quote), shares beyond the best-quote quantity priced at the next worse of those, then one tick against; each second fills at most 25% of its volume; the remainder rolls on. Output: the fill schedule (second offset, qty, price), the average, the unfilled remainder. O(seconds used) per order, no allocation into a caller-owned buffer.
- **LF-3 `brutex_host::order_price`** (pure): the marketable LIMIT price: buy `min(ltp × (1 + band), slot × 5 / qty)` rounded DOWN to the tick, sell `ltp × (1 − band)` rounded UP to the tick, `band` = 0.10 from config, clipped to the day's price band when known; refuses NaN/zero/negative inputs. O(1).
- **LF-4 `brutex_host::send_queue`** (pure): a fixed-capacity priority queue for intents waiting on the order rate limits, ordered by the strategy's rank then arrival; records the wait. O(log n), n ≤ capacity (64), flagged.
- **LF-5 storage `live_order_events`**: one row per event (decision, built, sent, ack, exchange order time, fill, reject, modify, cancel, exit, stop, square-off) with millisecond IST and exchange times, recipe, version, signal id, instrument, side, qty, slot, candle start/end, last tick in candle, close trigger, book at decision, feed lag, API round trip, limit price, queue wait, fill qty/price, remainder, reason, charges; DEDUP `(ts, signal_id, event, seq, feed)`. Off the hot path through a bounded channel; ILP like `order_audit`.
- **LF-6 app paper wiring**: an O(1) `try_send` tap beside `consume_tick` in `LiveIngest` into a bounded pre-allocated channel; a strategy task owns the configured `StrategyEngine` (none configured today: the task idles and says so), the strategy candles, the per-second state and the send queue; intents become paper orders on the existing `order_runtime` OMS (no second `spawn_order_runtime`); the would-be fill comes from LF-2 on live per-second data; every step writes LF-5 rows. Clock offset (chronyc) every minute into `host_capacity_minute` (new column) and the page in §2.22; a TCP+TLS handshake to the feed, order and order-update hosts 5 times per session into a new `network_rtt_session` table.
  - **Recorded 2026-11-12 (LF-5 review):** nothing starts the `live_order_events` boot ensure or its disk-tier drain yet. Where the paper chain builds `LiveOrderEventsWriter::new`, first await `ensure_live_order_events_table` and call `spawn_audit_spill_drain_once(AuditSpillTable::LiveOrderEvents, ..)`, as `crates/app/src/order_observability.rs` does for `order_audit`, with a source-scan ratchet that fails the build if either call is missing beside the writer's construction.
- **LF-7 daily calibration report**: after 15:40 IST, from LF-5 rows plus `ticks`/`tick_quotes`/`market_depth_book`: fill-second distribution from the decision, live or paper price vs the LF-2 worst case per order, every worse-than-worst fill flagged loudly (coded ERROR, full row), step latency p50/p95/p99/max, feed lag, rejects, partials. JSON + CSV to `s3://tv-prod-cold/live-fill-logs/YYYY-MM-DD/` (PutObject on that prefix only).
- **LF-8 replay**: a CLI replays one recorded day from the archived `ticks` CSV through LF-1/LF-2 with a TEST FIXTURE intent source (never a strategy, never on the live path) and prints every decision time against its candle boundary, plus a sample log and report.

#### Edge Cases
Feed gaps; duplicate, out-of-order and late ticks (late = stamped before the open bucket); clock skew and steps (both directions); a reconnect mid-candle; empty seconds and empty candles (no bar emitted, counted); crossed, zero or one-sided quotes (worst fill uses the trade side only, flagged); trading halts and circuit limits (band clip; an order the band refuses is a would-be reject); Dhan protection rejects; rate-limit errors (queue); API timeouts and outages; token expiry; partial fills across many seconds and an exit that never fills (remainder carried to 15:10 square-off, then reported unfilled); freeze quantity (split, each leg logged); F&O ban days; expiry days; holidays and Muhurat (calendar-driven boundaries); the 09:15:00.000 and 15:29:59 edges; Dhan's own intraday square-off; tick-size or lot-size changes between days (read at configure); a 1 s frame where the trade second and the boundary coincide; a tick with exchange time ahead of receipt; volume 0 seconds (25% of 0 = no fill that second); u32 cumulative-volume wrap; NaN/inf prices; an instrument with no ticks all day.

#### Failure Modes
Strategy channel full: the tick is dropped from the STRATEGY path only (storage path unaffected), counted, coded warn once per episode. Event writer down: rows retained in a bounded buffer then spilled like `order_audit`; counted. Clock sampler fails: gauge absent, coded warn, no page (the page needs readings). Report upload fails: retried 3 times, file kept on the box, coded ERROR. A worse-than-worst fill: coded ERROR with the full row (never silent). No strategy configured: the chain idles; the report says "no orders today".

#### Test Plan
Every LF module ships tests written to fail first: unit tests per edge case above; property tests (random tick streams vs a brute-force reference for LF-1 close timing and bucket membership; LF-2 against an exhaustive reference on small inputs; LF-3 rounding never crosses the band or the cap); DHAT zero-allocation for LF-1 per tick and LF-2 per order; Criterion benches printing p99 for LF-1 per tick, LF-2 per order, LF-3, LF-4; integration tests for LF-5 DDL and DEDUP, the LF-6 tap (no allocation, no blocking), LF-7 report from fixture rows; source-scan guards that no LF path places a real order or flips a live switch.

#### Rollback
Each LF PR reverts on its own; the tap is behind `[live_fill] enabled` (default false until the paper chain is reviewed live), the report behind the same switch; the table and the S3 prefix stay (harmless).

#### Observability
`live_order_events`, `network_rtt_session` and the new `host_capacity_minute.clock_offset_ns` column in QuestDB; the daily report in S3; counters for strategy-path drops, late ticks, close-by-clock vs close-by-tick, queue waits; the §2.22 page; the status page.

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] LF-0 rule-file-first: Quote 57 (full + summary), noise lock §2.22 (full + summary), this item.
- [x] LF-1 `brutex_host::live_candles` + tests + DHAT + bench.
- [x] LF-2 `brutex_host::worst_fill` + tests + DHAT + bench.
- [x] LF-3 `brutex_host::order_price` + tests + bench.
- [x] LF-4 `brutex_host::send_queue` + tests + bench.
- [x] LF-5 storage `live_order_events` table and writer.
- Owner decisions for LF-6b (2026-11-12, recorded in the Quote 57 addendum): skip and log an order from a candle that took a late price; cancel a partial remainder; 60 s fill limit; forward 1 s closes for instruments with an open paper position to the paper risk engine. Synthesized design: scratchpad lf6b-plan.md (judge of three designs).
- [x] LF-6 app paper wiring, clock offset column and page, handshake RTT table.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. LF-6a 3b5f07382 (#2238): crates/storage/src/host_capacity_minute.rs clock_offset_ns, crates/app/src/clock_offset_page.rs CLOCK-SKEW-01, crates/app/src/network_rtt.rs + network_rtt_session_persistence.rs. LF-6b 25f1d5f22 (#2239): crates/app/src/dhan_feed_stack/
  - 2026-11-12: LF-6a merged (#2238; clock offset column, §2.22 page, handshake table; the paper wiring is LF-6b): `host_capacity_minute.clock_offset_ns` (`crates/storage/src/host_capacity_minute.rs`, fed by `crates/app/src/infra.rs`), `ClockOffsetEpisode` + `CLOCK-SKEW-01` (`crates/app/src/clock_offset_page.rs`, `crates/common/src/error_code.rs`, `deploy/aws/terraform/error-code-alarms.tf` `clock-skew-01`, runbook `docs/error-runbooks/clock-offset-and-network-rtt-error-codes.md`), `network_rtt_session` (`crates/storage/src/network_rtt_session_persistence.rs`, `crates/app/src/network_rtt.rs`, `NET-RTT-01` log-only, `tls::shared_http11_client_config` in `crates/core/src/websocket/tls.rs`).
  - 2026-11-12: LF-6b built, not merged (the live paper fill chain; LF-6 stays unticked until it merges): tap `crates/app/src/dhan_feed_stack/live_fill_tap.rs` (Folded arm, live socket and not `replaying_wal`, busy-polled `frame_ring`, `drop_seq`), chain `crates/app/src/live_fill/{mod,chain,timing,taint,fill_window}.rs` (`tv-live-fill` thread, generic over `StrategyEngine`; per-frame 09:15:00 clamp of the book clock to `end − 1 ns` until `end + open_wait`; release at `end + W(bar)`; drop / feed-gap / clock-step taint; held order with the worst fill worked out once, 60 s window; `skip:late_price`; remainder cancelled; 1 s marks for paper positions), runtime arm `crates/app/src/order_runtime_live_fill.rs` (dry-run only, `PAPER-` ids, `PART_TRADED` + cancel), event writer `crates/app/src/live_order_events_boot.rs` (ensure, then disk-tier drain, then writer; source-scan ratchet), `[live_fill] enabled = false` (`LiveFillConfig`), `LiveCandleBook::last_tick_late`, DHAT `dhat_live_fill`, bench `live_fill` (keys `live_fill_tap`, `live_fill_chain`). `select_engine()` returns `None` (no approved brutex crate), so production idles. Open: the per-contract tick/lot/label map from the day's artifact is not built (no engine to use it); no partial fill survives a restart (held orders are RAM only).
  - 2026-11-12: LF-6b review round 2 (3 passes, 5 lenses, 2 refuters per finding): 22 more confirmed findings fixed (socket-loss taint, fresh first trade, older real trades, exits capped to the held position, partial first bars, taints over fill seconds, 15:40 gap watch, exit retries and the rate-limit page once per episode, outbox room, live_shed.rs split for the size pin). Bench (x86 dev container): tap 25.5 ns median, chain 101 ns per tick median, 150 ns per tick p99 of sample means. Owner set the opening wait to 1 s (Quote 57 addendum, card "1 s, same as all (Recommended)").
- [x] LF-7 daily calibration report to S3 + IAM grant.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. d75930931 (#2240): crates/app/src/live_fill_report/{mod,rows,recheck,build,render,upload}.rs and crates/storage/src/live_fill_report_persistence.rs (live_fill_report_daily). IAM grant: deploy/aws/terraform/main.tf:328, Resource arn:aws:s3:::tv-${var.environmen
  - 2026-11-12: LF-7 built, not merged (stays unticked until it merges; built on the LF-6b head): `crates/app/src/live_fill_report/{mod,rows,recheck,build,render,upload}.rs` (attempts 15:47, 15:54, 16:01 IST on trading days, 300 s each; readiness = seal barriers + `wal_tables()` applied for `live_order_events` and `candles_1s` + empty event spill; re-prices each order from stored `candles_1s` through the moved `live_fill::fill_window::price_held_window`; five files in `data/live-fill-logs/<D>/` copied with `raw_frame_upload::upload_file` to `live-fill-logs/<D>/`; marker `live_fill_report` only when all five verify; leftover days up to 3 trading days back), four Decision-row columns on `live_order_events` (`tick_paise`, `lot_size`, `participation_bps`, `max_fill_seconds`), table `live_fill_report_daily` (`crates/storage/src/live_fill_report_persistence.rs`, DAY partition, DAY retention list), `live_fill::last_boot_outcome`, LIVE-FILL-01/02 log-only (runbook `docs/error-runbooks/live-fill-report-error-codes.md`), IAM: an explicit Deny of DeleteObject/DeleteObjectVersion on the prefix (no new Allow: the whole-bucket grant already covers PutObject). **Deviation from the line above:** the report reads `live_order_events` plus stored `candles_1s`, not `ticks`/`tick_quotes`/`market_depth_book`, because the chain prices on 1 s bars and the best quote only; and the paper rows' own `worse_than_model` is always `not_worse`, so the check is a re-pricing, not that column. Wiring: `live_fill_report::start` from `main` (spawns only with `[live_fill] enabled`). Limits: paper only (chain vs stored data, not a real fill); a catch-up day after `candles_1s` is archived reads Amber (`recheck_unavailable`); the re-pricing cuts at the trigger second's successor as the chain usually does.
  - 2026-11-12 (LF-7 review, 14 findings, still unticked): an exit cut to the held position is judged on the Sent quantity; `process_started_after_0900` only for a start inside the day's session; today's attempts first, leftovers after and only while a whole run stays outside 09:00–15:40 and the stop window, one late final attempt after 16:01; every step budgeted inside a 420 s attempt; the summary row written before the copy and upserted after it (designated `ts` = the day, `reported_at` column); no row unless the table is ensured; the day read cap 50,000 rows with the body freed early and the parse off the worker; a stored `max_fill_seconds` bounded by the config ceiling (600); tests renamed to name every new pub fn. Runbook stages added: `db_row_not_ensured`, `db_row_from_files`, `copy_timeout`.
  - 2026-11-12 (LF-7 review round 2, 8 findings, still unticked): runtime refusals (`risk:`, `place_refused:` incl. given-up exit retries, `refused:`, `cancel_refused:`, `fill_not_applied`, runtime `exit_without_position` after a Built row) read `rejected` with no Sent row, the fixture now writes `refused:non_paper_id` without one; a `fill_model_refused` reject is priced as filling nothing (stored data that fills it reads `qty_differs`, Red); the 500-order cap and the wall budget count only the orders the report compares (`build::priced_signal_ids`); the copy uses the new marker-free `raw_frame_upload::copy_file_verified` and writes its own per-file record, a failed record reported only as LIVE-FILL-01 `stage="marker"`, never on the paged `cold-backup-failing` counter; a `copy-started` record stops every later rebuild of a day once its copy began (`copy_started`, `rebuild_wanted`; stage `rebuild_after_partial_copy`); `live_fill_report_daily` added to both console SEBI export lists, offset by moving the shell comment block into Rust comments (console shell still under its ceiling, no ceiling raised); the cost wording corrected: each re-pricing's reply is at most `max_fill_seconds + 3` rows but the server filters every instrument's `candles_1s` rows in the window (`security_id` unindexed), and the day read's LIMIT does not bound the server sort.
  - 2026-11-12 (LF-7 review round 3, 3 findings, still unticked): (1) a no-orders day reads Amber (`partial`, reason `live_fill_not_running`) unless live fill ran in this process (`build::live_fill_ran`: `Running` or `IdleNoEngine`); (2) a day folder older than the three-trading-day lookback whose five files have no copy record (`upload::folder_copied`, never swept, unlike the 7-day daily marker) is found each pass by `upload::unreported_day_folders` (O(folders), once a pass, `off_worker`) and COPIED as is, never rebuilt, at most `OLD_DAY_COPIES_PER_PASS` (3) a pass; an incomplete one logs LIVE-FILL-01 `stage="outside_lookback_incomplete"` once per process; runbook sentence corrected (it promised a copy the old code never made) with the manual remedy; (3) a run still owed (today unmarked, or a leftover or old day deferred) when the loop ends inside 15:40–16:45 wakes at the stop window's end the same day (`wake_after_stop_window`, O(1)) instead of the next day. Also fixed: the percentile proptest's f64 reference (0.68 × 150 read as 102.00000000000001, ceiled to 103) is exact integer arithmetic; the saved regression case is kept.
- [x] LF-8 replay CLI, sample log and report.
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. 5db0eb280 (#2242): binary crates/app/src/bin/tv_live_fill_replay.rs, crates/app/src/live_fill/replay/*, and a sample log and report as golden fixtures (crates/app/tests/fixtures/lf8_golden/expected_events.csv, expected_report.json, expected_summary.txt; test c
  - 2026-11-12: LF-8 built, not merged (stays unticked until it merges; built on the LF-7 head). **Input source changed (dated amendment to the LF-8 line above):** the replay reads the day's raw WAL segments (a local folder, or `s3://tv-prod-cold/raw-frames/<D>/` with List and Get only), not the archived `ticks` CSV, because the CSV has no best bid/ask (the LF-2 worst-case model prices from the best quote), no new-trade flag, receipts only to the microsecond, and is archived days later; the raw segment is the frame as it came off the socket, so the replay walks it with the live drain's own code. The owner approved the CSV wording; this change is stated in the PR body. Files: `crates/app/src/live_fill/replay/{mod,source,drive,scripted,out,replay_tests}.rs`, binary `tv-live-fill-replay` (`crates/app/src/bin/tv_live_fill_replay.rs`), `crates/app/src/live_fill/paper_rows.rs` (the runtime's paper order rows, lifted out of `order_runtime_live_fill.rs` unchanged and shared), `crates/app/src/dhan_feed_stack/fold_verdict.rs` (the drain's per-tick verdict, moved unchanged out of `ingest_tick_at`, pinned by a proptest against the old expressions; `tick_row_retention_guard.rs` now reads the moved binding), `crates/storage/src/raw_frame_fetch.rs`, `live_order_events_persistence::{write_csv_header, write_csv_record}`, golden day `crates/app/tests/live_fill_replay_golden.rs` (WAL written at test time, fixtures in `tests/fixtures/lf8_golden/`), isolation guard `crates/app/tests/live_fill_replay_isolation_guard.rs` (4 rules, a bite test each). Outputs: `decisions.csv`, `events.csv`, the five LF-7 report files from LF-7's own builder (re-priced from the replay fold's 1 s seals), `summary.txt` (with the honest limits and file hashes), and `diff.csv` with `--compare`. Paper only: no order, no broker, no database row, no bucket write, no new error code, page, alarm, IAM, Terraform or config change, no new dependency. Deviations from the judged plan: passes only on the grid (no extra pass at each receipt); the grid also ends at the last frame plus the longest frame, the wait and the fill window (a partial day is not driven to 15:30); the elapsed time is printed, not written into `summary.txt` (it would break byte-identical output); the chain starts at the day's first frame (as the live chain starts at boot), so a WAL that starts after 09:15 marks the first candles `chain_start`.
  - 2026-11-12 (LF-8 review, 16 findings, still unticked): (1) a loss is marked where it happened: the first frame of a segment that was resynced at its head now moves the loss count (no applied watermark, so `after_gap` there can only be damage), a segment whose damage was all resynced past is counted but never bumped a second time after it, and only a walk that STOPPED early (`SegmentRead::stopped_early`, new storage field) or a trailing skip bumps after the segment; (2) every loss the replay sees reaches the chain at once through `LiveFillChain::note_tap_loss`, as the live thread reads the tap total before every pass; (3) exit 3 reads the LF-7 re-pricing (`worse_than_worst` + `stored_worse`, `self_check_failures`), the old row check could never fail; (4, 5) the isolation guard bans the bucket's delete, copy and upload calls, the paging types and `Level::ERROR`, allowlists the storage and report modules the replay may name, and catches grouped imports, `super::replay` inside `live_fill/`, renames and globs, each with a bite test; (6, 11) a local folder holding a segment twice is refused (exit 2) and one with a `.sha-` sidecar copy too (exit 3); (7) `--staging` must be new or empty and the bucket fetch creates its `.gz` with `create_new` (`raw_frame_fetch::reserve_new_file`), never overwriting or removing a file it did not make; (8) `tick_row_retention_guard` also pins that `ingest_tick_at` calls `fold_verdict::fold_verdict` and binds none of the three verdicts itself; (9) a day whose first frame came after 09:15 is incomplete (exit 2); (12) `--wal-dir` reads only the segments named on the day plus the newest before it; (13) a `bar_open_ist` off the frame's grid or outside the session is refused; (14) `--compare` is read before any segment; (15) the segment-split proptest now writes real segments with the live WAL writer and reads them back through `feed_segment`; (16) the stated memory now includes the fold and the never-pruned 1 s bars, and "largest segment read" is the unzipped size. The golden's only change: loss count 2 to 1 (the double bump), and the honest-limits wording; its segments are now named on the replayed day.
  - 2026-11-12 (LF-8 review round 2, 10 findings, all judged real, still unticked): (1) a loss found before the day's chain exists (the previous date's damaged segment, damage at the head of the day's first segment) no longer moves the loss count; it is counted apart (`losses_before_chain`, printed), as the live tap takes its baseline at creation, so the 09:15 bars are no longer tainted `tick_dropped` for a loss live never saw; (2) honest limits: a main-feed socket outage on the recorded day is invisible to the replay (its bars are built short and trusted, where live refuses them), and the first limit no longer calls the output "the no-loss view"; reading the socket audit to reproduce outages is NOT built; (3, 4) the isolation guard is now an allowlist of every path the replay names under `crate::`, `super::`, `tickvault_*` and `live_fill_report::` (groups expanded, renamed roots and items refused), reads paths with whitespace squeezed, flags `live_fill::{self as x}`, and strips comments with a lexer that keeps a `//` inside a string; every bypass in the finding was run against the old guard (zero violations each) and is now a bite case; (5) the Z11a reader tests moved to `ws_frame_spill/tests/z11a_tests.rs`, so `ws_frame_spill.rs` is 13,486 lines, under its 13,667 ceiling (pin not raised; it cannot be lowered below the current count); (6) the in-session silence is clamped at 09:15 and 15:30, so a hole across the open or the close marks the day incomplete; (7) an odd `--pass-us` gets one pass at exactly the grid's end, before the frame that reached it is tapped (a pass in `finish` alone ran after later frames and tainted the order), and at an early-stopped day's tail end; (8) `--compare` matches on candle start and end and keeps one row per decision (the export query selects `candle_start`); (9) the bucket listing refuses a `.sha-` copy of the previous date's segment it reads; (10) an `every_bar` frame with no bar inside the session is refused (`check_every_bar`). Each fix has a test that failed with the fix reverted. The golden's only change: the summary's new loss line, the two honest-limit lines and the compare query.
  - 2026-11-12 (LF-8 review round 3, 8 findings, all judged real, still unticked): (1) a process restart on the recorded day is not reproduced (one chain, fold and paper position for the whole day, where live starts fresh and flat at each boot): a new honest-limit line says so, and an in-session silence over 30 s (`RESTART_HINT_GAP_NS`) is named as a possible restart in the incomplete reason; rebuilding the chain on a silence is NOT built, because a feed outage without a restart would then reset a real paper position, and no recorded frame says which it was; (2) a local folder now picks the previous segment by the bucket's rule (the newest named on D-1 only, so none after a weekend), pinned by a parity test against `plan_day_listing`; (3) the guard reads a leading `::` (and `use ::x`, squeezed by `normalize`) as a path root; (4) the AWS SDK named directly (`aws_sdk_`, `aws_config`, multipart and bucket calls) is refused in the replay and in the bucket reader outside its tests; (5) `tickvault_storage` and `tickvault_common::config` allow exact items only (never a whole module), `questdb` is refused in any case, and only the replay's tests may name `WsFrameSpill`; (6) a day with no segment named on it is refused in both sources (the bucket's before any download), no frame of the day exits 2 even with `--allow-partial`, and a run with no decision is incomplete and its report Amber (`settled` false); (7) a duplicate or `.sha-` copy of a segment the day does not read no longer blocks the folder (`select_day_inputs` refuses only what it reads, as the bucket does); (8) the feed-gap pin now streams a busy contract OUTSIDE the universe. Each fix has a test that failed with the fix reverted (the guard's three by reverting each in turn). The golden's only change: the summary's new restart limit line. The bucket-side `day_segments` refusal is covered by the storage listing test only (no bucket in tests).
  - 2026-11-13 (LF-8 review round 4, 7 findings, all judged real, still unticked): (1) the chain and the fold's capture start now begin at the live BOOT, as live builds both before any socket is dialled, not at the day's first frame: `--boot-ist HH:MM:SS` gives it, and without it the scheduled 08:30 boot is assumed (or the first frame when earlier); a first frame after 09:10 with no `--boot-ist`, or a frame before a given `--boot-ist`, reads incomplete (exit 2); the summary prints where the chain started (`BootInstant`, `chain_start_ist_ns`, `frames_before_boot`); a box booted at 09:14:40 with its first frame at 09:15:01.2 now decides the opening bar, where the old replay refused it as `chain_start` and still read complete; (2) the isolation guard reads `std` and `tokio` as allowlisted roots (files, I/O, paths, collections, clocks, the runtime) and bans a process spawn or a socket under any root (`Command::new`, `TcpStream`, `UdpSocket`, `net::`, `hyper`, `ureq`, `aws_smithy` and the like), and rule 1 and rule 4 strip raw identifiers, so `live_fill::r#replay` is the same path; (3) under `tickvault_trading` and `live_fill_report` the allowlist names exact items (`fixture::FIXTURE_COMMIT`, the engine's traits and types, the recipe types, the report's pure builders), so `write_demo_fixture`, `ReferenceDouble`, `rows::read_day` and `recheck::read_seconds` are refused; (4) `replay_tests.rs` starts with `#![cfg(test)]`, so the production panic guard skips it; (5) `replay_full_day_cost_harness` is on the ignored-test allowlist with its reason (31 to 32); (6) an empty path for any path flag is refused at parse (exit 2), as `--out ""` wrote into the current folder; (7) the lot-size check reports a derivative the artifact does not hold, or holds with no lot, as a problem (exit 2), never a silent pass. Each fix has a test that failed with the fix reverted (the guard's three by reverting each in turn). The golden now passes `--boot-ist 08:30:00`; its only changes are the signal ids (derived from the chain start), the events' order that follows them, and two summary lines; decisions and fills are unchanged.
  - 2026-11-13 (LF-8 review round 5, 9 findings, all judged real (findings 2 and 7 are the same defect), still unticked): (1) the replay's fold is handed over as live hands it over at every lane start (`set_replay_mode(true)` then `finish_replay` on the empty fold, as `LiveIngest::finish_wal_replay` does after the always-run WAL refold), so its capture start is provisional and the first folded tick confirms it at its own receipt; before, it stayed at the boot, so a first trade between the boot and the first receipt read as a new trade (an extra decision live never made); (2, 7) a loss found before the day's chain exists is held and judged by its next readable frame: on the previous date, or at or before the chain's start, it is counted apart (`losses_before_chain`), and after the chain's start (damage at the head of the day's first segment past the boot) it is handed to the chain as it is built, so the 09:15 bar is refused `tick_dropped` instead of decided untainted; (3) the isolation guard reads `self::super::..` paths against the `super` allowlist (they passed unread); (4) rule 1 expands `super::{..}` and `self::{..}` groups inside `live_fill/` (`use super::{chain, replay};` passed); (5) the LF-7 report reads the process start from the chain start, not the first frame, so a pre-market boot no longer reads Amber `process_started_after_0900`; (6) an unzipped `.sha-` copy in a local folder is refused like a zipped one (exit 3); (8) the lot-size cross-check reads only artifact rows expiring on or after the day and refuses an id held on two such rows with different lots (never first-wins); (9) a chosen `.gz` with no `--staging` is refused (exit 2) before `--out` is made or any segment is read (it was exit 4 after earlier segments replayed). Each fix has a test that failed with the fix reverted (the guard's two by reverting each in turn). The golden's only changes: the report now reads complete/green (an 08:30 boot), the summary's report light, two relabelled summary lines and the report file's hash; decisions and events unchanged. The 09:10 incomplete line is kept as a conservative bound (the boot now matters only to the chain's 09:15 `chain_start` taint).
  - 2026-11-13 (LF-8 review round 6, 6 findings, all judged real, still unticked): (1) the replay folds only what the live drain folds (`frame_feeds_the_candle_fold`): a TrueData record or a v1 to v3 order-update record (no endpoint byte, so it reads as main feed) is counted (`other_transport_frames`, a new summary line) and skipped before the clock, the receipt checks and the packet walk; before, it was walked as Dhan binary, abandoned and counted as a loss, refusing later candles `tick_dropped` once TrueData is on (latent: it ships off), and a legacy order-update record with no receipt failed the day; (2) the isolation guard refuses a `#[path]` attribute (also in `cfg_attr`) or an `include!`, `include_str!` or `include_bytes!` whose path (escapes decoded, a `concat!` split joined) has a component named `replay`, in any live module (rule 1) and in `main.rs` (rule 4); (3) an incomplete day is not settled, so the LF-7 report files read partial and Amber with `unsettled` (they said complete and Green while summary.txt said INCOMPLETE); (4) the non-trading-day, non-empty `--out` and missing-config refusals are tested on a folder that would replay (each case also run with only its condition removed, exit 0), and `--allow-non-trading-day` is covered; (5) the bucket go-ahead (second copy exit 3, no segment of the day exit 2, the download cap exit 2 unless `--yes`) is one pure function, `bucket_go_ahead`, unit-tested at the cap edge and for its order; (6) the 1 s bar memory figure is restated as about 80 B per kept second, about 3.5 to 4 GB for 2,000 liquid contracts over a full day (Assumed from the types, not measured; it said about 2 GB). Each fix has a test that failed with the fix reverted (the guard's by reverting the new check). The golden's only changes: the report reads partial/amber (its day ends at 09:21), the summary's report light, the new skipped-records line and the report file's hash.
  - 2026-11-13 (LF-9 hardening, 12 confirmed findings of the LF-6b/LF-7/LF-8 review, 8 and 9 the same defect, still unticked): (1) a held order's early finish counts only volume its pricing allows: the chain settles each second's share once the next second is known and a second beyond the LIMIT counts nothing (`allot_second`, shared with the re-pricing); (2) a held exit reserves its quantity (`exit_already_held`) and the runtime reports what it booked for every Execute back through a pre-allocated ring, so the chain's position follows the paper book (`PositionReport`, `on_position_report`, `forget_unsent`); (3) held orders of one instrument share each second's 25% cap, earlier orders first, and the daily re-pricing and the offline replay walk the held orders the same way (`recheck_walk`; an order overlapping one the chain finished unpriced reads `shared_volume_unknown`); (4) a Mark no longer triggers the runtime's O(orders) republish scan; (5) the paper command channel is a pre-allocated ring, the thread's counter publish resolves its handles once, and `dhat_live_fill` now drives older trades, late ticks, every taint kind with held orders, backlogged passes and held orders through finish (rows per order only); (6) the report marks a day only after the summary row that says its copy is verified; (7) a catch-up of a day with no local state asks the bucket and the summary row first and never rebuilds a day already copied; (8, 9, 10) the chain's bars take the candle fold's own per-tick volume (opening trade, `u32` wrap, counter restart); (11) a main-feed socket that stays down counts one loss per change of the down mask, never one a second, so a parked socket no longer taints every instrument for the rest of the day; (12) after a day roll the chain decides nothing until the process restarts (`reload_for_day` exists for a later reload and has no production caller; corrected by the LF-9 review below). Each fix has a test that failed with the fix reverted. Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.
  - 2026-11-13 (LF-9 review, 12 findings judged against the code, all real; 4, 5 and 11 one defect, 6 and 12 one defect; still unticked): (1, HIGH) a chain bar's close moves on every trade the fold does not call stale (`ConsumeStats::stale_packet`, carried on `TapTick`, 64 B unchanged), so an index printing twice in one second closes where `candles_1m` closes (LF-9 had kept every `older_trade` off the close); (2) an exit decided while its entry is still held is sized against the position the entry opens (`held_entry_qty`), not refused `exit_without_position`; (3) an order already known to send nothing (taint, late price) takes no share of later settled seconds; a share taken before that was known is not given back and later orders read `shared_volume_unknown`, as before; (4, 5, 11) a late 1 s print that moves a settled fill second (or the settled second it is the candidate of) past the LIMIT refuses the order (`skip:late_fill_price`), fail-closed, instead of pricing it short or over the shared cap; (6, 12) `reload_for_day` is documented as having no production caller, the stale-setup warning now says the chain waits for a restart, and the CLAUDE.md row is corrected; (7) a catch-up whose bucket probe fails builds a never-reported day locally without copying or marking it, and a complete local folder is probed before its copy; (8) a day found in the bucket is marked only when its summary row already says the copy was verified; (9) tests now drive the runtime's give-up and late-booked exit reports and the thread's own report and forward steps (`apply_position_reports`, `forward_outputs`); (10) volume of tapped ticks the tap ring dropped is carried to the instrument's next trade, so the chain's day total equals the fold's. Each fix has a test that failed with the fix reverted. Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.
  - 2026-11-13 (LF-9 review round 2, 11 findings judged against the code; 6 and 10 one defect; finding 1 judged wrong and not changed; still unticked): (1, NOT changed) with a book, shares past the best quantity are priced one more tick and cut at the LIMIT but still taken out of the order's remainder, so finishing at the trigger gives exactly the whole window's fill; a test pins it (`test_trigger_finish_equals_the_whole_window_with_a_book_past_best_qty`); (2, 7) the exit reservation (`held_reduce_only_qty`, `exit_already_held`) is removed: the held book finishes an exit only after every earlier held order of its instrument, and lists ready orders in insert order, so the runtime books the entry or the earlier exit first and clamps the exit against what is left (a short first exit is completed by the second, an exit in a lower slot never reaches the runtime before its entry); (3) volume of dropped tapped ticks is added to the next trade only inside a tainted stretch, else discarded (`missed_volume_discarded`) and the instrument's day volume marked unknown; (9) an instrument whose first tapped tick follows a loss the same day without the fold crediting its whole cumulative is marked unknown too; an unknown instrument's orders are refused `day_volume_unknown` for the day (refuses more than needed when the loss was upstream of the fold, never fewer); (4) the re-pricing treats a known-share order whose re-price differs from the chain's own model price as share-unknown for the later overlapping orders (`shared_volume_unknown`, not a false mismatch); (5) a stale-setup day roll sets `tv_live_fill_engine_configured` to 0 from the thread's own pass step (`CounterPublisher::note_inert`, local `/metrics` only); (6, 10) `read_row_uploaded` keeps "no row" apart from "read failed", and a catch-up whose bucket probe failed never builds a day whose summary row could not be read (`probe_failure_may_build`, reported `summary_row_read`); (8) one `TapVolume::from_stats` mapping shared by the drain, the replay and the tests, with a drain-level test against a twin fold; (11) a source scan pins the runtime's republish inside `if changes_orders {`. Each fix has a test that failed with the fix reverted (finding 1: an evidence test, no fix). Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.
  - 2026-11-13 (LF-9 review round 3, 11 findings judged against the code, all real; 3, 5 and 8 one defect, 2 and 9 one defect, 6 and 11 one gate; still unticked): (1, HIGH) the day-long `day_volume_unknown` mark refuses only entries, so a paper position opened before the mark is still closed by the strategy's exit (`test_regression_a_day_volume_unknown_mark_still_lets_an_exit_out`); (2, 9) `PendingBook::on_taint` bounds a triggered order at its trigger's candidate second, so an exit waiting for an earlier held order is not refused by a taint in seconds it never used (`test_regression_a_triggered_waiting_exit_ignores_a_later_taint_on_taint`); (3, 5, 8) the first-tick unknown mark skips the fold's own seed (`ConsumeStats::seeded` carried as `TapTick::fold_seed`): a mid-session boot's first trade and a cash equity's 09:15 first trade after the auction are no longer refused for the day after an unrelated loss, while a dropped seed is still caught (`test_regression_a_seed_tick_after_a_loss_is_never_marked_unknown`, driven through the real fold); (10) a counter restart on a dropped tap tick is carried to the next trade as a restart and marks the day unknown (`test_regression_a_dropped_counter_restart_tick_never_lengthens_a_chain_bar`); (4) the re-pricing walk keeps a held order whose Decision row was dropped, with its share unknown (`test_regression_a_held_order_missing_its_decision_row_leaves_later_orders_unknown`); (7) a day folder counts as finished only with its summary row's own local record (`upload::ROW_WRITTEN_RECORD`), so the old-day pass rewrites a copied day's missing row from its report file (`test_unreported_day_folders_finds_an_old_unmarked_day_and_folder_copied_clears_it`); (6, 11) `dhat_live_fill` drives the dropped-volume carry, discard and unknown mark in (C) and counts held-order refusals per reason and late fill prices from the chain's Reject rows in (D); its taint minute moved from 10 to 8 of each twelve, because the minute before 10 was always a drained-behind minute whose stretch refused the order at decision, so no held order was ever tainted. Each fix has a test that failed with the fix reverted (the DHAT gate failed with clock-step taints ignored on held orders, and with the discard branch removed). Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.
  - 2026-11-13 (LF-9 review round 4, 7 findings judged against the code, all real; 6 and 7 documentation and test honesty; still unticked): (1) the re-pricing walk also treats a known-share order whose rows carry the chain's `late_fill_ticks=N` (N above 0) as share-unknown for the later overlapping orders: a late print that only adds volume to a settled second moves the order's re-priced share and trigger with its price unchanged, which the price comparison missed (`test_regression_a_late_volume_amendment_with_equal_price_leaves_later_orders_unknown`; the key is one constant, `live_fill::LATE_FILL_TICKS_KEY`, the chain's reason is built from it); honest limit, recorded at the site: a late print after the order finished, or on an order the runtime then refused, is still not seen; (2) `widen_late` refuses a held order only when the late print moves a settled second that gave it shares (`Slot::gave`, pre-sized), so a late print on a zero-share second (floored to 0, left empty by earlier orders, or at the horizon) no longer refuses a valid order (`test_regression_late_price_on_a_zero_share_settled_second_refuses_nothing`); (5) the first tapped tick that ended a replay gap (`ConsumeStats::gap_reseed`, carried as `TapTick::fold_gap_reseed`, the struct still 64 B) is exempt from the `day_volume_unknown` first-tick mark like the seed, so a mid-session boot that re-folded the WAL tail no longer refuses that instrument's entries for the day after an unrelated loss (`test_regression_a_replay_gap_tick_after_a_loss_is_never_marked_unknown`, through the real fold's replay and hand-over; the chain.rs comment that claimed every mid-session first trade is a seed is corrected); (3, 4) the CLAUDE.md rows for the tap and the chain are corrected (`TapTick` 64 B and a 4 MiB ring, six new `ConsumeStats` fields, `IngestOutcome::Folded` carrying `TapVolume` on every folded tick; the DHAT count re-measured as 3,505 order-free steps and 95 order steps, worst 8 blocks per order; the held book's O(64²) per-pass worst case); (6) the `fill_window` module header now describes the shared, LIMIT-filtered trigger and the real per-pass cost; (7) the first-sight test now checks that a non-trade packet adds no volume (renamed `test_first_sight_packet_opens_no_bar_and_adds_no_volume`), and the two overlapping-exit tests no longer assert against the removed `exit_already_held` reason (they assert no Reject for the held exits). Each code fix has a test that failed with the fix reverted. Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.
  - 2026-11-13 (LF-9 hardening round, 6 findings judged against the code, all real; still unticked): (1, 4) a late 1 s print on a second the chain never released a bar for is that second's price once it is final: kept for a second whose successor turns out final with no bar, it is the candidate of the second before it when `settle_key` settles that one (`late_widen_bar`); arriving after that second settled, or after a later second was appended, it is inserted as a settled second with no volume (`insert_late_second`), so `price_held_window` reads it and an order whose settled share it moves past the LIMIT is refused `skip:late_fill_price`; kept prices for seconds an append has passed are dropped (`take_late_widen`), so they no longer fill the four `LATE_WIDEN_SLOTS` (`test_regression_late_print_on_an_untraded_second_after_a_settled_share`, `test_regression_kept_late_price_is_the_candidate_when_its_second_never_trades`, `test_regression_stale_kept_late_prices_do_not_crowd_out_a_waiting_one`); honest limit: the inserted second has no volume where the stored candle has the late trade's, so the re-pricing can still give it a share (the order carries `late_fill_ticks`); no chain-vs-re-pricing test for that case was built; (2) `dhat_live_fill` reads the paper command ring in production mode: (D) is never busy-polled, (E1) sends 2,000 Marks each waking a consumer task parked in `recv()` on another thread, (E2) fills a ring nobody drains to its 64 slots and past them (`send_output`'s full branch); a temporary allocation in `try_send`'s wake branch failed (D) and (E) (14,800 blocks), where the old (E) passed it; the CLAUDE.md row is corrected; (3) the old-day pass lists never-copied folders first and counts a slot only for a run that made progress; a folder run once with no progress is not run again by the process (`walk_old_days`, `test_regression_stuck_old_days_never_starve_a_never_copied_one`); (5) a `u32` wrap of the cumulative on a tapped tick after a global loss is read by the fold's own wrap rule (`forward_cumulative`), not as a dropped restart (`test_regression_u32_wrap_after_a_global_loss_is_not_a_dropped_restart`); (6) `ChainSetup::trading_day` is the day the setup was checked for and the chain's setup day comes from it, never from the start clock, so a setup checked before midnight on a chain started after it stays inert (`test_regression_a_setup_checked_before_midnight_is_never_todays_setup`). Each fix has a test that failed with the fix reverted. Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.
  - 2026-11-13 (LF-9 final independent check, still unticked): fmt, clippy (common, storage, trading, core, app, all targets, `-D warnings -W clippy::perf`), the named lib filters, the app and common guard tests and the three hooks (through a temporary index) were run on the uncommitted change. One gate failed: `source_scan_budget_guard` refused the new `include_str!` scan in `order_runtime_live_fill.rs` (review round 2, finding 11) because the file had no budget row; the row is added at 1 with its paired behaviour test (`test_handle_live_fill_cmd_asks_for_the_republish_only_after_an_execute`) named, and the guard failed before the row and passes after it. Findings 1 and 11 of the original twelve were re-proven by reverting the fix briefly (their tests failed, then the fix was restored byte for byte). Paper only: no order path, broker, page, alarm, EMF name, IAM, terraform, `[live_fill] enabled` or `select_engine` change.

### B1, 2026-11-13: live-system data-safety fixes from the production audit (storage, app, docs)

**Approved by:** the coordinator's B1 task (production audit findings confirmed #1 to #5 and two critic findings). No new page, alarm, filter or EMF name; one new local-only counter registered at 0.

#### Design
- B1-1 (WAL catch-up drain): `WalReplayBatch::read_failed_segments` reports segments put back unread after an I/O error below the retry cap; `catchup_stop::batch_stop_reason` names such an empty pass `read_failed`, and the lane decides "drained" from that one verdict, so the drained branch no longer clears the unapplied marks guarding an unread segment (the not-drained branch's `guard_pending_backlog` runs).
- B1-2 (mid-session exit): REVERTED by B1 review (10). The first draft ended `is_mid_session_exit` at 15:44 (15:40 plus `CATCHUP_LATENESS_MARGIN_SECS`); withholding at 15:40 to 15:44 lost every instrument's final bar of every timeframe for good, so the window ends at 15:40 again, as on main, and a graceful exit at 15:41:30 force-seals.
- B1-3 (live writers): `ilp_table_gate::arm_live_write_gate` (armed by `run_live_table_ddl_at_boot` before its first ensure); the tick writer (sink and synchronous arm) posts only when `ticks`, `tick_quotes` and `feed_aux_packets` are ensured, the depth writer only when its layout's table is; held batches take the existing rescue (spill or WAL deferral) and replay after the `DdlTables::Live` re-run keys the tables. The main.rs comment claiming a DEDUP re-run repairs an auto-created table is corrected (same line count).
- B1-4 (cross-verify tables): `ensure_dhan_live_crossverify_tables` returns a verdict and sets a keyed flag; the writer refuses to post until keyed; each spot and option attempt re-runs the ensure first while not keyed (bounded by its deadline). main.rs comment corrected.
- B1-5 (audit spill replay): permanent refusals are isolated by bisection (rows QuestDB takes land, refused rows go to `.rejected-lines`); a whole-file quarantine counts only the rows that did not land; the round stops after 3 files in a row quarantined with the same status. The line splitter ignores a newline escaped inside a string field.
- B1-6 (tick spill replay): the out-of-window drop judges a row by the Muhurat status of its own IST date (installed calendar), not the replaying process's flag. (B1 review 3: matters only for an evening Muhurat session, 18:00 to 19:30; the shipped 2026-11-08 session, 14:05 to 15:40, lies inside the regular window and is unaffected.)
- B1-7 (backup replay dedup): history keeps 15 publication days (was 2) and 64 entries (was 16), records the newest trimmed day, and counts frames from trimmed days on `tv_dhan_feed_backup_replay_unjudged_frames_total` (local only, registered at 0).

#### Edge Cases
Read failure on the last waiting segment of a round; a read failure plus a disk stop (disk wins); exit at 15:40:00 and 15:41:30 (B1-2 reverted: both force-seal, as on main); a partial ensure (ticks keyed, feed_aux refused) holds the whole tick batch; a process that never runs the boot DDL step (unit tests) never arms the gate; a refused cross-verify DDL then an accepted one in a later attempt; an audit file with an escaped newline in a string; all audit files refused the same way; a Muhurat evening row replayed on a later ordinary day, and the same evening on an ordinary date; a frame from a day the backup history trimmed.

#### Failure Modes
A held live batch logs its existing rescue line per batch (`rescued_to_spill`, not paged) and one coded `warn!` per process; if QuestDB keeps refusing the DDL, the rows stay in the spill and WAL until it accepts (the re-run backs off to 10 minutes). The audit streak stop leaves the rest of the backlog on disk with the existing AUDIT-06 lines. (B1 review 5: corrected; since B1 review 2 item 6 the depth and candle writers judge the window with the Muhurat flag of each row's own date, through `session_window::row_is_in_an_open_window` / `arrival_row_is_in_an_open_window`, pinned for the candle writer by `crates/storage/tests/muhurat_candle_writer_window.rs`.) Not fixed: a Muhurat evening exit is still judged by the 15:40 constant.

#### Test Plan
Each fix has a test that failed with the fix reverted (the 14 below; restored, all pass): `test_regression_k2_unreadable_segment_is_kept_for_retry_not_archived` (extended), `test_regression_an_unread_segment_never_reads_as_drained`, `test_live_batch_writable_regression_armed_gate_refuses_an_unkeyed_table`, `test_regression_tick_sink_never_posts_into_an_unkeyed_table`, `test_regression_depth_sink_never_posts_into_an_unkeyed_table`, `test_boot_live_ddl_arms_the_write_gate_before_its_first_ensure` (B1 review: replaced the source scan), `test_arm_live_write_gate_then_live_tables_writable_waits_for_every_keyed_ensure` (own binary), `test_ensure_dhan_live_crossverify_tables_regression_verdict_keys_the_writer`, `test_regression_each_attempt_ensures_the_tables_before_persisting`, `test_regression_drain_isolates_one_refused_row_and_replays_the_rest`, `test_regression_drain_stops_after_three_files_refused_the_same_way`, `split_at_line_boundary_splits_whole_lines_near_the_middle` (extended), `test_regression_replay_keeps_a_muhurat_evening_row_on_a_later_day` (B1 review 5: replaced `test_regression_muhurat_row_is_judged_by_its_own_day`, which drove only a seam production never called), `test_regression_old_frames_are_judged_or_counted_never_silent`. B1-2 was reverted (review (10)), so `test_is_mid_session_exit_covers_the_ingest_window_only` (extended) now pins main's 15:40 end: it is a guard against re-applying the reverted widening and passes on main unchanged; it is NOT a fails-without-the-fix test. Full `tickvault-storage` and `tickvault-app` lib suites, clippy, fmt, the guards that pin the touched files, `dhat_live_ingest_seam`.

#### Rollback
Revert the commit. The new history field reads `None` in old files and is ignored by the old code; nothing on disk changes shape.

#### Observability
`tv_dhan_feed_backup_replay_unjudged_frames_total` (local `/metrics` only, registered at 0); the catch-up summary's `stop_reason = read_failed`; `AuditDrainOutcome::{rows_isolated, stopped_on_refusal_streak}`; one coded `warn!` per process for a held live batch (`live_write_held_table_not_keyed`) and per refused cross-verify ensure attempt (`xverify_tables_not_keyed`).

This item carries the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

- [x] B1-1 to B1-7 implemented on branch `claude/b1-data-safety` (unticked until merged).
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. B1 merged 400671d26 (#2245): crates/storage/src/ilp_table_gate.rs mark_table_keyed, crates/app/src/dhan_feed_stack/catchup_stop.rs wait_for_tables_keyed/refold_may_start_after_wait, READ_FAILURE_BOOK_FILE, tick_spill_replay.rs split_unensured_out_of_tick_file.
  - 2026-11-13 (B1 review, 14 findings, 11 distinct, all judged real, still unticked): (1) the gate's flag now means KEYED: `ilp_table_gate::mark_table_keyed` is set when every key-bearing statement (CREATE, `DEDUP ENABLE`; `ddl_is_key_bearing`) was accepted, even if a column self-heal was refused, in `ensure_ticks_table`, `ensure_feed_aux_table` and `run_depth_ddl`; one refused `ADD COLUMN` on a keyed table no longer shuts the live writers and the spill replay all session (test `test_arm_live_write_gate_then_live_tables_writable_waits_for_every_keyed_ensure`, the storage binary now drives the real ensures against a stand-in that refuses every `ADD COLUMN`); (2) while the live gate is shut the `Live` re-run retries at most every 30 s (`DDL_LIVE_UNKEYED_RETRY_MAX_SECS`, `background_retry_delay`), then doubles to 10 min again (a probe of an existing keyed table was not built: it would hit the same `/exec` that timed out); (3) the boot refold and each WAL catch-up round do not start while the replay's tables are not keyed (`LiveIngest::replay_tables_keyed`, stop reason `table_not_keyed`), so frames stay in the WAL instead of being re-encoded into a spill that cannot drain; (4) a NON-empty catch-up round whose pass put a segment back unread ends the drain after its ack (`catchup_stop::round_end_stop`, `read_failed`), so the K2 retry attempts are not spent within one drain; (5) the after-close depth pass carries every bucket untouched while its table is not keyed (`DepthIngest::table_keyed`), so it no longer re-spills the same rows every minute; (6) the cross-verify not-keyed flush uses `abandon_pending` (local counter), never the paging discard counter; (7) the audit refusal streak lives across rounds (the drain loop keeps it): at most three files are ever set aside until one lands; (8) an isolated audit row is counted lost only after its file is removed; (9) a backup history with no trim record (every pre-B1 file) treats days before its oldest publication as trimmed, so the unjudged counter covers the deploy-time backlog; (10) B1-2 is REVERTED: `is_mid_session_exit` ends at 15:40 again, since withholding at 15:40 to 15:44 lost every instrument's final bar of every timeframe for good; (11) the boot arming order is a behaviour test in its own binary (`crates/app/tests/live_write_gate_boot.rs`, `test_boot_live_ddl_arms_the_write_gate_before_its_first_ensure`), the source scan `test_regression_live_ddl_arms_the_write_gate_before_any_ensure` is removed and the `candle_ddl_boot.rs` scan budget stays at 7. Each fix has a test that failed with the fix reverted (all reverted, all failed; restored, all pass). No new page, alarm, filter or EMF name; no new counter. Not fixed: the tick spill replay's own per-round quarantine streak (K1, not in this review); a held tick batch still counts on `tv_ticks_dropped_total` like any rescue.
  - 2026-11-13 (B1 review 2, 11 findings, 7 distinct, all judged real, still unticked): (1) the K2 read-failure count is kept across boots in a book beside the WAL (`READ_FAILURE_BOOK_FILE`, `replay_read_failures.tvrf`, atomic write, removed at the give-up or when the segment reads again), so a segment that stays unreadable reaches `WAL_REPLAY_IO_RETRY_CAP` on a later boot and is given up on and counted on the paged corrupted counter; `round_end_stop` now cuts at most one boot's drain short for it (test `test_regression_b1_read_failure_count_survives_a_restart_and_reaches_the_cap`); (2) the boot refold and each catch-up round WAIT for the tables to be keyed (`catchup_stop::wait_for_tables_keyed`, one look a second, bounded by the catch-up clock, the refold's wait taken before the archive lock) instead of reading the gate once and giving up for the process (test `test_regression_wait_for_tables_keyed_sees_a_gate_that_opens_later` plus the extended source scan); (3) the tick writer judges `ticks` / `tick_quotes` and `feed_aux_packets` on their own tables: while only `feed_aux_packets` is not keyed the writer thread posts the tick rows and sets only the aux rows aside to the spill (`StagedBatch::encode_part_into`, `TickWriterSink::set_aside_aux_rows`); the synchronous arm holds a batch only when it holds an aux row; the replay check requires only `ticks` and `tick_quotes` (tests `test_regression_an_unkeyed_aux_table_does_not_hold_the_ticks`, `test_sync_flush_posts_ticks_while_only_the_aux_table_is_unkeyed`); (4) after QuestDB refuses a key statement the ensure probes the table's shape (`ilp_table_gate::diagnose_refused_key`): a table QuestDB created itself (designated timestamp not `ts`) is recorded un-keyable with ONE coded HOT-PATH-02 error per table per process (`source = live_table_unkeyable`, same page family) naming the repair, the `Live` re-run returns to the doubling delay for it (`live_rerun_settled`), and the held-batch line no longer says "nothing is lost" (test `test_regression_diagnose_refused_key_marks_an_auto_created_table_unkeyable`); (5) the audit spill drain probes one file past a head file the streak keeps in place: a probe that lands resets the streak and the good files behind drain (test `test_regression_refused_head_file_does_not_block_the_good_files_behind_it`); (6) the tick and depth writers' window gates judge each stamp with the Muhurat flag of its own IST date (`session_window::row_day_had_muhurat`, asked only for rows outside the regular session), so a Muhurat evening frame replayed by a later boot stays in `ticks` / `market_depth_book` (test binary `crates/common/tests/muhurat_row_day_window.rs`); (7) `LiveIngest::replay_tables_keyed` reads its gate through an injectable seam (`replay_gate`, `replay_keyed_check`) with unit and own-binary behaviour tests (`test_regression_replay_tables_keyed_reads_shut_through_its_seam`, `crates/app/tests/replay_tables_keyed_gate.rs`). Each fix has a test that failed with the fix reverted (all reverted, all failed; restored, all pass). No new page, alarm, filter, EMF name, counter or dependency. Honest limits: in session the refold waits at most the 20 s in-session catch-up budget, shorter than the 30 s re-run, so a mid-session boot whose DDL gave up still defers its refold to the catch-up or the next boot; an un-keyable table still holds its own rows until repaired by hand (now named, not silent); a book that cannot be written falls back to the in-memory count.
  - 2026-11-13 (B1 review 3, 8 findings, 6 distinct; 7 judged real, 1 judged partly wrong, still unticked): (1, 3, 6: one issue) the boot refold's wait and the catch-up round's wait took separate clocks, so a shut gate held the sockets dark for two budgets (2 x 20 s in session, live ticks lost for good): both now share ONE deadline taken before the refold (`catchup_stop::replay_gate_wait_secs`), ZERO in the 09:00 to 15:40 capture window (the gate is read once; a shut gate defers the replay, the frames stay in the log), and an un-keyable `ticks` ends the wait at once (`replay_cannot_open`) (tests `test_regression_refold_and_round_waits_share_one_deadline`, `test_replay_gate_wait_secs_is_zero_in_the_capture_window`, extended scan `test_regression_gate_and_unread_segment_stop_the_drain_not_drained`). Finding 3's "the refold wait runs with an empty WAL" is wrong: the refold and the catch-up are inside `if !params.wal_replay_live_feed.is_empty()`; its other halves are fixed here. (4) the replay's archive registration was held through the wait, so the archiver (the disk relief) started nothing: a shut-gate wait now releases it and registers again after (`wait_for_tables_keyed_releasing`; test `test_regression_a_shut_gate_wait_releases_the_archive_registration`); the false comment is corrected. (2) `ticks` and `tick_quotes` were keyed on one chained verdict: now per table (`ensure_ticks_tables_verdict`, `TableKeyVerdict`), only the refused table is probed, and the writer thread sets `tick_quotes` rows aside on their own like aux rows (`encode_tables_into`, `has_rows_for`) (tests `test_regression_a_refused_tick_quotes_key_leaves_ticks_keyed`, `test_encode_tables_into_and_has_rows_for_split_a_batch_by_table`). (5) set-aside rows went into the tick rescue file, so the replay held later rescued ticks of that hour behind `feed_aux_packets`: each held table now has its own file, `held-<table>-<feed>-<hour>.ilp` (`held_spill_prefix`) (test `test_regression_held_tables_are_set_aside_to_their_own_spill_files`). (7) the replay check waited on an un-keyable depth (or quotes) table forever: a table other than `ticks` recorded un-keyable no longer holds the replay; its rows take their writer's rescue (`catchup_stop::replay_ready`; test `test_regression_an_unkeyable_table_other_than_ticks_does_not_hold_the_replay`). (8) judged partly wrong: its failure scenario (a configured Muhurat session outside both writer windows) cannot ship, `muhurat_session_calendar.rs` fails the build for it; its honesty point is right: the shipped 2026-11-08 session is 14:05 to 15:40, inside the regular window, so B1-6 does nothing for it and applies only to an evening session (18:00 to 19:30, like 2024). Stated in `muhurat_row_day_window.rs` and pinned by `test_shipped_2026_session_rows_are_in_window_on_any_replaying_day` (an honesty pin, passes before and after). Every other fix's test failed with its fix reverted (reverted, failed, restored). No new page, alarm, filter, EMF name, counter or dependency. Honest limits: inside the capture window a boot whose DDL gave up never refolds in that process (the frames stay in the log for the next boot); the synchronous fallback arm (offload spawn failed) still rescues a whole batch to the tick file; held rows wait in their own file until the table is repaired by hand.
  - 2026-11-13 (B1 review 4, 8 findings, 6 distinct, all judged real, still unticked): (1) the cross-verify persist checks the writer's keyed flag before any append (`DhanLiveXverifyAuditWriter::tables_keyed`, `for_test_unkeyed`; `for_test` now treats the tables as keyed): an un-keyed attempt appends and flushes nothing, counts locally (`tv_dhan_live_xverify_audit_rows_abandoned_total`, `tv_dhan_xverify_persist_unkeyed_skips_total{pass}`, local only), reads `NotPersisted` and never moves the paging `tv_dhan_feed_xverify_persist_errors_total` (spot and option pass; test `test_regression_unkeyed_tables_skip_the_persist_and_never_page`, storage `test_tables_keyed_and_for_test_unkeyed_follow_the_writer_flag`). (2, 3, 5: one issue) every tick rescue route but the writer's set-aside still writes mixed tick, quote and aux rows into `ticks-*.ilp`, and the replay held such a file whole from its first aux row: fixed at the replay, which covers every route at once: while `ticks` is ensured, unensured `tick_quotes` / `feed_aux_packets` lines move to their own `held-<table>-replay-<feed>-<hour>.ilp` (synced) and the ticks are posted (`split_unensured_out_of_tick_file`; test `test_regression_a_held_table_in_a_tick_file_never_holds_its_ticks`; counter `tv_spill_replay_lines_moved_to_held_file_total`, local only; reviewed warn site `spill_held_lines_set_aside_failed`). (4) the K2 read-failure book gains at most one per process per segment, so the cap means three boots, not about 1.5 (test `test_regression_b1_read_failure_count_survives_a_restart_and_reaches_the_cap`, now two passes per boot). (6) the replay gate wait ends by 08:58 on a pre-open boot (test `test_regression_a_pre_open_gate_wait_never_runs_past_0858`). (7) the Design, Edge Cases and Test Plan text above now say B1-2 was reverted; `test_is_mid_session_exit_covers_the_ingest_window_only` is a guard against re-applying it, not a fails-without-fix test. (8) the backup history's entry cap drops whole oldest days (test `test_regression_entry_cap_trims_whole_days_never_part_of_one`). Each real fix's test failed with its fix reverted (reverted, failed, restored). No new page, alarm, filter, EMF name or dependency. Honest limits: a crash between the held-line move and the offset record moves the lines again (upserted by `capture_seq`); one day above 64 backup publications still trims its own oldest entries.
  - 2026-11-13 (B1 review 5, 6 findings, all judged real, still unticked): (1) the replay gate bound only the WAIT: a gate that opened late in it still started the refold (archive lock, fold, flush, ack) and then a FRESH catch-up budget, so a pre-open gate opening at 08:57:50 dialled after 09:00, and an evening restart could be dark for the wait, the refold and another budget. The pre-open wait now ends a minute before 08:58 (`REPLAY_GATE_REFOLD_MARGIN_SECS`), a refold whose gate opened only after a wait starts only while the wait still reads above zero (`catchup_stop::refold_may_start_after_wait`, `gate_wait_secs`; else deferred as `boot_refold_table_not_keyed`, frames kept in the log), and the catch-up clock is its budget less the wait (`catchup_budget_after_gate_wait`), so the dark time is the refold plus one budget, as before B1 (test `test_regression_refold_and_catchup_after_a_gate_wait_are_bounded`; the two existing gate-wait tests moved to the margin). Honest limit: the refold's own duration is still not bounded. (2) a failed move of held lines out of a mixed tick file (`HeldSplit::Failed`: full disk, an unwritable held-file path) stopped the whole spill round; it now holds the file, as before B1, and the round goes on (test `test_regression_a_failed_held_move_holds_the_file_and_the_round_goes_on`). (3) CLAUDE.md and the Failure Modes above said the depth and candle writers still used the process Muhurat flag, false since review 2 item 6; corrected, dead symbol names (`encode_part_into`, `set_aside_aux_rows`, `has_aux_rows`) replaced, and the candle writer's per-date gate pinned (`crates/storage/tests/muhurat_candle_writer_window.rs`). (4) the spill replay had a private copy of the per-date Muhurat lookup behind a seam only a unit test called; the copy and the seam are gone, the replay calls `session_window::row_is_in_an_open_window` / `arrival_row_is_in_an_open_window` again, and the production replay is pinned with the shipped calendar installed (`crates/storage/tests/muhurat_spill_replay_window.rs`, tick and depth folders). (5) the gate wait was zero only in 09:00 to 15:40; on a Muhurat day the evening window (18:00 to 19:30) is capture time too, and a pre-Muhurat wait ends by 17:57 (`replay_gate_wait_secs_on`, the boot Muhurat flag the writers read; test `test_regression_muhurat_evening_session_is_capture_time`). (6) the K2 read-failure list, when full (1,024), gave a new failing segment up on its FIRST failure (a volume-wide read blip archived every segment past the 1,024th unread); it is now kept ("keep more"), and a given-up segment frees its slot (tests `test_regression_a_full_list_keeps_a_new_failing_segment`, `test_a_given_up_segment_frees_its_slot`). Honest limit (6): the book is still rewritten once per newly failing segment in a pass (at most 1,024 rewrites of at most 1,024 lines, cold); not batched. Each fix's test failed with its fix reverted (reverted, failed, restored). No new page, alarm, filter, EMF name, counter or dependency. Re-check (same day): the target dir is shared with another worktree, so cargo can call this tree fresh and run the other tree's build; every bite above was re-run after touching each crate's `lib.rs` to force a rebuild of this tree (fix reverted, test failed; restored, test passed), and the (2) arm, the (4) replay wiring and the candle gate were found reverted in the working tree mid-check and are restored.
  - 2026-11-13 (B1 final independent check, still unticked): fmt, clippy (common, storage, app, all targets, `-D warnings`), the storage lib (2,925 passed), the app lib (3,498 passed), the common lib (1,103 passed), `dhat_live_ingest_seam` (7 passed) and every guard that names a touched file in common, core, trading, storage, api and app all pass, and the three hooks pass on a temp index. Two guards failed and are fixed: (1) `loss_counter_visibility_guard` reported `tv_wal_replay_listing_refused_total` and `tv_wal_replay_stage_failed_total` as reaching no one, because the test-only `forget_in_memory_for_test` (column-0 `#[cfg(test)]`) sat above their emit sites and the guard reads that line as the start of test code; the function now sits below every production fn of `replay_retry.rs`; (2) `wal_applied_watermark_wiring_guard::out_of_order_rescues_never_ack_the_watermark` pinned exactly two in-order tick rescue sites; `TickWriterSink::set_aside_rows` adds a third on the writer thread (in batch order), so the guard now expects 3 for ticks and 2 for depth. Each guard failed before its fix and passes after. The Test Plan name `test_regression_refused_key_on_an_auto_created_table_is_named_unkeyable` (review 2) is corrected to the real `test_regression_diagnose_refused_key_marks_an_auto_created_table_unkeyable`.
  - 2026-11-13 (audit B2, sockets, order safety and ops; built, not merged, stays unticked until it merges; from the 2026-11-13 production audit findings 6 to 11): (6) the order-update dial is bounded by the main feed's `DIAL_TIMEOUT` (15 s) through `dial_order_update_socket` in `crates/core/src/websocket/order_update_connection.rs`; a dial that never finishes is a `Connect` error and takes the ordinary reconnect and paging path (test `test_regression_order_update_dial_times_out_on_a_silent_peer`, failed with the bound removed); (7) every Dhan WebSocket TCP socket (main feed, depth, order update) is dialled by `crates/core/src/websocket/ws_dial.rs::dial_ws_tls_with_keepalive`, which opens a `tokio::net::TcpSocket` with `SO_KEEPALIVE` (and `TCP_NODELAY` when asked) before the connect and hands it to `tokio_tungstenite::client_async_tls_with_config`; TLS, config and the read path unchanged; the sysctl file still sets the timings (tests read the option back: `test_tcp_connect_with_keepalive_sets_so_keepalive`, `test_dial_ws_tls_with_keepalive_upgrades_a_plain_socket`; guards `ws_nagle_disabled_guard.rs` and `websocket_connect_config_guard.rs` moved to the new call and pin the helper); (8) the three new-order exit live arms (`place_super_order`, `place_forever_oco`, `place_order_sliced` in `crates/trading/src/oms/engine.rs`) call `check_live_exit_gates` after the dry-run branch and before the token fetch: the sandbox sentinel (`tv_sandbox_gate_blocks_total`, existing) and `check_live_order_gates` (halt latch, readiness); `dry_run` unchanged, no setter added, `[exit_orders]` unchanged, cancels still exempt; not done: routing them through the `*_with_policy` wrappers (STOP-ALL latch, DH-904 ladder, DH-901 rotate-retry, halt engagement on their errors), which needs wrapper variants for three more endpoints; (9) `reset_daily` resets the order budget and `clear_order_halt` no longer does; (10) the hourly hard-stop guard, in its already-stopped branch, disables the `daily-start` rule while this month's budget-stop latch holds (`hold_current_month_budget_stop`, `crates/aws-lambdas/src/hard_stop_guard.rs`; existing DisableRule grant, no new IAM, no page; fail-open on an unreadable latch); honest limits: up to one hour between the latch write and the disable (a crossing reported in the hour before 08:30 IST can still start the box), and a crossing of the code line below the native $90 limit writes no latch and is still caught only once the box runs; (11) `.github/workflows/grow-ebs-volume.yml` defaults `target_size_gb` to 150 and refuses above 150 (Quote 51), IOPS and throughput unchanged (`aws_deploy_safety_guard.rs::grow_ebs_workflow_defaults_to_150_and_refuses_a_bigger_disk`); `variables.tf` validation ceiling (600) not changed here.
  - 2026-11-13 (audit B2 review round 1, 9 findings, 7 distinct (two pairs were the same defect), all judged real, built, still unticked): (a) a live gate refusing after `circuit_breaker.check()` left the single HalfOpen probe taken with no success or failure recorded, so every later order on every path read CircuitBreakerOpen until the 16:00 reset (dormant: `dry_run` is hardcoded): `OrderCircuitBreaker::release_probe` (O(1), only while HalfOpen) is called on every refusal of `check_live_order_gates` (place, modify, the exit arms) and on both sandbox refusals (test `test_regression_live_gate_refusal_gives_back_the_half_open_probe`, failed with the release a no-op; source pin on both sandbox branches); (b) `modify_super_order_leg`'s live arm now calls `check_live_exit_gates(OrderEndpoint::Modify, ..)` (sandbox, halt, readiness) before its token fetch; the gate takes an endpoint (test `test_regression_super_leg_modify_takes_the_live_gates`, failed without the call; the source pin covers the fourth arm); cancels still exempt, `dry_run` untouched; (c) `OrderBudget::reset_daily` clears the DAY tier only: clearing the minute and hour tiers at 16:00 let a burst across the reset send twice the broker's 250/min or 1,000/hr in one window (tests `test_regression_reset_daily_keeps_a_full_minute_tier`, `the_daily_reset_clears_only_the_day_tier`, both failed with all tiers cleared); (d) the kill-switch page's step 3 now names `aws ssm delete-parameter` for the latch AND `aws events enable-rule --name tv-<env>-daily-start` (the hold keeps that rule off, and a deleted latch is never released), text only (test `test_regression_recovery_steps_name_the_latch_and_the_start_rule`); (e) the hold trusts the latch only when this guard's own month-to-date read (`mtd_usd`, the free Budgets API it already uses) is at or above this month's effective line; unknown or lower leaves the rule alone (test `test_regression_hold_needs_this_months_spend_over_the_line`; wiring guard pins latch, spend read, compare, disable in that order); (f) the hard-stop guard cron moves 0 -> 50 (`budget-guards.tf`), so its 02:50 UTC run holds the rule before the 03:00 UTC start (two rules in the same minute have no order); residual window: a latch written 02:50 to 03:00 UTC can still let that start through, then the 03:50 UTC run breach-stops it at 09:20 IST if spend is over; side effects: out-of-window runs now land at XX:20 IST (a box running at 08:20 IST without keep-alive is stopped, per the window policy; the after-close catch moves 17:30 -> 17:20); takes effect only at the next Terraform apply (pin `hard_stop_guard_runs_before_the_daily_start_in_the_same_hour`); (g) `scripts/aws-upgrade-instance.sh --ebs-size` (was 10 to 200) and the `variables.tf` `ebs_gp3_size_gb` validation (was 10 to 600) both stop at 150 like the workflow, and its stale description is corrected (the grow-workflow test now also reads the script and the validation; same line count, shell budget green). Not run: the aws-lambdas crate build and tests (3.3 GB free, below the 6 GB floor; CI covers it), so (d) and (e) are Assumed until CI runs them.
  - 2026-11-13 (audit B2 review round 2, 7 findings, 5 distinct (two pairs were the same defect), all judged real, built, still unticked): (a, f) the HalfOpen probe is also given back on every other exit after `circuit_breaker.check()` that records no outcome: a failed token fetch (`probe_back_on_token_err`, wrapped around the fetch at place, modify, cancel and the five exit arms; `reconcile` and `verify_order_execution` take no probe), a throttled exit-arm answer (`record_exit_api_failure`), and a broker class the breaker does not count on place, modify and cancel unless the policy retries (`apply_engine_error_policy`, now a wrapper over `decide_engine_action`); tests `test_regression_failed_token_fetch_gives_back_the_half_open_probe`, `test_regression_rate_limited_exit_probe_gives_back_the_half_open_probe`, `test_regression_rate_limited_place_probe_gives_back_the_half_open_probe`, `test_token_fetches_after_the_breaker_check_go_through_the_probe_release`, each failed with its fix removed; (b) `modify_order` now runs the sandbox sentinel (`refuse_inside_sandbox`, shared with the exit gate) before halt and readiness; only a gate was added, `dry_run` untouched; (c) the hard-stop guard's minute-50 run at 08:20 IST no longer stops a box inside the curfew's 08:00-08:30 operating slot (budget breach still stops), tests `test_pre_open_slot_leaves_an_early_started_box_alone`, `test_pre_open_slot_still_takes_a_budget_breach_stop`, `test_before_the_curfew_open_still_stops`, and the stale `cron(0 ...)` row in the full daily-universe file now reads minute 50; (d) `grow-ebs-volume.yml`, `aws-upgrade-instance.sh` and the Terraform validations hold IOPS at 3000 and throughput at 125 (Quotes 30, 32/33), pinned by `grow_ebs_workflow_defaults_to_150_and_refuses_a_bigger_disk` (failed against the 16000 ceiling); (e) the order budget's day tier is the IST calendar date and nothing clears it at the 16:00 reset (`OrderBudget::reset_daily` removed), so a day's 7,000 can no longer be spent twice in one IST date; tests `the_day_tier_is_the_ist_calendar_date` and `test_regression_reset_daily_keeps_the_day_tier_of_the_ist_date` failed with the old rolling window (⚠ CORRECTED in round 5: this note first said all four tests did; `a_backward_clock_step_never_reopens_the_day` passes under the rolling window and pins only the `>` comparison, failing if the roll uses `!=`, and `ist_day_start_is_ist_midnight` is a pure helper test that never calls `would_admit`); (g) the latch test now runs with spend over the line so only the latch check keeps the rule on. Not run here: the aws-lambdas crate (disk under 6 GB; CI covers it).
  - 2026-11-13 (audit B2 review round 3, 4 findings, all judged real, built, still unticked): (1) `crates/core/tests/websocket_connect_config_guard.rs` now refuses ANY library dial (`connect_async*`, `client_async*`, a call, an import or a function value) outside `crates/core/src/websocket/ws_dial.rs`, explicit config or not, so a new socket module cannot dial with SO_KEEPALIVE off; the keepalive dial still needs an explicit config; bite: the old guard's own test accepted `connect_async_tls_with_config(request, Some(..), ..)`, the new `the_guard_flags_the_library_dial_outside_the_dial_module_even_with_a_config` refuses it. Honest limit: a source scan, so a dial built another way (a raw socket wrapped by `WebSocketStream::from_raw_socket`) is not seen. (2) `ws_dial::tcp_connect_with_keepalive` gives each resolved address `PER_ADDRESS_CONNECT_TIMEOUT` (5 s, compile-time checked to fit twice in `DIAL_TIMEOUT` 15 s) through the generic walk `connect_first_reachable`, so a first address that drops SYNs no longer uses up the whole dial (`test_a_silent_first_address_does_not_use_up_the_dial`, paused time; fails with the per-address limit removed). (3) every live local refusal after `order_budget.try_consume` (sandbox, halt, readiness, the per-second limiter, the circuit breaker; place, modify, cancel, verify and the exit arms) gives the order back (`OrderBudget::give_back`, `OrderManagementSystem::release_unsent_order`, `rate_and_circuit_or_give_back`), so refusals during a halt no longer spend the hour tier and lock out cancels after `clear_order_halt` (`test_regression_halt_refused_orders_spend_no_budget`, `..._readiness_refused_modify_spends_no_budget`, `..._circuit_refused_orders_spend_no_budget`, all three fail with the give-backs removed); dry-run ordering unchanged; `dry_run` stays hardcoded. (4) the budget is per IST date WITHIN ONE PROCESS: a restart starts a fresh count (doc in `rate_limiter.rs` and the CLAUDE.md `oms/` row corrected; stale `clear_order_halt` comment fixed). FOLLOW-UP, not built: keep the day count across restarts (for example rebuilt at boot from the day's `order_audit` rows); must land before live orders are switched on. Not reachable while `dry_run` is hardcoded.
  - 2026-11-13 (audit B2 review round 4, 2 findings (the same defect twice), judged real, built, still unticked): two local refusals after `order_budget.try_consume` kept one order of budget spent with nothing sent. (1) A failed token fetch: `probe_back_on_token_err` now takes `nothing_sent` and gives the budget back as well as the HalfOpen probe; the five exit arms pass `true`, the place, modify and cancel loops pass `!auth_retry_used` (after an auth rotate-retry the first request was sent and stays counted), and `verify_order_execution` uses `budget_back_on_token_err` (no probe). (2) The DATA-805 STOP-ALL latch: place, modify and cancel check it once before the first send (`refuse_unsent_inside_stop_all`), which gives back the probe and the budget and raises the stop-all alert once per episode as the policy arm does; a latch the call's own ladder engages later keeps the budget spent (counts more, never less). Tests `test_regression_failed_token_fetch_spends_no_budget`, `test_regression_stop_all_latch_refusals_spend_no_budget` and `test_token_fetch_failing_on_the_auth_retry_pass_keeps_the_budget` each failed with its fix reverted; the source pin `test_token_fetches_after_the_breaker_check_go_through_the_probe_release` counts the 3 + 5 + 1 wrapped fetches and the 3 latch checks. The `clear_order_halt` comment and the CLAUDE.md `oms/` row now name the two paths that still count. Only refusals and give-backs added; `dry_run` stays hardcoded, no setter, `[exit_orders]` unchanged; not reachable while `dry_run` is hardcoded. `cargo test -p tickvault-trading --lib oms::`: 900 passed; clippy `-D warnings` clean; fmt clean.
  - 2026-11-13 (audit B2 review round 5, 4 findings, 3 distinct (two were the same dial defect), all judged real, built, still unticked): (1) `ws_dial::connect_first_reachable` gives the per-address 5 s limit only to an address with another one still to try; the last or only address runs until the caller's `DIAL_TIMEOUT` (15 s), as the library dial did, so a single-address host whose first SYNs are lost still connects on the kernel's 7 s retransmit; tests `test_the_only_address_may_use_the_whole_dial` and `test_the_last_address_after_a_silent_one_is_not_cut_short` (both failed with `TimedOut` with the cap put back on every address), `test_the_address_walk_reports_timeouts_and_skips_refusals` rewritten (all addresses silent is bounded only by the outer dial timeout; silent then refused reports the refusal after 5 s); (2) the hard-stop guard's pre-open exemption (step 1c) now applies only to a box launched on this IST date (`launched_on_this_ist_date`; an unknown launch time is not exempt), so a box the drain hold kept up from yesterday whose 07:35 IST curfew stop failed is still stopped by the 08:20 IST run; test `test_regression_pre_open_slot_stops_a_box_held_up_from_yesterday` (written to fail with the old 1c, which took the `pre_open` arm for any running box; NOT compiled or run here, see below), plus `test_launched_on_this_ist_date_uses_the_ist_calendar`; NOT the review's suggested "at or after 07:30 IST" bound, which would stop the 07:10 IST manual start 1c exists for (`test_pre_open_slot_leaves_an_early_started_box_alone`); honest limit: a box launched after 00:00 IST today and held until 07:29 is still exempt; the stale `market_open_readiness.rs` comment about the guard's 03:00 UTC tick now reads minute 50; (3) the round 2 note's revert evidence is corrected in place (only two of the four tests fail under the rolling window), and `a_backward_step_after_ist_midnight_counts_on_the_newer_date` is added, which fails under both the rolling window and a `!=` roll (both mutations run here: the rolling window failed only the new test, confirming the finding; `!=` failed it and the older backward test). Not run here: the aws-lambdas crate (disk stayed at 2 to 2.5 GB free for 30 minutes, under the 6 GB floor; CI covers it), so the two hard-stop guard tests above are unverified locally.
  - 2026-11-13 (audit B2 final independent check, still unticked): fmt, clippy `-D warnings` on core, trading and storage (all targets), the trading lib (2073 passed), core lib (2948 passed), the exit-order lockout guard (14), both websocket guards (5 + 5), storage `aws_deploy_safety_guard` (17) and the common shell budget, rust-only, browser surface, codebase map and deploy safety guards all green, each binary checked to embed this worktree's path; one text fix: the `ebs_gp3_iops` and `ebs_gp3_throughput` descriptions in `variables.tf` still said "Range 3000-16000" and "Range 125-1000" after the validation was cut to 3000 and 125, now they say so. Honest limit found on the way: worktrees sharing one target folder can reuse each other's test binaries (dep-info paths are relative), so an earlier run here first executed another worktree's trading binary; the runs above were redone after touching each crate's sources. Not run: the aws-lambdas crate (2.2 GB free, under the 6 GB floor), so the hard-stop guard and kill-switch tests are verified only by CI.
- [x] B3 measurement and test honesty (prod audit findings 12, 13, 14; built on main 5db0eb2, unticked until it merges).
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Merged a50f123fb (#2246): hot_path_telemetry Stage::DrainFramePost used in crates/app/src/dhan_feed_stack.rs and crates/api/src/handlers/speed_health.rs; crates/common/src/bin/coverage_prod_report.rs wired in .github/workflows/ci.yml; crates/app/src/tick_conse
  - 2026-11-13: (12) the frame arm's synchronous work after the fold (socket stamping, tick and depth size-trigger and unbacked hand-offs including a spare-less batch's reserve and page touch, the 1,024-frame publish) was in no latency stage, because `drain_main_frame`, `drain_main_tick` and `receipt_to_fold` stop at the fold. New ninth stage `drain_frame_post` (`hot_path_telemetry::Stage::DrainFramePost`, never paged, 1 ms budget, one clock read and four relaxed atomics per frame, no allocation), recorded once per frame from the instant `drain_main_frame` ends, written to `hot_path_latency_minute` (nine rows a minute) and shown on the speed page; CLAUDE.md DT-small read-back corrected (A2 is read on `drain_frame_post`, not `drain_main_frame`), telemetry and minute rows, runbook `hot-path-capacity-proof.md`. Not covered: the 500 ms timer arm's hand-offs (still `ring_dwell`). Tests: `test_regression_b3_drain_records_the_post_frame_stage_after_the_hand_offs` (bite-checked: removing the record fails it), `test_regression_b3_drain_frame_post_is_a_recorded_never_paged_stage`, `test_regression_b3_every_minute_has_a_drain_frame_post_row`.
  - 2026-11-13: (13) `[crates]` floors raised to the minimum gate figure of four green main CI runs (43319207393, 43255665898, 43124168055, 43070508690), rounded down to one decimal, minus 0.3: app 72.6 -> 86.4, core 91.6 -> 94.5, storage 90.1 -> 93.7, trading 96.9 -> 97.1, aws-lambdas 81.1 -> 90.5, tickvault-logs-mcp 87.3 -> 92.0; api and common unchanged (the rule would lower them). The toml header now says the gate figure counts test code inside src as covered. Second check: a `[production]` table (production-only per-line floors from the same four runs, same rule) enforced by `coverage_prod_report` in the Coverage & Perf job (the step lost its continue-on-error); a missing crate, no production lines, an unparseable floor or an unreadable thresholds file fail. Known limit: a nested `#[cfg(test)]` module and a top-level `#[cfg(test)]` fn, impl or use still count as production. Tests: `test_production_floors_parse_and_gate_exactly`, `test_outcome_exits_one_below_a_production_floor_and_on_an_unreadable_thresholds_file`, `coverage_lockdown_production_floors_present_and_at_or_above_pins`.
  - 2026-11-13: (14) `tick_conservation::spawn_tick_conservation_with_clock` takes the clock as an input (production `spawn_tick_conservation` passes the wall clock); `cov_xvs_tick_conservation_spawn` now runs five fixed-clock scenarios every run (in session, after the 15:45 check, a weekend, across IST midnight, the 5 s / 6 s restart edge), with its hand-written edges pinned to the exported constants. Bite-checked: reading the wall clock for the downtime decision fails it. Not done: the same wall-clock pattern in `cov_xvs_crossverify_spawn`, `cov_xvs_expiry_spawn` and `cov_xvs_holiday_gate`.
  - 2026-11-13 (B3 review fixes): (a) CLAUDE.md `hot_path_telemetry` row: the cost note read `(Assumed under -e.05 a month)` (a dollar amount eaten by a double-quoted shell string); now `$0.05`. Guard `claude_md_carries_no_shell_mangled_dollar_amount` (bite-checked: the mangle fails it). (b) HOT-PATH-STALL-01 runbook names `drain_main_tick` and `drain_frame_post` as never-paged stages, adds a triage line for a `frame_drain` stall with a small `drain_main_frame` and a large `drain_frame_post` (a tick or depth hand-off held the drain), and documents the log-only `stage_p99_over_budget` warn. Guard `crates/storage/tests/hot_path_stall_runbook_stage_guard.rs`: every `Stage::as_str()` value must appear in the runbook (bite-checked against the HEAD runbook). (c) `[production]` floors could be lowered by a duplicate key: `coverage_prod_report::parse_production_floors` kept the LAST line, the lockdown test read the FIRST. The parser now refuses a duplicate crate (quotes trimmed, across repeated `[production]` headers) and exits 1; the lockdown checks every line, refuses duplicates and unpinned crates. Tests `test_regression_a_duplicate_production_floor_fails_the_run`, `production_floor_checker_refuses_duplicates_unpinned_and_lowered_floors`. (d) `expiry_scope_check::spawn_expiry_scope_check_with_clock` takes the clock (production passes the wall clock, pinned by `test_spawn_expiry_scope_check_with_clock_gets_the_wall_clock_in_production`); `cov_xvs_expiry_spawn` now runs a fixed Wednesday 10:00 IST (one row, that day's candle read) and a fixed Saturday 10:00 IST (nothing) on every run, so the expiry run path no longer depends on the IST weekday CI runs on (bite-checked: reading the wall clock for today fails it). `cov_xvs_crossverify_spawn` and `cov_xvs_holiday_gate` already reach the same lines at any time of day (their headers); not converted. The thresholds header now states what the four calibration runs did not sample (all weekday, outside market hours; no weekend, no in-session run, and not the 5db0eb2 tree). Floors unchanged. (Corrected later the same day, see the B3 review round 2 note below: the 5db0eb2 tree WAS measured, by PR #2242's final CI run, and it leaves every floor unchanged; app slack there is 0.69 gate, 2.43 production.) (e) Ratchet `production_coverage_gate_step_is_wired_and_cannot_fail_open` (in `coverage_claim_honesty_guard.rs`): the ci.yml production step must exist, carry no `continue-on-error` (step or job), pass `quality/crate-coverage-thresholds.toml` as its second argument, and `all-green` must need `coverage-and-perf` (bite-checked: putting `continue-on-error` back fails it). Also `test_spawn_tick_conservation_with_clock_gets_the_wall_clock_in_production`. Note for whoever runs B3's tests locally: the shared `CARGO_TARGET_DIR` keys path crates by relative path, so a library another worktree built last can be linked as-is; touch the edited source before a run (seen here: the storage lib without `DrainFramePost` was linked until touched).
  - 2026-11-13 (B3 review round 2, 4 findings, all judged real): (a) the HOT-PATH-STALL-01 runbook's triage step 4 told the operator to read a large `drain_frame_post` for a hand-off stall, but a stage records only when its step ends (`record_stage(Stage::DrainFramePost, ..)` is the frame arm's last statement), so a hand-off still blocked when `frame_drain` pages shows both frame stages small. The stage paragraph and step 4 now say so and point at the park gauges, the inline-fallback counters and disk health, and say the 75 s maximum shows the stall only after the hand-off returns. Guard `post_fold_honesty_check_bites_when_the_sentence_is_removed` + the extended `hot_path_stall_runbook_triages_a_stall_after_the_fold` (bite-checked: removing the wedged-volume sentence fails both). (b) `production_gate_wiring_problems` now refuses a step `if:` other than `always()` and a run line that does not end with the thresholds argument or has `||`, `;`, `&` or `|` after the report call (bite cases `|| true`, `; true`, `| cat`, `& wait`, `if: github.event_name == 'push'`, `if: false`; bite-checked by planting `|| true` in ci.yml). (c) `coverage_lockdown_production_pins_are_sane` (`production_pin_problems`): exactly one production pin per pinned crate, each in (0, 100] and at or above the default floor (63.0), so dropping a crate from both the toml and the pins, or a 7.14-for-71.4 typo in both, fails (`production_pin_sanity_bites_on_a_dropped_or_mistyped_pin`). (d) the expiry-scope task's readiness wait read the wall clock (`ProductionReadiness::now_unix_secs`), not the injected one. The clock is now threaded: `dhan_live_crossverify_boot::live_side_readiness_with_clock` (the plain form passes `wall_clock_unix_secs`, as does the cross-check's own attempt), and `run_one_check` hands it its own clock. Tests `production_readiness_reads_the_clock_it_was_given`, `live_side_readiness_with_clock_is_not_ready_without_a_drained_seal_writer`, and the source scan in `test_spawn_expiry_scope_check_with_clock_gets_the_wall_clock_in_production` (bite-checked: calling the wall-clock wait from `run_one_check` fails it). Limit: in `cov_xvs_expiry_spawn` the fixed 15:50 clock is past the live-final instant, so the wait's early-sleep branch is still driven only by the cross-verify tests. No floor changed.
  - 2026-11-13 (B3 review round 2, three MEDIUM findings): (a) CLAUDE.md's coverage table carries a production-only column that no guard read (`floor_claims_on_line` parses only the first number after a crate name). `coverage_claim_honesty_guard` now parses the toml's `[production]` table (`production_floors_from`) and compares the third cell of every CLAUDE.md pipe row whose first cell is a `[production]` crate (`production_column_claim`): tests `production_column_parser_self_test` (fixture bite: a stale `core 80.0` is reported) and `every_documented_production_floor_matches_the_production_table` (8 rows compared, measured). Bite-checked on the real file: CLAUDE.md `app` production 71.4 -> 73.5 fails it ("claims a production-only floor of `app 73.5` but [production] says 71.4"); dropping the column fails the count (7 of 8). The toml header's per-run figures are dated measurements, not floor claims, and stay unguarded. (b) `cov_xvs_expiry_spawn` now asserts the weekday row's `reason=seals_pending` (a readiness reason, so the artifact and the candle read both succeeded; the artifact exists only for the injected day and the next) and `rows_read` not -1, and both it and `cov_xvs_tick_conservation_spawn` assert the row's designated timestamp (`checked_at`) lies between the injected check time (15:50 / 15:45 IST on the injected day) and what the injected clock read when the row was seen. Not an exact instant: the paused-clock driver advances in steps of up to 1,800 s, so a sleeping task wakes up to one step late (measured: expiry checked_at 15:50 + 3,155 s). Bite-checked, each separately, then restored: the artifact read by `chrono::Utc::now()`'s date fails on `reason=artifact_missing`; expiry and tick-conservation `checked_at` from the wall clock both fail the window. The module wall-clock fns are renamed `wall_now_utc_nanos` in `expiry_scope_check.rs` and `tick_conservation.rs`, so a refactor that drops the `now_utc_nanos` clock parameter fails to compile instead of binding to the wall clock; both production-spawn source scans assert no `fn now_utc_nanos(` exists. (c) The 5db0eb2 tree WAS measured: PR #2242's final CI run 43353487212 (Coverage & Perf job 131651116936, head 1ac30cfb, merge ref onto c77d80d; `git rev-parse 1ac30cfb^{tree} 5db0eb2^{tree}` both a33b0486). Gate / production: api 98.76 / 97.02, app 87.09 / 73.83 (gate step printed 87.10), aws-lambdas 90.90 / 78.20, common 99.43 / 99.59, core 94.83 / 88.72, storage 94.07 / 88.19, tickvault-logs-mcp 92.31 / 88.42, trading 97.48 / 95.55. Every value is at or above the four-run minimum, so no floor changes. app slack on that tree: 0.69 gate, 2.43 production (the earlier "0.35 / 0.37" was the oldest run's minimum, not this tree). The toml header and the round-1 Risk sentence above are corrected. Tests run: `cov_xvs_expiry_spawn` 1 passed, `cov_xvs_tick_conservation_spawn` 1 passed, `coverage_claim_honesty_guard` 13 passed, app lib filter `expiry_scope_check tick_conservation` 116 passed; clippy (`-D warnings -W clippy::perf`) clean on app lib + tests and the guard; fmt clean. No floor, page, alarm, filter, EMF name or dependency changed.
  - 2026-11-13 (B3 review round 3, 4 MEDIUM findings, all judged real): (a) the speed page's `drain_frame_post` strict tile said "not in any other stage", and the capacity-proof runbook, the stage doc and the CLAUDE.md `hot_path_telemetry` row said the post work was in no stage before 2026-11-13 and that `drain_main_frame + drain_frame_post` is the frame's whole time on the drain. The time a post step holds the drain is also inside the `ring_dwell` and `receipt_to_fold` of every frame queued behind it, and the ring-dwell bookkeeping before the frame timer starts is untimed. The tile now says "not in this frame's other stages; later frames' ring_dwell and receipt_to_fold include the wait it causes; do not add them", the operational note names ring dwell and drain_frame_post, and the runbooks and row say "no stage timed it directly; it showed only as later frames' `ring_dwell`" and qualify the sum as from the frame timer's start. Tests `test_regression_b3_drain_frame_post_text_warns_of_the_ring_dwell_overlap` (api, bite-checked against the old tile text) and a fourth `POST_FOLD_HONESTY_PHRASES` entry in `hot_path_stall_runbook_stage_guard` (with a bite case). (b) a depth or order-update frame's own handling (`drain_depth_frame`, O(levels), up to 200 levels, staged growth, ghost resend) was timed by no stage: the post stage started after it with a fresh clock read. Its post sample now starts at the frame timer's start (`post_start.unwrap_or(frame_work_start)`), so that handling is inside `drain_frame_post` and the depth arm costs one clock read fewer; depth and main-feed samples share the stage, said in the stage doc, the stall runbook (step 4 too), the capacity runbook and the CLAUDE.md row. No new stage, metric, page, alarm, filter or EMF name. Test `test_regression_b3_depth_frame_handling_is_inside_the_post_stage` (source scan, bite-checked by planting the old fresh-clock start). (c) the tick-conservation midnight-rollover sleep's clock read was checked only through which day's row the spawn harness sees, which catches a wall read there only when CI runs between about 00:00 and 08:15 IST. Source scan `test_run_daily_checks_loop_reads_only_the_injected_clock` pins the loop body line by line and refuses `Utc::now`, `wall_now_utc_nanos`, `SystemTime` and `Local::now` in `run_daily_checks`, `write_process_down_row` and `run_one_check` (bite-checked by planting `chrono::Utc::now()` in the midnight read); the module doc and the spawn harness doc now state that limit. (d) nothing at run time proved `live_side_readiness_with_clock` hands the readiness wait the clock it was given. New paused-clock test `live_side_readiness_with_clock_sleeps_on_the_clock_it_was_given`: the clock reads 600 s before the day's live-final instant and counts its reads; the count must be at least 1 and the call must return no earlier than its 300 s deadline (bite-checked by building `ProductionReadiness` with the wall clock inside the function). Evidence: api lib `speed_health` 45 passed; storage `hot_path_stall_runbook_stage_guard` 4 passed, lib `hot_path_telemetry` 46 passed; app lib filter `test_regression_b3 tick_conservation live_side_readiness production_readiness test_spawn_expiry_scope` 28 passed; the three app bites failed as planted (3 failed) and pass restored. No floor, page, alarm, filter, EMF name or dependency changed.
  - 2026-11-13 (B3 review round 4, 4 MEDIUM findings, all judged real, Verified in source): (a) the capacity runbook, the CLAUDE.md `hot_path_telemetry` row and the DT-small row's B3 correction named only the 500 ms timer arm as drain work in no stage; the 30 s silence arm (`scan_silence_named`, O(tracked), `check_depth200_cross_feed`, gap gauges), the idle arm (`step_idle_work`), the catch-up timer, seed and shutdown arms and the frame's drop after its record are untimed too. All three (and the stall runbook's triage step 2) now list them; `hot_path_stall_runbook_stage_guard::every_untimed_drain_arm_is_named_where_the_post_stage_is_explained` pins the list in the runbook and CLAUDE.md and refuses the old timer-only sentences (bite-checked: cutting the silence arm fails it). (b) the stall runbook said a blocked hand-off's gauge "still shows the last step that finished"; `publish_once` swaps the per-second maximum to 0 and sets it unconditionally, so it reads 0 (the 75 s gauge keeps the finished step for 75 s, then 0). Text corrected, two phrases added to `POST_FOLD_HONESTY_PHRASES`, the false phrase refused, and `hot_path_telemetry::tests::test_publish_once_reads_0_for_a_second_with_no_sample` pins the code side (bite-checked: a `max > 0` guard on the set fails it). (c) `test_regression_b3_drain_records_the_post_frame_stage_after_the_hand_offs` sent only main-feed frames; it now also sends a depth-20, a depth-200 and an order-update frame (delta at least 6) and checks the record's brace depth is 0 relative to its start line (`post_record_brace_depth`, with `test_post_record_brace_depth_bites_on_a_main_feed_only_record`). Bite-checked with the planted MainFeed-only `if`: both fail. Not done: an exact-equality run in its own test binary, because `run_frame_drain` is private to the app crate and cannot be called from `crates/app/tests`; the brace-depth check is the exact half. (d) `tick_conservation` and `expiry_scope_check` gated on `is_trading_day`, false for a Muhurat session on a weekend or holiday (Quote 49 says it is a session day): both now gate on `TradingCalendar::is_session_day`, and the downtime row reads the Muhurat date's published window (`tick_conservation::session_window_nanos`, O(1); `process_down_gap_row` takes the window). Fixed-clock harness scenarios added on a new `session_calendar` (Muhurat Sunday 2026-11-08 14:05 to 15:40, weekday holiday 2026-11-09): tick conservation writes a 3,300 s downtime row and a Sunday daily row, writes nothing on the holiday; expiry writes a Sunday row, nothing on the holiday; the expiry loop simulation's calendar gained the Muhurat Sunday. Bite-checked: reverting either gate, or the window, fails the harness. Honest limit (documented in the module): a Muhurat date's checks still run at 15:45 / 15:50 IST, which fits the 2026 session (ends 15:40); a later-ending session would be checked before its end. No new page, alarm, metric filter, EMF name or dependency; no hot-path code changed (the drain edits are test-only). Evidence: storage lib 2897 passed, app lib 3488 passed, both spawn harnesses passed, stall runbook guard 6 passed, codebase-map guard 6 passed, clippy (`-D warnings -W clippy::perf`, all targets, storage and app) clean, `cargo fmt --check` clean.
- [x] C-1 Order host TLS pre-warm, connect-only, default OFF (branch `claude/c-speed-dhan`, unticked until merged).
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Merged e9b812d7f (#2247): crates/app/src/order_prewarm.rs order_runtime_http_client; config/base.toml prewarm_order_connection (default false); order_prewarm_tests.rs.
  - Files: crates/app/src/order_prewarm.rs, crates/app/src/order_prewarm_tests.rs, crates/app/src/oms_wiring.rs, crates/app/src/order_runtime.rs, crates/app/src/network_rtt.rs, crates/common/src/config.rs, config/base.toml, crates/app/tests/order_prewarm_switch_guard.rs
  - Tests: test_prewarm_once_full_handshake_sends_no_application_data, test_prewarm_once_drive_tls_handshake_sends_only_tls_records, test_order_runtime_prewarm_defaults_off, test_order_runtime_http_client_choose_order_client_calls_only_the_chosen_builder, test_switch_off_builds_the_plain_client_and_spawns_no_prewarm, test_order_runtime_builds_its_client_through_the_switch, test_secs_until_order_prewarm_before_inside_after_and_holiday
  - 2026-11-13 (owner card 3, verbatim): Q: "Orders are paper-only today. For when real orders start: open the connection to Dhan's order server at 9:14 AM, before the first order, so it doesn't pay a 13–22 ms handshake? Connect-only, no request sent." A: "Yes, connect-only (Recommended)" — "Saves 13–22 ms on the first order of the day. Sends no order and no request; the order safety locks stay." Built under no-rest rule §12.16: `[order_runtime] prewarm_order_connection` (default false; tracked config false). With it on, one task per process opens DNS + TCP + a TLS handshake to the REST API host at 09:14 IST on trading days (or at once after a later boot before 15:30), keeps the session ticket in a store shared with the order HTTP client (`oms_wiring::build_oms_http_client_with_tls`), sends `close_notify` and closes; no HTTP byte and no application data. The order runtime builds its client only through `order_prewarm::order_runtime_http_client(prewarm, ..)` (PR C review: the switch was an untested inline `if`; now a behaviour test in its own binary and a wiring pin). Honest limit: reqwest cannot pool a connection without a request, so the first order still opens TCP and does a resumed handshake; the saving is low single-digit ms (Assumed, not measured). `dry_run` hardcode and the exit-order lockout unchanged. No new page, alarm, metric filter or EMF name.
- [x] C-2 NIC receive coalescing off for one measured day (branch `claude/c-speed-dhan`, unticked until merged).
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Merged e9b812d7f (#2247): crates/core/src/network/nic_coalesce.rs, crates/app/src/host_tuning/nic_rx.rs, deploy/systemd/tickvault-host-tuning.service TV_NIC_RX_COALESCE=off / UNTIL=2026-11-16 (trial date now past; code restores after it).
  - Files: crates/core/src/network/nic_coalesce.rs, crates/core/src/network/mod.rs, crates/app/src/host_tuning/nic_rx.rs, crates/app/src/host_tuning.rs, deploy/systemd/tickvault-host-tuning.service, crates/core/tests/unsafe_code_lint_guard.rs, crates/app/tests/host_tuning_boot_wiring_guard.rs, docs/runbooks/hot-path-capacity-proof.md
  - Tests: test_struct_round_trips_with_rx_usecs_and_adaptive_rx_offsets, test_request_and_command_numbers, test_with_rx_set_changes_only_the_two_rx_fields, test_plan_rx_coalesce_matrix, test_trial_active_is_bounded_by_its_date, test_verify_rx, test_before_file_text_and_parse_before_file_round_trip, test_nic_rx_coalesce_step_trial_saves_first_sets_and_verifies, test_rerun_during_the_trial_keeps_the_first_before_values, test_stop_start_during_the_trial_reapplies_it_so_it_is_not_an_undo, test_trial_over_restores_saved_values_and_removes_the_file, test_nic_rx_coalesce_run_never_starts_the_trial_inside_market_hours, test_nic_rx_coalesce_run_still_restores_inside_market_hours, nic_rx_coalesce_trial_is_wired_and_bounded, nic_rx_coalesce_unit_edit_undo_reloads_systemd_before_the_restart, nic_rx_coalesce_undo_text_names_the_env_file_as_the_one_that_survives_a_deploy, nic_undo_order_check_ignores_an_env_file_named_before_the_nic_block
  - 2026-11-13 (owner card 2, verbatim): Q: "The server's network card can hold incoming packets for a few microseconds (about 20) before handing them over. Turn that batching off and measure one trading day?" A: "Yes, measure 1 day (Recommended)" — "About 0–20 µs per packet faster, slightly more CPU. Applied outside market hours; easy to undo." Built: `crates/core/src/network/nic_coalesce.rs` (the 92-byte ethtool struct, the bounded-date decision, and one `SIOCETHTOOL` ioctl in a fourth listed `unsafe` opt-out, `mod ioctl_call`), `crates/app/src/host_tuning/nic_rx.rs` (save the before values once to `/opt/tickvault/nic-coalesce.before`, set `rx-usecs 0` / `adaptive-rx off`, read back, one log line; after the date, restore, read back, delete the file; a missing interface or ioctl is a "skipped" line), called from `host-tuning apply`; switch `TV_NIC_RX_COALESCE=off` and end date `TV_NIC_RX_COALESCE_UNTIL=2026-11-16` in `deploy/systemd/tickvault-host-tuning.service` (undo: `keep`). How to read the day: `docs/runbooks/hot-path-capacity-proof.md` "NIC coalescing trial". Honest limits: no stage clock can show the gain (they start after the kernel hands the packet over), only side effects (CPU, reader run delay, stage tails); ENA's acceptance of `rx-usecs 0` is Assumed until the boot line on the box shows "verified"; the date assumes the deploy lands before Mon 16 Nov. No new page, alarm, metric filter or EMF name.
- [x] C-3 Live paper fill chain: instant wake instead of the idle nap (branch `claude/c-speed-dhan`, unticked until merged).
  - Closed 2026-11-22 (plan-box audit, confirmed by a second checker): done on main. Merged e9b812d7f (#2247): crates/app/src/dhan_feed_stack/live_fill_tap.rs ChainWake + flush_live_fill_wake, crates/app/src/live_fill/mod.rs ParkWait, crates/app/src/live_fill/wake_tests.rs.
  - Files: crates/app/src/dhan_feed_stack/live_fill_tap.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/wake_tests.rs, crates/app/src/dhan_feed_stack.rs, crates/app/benches/live_fill.rs, crates/app/tests/dhat_live_fill.rs, crates/app/tests/live_fill_wake_wiring_guard.rs
  - Tests: test_old_and_new_idle_wait_give_identical_chain_outputs, test_regression_a_descheduled_producer_still_meets_the_park, test_park_wait_idle_never_waits_on_queued_work_and_is_bounded, test_tap_offer_wakes_a_parked_chain_thread_at_once_with_wake_from_link, test_wake_unparks_once_per_idle_to_busy_edge_with_wake_none_while_awake, test_park_unless_skips_the_park_when_work_is_queued_register_current_thread_and_new, test_steady_state_costs_one_unpark_per_frame_is_parked, test_flush_wake_costs_at_most_one_unpark_per_frame_while_the_consumer_reparks, main_feed_arm_flushes_the_chain_wake_once_per_frame, frame_flush_check_refuses_a_missing_timed_or_late_flush
  - Reproduce the wake-placement guard with `cargo test -p tickvault-app --test live_fill_wake_wiring_guard frame_flush_check_refuses_a_missing_timed_or_late_flush -- --exact`.  - 2026-11-13 (owner card 1, verbatim): Q: "The paper-trading decision thread naps 1 ms (5 ms after a quiet spell) whenever no tick is waiting, so a tick arriving during a nap waits up to 1–5 ms. Replace the nap with an instant wake-up? Speed only, the strategy logic is untouched, but this code sits under the brutex strategy lock so it needs your OK." A: "Yes, instant wake (Recommended)" — "About 1 ms faster per tick on average. No logic change; old-vs-new identical-output test; no extra CPU core used." Built under daily-universe §28.6: `ChainWake` (the tap's half: one `SeqCst` load per offer while awake, one unpark per idle-to-busy edge); `ParkWait` replaces the nap in `run_chain_loop`, with the old nap kept as the park's bound. The old-vs-new test runs the real loop with the old nap (`SleepWait`, test only) and the new park over one scripted day and compares the paper commands and event rows byte for byte, with exactly one unpark per queued tick (PR C review: a wait the producer will queue into gets a long bound, so a producer descheduled past the 1 ms nap can no longer make the count, and the test, depend on the scheduler). `[live_fill] enabled` stays false; nothing an engine or the fill model decides changed. No new page, alarm, metric filter or EMF name.
  - 2026-11-13 (PR C review, 6 findings, all judged real, still unticked): (1) C-3: `offer` no longer wakes per queued tick; it sets one `bool` and the drain calls `LiveFillTap::flush_wake` once per frame right after `drain_main_feed_frame` (`LiveIngest::flush_live_fill_wake`), so a chain thread that catches up and parks mid-frame is not woken (and on 2 cores cannot preempt the drain) once per tick; tests `test_flush_wake_costs_at_most_one_unpark_per_frame_while_the_consumer_reparks` (failed with the per-tick wake: 72 unparks for 6 frames) and the wiring guard `main_feed_arm_flushes_the_chain_wake_once_per_frame` (+ bite test); (2) C-2 gained its `- Files:` and `- Tests:` lines; (3) C-2: the code now never STARTS the trial between 09:00 and 15:45 IST (`nic_rx_coalesce_run`; a restore, the undo, still runs), because an override deploy or a mid-session boot runs the unit; the unit text and §12.16's "deploys are blocked" wording corrected; tests `test_nic_rx_coalesce_run_never_starts_the_trial_inside_market_hours` (failed without the gate: the 11:00 run wrote the card), `test_nic_rx_coalesce_run_still_restores_inside_market_hours`; (4) the Dhan email stays NOT READY: its packet samples and JSON need the box's `ticks` rows, which no database reachable from this session could give (Blocker, not invented); (5) the email now states our zone ID slot and asks Dhan for zone IDs, not letters, and drops "multi-AZ setup" (the instance runs in one zone); (6) the env-file undo-order guard reads each file from its NIC undo block (`undo_order_holds`, bite test `nic_undo_order_check_ignores_an_env_file_named_before_the_nic_block`).
  - 2026-11-13 (PR C review, second pass, 3 findings, 2 fixed, 1 Blocker): (1) the old-vs-new wake test's exact unpark count assumed every queued tick met a real park; a consumer stalled between its parked-flag store and its ring check took the tick without parking, so the count fell short at random. The producer now queues only once the thread is inside `park_timeout` (test-only `ChainWake::parks_entered`), test `test_regression_a_consumer_stalled_before_its_ring_check_still_meets_the_park` (forced 2 ms check stall + 5 ms flush delay; failed with the old `is_parked` gate: unpark count short); production handshake unchanged. (2) `ingest.flush_live_fill_wake()` moved after the frame's stage timings (first statement after `record_receipt_to_fold_nanos`), so the futex wake is no longer timed in `drain_main_frame` / `drain_main_tick` / `receipt_to_fold`; guard `frame_flush_holds` rewritten (bite test `frame_flush_check_refuses_a_missing_timed_or_late_flush` refuses the old placement). (3) the Dhan email stays NOT READY (Blocker): QuestDB at 127.0.0.1:9000 unreachable from this session (verified 2026-11-13), so its zone ID, packet samples and JSON cannot be filled without inventing them.
  - Items C-1, C-2 and C-3 carry the 15-row + 7-row guarantee matrix by reference to `.claude/rules/project/per-wave-guarantee-matrix.md`.

## ITEM BRUTEX-EXPORT — Brutex daily export + read-only role (owner Quote 60, 2026-11-14)

> Folded in from its own `active-plan-brutex-export.md` (2026-11-14 second review) so the
> active-plan count stays at the V7 cap of 5 without archiving another workstream's plan.
> Its six design sections are the `###` headings below.


**Status:** IN_PROGRESS
**Date:** 2026-11-14
**Approved by:** Parthiban (owner), 2026-11-14: "yes build the daily export and read-only login dude"; cards "Everything daily, kept forever", "CSV.gz, same as now (Recommended)", "Role your Mac login switches into (Recommended)".
**Crates:** tickvault-storage (`crates/storage/src/partition_archive.rs`, new `crates/storage/src/partition_archive/daily_export.rs`), tickvault-app (new `crates/app/src/brutex_export_boot.rs`, `crates/app/src/daily_archive_boot.rs`, `crates/app/src/drain_hold.rs`, `crates/app/src/contract_name_repair_boot.rs`), tickvault-common (`crates/common/src/market_hours.rs`, `crates/common/src/config.rs`, new guard tests), terraform (`deploy/aws/terraform/brutex-readonly-role.tf`, `outputs.tf`).

> **Guarantee matrices:** every item below carries the 15-row + 7-row matrices
> by cross-reference to `.claude/rules/project/per-wave-guarantee-matrix.md`
> (the canonical copy), instantiated in Design / Test Plan / Observability.
> Honest claim wording (charter §F): the export is "complete inside the tested
> envelope": every listed object is verified (S3 length + SHA-256 + recount)
> before the manifest names it, and DONE is written last. It is NOT a claim
> that every row of the day is in it; the manifest says what was pending.

### Owner decisions (to record rule-file-first, item 1)

| Card | Choice |
|---|---|
| Daily export: what goes in | "Everything daily, kept forever" (every trading day by about 4:15 PM IST, list of files, row counts, checksums, a done file; never deleted) |
| Format | "CSV.gz, same as now (Recommended)" |
| Read-only login | "Role your Mac login switches into (Recommended)" (read-only, Brutex files only, no new password or key) |

### Design

#### Determinism verdict (evidence)

| Layer | Verdict | Evidence |
|---|---|---|
| gzip header | **Verified deterministic** | `GzEncoder::new(.., Compression::default())` uses `GzBuilder::new()`: mtime 0, OS byte 0xff, level 6 (flate2 1.1.11 `src/gz/mod.rs` `into_header`); measured header `1f 8b 08 00 00 00 00 00 00 ff` |
| deflate body vs input chunking | **Verified deterministic** (for the sample) | the app build uses the miniz_oxide backend (`cargo tree -e features -i flate2 -p tickvault-app`: no zlib feature); a scratch program fed a 36.8 MB CSV through the same encoder in 6 split patterns (whole, 1 byte, 7/8191/65536/3, 16 KiB, 100000/1/31, 1 MiB): all 6 outputs byte-identical (6,697,864 bytes) |
| CSV bytes from QuestDB `/exp` | **NOT deterministic today** | `build_export_sql` is `SELECT * FROM {t} WHERE ts >= .. AND ts < ..` with **no ORDER BY**, so rows come in physical order: ts ascending, ties in commit/merge order. `ticks` stamps exchange time in whole seconds, so ties are thousands per second. Day-D partitions are rewritten after 16:15 by the evening WAL replay (DEDUP upsert of identical rows), spill replay, the after-close depth pass and the contract name repair (`INSERT … SELECT`). Whether a dedup merge keeps the old tie order is Unknown (QuestDB source not checked), so an unchanged ROW SET can come back in a different ORDER and different bytes |
| value formatting | Assumed deterministic | QuestDB renders the same stored value the same way within one QuestDB version (9.3.5 pinned); an upgrade can change it (Limitation: new bytes, a sidecar, never a loss) |

**Consequence (design rule):** both export paths (the daily export AND the
archiver) add an explicit total `ORDER BY` on the table's DEDUP key columns,
taken from the DEDUP constants themselves so they cannot drift:

| Table | ORDER BY (= DEDUP key constant) |
|---|---|
| `ticks` | `DEDUP_KEY_TICKS` = ts, security_id, segment, capture_seq, feed |
| `tick_quotes` | `DEDUP_KEY_TICK_QUOTES` = ts, security_id, segment, capture_seq, feed |
| `feed_aux_packets` | `DEDUP_KEY_FEED_AUX_PACKETS` = ts, security_id, segment, kind, capture_seq, feed |
| `market_depth` | `DEDUP_KEY_MARKET_DEPTH` = ts, security_id, segment, depth_kind, side, level, capture_seq, feed |
| `market_depth_book` | `DEDUP_KEY_MARKET_DEPTH_BOOK` = ts, security_id, segment, depth_kind, side, capture_seq, feed |
| every emitted candle table | `DEDUP_KEY_CANDLES` = ts, security_id, segment, feed |

DEDUP UPSERT keys are unique per row, so the order is total. Every other
table the archiver sweeps keeps today's query (no Brutex reader, no need).
**Stated effect on already-archived objects:** only partitions that already
have a canonical object AND are re-exported (an earlier upload that was not
dropped) produce new ordered bytes and therefore one sidecar each, once. A
partition never uploaded is unaffected. Nothing is deleted or overwritten.

**Risk (unmeasured):** QuestDB must sort each partition before the first
byte. A `ticks` hour is ~10M rows (Assumed from 64,349,753 ticks/session);
time and memory of that sort on the r8g.large are Unknown. Mitigation: the
archiver falls back ONCE per partition to the unordered query when the
ordered export fails (counted, `tv_partition_archive_export_unordered_fallback_total`),
so an ORDER BY failure can never stop the disk from being freed (cost: a
sidecar for that partition, never a loss). The daily export does not fall
back (an unordered export would defeat reuse); it records the table as
failed and retries.

#### What the daily export writes

For trading/Muhurat day D, for each table in the export set (`ticks`,
`tick_quotes`, `feed_aux_packets`, `market_depth`, `market_depth_book`, and
`emitted_candle_table_names()`), for each QuestDB partition whose name starts
with D (hour tables `D T00..T23`, candle tables `D`):

1. export with the ordered SQL through the archiver's own `export_query_csv`
   (same gzip, same SHA-256, same quote-aware record count) into its OWN temp
   dir `data/tmp/brutex-export/` (never the archiver's dir, which
   `clean_temp_dir` empties), with an instrument tally hook (below);
2. place it with the archiver's own `place_archive` (HeadObject; same length
   AND same stored SHA-256 → reuse; absent → conditional PutObject
   `If-None-Match: "*"` + `checksum_sha256` at
   `questdb-partitions/<table>/<partition>.csv.gz`; different content → the
   content-addressed sidecar `<partition>.sha-<hex>.csv.gz`);
3. verify: recount (`count(), max(ts)`) equals the exported rows, S3 length
   equals the local gzip length (same `verify_archive` rules). A mismatch
   (a write landed during the export) retries the partition once, then marks
   the table failed for this attempt;
4. NO audit row, NO drop, NO delete. The export never calls
   `drop_partition`, `delete_s3_object`, `DeleteObject` or `DROP` (source
   scan guard).

A partition already archived AND dropped before the export (the hour path
can drop a depth hour after 4 h under disk pressure) is listed from its
`partition_archive_audit` `verified` row (key, rows, SHA-256), confirmed
with a HeadObject, placement `archived_before_export`, instrument counts
`unknown` for that partition.

Then, in this order, each a conditional PutObject that never overwrites:

5. `questdb-partitions/_daily/<D>/instrument-counts-<n>.csv.gz`: rows per
   `(table, security_id, segment, feed)`, counted from the very bytes
   uploaded (header-indexed, quote-aware field split on the raw stream; a
   `HashMap` on the composite key, cold path). Chosen over a separate
   `GROUP BY` query because it cannot disagree with the file. The sum per
   table must equal the table's exported rows or the attempt fails.
6. `questdb-partitions/_daily/<D>/manifest-<n>.json`: schema version, D,
   attempt n, export start/end IST, app git sha, `complete` + list of
   `incomplete_reasons`, cross-verify state of D at export time, per table
   the ORDER BY used, total rows, and per partition: key, placement
   (`uploaded` / `reused` / `sidecar` / `archived_before_export`), rows,
   csv bytes, gzip bytes, SHA-256 hex; plus the counts file's key, bytes and
   SHA-256.
7. re-HeadObject every listed key (length + SHA-256 still match; guards the
   one race where the archiver deletes its OWN just-uploaded object on its
   pre-drop mismatch arm);
8. LAST: `questdb-partitions/_daily/<D>/DONE` = `{manifest_key,
   manifest_sha256_hex, written_at_ist}`.

**Re-run rule (simplest correct):** DONE exists → nothing to do. No DONE →
list `_daily/<D>/manifest-*.json`, n = highest + 1 (1 if none), write
counts-n, manifest-n, then DONE pointing at manifest-n. Brutex reads DONE
first and only the manifest it names. Old attempts stay (never deleted). A
412 on DONE means another writer sealed the day first: read it, done.
Later corrections (a partition rewritten after DONE) appear as the
archiver's sidecar objects; item 8 adds an `_daily/<D>/amend-<table>-<partition>-<sha12>.json`
record so Brutex can find them without listing every key.

#### When day D is final enough

Pure scheduler (`brutex_export_boot`), polling every 60 s:

| Gate | Rule |
|---|---|
| Window | allowed only outside `[08:30, 15:45)` IST on a trading or Muhurat day; on a Muhurat date also only after its configured `session_end_ist` + 360 s. Pure `export_window_open(date, secs, is_session_day, muhurat_end)`, proptest: never true inside the forbidden window |
| Session day | `archive_session_day` rule: before 07:30 the clock belongs to the previous day |
| Live side final (today only) | `dhan_live_crossverify_boot::live_side_readiness` (catch-up sweep published, seal writer drained after it, `candles_1m` WAL applied) |
| Contract names (today only) | the after-close name repair of D finished (new `CONTRACT_REPAIR_DONE_DAY` atomic set by `contract_name_repair_boot` after a run with 0 failures or the last attempt) |
| Per table | WAL snapshot: read `sequencerTxn` S, wait for `writerTxn >= S` (`snapshot_gate::wait_for_snapshot`, ≤ 300 s); the table's spill folder not pending (`spill_dirs_have_pending_data`) |
| Hard gates (session day, never run anyway) | `seal_not_drained` (live side not final), `candles_not_final` (the catch-up sweep has not sealed past the day's last candle bucket end, 16:15 on a normal day, the hourly 15:15 bar), `contract_names_unrepaired` (only while the clock is still on the session date) |
| Soft gates (session day) | `wal_not_applied:<t>`, `spill_pending:<t>`, `deferred_depth_marks`: waited for until 18:00 IST (window + 2 h 15 min), then the export runs and names them in `incomplete_reasons` |
| Backoff | a failed attempt waits 15 min, then 30, then 60 before the next |
| Give up | 3 attempts per day; then one coded `error!`. From 20:45 IST (window + 5 h) the session day is handled like a catch-up day (no hold, no time give-up) |
| Catch-up | the session day FIRST, then every trading/Muhurat day of the last 7 calendar days without DONE, oldest first; a past day runs once its WAL is applied and no skipped-depth marks wait, or on its last chance (the oldest day of the window) whatever is pending |
| Window re-check | before every day, table and partition; a closed window stops the attempt (`Stopped`, not counted) |
| Done cache | a local `daily_task_marker` ("brutex_export") after DONE is confirmed, so a poll costs no S3 call once a day is sealed; S3 DONE stays the authority |

#### Where it lives

- `crates/storage/src/partition_archive/daily_export.rs` (new submodule):
  pure planners (table set, ORDER BY map, partition filter, manifest/DONE
  JSON, attempt number, instrument tally) + `run_daily_export(day)` on a
  dedicated `PartitionArchiver` built with its own temp dir. Keeps
  `partition_archive.rs` (9,201 lines, ceiling 10,000 without a pin row)
  growth to the ORDER BY change, the fallback, and `pub(crate)` on the
  reused functions.
- `crates/app/src/brutex_export_boot.rs` (new): the scheduler; spawned from
  inside `daily_archive_boot::spawn_supervised_daily_archive_loop` (same
  questdb + retention config, same `archive_enabled` gate), because
  `main.rs` is AT its size pin (7,158 = 6,958 + 200) and may not grow.
- Calendar: one new `market_hours::installed_calendar_says_trading_day`
  (common; escalates tests to the workspace).
- Config: `[partition_retention] brutex_export_enabled` (serde default false;
  `config/base.toml` true). The archiver's ORDER BY does NOT follow the
  switch since the 2026-11-14 review (see "Review fixes" below).

#### Drain hold

`DayWork` gains `brutex_export_pending` (one atomic load, published by the
scheduler: today is an export day, past 15:45, no DONE, not given up).
`is_done()` requires it false; `data_in_database()` does not (the evening WAL
restart is not blocked by it, same as the archive backlog). Each placed
object bumps a progress counter read by `ProgressTracker` as an anchor, so a
stuck export releases after the usual hour; 07:30 cap unchanged.
`evening_drain::evening_step` waits only while an export RUNS (`DayWork::brutex_export_running`; a planned restart mid-export would waste the attempt); a due export waits for the restart's replay instead (2026-11-14 second review).

#### Read-only role (terraform, applied by the owner's terraform-apply run)

`deploy/aws/terraform/brutex-readonly-role.tf`:
- `aws_iam_role.brutex_readonly`, name `tv-${var.environment}-brutex-readonly`,
  trust: `Principal.AWS = "arn:aws:iam::${data.aws_caller_identity.current.account_id}:root"`,
  `Action = "sts:AssumeRole"`, `max_session_duration = 43200`, standard tags.
- inline policy, nothing else: `s3:ListBucket` on `arn:aws:s3:::tv-${var.environment}-cold`
  with `StringLike s3:prefix = ["questdb-partitions/*", "instrument-snapshots/*", "raw-frames/*"]`;
  `s3:GetObject` + `s3:GetObjectAttributes` on those three prefixes `/*` only.
- `outputs.tf`: `brutex_readonly_role_arn`.
- The bucket uses default SSE-S3 (no KMS key in terraform), so no `kms:` grant
  is needed. No secret, user or access key is created.
- Brutex side (owner, one line in `~/.aws/config`):
  `[profile brutex]` / `role_arn = <output>` / `source_profile = <owner login>`.

### Edge Cases

| # | Case | Expected |
|---|---|---|
| 1 | Holiday / weekend | no export, no hold |
| 2 | Muhurat date | export after session end + 6 min, same steps |
| 3 | App boots after 16:30 (evening deploy) | catch-up exports D and up to 7 days back that lack DONE |
| 4 | Partition dropped by the hour path before export | listed from its verified audit row + HeadObject, `archived_before_export`, counts `unknown` |
| 5 | Table absent (`market_depth` never created, depth off) | table entry `absent`, rows 0, not a failure |
| 6 | Table with no partition for D | entry with rows 0, no partitions |
| 7 | Canonical key already holds identical bytes (archiver got there first) | `reused`, no upload |
| 8 | Canonical key holds different bytes | sidecar uploaded, manifest names the sidecar |
| 9 | Late row lands during the export | recount mismatch → one retry → table failed for this attempt, next attempt n+1 |
| 10 | Concurrent archiver upload of the same partition | conditional put 412 → HeadObject → reuse or sidecar |
| 11 | Archiver deletes its own upload on its mismatch arm after export listed it | step 7 re-head catches it, attempt fails, rerun |
| 12 | Crash between manifest-n and DONE | rerun writes manifest-(n+1) and DONE; manifest-n stays, unreferenced |
| 13 | Two runs race on DONE | one wins (412 for the other), loser reads it and stops |
| 14 | Temp volume below the archive floor (2 GiB) | partition skipped, reason `temp_space`, attempt fails |
| 15 | QuestDB down / S3 unreachable | attempt fails, retried after the 15/30/60-minute backoff; give up after 3 attempts per process |
| 16 | No cold bucket configured (dev, no env var) | export disabled, one `info!` |
| 17 | Clock just past midnight | session-day rule: before 07:30 = previous day |
| 18 | A table later gains a column (ALTER ADD) | new header → sidecar at archive time, manifest unchanged (Limitation) |
| 19 | A table whose DEDUP is not enabled on the box (LH-01 shape) | ORDER BY may tie on duplicate keys → bytes may differ → sidecar, never loss (Limitation) |
| 20 | Evening drain planned restart due | deferred only while an export RUNS; a due export waits for the restart's replay instead |
| 21 | CSV field with comma/quote/newline | quote-aware field split; counts sum must equal rows |

### Failure Modes

| Failure | Detect | Effect | Recover |
|---|---|---|---|
| ORDER BY sort too slow / too big in QuestDB | export error or timeout (600 s) | daily export attempt failed (backoff, retry); archiver falls back to unordered once | set `[partition_retention] brutex_export_enabled = false` (stops the export; the archiver still sorts only outside the trading-day window and only against an existing object); measure (follow-up) |
| S3 put refused / timeout | error from `put_if_absent_path` | no DONE | next poll, attempt n+1 |
| Manifest names a key that vanished | step-7 re-head | no DONE | rerun |
| Export never finishes | give-up after 3 attempts per process (no time give-up: past 20:45 the session day is handled as a catch-up day) | coded `error!` STORAGE-GAP-04 `source="brutex_daily_export"`, no DONE for D; Brutex sees no DONE | next day's catch-up retries D (7-day window) |
| Drain hold keeps box up forever | ProgressTracker anchor + give-up + 07:30 cap | at most until 20:45 for the session day's export (the stall rule does not release a due export) | none needed |
| Export competes with archive temp dir | separate temp dir | none | n/a |
| Role too wide | terraform guard test | build fails | n/a |
| Pager noise | none added | export failure is log-only (STORAGE-GAP-04 is in no CloudWatch filter, verified grep of `error-code-alarms.tf`; `partition_archive_failed` was removed by Quote 53) | owner may add a page later with a noise-lock row |

### Test Plan

Scoped: `cargo test -p tickvault-storage`, `-p tickvault-app`, workspace for
the common change. Every fix test fails without its fix (bite-checked).

- Pure: `test_export_order_by_equals_dedup_key_for_every_export_table`
  (pins each ORDER BY to its DEDUP constant), `test_build_export_sql_orders_by_dedup_key_when_enabled`,
  `test_build_export_sql_unchanged_for_tables_outside_the_export_set`.
- Determinism: `test_gzip_of_same_csv_is_byte_identical_across_chunk_splits`
  (the archiver's encoder path, split patterns, same SHA-256),
  `test_gzip_header_has_zero_mtime_and_unknown_os`.
- Window: `proptest_export_never_runs_inside_the_session_window_on_a_session_day`,
  `test_muhurat_export_waits_for_session_end`, `test_session_day_before_0730_is_previous_day`.
- Manifest: `test_manifest_json_golden`, `test_done_names_manifest_and_its_sha`,
  `test_next_attempt_number_from_listing`, `test_done_present_means_nothing_to_do`.
- Tally: `proptest_instrument_tally_sum_equals_record_count`
  (quoted fields with commas/newlines), `test_tally_keys_on_security_id_segment_feed`.
- Stub integration (existing `stub_integration_tests` pattern, stubbed
  QuestDB + S3): `test_daily_export_uploads_then_archiver_reuses_without_sidecar`,
  `test_daily_export_lists_dropped_partition_from_audit`,
  `test_daily_export_never_overwrites_an_existing_key`,
  `test_daily_export_writes_done_last`, `test_recount_mismatch_fails_the_attempt`,
  `test_archiver_falls_back_once_to_unordered_export`.
- Source scans: `test_daily_export_module_never_deletes_or_drops` (no
  `delete_s3_object`, `DeleteObject`, `drop_partition`, `DROP`).
- Drain hold: `test_brutex_export_pending_keeps_day_not_done`,
  `test_brutex_export_pending_does_not_block_data_in_database`,
  `test_evening_step_waits_only_while_an_export_runs`.
- Terraform guard `crates/common/tests/brutex_readonly_role_guard.rs`:
  `test_brutex_role_trusts_only_this_account_root`, `test_brutex_role_actions_are_exactly_list_get_getattributes`,
  `test_brutex_role_prefixes_are_exactly_three`, `test_brutex_role_has_no_put_delete_or_wildcard`,
  `test_brutex_role_max_session_is_12h`, `test_brutex_role_arn_is_an_output`.
- Measurement: NOT built (no QuestDB holding a production-size hour is
  reachable from this session). The first live run reports it through
  `tv_brutex_export_duration_secs` and the per-day `info!` line; see the
  follow-up under "Review fixes".
- Existing guards that must stay green: `source_size_ratchet_guard`,
  `rust_only_guard`, `shell_budget_guard`, `claude_md_codebase_map_guard`,
  `aws_infra_wiring`, `terraform_tag_value_guard`, `dedup_segment_meta_guard`,
  `pub-fn-test-guard.sh`, `pub-fn-wiring-guard.sh`.

### Rollback

- `[partition_retention] brutex_export_enabled = false` in config: no
  export, no hold, no amend records. The archiver keeps sorting only when an
  object already sits at the canonical key and only outside the trading-day
  window (so objects the export placed are still reused, never re-copied).
  Objects already written stay (never deleted; Quote 27).
- Role: remove `brutex-readonly-role.tf` and the output; the next terraform
  apply deletes the role (no data touched).
- Code revert is safe: nothing reads `_daily/` inside tickvault.

### Observability

- Local `/metrics` only (no EMF name, no filter, no alarm, so no noise-lock
  row): `tv_brutex_export_runs_total{outcome="done|failed|skipped_done|gave_up"}`,
  `tv_brutex_export_objects_total{placement}`, `tv_brutex_export_rows_total{table}`,
  `tv_brutex_export_duration_secs` (last run), `tv_brutex_export_last_done_day`
  (days since epoch), `tv_partition_archive_export_unordered_fallback_total`,
  all registered at 0 at boot.
- Logs: one `info!` per sealed day (D, attempt, tables, rows, bytes,
  seconds, complete, reasons); coded `error!` STORAGE-GAP-04
  `source="brutex_daily_export"` on give-up (log-only); runbook paragraph in
  `docs/error-runbooks/wave-2-error-codes.md`.
- Brutex-side proof: DONE + manifest in S3 (the record itself).
- Drain hold line `left_text` names `brutex_export_pending`.

### Plan Items

- [x] 1. Record Quote 60 rule-file-first (owner quote + three cards + design + REJECT rows: any delete/overwrite/expiration of export objects, export inside the session window, a role wider than the three prefixes or with Put/Delete, a duplicate-copy design)
  - Files: docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/aws-budget.md
  - Tests: daily_universe_scope_guard
- [x] 2. ORDER BY on the DEDUP key for the export table set (the archiver sorts only against an existing canonical object outside the session, independent of the switch since the 2026-11-14 review), plus the archiver's one-time unordered fallback under disk pressure
  - Files: crates/storage/src/partition_archive.rs, crates/common/src/config.rs, config/base.toml
  - Tests: test_export_order_by_equals_dedup_key_for_every_export_table, test_build_export_sql_orders_by_dedup_key_when_enabled, test_build_export_sql_unchanged_for_tables_outside_the_export_set, test_archiver_falls_back_once_to_unordered_export, test_gzip_of_same_csv_is_byte_identical_across_chunk_splits, test_gzip_header_has_zero_mtime_and_unknown_os
- [x] 3. Daily export module: plan, export, place, verify, instrument tally, counts file, manifest, re-head, DONE; never delete
  - Files: crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/partition_archive.rs
  - Tests: test_manifest_json_golden, test_done_names_manifest_and_its_sha, test_next_attempt_number_from_listing, test_done_present_means_nothing_to_do, proptest_instrument_tally_sum_equals_record_count, test_tally_keys_on_security_id_segment_feed, test_daily_export_uploads_then_archiver_reuses_without_sidecar, test_daily_export_lists_dropped_partition_from_audit, test_daily_export_never_overwrites_an_existing_key, test_daily_export_writes_done_last, test_recount_mismatch_fails_the_attempt, test_daily_export_module_never_deletes_or_drops
- [x] 4. Scheduler: window, session day, readiness gates, deadline, give-up, catch-up, done cache; spawned from the daily archive spawn; repair-done atomic; calendar accessor
  - Files: crates/app/src/brutex_export_boot.rs, crates/app/src/daily_archive_boot.rs, crates/app/src/contract_name_repair_boot.rs, crates/app/src/lib.rs, crates/common/src/market_hours.rs
  - Tests: proptest_export_never_runs_inside_the_session_window_on_a_session_day, test_muhurat_export_waits_for_session_end, test_session_day_before_0730_is_previous_day, test_session_day_step_hard_gates_never_run_anyway, test_failed_attempt_backs_off_before_the_next, test_past_day_waits_for_ready_until_its_last_chance, test_visit_order_is_session_day_first_then_oldest_first, test_candle_final_target_is_the_hourly_bar_end, test_repair_state_is_set_only_when_the_day_is_over, test_the_repair_loop_publishes_through_record_run, test_calendar_session_day_reports_trading_and_muhurat_end
- [x] 5. Drain hold + evening restart wiring
  - Files: crates/app/src/drain_hold.rs
  - Tests: test_brutex_export_pending_keeps_day_not_done, test_brutex_export_pending_does_not_block_data_in_database, test_evening_step_waits_only_while_an_export_runs, test_export_objects_count_as_drain_progress, test_measure_day_work_reads_the_export_pending_flag
- [x] 6. Read-only role terraform + guard
  - Files: deploy/aws/terraform/brutex-readonly-role.tf, deploy/aws/terraform/outputs.tf, crates/common/tests/brutex_readonly_role_guard.rs
  - Tests: test_brutex_role_trusts_only_this_account_root, test_brutex_role_actions_are_exactly_list_get_getattributes, test_brutex_role_prefixes_are_exactly_three, test_brutex_role_has_no_put_delete_or_wildcard, test_brutex_role_max_session_is_12h, test_brutex_role_arn_is_an_output
- [x] 7. Observability: metrics registered at 0, runbook paragraph, CLAUDE.md O(1) table rows for the new structures (the tally HashMap, the scheduler poll)
  - Files: crates/storage/src/partition_archive/daily_export.rs, docs/error-runbooks/wave-2-error-codes.md, CLAUDE.md
  - Tests: test_brutex_export_metrics_registered_at_zero
- [x] 8. Amend records for partitions the archiver re-uploads as sidecars after a day's DONE
  - Files: crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/daily_export.rs
  - Tests: test_archiver_copy_writes_one_amend_record_without_done, test_amend_failure_keeps_the_partition
- [x] 9. Keep the unmeasured sort off the live session: the export runs only outside the trading-day window and stops at 08:30; the archiver sorts only outside it and only against an existing canonical object (the measurement itself is a follow-up, see "Review fixes")
  - Files: crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/daily_export.rs
  - Tests: test_archiver_never_sorts_inside_the_trading_window, test_archiver_streams_unordered_when_no_object_exists, test_archiver_orders_only_against_an_existing_object_outside_the_session, test_stop_before_the_window_closes_writes_no_done
- [x] 10. Third hostile review fixes (2026-11-14): arrival-time hours still open left out and named; the session day waits for the close hour to end; a partition dropped without the lock mid-export recorded as dropped; the disk-pressure line in the export floor; a failed HEAD makes the archiver sort; amend records for sealed days with the switch off; a loop panic booked as a failed attempt with the running flag cleared; name-repair gates for catch-up days; per-object ordered flag and per-table columns; drain-hold wiring pinned
  - Files: crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/partition_archive.rs, crates/storage/src/contract_name_repair.rs, crates/app/src/brutex_export_boot.rs, crates/app/src/contract_name_repair_boot.rs, crates/app/tests/chaos_combined_evening_drain.rs
  - Tests: test_open_arrival_hours_are_left_out_of_the_session_day, test_arrival_open_from_and_left_out_as_open_cut_at_the_open_hour, test_arrival_close_secs_is_the_close_hour_end, test_partition_dropped_without_the_lock_mid_export_is_not_a_failure, test_pressure_free_floor_bytes_is_the_room_below_high_water, test_export_floor_bytes_includes_the_pressure_line, test_archiver_head_failure_still_orders_and_reuses, test_canonical_maybe_exists_reads_a_failed_head_as_maybe, test_switch_off_still_amends_a_sealed_day, test_book_panicked_run_counts_the_run_as_failed, test_blocks_even_forced_holds_a_repair_even_on_a_forced_past_day, test_covered_state_counts_a_later_run_that_reaches_the_day, test_repair_run_covers_day_only_while_a_run_reaches_the_day, test_compose_reasons_labels_hard_soft_and_note, test_manifest_json_golden, test_merge_lists_the_archived_bulk_beside_the_re_created_rows, the_supervisor_model_matches_drain_hold_rs, test_the_loop_marks_a_run_and_reads_every_gate

### Cost note (for aws-budget.md, all Assumed until a bill)

No duplicate copy: the archive later reuses the export's object. New cost is
(a) objects reach S3 earlier than the archive would put them (ticks ~15 days,
candles ~90 days earlier; roughly $1–2 a month of standing storage, Assumed
sizes), (b) a few hundred PUT/HEAD requests a day (cents a month), (c) sidecars
for partitions changed after the export (Unknown fraction), (d) **Brutex
downloads**: internet egress beyond the account's 100 GB a month free tier
(about $0.11/GB, Assumed) and Glacier Instant Retrieval reads of `raw-frames/`
older than 30 days (about $0.03/GB). (d) is the one that can move the bill;
December's $62 line (Quote 54) is unchanged.

### Scenarios

| # | Scenario | Expected |
|---|---|---|
| 1 | Normal trading day | DONE for D after the hourly 15:15 bar seals (~16:19) and the export runs: ~16:25 to 16:45 (Assumed, unmeasured), archive later reuses every object |
| 2 | Export slower than 16:30 | drain hold keeps the box up until DONE or 20:45 (07:30 cap and the one-hour stall rule unchanged) |
| 3 | Box off for 2 days | catch-up exports both days, partitions dropped meanwhile listed from audit |
| 4 | Partition changed at night | archive writes a sidecar + amend record; DONE manifest unchanged |
| 5 | Brutex assumes the role | can list/get the three prefixes, nothing else |

### Implementation notes (2026-11-14)

- Switch is `[partition_retention] brutex_export_enabled` (in `PartitionRetentionConfig`, not a new `[brutex_export]` section), so `main.rs` (at its size pin) stays unchanged and one config value reaches both the export and the archiver's ORDER BY.
- The export places objects with its own routine (`DailyExporter::place`) using the archiver's HeadObject, `classify_existing`, canonical/sidecar keys and create-only upload, because the archiver's `place_archive` writes failure audit rows and the export writes none.
- The instrument tally re-reads the local gzip (the exact bytes uploaded) instead of tapping the export stream, so `export_query_csv` is unchanged.
- An archived-before-export partition whose S3 copy cannot be confirmed is recorded as `archived_copy_unconfirmed:<table>/<partition>` in `incomplete_reasons` (the day is still sealed), not a failed attempt.
- Item 9 (measure the ordered export on a production-size `ticks` hour) is NOT done: no production QuestDB was reachable (the server is stopped).

### Review fixes (2026-11-14, hostile review of this branch)

| Finding | Fix | Test (fails without the fix) |
|---|---|---|
| CRITICAL / HIGH: the export took no lock; the hour-path archiver could drop a day-D partition mid-export (listed hour missing from the manifest, or an EMPTY sidecar listed with 0 rows, DONE written) | each partition is exported under the SHARED side of the archive quiesce lock after a re-list under that lock (the archiver drops only under the exclusive side); a vanished partition must be covered by an intact verified archive copy or the attempt fails; the audit rows are read AFTER every table; a listed partition exporting 0 rows fails the attempt | `test_hour_dropped_mid_export_is_listed_or_refused_never_sealed_empty`, `test_export_waits_for_the_archive_quiesce_lock`, `test_merge_requires_a_copy_for_every_vanished_partition` |
| HIGH: a partition archived, dropped and re-created by late rows listed only one object | every distinct verified copy is listed (`parse_archived_rows` keeps every key); the export's own object is not repeated; `rows_may_overlap` tells Brutex to union by the DEDUP key | `test_parse_archived_rows_keeps_every_copy_of_a_partition`, `test_merge_lists_the_archived_bulk_beside_the_re_created_rows` |
| HIGH: an orphan counts file (manifest PUT failed) wedged the day | `next_attempt` takes the highest `n` of manifests AND counts files | `test_next_attempt_number_from_listing`, `test_orphan_counts_file_does_not_wedge_the_day` |
| HIGH x2 / MEDIUM x2: the window was checked once per poll; a run started before 08:30 read on into the session | `keep_going` (the window) is re-checked before every day, table, partition and the seal; a stop is not an attempt | `test_stop_before_the_window_closes_writes_no_done` |
| HIGH x2: past days ran before today and released the drain hold | the session day is visited first; the hold is set while ANY export runs | `test_visit_order_is_session_day_first_then_oldest_first` |
| HIGH / MEDIUM: no backoff, three attempts in three minutes | 15 / 30 / 60 minute backoff | `test_failed_attempt_backs_off_before_the_next` |
| HIGH: candles 30m/60m exported before their last bars were sealed (second copy every day, Brutex missing bars) | hard gate `candles_not_final` until the catch-up sweep passes the day's last candle bucket end (16:15) | `test_candle_final_target_is_the_hourly_bar_end` |
| HIGH: export ran before this process's contract-name repair | hard gate, never run anyway (only while the clock is on the session date) | `test_session_day_step_hard_gates_never_run_anyway` |
| (review follow-on) a process booted after midnight would GIVE UP a session day it never tried (time give-up) | past 20:45 the session day is handled like a catch-up day (no hold, no time give-up) | `test_session_day_step_hard_gates_never_run_anyway` |
| MEDIUM: soft gates ran anyway at 16:05 | waited for until 18:00 | `test_session_day_step_hard_gates_never_run_anyway` |
| MEDIUM: a day with no data sealed complete (Rule 11) | no `ticks` object → refused; sealed INCOMPLETE (`no_ticks_captured`) only on its last chance | `test_a_day_with_no_ticks_is_never_sealed_complete` |
| MEDIUM: amend records only after DONE, not for a reused sidecar, before verify, never retried | written for every verified archiver copy the manifest may not name (uploaded, or content-addressed), after verify, before the audit row and drop, whatever DONE says; idempotent; a failure withholds the drop | `test_archiver_copy_writes_one_amend_record_without_done`, `test_amend_failure_keeps_the_partition` |
| MEDIUM x3 / HIGH: archiver ORDER BY in session, tied to the switch | the archiver sorts only against an existing canonical object and only outside the trading-day window; never reads the switch | `test_archiver_never_sorts_inside_the_trading_window`, `test_archiver_streams_unordered_when_no_object_exists`, `test_archive_with_the_switch_off_still_reuses_the_export_object` |
| HIGH: two new self-source scans grew `source_scan_budget_guard` | both removed; behaviour tests instead | `source_scan_budget_guard` green |
| MEDIUM: vacuous metric/calendar tests, untested wiring | local recorder test; calendar test reads the installed calendar; `evening_work_done`, `drain_progress_count`, `record_run` extracted and tested | `test_brutex_export_metrics_registered_at_zero`, `test_calendar_session_day_reports_trading_and_muhurat_end`, `test_evening_step_waits_only_while_an_export_runs`, `test_export_objects_count_as_drain_progress`, `test_measure_day_work_reads_the_export_pending_flag`, `test_repair_state_is_set_only_when_the_day_is_over, test_the_repair_loop_publishes_through_record_run` |
| MEDIUM: incomplete or missed days never surfaced | a sealed-incomplete day logs coded `error!` STORAGE-GAP-04 `source="brutex_daily_export_incomplete"`; still LOG-ONLY (no CloudWatch filter matches STORAGE-GAP-04; no daily report runs after the export). A page needs a noise-lock row and an owner quote: open decision | n/a (log line) |
| MEDIUM: recheck after DONE vs the archiver deleting its own upload | covered by the lock: the archiver uploads, verifies and deletes its own upload only under the exclusive side, so a key the export places or reuses under the shared side is never one of an in-flight archiver run | `test_export_waits_for_the_archive_quiesce_lock` |

**Follow-up, not in this PR (Risk):** the ordered `/exp` export of a
production-size `ticks` or `market_depth_book` hour is still unmeasured
(time and QuestDB memory). It now runs only outside the trading-day window
(after 15:45, or before 08:30), so it cannot slow live capture, but a sort
QuestDB cannot finish fails the attempt (retried, then given up, with no
DONE). Measure on the first live run (`tv_brutex_export_duration_secs`, the
sealed-day `info!` line).

**Honest limits:** while the export holds the shared side of the quiesce lock for one partition (a big `ticks` hour can take minutes), an archive pass waiting for the exclusive side gives up after `archive_quiesce_wait_secs` (120 s) and holds its remaining hour-path partitions for its next pass (`quiesce_busy`, keep more, never a loss). **Honest limits:** a day sealed INCOMPLETE stays sealed (DONE is final);
later copies appear only as amend records. After midnight this process no
longer waits for the session day's contract-name repair. The candle gate
trusts `CATCHUP_PROGRESS`; a process with no live lane for the day reads
the candles as final (a predecessor's exit seal or the mid-session
hand-over sealed them).

### Review fixes (2026-11-14, second hostile review of this branch)

| Finding | Fix | Test (fails without the fix) |
|---|---|---|
| HIGH x2: a day sealed `complete: true` while its shed frames still waited for the evening WAL replay, which the export forced to run AFTER DONE | the evening restart waits only while an export RUNS (`DayWork::brutex_export_running`); the session day waits (hard `wal_backlog_replaying`) while `drain_hold::evening_replay_pending`; a backlog no replay reaches tonight is named (`wal_backlog:<n>`, `complete` false) | `test_evening_step_waits_only_while_an_export_runs`, `test_evening_replay_value_needs_a_holding_step_and_a_backlog`, `test_compose_reasons_labels_hard_soft_and_note` |
| HIGH: only a 2 GiB floor before each partition gzip; the export could push the disk past the 5% pinned-delete line and hold the lock a pressure pass needs | before the lock: the after-close floor plus the partition's on-disk size free, else `Stopped(Disk)` (not counted, retried in 15 min) | `test_export_space_ok_needs_floor_plus_partition`, `test_export_stops_when_the_disk_is_below_the_floor`, `test_apply_run_end_books_each_end` |
| HIGH: the archiver's no-sort window ran to 15:45 while the daily leg opens 15:40:02 (every opening hour copied twice) | no-sort window ends at the ingest end (15:40) | `test_archiver_sort_forbidden_until_archiver_sort_end_secs`, `test_the_archive_leg_opens_after_the_archiver_sort_window` |
| HIGH: a not-ready past day was forced only as the oldest window day (a weekend hid it) and dropped out silently | forced once 2 days old; a session day leaving the window without DONE is logged once (`brutex_daily_export_left_window`) | `test_past_day_forced_two_days_on_and_across_a_weekend`, `test_days_leaving_window_start_at_first_export_day` |
| MEDIUM: past 20:45 the session day skipped its hard gates; past days never read spill folders | past the horizon `today_reasons` (hard gates kept); `pending_reasons` reads spill folders for every day | `test_the_loop_marks_a_run_and_reads_every_gate` (source scan), `test_pending_reasons_name_a_lagging_table` |
| MEDIUM: a canonical reuse got no amend record; the audit table's WAL lag was invisible | amend record for every verified copy; `wal_not_applied:partition_archive_audit` is a reason | `test_archiver_copy_writes_one_amend_record_without_done`, `test_pending_reasons_name_a_lagging_archive_audit_table` |
| MEDIUM: a partition could start minutes before 08:30 and run into the session | needs 30 min left before 08:30; the lock wait is cut to the time left; the window re-checked after the lock | `test_secs_until_forbidden_bounds_a_run_before_0830`, `test_export_never_starts_a_partition_it_cannot_finish_before_0830` |
| MEDIUM: a failed ordered archiver export always fell back to unordered (permanent duplicate) | fallback only under disk pressure | `test_failed_ordered_export_keeps_the_partition_outside_pressure` |
| MEDIUM x2: sealed at 18:00 while the after-close depth pass still wrote into the day's hours | hard `deferred_depth_pass_running` while marks exist and the pass is not floor-blocked for an hour; floor-blocked is named only | `test_compose_reasons_labels_hard_soft_and_note` |
| MEDIUM: pressure-leg in-session sidecar copies undocumented | recorded as an accepted trade in `aws-budget.md` and Quote 60 | docs |
| MEDIUM: an exhausted name repair read as finished | `RepairDayState::GaveUpWithFailures`, named `contract_names_repair_failed` | `test_exhausted_repair_with_failures_is_not_clean` |
| MEDIUM: the stall rule released the hold while the export waited | `stall_releases_hold` never releases a due export | `test_stall_releases_hold_never_for_a_due_export` |
| MEDIUM x2: vacuous / untested wiring | `in_trading_day_window_at` pinned on a real date; repair loop and export loop wiring source-scanned | `test_in_trading_day_window_at_bites_on_a_session_day`, `test_the_repair_loop_publishes_through_record_run`, `test_the_loop_marks_a_run_and_reads_every_gate` |
| MEDIUM: a shell-mangled dollar amount in `aws-budget.md` | fixed; the guard now scans every project rule file | `rule_files_carry_no_shell_mangled_dollar_amount` |
| MEDIUM: another workstream's APPROVED plan (dhan-order-surface, item E2 unchecked) was archived to stay at the V7 cap | restored; this plan is folded in here instead of a sixth active file | (plan gate V7: 5 active files) |
| MEDIUM: stale docs (ordering tied to the switch, `table_partitions`, the catch-up text) | corrected in the code doc, CLAUDE.md row and runbook | docs |

### Review fixes (2026-11-14, third hostile review of this branch)

| Finding | Verdict and fix | Test (fails without the fix) |
|---|---|---|
| MEDIUM x2: `tick_quotes` and `feed_aux_packets` (arrival time) keep taking day-D rows after the close while the feed stays up; the export sealed `<D>T16` while still open (rows missing from a "complete" day, a second copy at archive time, a recount that could fail the day) | Real. The session day leaves out every arrival-time hour still able to take rows (`arrival_open_from`: from the start of the hour that ended less than 2 min before the run) and names it (`open_from_ist`, `open_partitions_left_out`); it never runs before the close hour ended plus 2 min (hard `arrival_hours_open`, `arrival_close_secs`: 16:02). A left-out hour is archived as one object with an amend record | `test_open_arrival_hours_are_left_out_of_the_session_day`, `test_arrival_open_from_and_left_out_as_open_cut_at_the_open_hour`, `test_arrival_close_secs_is_the_close_hour_end`, `test_compose_reasons_labels_hard_soft_and_note` |
| MEDIUM: amend records stopped with the switch off, hiding later copies of sealed days | Real. Written for any day with a DONE (one HEAD per copy while off; an unreadable DONE writes it) | `test_switch_off_still_amends_a_sealed_day` (and the switch-off reuse test now expects the record) |
| MEDIUM: `process_one` drops without the quiesce lock; a drop mid-export failed the attempt (3 races gave up the day) | Real. After a failed or empty export the partition is re-listed; gone = dropped mid-export, listed from its verified copy. Module doc corrected | `test_partition_dropped_without_the_lock_mid_export_is_not_a_failure` |
| MEDIUM: between the after-close floor and the pressure line the export starved the pressure archiver of the exclusive lock | Real. The export floor is the larger of the after-close floor and the room below `pressure_high_water_pct` (`export_floor_bytes`, `pressure_free_floor_bytes`), checked before each partition and its lock. Honest limit: a disk that fills during one partition is not re-read until the next | `test_pressure_free_floor_bytes_is_the_room_below_high_water`, `test_export_floor_bytes_includes_the_pressure_line` |
| MEDIUM x2 (same defect): the panic arm left `EXPORT_RUNNING` set and the respawn lost the attempt count | Real (debug builds; release aborts on panic). The flag is a drop guard, the panic arm clears both flags, and the run in flight is booked as a failed attempt in a carry the respawn starts from | `test_book_panicked_run_counts_the_run_as_failed`, `test_the_loop_marks_a_run_and_reads_every_gate` |
| MEDIUM: a failed HEAD read as "absent" made the archiver write a second full copy | Real. A failed HEAD reads "may exist", so the archiver sorts (safe both ways) | `test_archiver_head_failure_still_orders_and_reuses`, `test_canonical_maybe_exists_reads_a_failed_head_as_maybe` |
| MEDIUM: catch-up days ran with no name-repair gate (sealed with blanks, rewritten later, second copy) | Real. A catch-up day (and the session day after midnight) waits while a repair run can rewrite it (`repair_run_covers_day`, hard) and while no run that reaches it has ended (`repair_covered_state`, soft `contract_names_repair_pending`); both hold even a forced day until the session day's midnight (the running one always). The `contract_names_not_repaired` NOTE is gone | `test_blocks_even_forced_holds_a_repair_even_on_a_forced_past_day`, `test_covered_state_counts_a_later_run_that_reaches_the_day`, `test_repair_run_covers_day_only_while_a_run_reaches_the_day` |
| MEDIUM: byte reuse depends on the column set and QuestDB formatting | Real, not fixable in code without losing columns from the archive. The manifest records each table's CSV header (`columns`); recorded as an OPEN OWNER DECISION in Quote 60 and `aws-budget.md` (a schema or QuestDB change needs the owner's decision on the one-time second copy first) | `test_manifest_json_golden` (columns) |
| MEDIUM: objects archived before the export are often unordered, but the manifest said one order per table | Real. `ordered_by_dedup_key` per object (`false` for `archived_before_export`) | `test_merge_lists_the_archived_bulk_beside_the_re_created_rows`, `test_manifest_json_golden` |
| MEDIUM: in-session pressure moves write a second copy of every exported hour; "accepted trade" without an owner quote | Real; NOT fixed in code (the only fixes are a sort on QuestDB during capture, or a reuse judged on row count, which an upsert can fool). Re-labelled an OPEN OWNER DECISION in Quote 60 and `aws-budget.md`; needs an owner card with the size bound | n/a (Blocker: owner decision) |
| MEDIUM: the drain-hold supervisor's export wiring had no pin | Real. Five needles plus one whitespace-free check added to the existing scan (no new scan) | `the_supervisor_model_matches_drain_hold_rs` (bite-checked: removing the replay-pending store fails it) |
| MEDIUM: this plan's ticked items named two tests that do not exist, and said 19:30 | Real. Names and Failure Modes corrected; this table added | `plan-verify.sh` |
| MEDIUM: a TEST-EXEMPT cited a missing test | Real. It cites the real tests, and the scan now asserts both flags start false and that the pending flag is set only in the Run arm | `test_the_loop_marks_a_run_and_reads_every_gate` |
| MEDIUM: the rule file said a day leaving the window is "logged once"; the owner has no notification channel | Real. "once per process" (about 7 to 28 lines), and the rule file, runbook and module doc now say that until a noise-lock row exists the owner learns of a missed export only from the app logs | docs |

## ITEM SA — 2026-11-17: the drain's silence arm reads reconcile slot cells, not a hash per report (core, app)

- [x] SA-1. Live 17 Nov 2026 the 30 s silence arm (`drain_arm_silence`) took about 2.9 ms per firing (ring dwell over 1 ms in 56 of 64 minutes), about 85% of it the subscribe reconcile's SipHash probe per report. The core detector now hands each report's slot (`TickGapDetector::scan_silence_slots`; `scan_silence` wraps it), and the app judges each report from a dense per-slot cell (`ReconcileSweep::note_at_slot`, fast path only while no round is reserved today; any doubt falls back to the unchanged `note`); the expected map moves to `ahash`; the lane attaches the book with `LiveIngest::with_subscribe_reconcile`. No new page, alarm, metric, config switch or dependency.
  - Files: crates/core/src/pipeline/tick_gap_detector.rs, crates/app/src/subscribe_reconcile.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/silence_arm_cost.rs, crates/app/src/dhan_feed_stack/silence_slot_oracle_tests.rs, crates/app/tests/dhat_silence_scan.rs, crates/app/tests/silence_arm_slot_guard.rs, CLAUDE.md
  - Tests: proptest_scan_silence_slots_equals_scan_silence, proptest_note_at_slot_matches_note, proptest_scan_silence_named_matches_frozen_oracle, test_forget_empties_the_cached_cell, test_rebind_empties_the_cached_cell, test_reinserted_key_is_probed_not_served_from_a_stale_cell, test_rounds_any_forces_the_probe_until_the_day_reset, test_cell_with_another_key_falls_back_to_the_probe, test_slot_past_cell_capacity_probes, test_cell_capacity_equals_detector_capacity, silence_scan_with_reconcile_slot_cells_does_not_allocate, the_silence_arm_judges_reconcile_by_slot_not_by_probe, silence_arm_cost_at_the_authorized_ceiling

### 2026-11-17 — operator portal remembers its key for 30 days (owner card "Remember 30 days (Recommended)")

- [x] The portal keeps the key in this browser for 30 days (`localStorage` `tv_key` with an expiry) instead of per tab, so a Telegram link no longer asks again; Lock and a 401 forget it; the server answers 503 when it cannot read its own secret, so a read failure never makes the browser forget a correct key; JS budget 34,696 → 35,000 (rust-only lock §0.20).
  - Files: crates/aws-lambdas/src/operator_control_console.html, crates/aws-lambdas/src/operator_control.rs, crates/common/tests/browser_surface_and_toolchain_guard.rs, docs/claude-rules-full/project/rust-only-forever-lock-2026-07-19.md, .claude/rules/project/rust-only-forever-lock-2026-07-19.md
  - Tests: console_remembers_the_key_for_thirty_days_only, route_does_not_count_wrong_keys_while_the_secret_is_unreadable, console_html_content_pin, javascript_bytes_inside_script_tags_stay_under_the_ceiling

## ITEM EXP429 — 2026-11-17: a `/exp` 429 (QuestDB export connection limit) is waited out for up to 120 s, not a failed day on a short overlap (storage)

- [x] EXP429-1. Live 17 Nov 2026 17:36 IST the daily Brutex export's `/exp` for `candles_10m` got `429 Too Many Requests: exceeded connection limit [name=http_export_connections, numOfConnections=3, connectionLimit=2]` and the whole day attempt failed (attempt 1 of 3, next in 900 s). Every `/exp` request goes through `PartitionArchiver::stream_slices` (`sliced_export.rs`); a 429 there now waits 1, 2, 4, 8, then 15 s steps (at most 120 s per export call, never past the ordered export's deadline) and sends the same request again from scratch (a 429 arrives before any CSV and before the slice reaches the joiner; earlier slices are kept). Once a call spends its whole budget, that archiver's later 429s fail at once for up to 10 minutes (`ExportBusyHold`, lifted only by a 2xx answer; it lives as long as the archiver, so for the rest of one daily-archive or disk-pressure pass, each of which builds a new archiver), so a pass over many refused partitions costs one budget, not one per partition. A competing `/exp` that holds its slot longer than 120 s still fails the attempt as before; which third connection made `numOfConnections=3` is Unknown. Give-up keeps today's error (`/exp export returned 429 ...`, plus the retry count); any other status is unchanged. Counted on `tv_partition_archive_export_busy_retries_total` (local `/metrics` only, registered at 0 by the archiver and the daily export; no page, alarm, filter or EMF name); one coded `STORAGE-GAP-04` `warn!` per export call, one `info!` when it completes after waiting. NOT changed: the daily export and the archiver may still run `/exp` at the same time (the copy registry already keeps them off the same partition; a process-wide `/exp` lock would make a disk-pressure pass wait behind a daily export partition, up to 4,200 s).
  - Files: crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/sliced_export.rs, crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/partition_archive/stub_integration_tests/sliced_export_stub_tests.rs, crates/storage/src/partition_archive/stub_integration_tests/tg_export_regressions_tests.rs, CLAUDE.md
  - Tests: test_export_429_then_200_gives_identical_bytes, test_export_429_forever_gives_up_at_the_bound, test_export_429_never_waits_past_the_export_deadline, test_export_non_429_error_is_not_retried, test_export_429_after_a_spent_budget_fails_at_once_until_an_answer, test_export_busy_backoff_production_schedule_doubles_then_caps, test_export_busy_backoff_total_wait_is_bounded, test_export_busy_backoff_next_wait_never_waits_into_the_deadline, test_export_busy_hold_note_give_up_holds_and_clear_lifts, test_regression_tg3_export_429_keeps_every_partition_and_uploads_nothing, test_brutex_export_metrics_registered_at_zero

- [x] EXP429-2. Review fixes the same day: (a) a wait that would leave the resent request 5 s or less before the export's deadline gives up on the 429 at once (`ExportBusyBackoff::resend_margin`), so a near-deadline export never ends on a sleep overshoot ("ran out of its total") or a near-zero request timeout that hides the 429; (b) docs say what the code does: the hold lasts for the rest of one pass (each daily-archive and disk-pressure pass builds a new archiver) and only a 2xx lifts it; (c) CLAUDE.md archive_quiesce and snapshot_gate rows record that a 429 wait can add up to 120 s to the exclusive quiesce hold (unordered 600 + 120 s); (d) the spent-budget stub test no longer asserts a 150 ms wall-clock bound (the request count proves there was no wait) and now pins that a 500 does not lift the hold.
  - Files: crates/storage/src/partition_archive/sliced_export.rs, crates/storage/src/partition_archive/stub_integration_tests/sliced_export_stub_tests.rs, crates/storage/src/partition_archive/stub_integration_tests/tg_export_regressions_tests.rs, CLAUDE.md
  - Tests: test_export_busy_backoff_next_wait_never_waits_into_the_deadline, test_export_429_after_a_spent_budget_fails_at_once_until_an_answer, test_export_429_never_waits_past_the_export_deadline

- [x] EXP429-3. 2026-11-17 (live): the box's `clock_step.tvcs` held a four-day window (12 Nov 16:10:50 to 16 Nov 16:12:17 IST, 1,257 buckets: the old one-window union loaded as one window) that never retired, and every hour inside it read `ClockStepped` (51 partitions held) although nothing was unapplied (no ranges, no bucket marks, no overflow, both acknowledgements past it, no after-close marks). Cause: `AppliedSnapshot::unapplied_in` returned `true` for any range of 128 buckets (about 9.8 h) or wider, so `clock_step_window_settled` could never read settled. It now answers exactly with one pass over the 128 slots (any recorded id in the range) after the unchanged overflow and range checks; a range reaching bucket 0 still reads unapplied. Exact because every mark the table cannot store sets the overflow flag (`note_unapplied` collision arm, `note_unapplied_range` wide arm, a v1 persist encoding that does not fit sets the file's bit) and overflow is cleared only into a bounded range (boot fold, in-session bound) or after a drain proved past its height (all read before the scan). Callers (snapshot gate, segment replay skip, prune) only get a narrower "unapplied" where nothing is recorded; a segment spanning more than 9.8 h (the last before an overnight gap) is now judged on its marks instead of always held. O(128), cold.
  - Files: crates/storage/src/wal_applied_watermark.rs, crates/storage/src/partition_archive/snapshot_gate.rs, CLAUDE.md
  - Tests: proptest_wide_range_scan_matches_the_exact_per_id_loop, test_regression_a_four_day_range_over_an_empty_table_reads_applied, test_a_mark_inside_a_wide_range_holds_it, test_a_same_slot_id_outside_a_wide_range_does_not_hold_it, test_an_overflow_or_a_range_still_holds_a_wide_range, test_a_wide_range_reaching_bucket_zero_still_reads_unapplied, test_regression_a_four_day_step_window_over_a_clean_state_settles_and_retires

- [x] EXP429-4. 2026-11-17 (live): the recorded clock steps were 1.0 to 1.1 s each (1,055, 1,105, 1,074, 1,011, 1,000, 1,104 ms) at restarts and load bursts while chrony's offset was 0.35 µs and it never stepped. Assumed cause: the thread was descheduled about 1 s between the wall-clock read and the monotonic read in `take_anchor`, so the anchor paired a wall time with an instant a second later and the next refresh read the difference as a step (and while any window is recorded `process_depth_ack_bound_trusted()` reads false). The anchor now reads monotonic, wall, monotonic (`read_anchor_clocks`) and `receipt_anchor::best_anchor_reading` retries up to `ANCHOR_READ_ATTEMPTS` (3) while the two monotonic reads are more than `ANCHOR_READ_TIGHT_NANOS` (1 ms) apart; the wall read is still paired with the second monotonic read (receipts early, never late, as before). A refresh with no tight reading keeps the previous anchor, notes no step, and counts `tv_wal_receipt_anchor_noisy_read_total` (local `/metrics` only, registered at 0 when the WAL writer starts; no page, alarm, filter or EMF name); the next refresh, 30 s later, reads again, so a real step (which shows on a tight reading) is never hidden, at worst noted one refresh late. The first anchor takes the tightest of 3 readings. O(3) clock reads, no allocation, no lock beyond the existing refresh lock, on the drain's 30 s arm.
  - Files: crates/storage/src/ws_frame_spill.rs, crates/storage/src/ws_frame_spill/receipt_anchor.rs, CLAUDE.md
  - Tests: test_regression_a_descheduled_read_records_no_clock_step, test_best_anchor_reading_retries_until_tight_and_pairs_the_second_read, test_a_real_step_on_tight_reads_is_still_recorded, test_refresh_noting_step_reports_steps_both_ways_and_ignores_slew, test_refresh_with_publishes_adopted_anchors_and_keeps_a_refused_one_out

- [x] EXP429-5. Review fixes the same day. (a) HIGH: the cause in EXP429-4 is Assumed, not shown. The step log line had three callers writing the same text (the anchor refresh, every WAL segment rotation when the frame counter or the segment name is ahead of the wall, and `follow_counter_lead`), and the frame counter advances one 131,072 ns base per frame, so a burst above about 7,630 frames a second leads the wall by a second within seconds: that fits the live 1.0 to 1.1 s steps at least as well. `ClockStepLog::note_from` now logs `source = receipt_anchor | segment_rotation | counter_lead`, so the next live step names its checker; a counter-lead cause touches the snapshot gate's protection and needs an owner decision (not changed here). (b) A noisy FIRST anchor is counted (`tv_wal_receipt_anchor_noisy_read_total`, now per noisy reading, first anchor included) and its read gap is kept with the cell; a step is judged only past what the gaps explain (forward jump: the old anchor's gap; backward: the new reading's), the full jump noted. (c) "At worst one refresh late" was unbounded under starvation: at most `ANCHOR_NOISY_REFRESHES_KEPT` (4) refreshes in a row keep the old anchor (`outcome = "kept_noisy"` on `tv_wal_receipt_anchor_refresh_total`), the fifth is adopted, a rewind its own gap explains is refused like slew (Limitation: a real step no larger than that gap, met on such a refresh, is not recorded). (d) The production path is `receipt_anchor::take_anchor_from` / `refresh_cell` with `read_anchor_clocks`, driven by the scripted tests, and a source scan pins the read order and the wiring (bite-checked: reordering the reads fails it). (e) `AppliedWatermark::snapshot` reads the overflow flag, height and slots under the ranges lock: before, a persist bounding an overflow between the ranges copy and the flag read left a snapshot with neither (pre-existing tear the wide scan widened); a persist meeting the lock skips that second, fail-safe. (f) The `unapplied_in` comment lists the fourth clearing site (a trusted sidecar at load; `to_bytes` names a generation only while not overflowed, pinned). (g) A randomized test interleaves colliding marks, wide rescue ranges, drains, the persist bound, reloads and the boot fold and checks every undrained mark still reads unapplied alone and inside wide ranges (bite-checked against a drain that clears the flag unconditionally).
  - Files: crates/storage/src/wal_clock_step.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/ws_frame_spill/receipt_anchor.rs, crates/storage/src/wal_applied_watermark.rs, CLAUDE.md
  - Tests: test_each_production_note_from_caller_names_its_source, test_regression_take_anchor_from_with_read_gap_noisy_first_anchor_records_no_step, test_refresh_cell_noisy_streak_ends_after_the_kept_refreshes, test_production_refresh_receipt_anchor_wiring_reads_mono_wall_mono_through_the_tight_path, test_snapshot_holds_the_ranges_lock_while_it_reads_the_flag, test_to_bytes_names_no_sidecar_while_overflowed, proptest_wide_ranges_hold_every_undrained_mark_across_overflow_drain_fold_and_reload
- [x] LATMIN-BOOT. 2026-11-18 (live): every boot or deploy logged one STORAGE-GAP-03 ERROR ("hot_path_latency_minute: flush failed", 8 times 14 to 18 Nov, at the first minute change, 08:31:00 IST on trading days) that recovered 30 s later with nothing lost: the writer's first flush is refused while the boot ensure task is still confirming the proof tables keyed (QuestDB starting), and the ensure task itself stays quiet for 10 tries 30 s apart. The writer now stays quiet over the same window (`boot_quiet_window` = `ENSURE_ATTEMPTS` x the retry interval, 300 s): a "not yet keyed" refusal inside it does not open a failure episode (`quiet_boot_refusal`, pure). Rows are retained and the overflow policy runs exactly as before; a send failure on keyed tables, or tables still unkeyed after the window, logs as before. One Acquire load per writer flush (`HotPathLatencyMinuteWriter::is_keyed`), writer thread only.
  - Files: crates/storage/src/hot_path_latency_minute.rs
  - Tests: test_quiet_boot_refusal_only_while_unkeyed_inside_the_window (bite-tested: dropping the keyed condition fails it), test_boot_quiet_window_saturates_and_scales_with_the_retry_interval, test_is_keyed_reads_the_readiness_gate

### K4 follow-up — replay a daily conservation receipt after a write outage

Publish the daily receipt's complete ILP row in the bounded audit disk tier before checking the schema or attempting its immediate write. The writer and drain share the file until QuestDB acknowledges it. Replay uses the original timestamp, trading day and feed. Confirm DEDUP immediately before every direct write and every file replay.

Check healthy direct writes, process death during the first send, ambiguous acknowledgement, schema refusal and retry, unavailable disk and recovery after restart. Compare the local files and keyed QuestDB rows in an isolated fixture. A process crash before publication, or both unwriteable local storage and an unreachable database, can leave no audit row.

Keep STORAGE-GAP-03 stages for queued receipts and unconfirmed copies. Use the existing table-labelled spill and replay counters. On rollback, preserve outstanding files under `data/spill/audit/tick_conservation_audit/` and drain them with a compatible build.

### November 25 · Daily WebSocket audit evidence

The same-day feed scoreboard reads the five producer drop reasons and both writer error stages seeded by the Rust metrics exporter. A known dropped event or rejected append marks the report degraded. A failed flush, missing series, unreadable scrape or malformed zero leaves the report partial until its delivery evidence can be established. Historical backfills use their existing database evidence. The integration fixture exercises complete, degraded and partial outcomes, partial label sets and unavailable scrapes.

### PR Q66 — 2026-12-14: strict under-₹5,000/mo incl. 18% GST (@ ₹92.19/USD) CloudWatch sparse-filter & alarm consolidation, $54 stop cap & live FX (`aws-lambdas`, `deploy/aws/terraform`, `deploy/aws/cloudwatch-agent.json`, `deploy/grafana-cloud`, `common`, `app`, `storage`)

**Approved by:** operator Quote 66 (2026-12-14), recorded in `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` and `.claude/rules/project/aws-budget.md`.

#### Design
- Lower `STANDING_BUDGET_KILL_USD` (`crates/aws-lambdas/src/hard_stop_guard.rs`) and `limit_amount` (`deploy/aws/terraform/budget.tf`) from `$62` to `$54` (`₹4,978.26` incl. 18% GST @ `₹92.19/USD`, strictly under ₹5,000/mo), keeping October (`$185`) and November (`$140`) historical allowances untouched.
- Update `crates/aws-lambdas/src/budget_digest.rs::INR_PER_USD` from `85.0` to `92.19`.
- Convert all 13 non-sparse (`= *`) `/tickvault/<env>/metrics` failure/loss log-metric filter groups to strictly sparse `> 0` patterns (exact same `Sum >= threshold` alerting, `$0.00/mo` custom metric billing during healthy hours).
- Pack the 69 unsliced `loss-group-alarms.tf` counters into **7** group-scoped compound `> 0` OR filters (`value = "1"`, each pattern strictly `<= 645` chars `<< 900` guard cap `<< 1,024` AWS cap) alongside the 6 sliced filters (`75 -> 13` filters; `91 + 7 = 98 <= 100` zero-race single-shot `terraform apply` peak, with `depends_on = [aws_cloudwatch_log_metric_filter.loss_group]` on all 14 newly added filters), keeping `local.loss_group_filters` as the audited 75-counter source of truth.
- Move all 14 paid EMF loss/drop counters off `deploy/aws/cloudwatch-agent.json` onto sparse `> 0` `/tickvault/prod/metrics` log-metric filters (`market_data_persistence_loss` 4 additive filters + 2 depth drop/spill filters, `live-lane-alarms.tf` 7 filters, `seal-drop-alarm.tf` 1 filter — ZERO counters dropped; `43 / 95` `/metrics` filters). `cloudwatch-agent.json` retains the 9 live gauges only (`23 -> 9` EMF; `38 -> 11` always-billed custom metrics).
- Update `deploy/grafana-cloud/tickvault-operator-dashboard.json` Panels 11 & 14 to query `tv_market_data_persistence_loss_total` instead of the 4 rolled-up persistence sub-counters, and update `crates/app/src/bin/tv_guarantees.rs` HCL map expansion for accurate deployed alarm/filter counts.
- Keep all 20 `local.error_code_alerts` filters + `hot_path_02` filter in `deploy/aws/terraform/error-code-alarms.tf` 100% intact and consolidate their 21 alarms into **6** operator-triage family alarms (`errcode-recoverable`, `errcode-data-loss`, `errcode-spill-deferral`, `errcode-live-feed`, `errcode-boot-auth-oms`, `errcode-universe-xverify`), isolating `errcode-spill-deferral` from `errcode-data-loss` so benign deferrals never mask `PROC-01`/`AGGREGATOR-DROP-01`/`HOT-PATH-02`, preserving exact `ok_recovery`, `period`, and `eval/dta` semantics and updating `ALARM_PHRASES` in `crates/aws-lambdas/src/telegram_webhook.rs`.

#### Edge Cases
- Sparse `> 0` filters emit zero datapoints on `0`-delta scrapes: every backed alarm uses `treat_missing_data = "notBreaching"` and `GreaterThanOrEqualToThreshold` with `threshold >= 1`, so `Sum({x > 0}) == Sum({x >= 0})` identically.
- `ticks_dropped` (`FILL(m_dropped,0)-FILL(m_spilled,0)`) and `market_data_persistence_loss` (`FILL(m_pers,0)+IF(FILL(m3,0)-FILL(m3b,0)>0,FILL(m3,0)-FILL(m3b,0),0)`) evaluate identically when all legs are sparse `> 0` filters.
- Single-shot `terraform apply` peak on `/tickvault/prod/metrics` is strictly `91 + 7 = 98 <= 100` (all 14 new filters in other files depend on `loss_group` completing first, dropping active count to `29` before creating the remaining `14` -> `43`).
- `errcode-recoverable` (`ok_recovery = true`) stays isolated from all 5 discrete `ok_recovery = false` error-code families so Rule-11 false-OK pages remain impossible.

#### Failure Modes
- A missing, duplicated, or `&&`-corrupted counter in a packed loss-group filter: prevented by a strict grammar + 1:1 bijection Rust guard (`every_loss_group_counter_is_covered_by_a_packed_sparse_filter_in_its_group`) with bite-proofs.
- A rendered filter pattern exceeding 1,024 chars (incl. `for_each` interpolations & heredocs): prevented by an expanded fail-closed pattern-length guard (`<= 900` chars).
- Drift between `error_code_alerts` and `error_code_alarm_groups` (`period`/`threshold`/`eval`/`dta`/`ok_recovery`): prevented by `every_error_code_filter_matches_its_family_alarm_semantics`.
- Drift between `budget.tf`, `hard_stop_guard.rs`, `budget_digest.rs`, and rule files: prevented by `budget_ceiling_lockstep_guard.rs`.
- Stale or missing Telegram alarm phrases or Grafana dashboard metrics: prevented by `alarm_phrase_coverage_guard.rs`, `telegram_webhook` tests, and `grafana_dashboard_wiring.rs`.

#### Test Plan
- `cargo test -p tickvault-aws-lambdas` (incl. `budget_ceiling_lockstep_guard`, `alarm_phrase_coverage_guard`, `budget_digest`, `hard_stop_guard`, `telegram_webhook`)
- `cargo test -p tickvault-common` (incl. `cloudwatch_app_alarms_wiring`, `cloudwatch_metric_filter_quota_guard`, `dashboard_live_lane_visibility_guard`, `error_code_paging_filter_drift_guard`, `grafana_dashboard_wiring`, `live_lane_paging_lockstep_guard`, `loss_counter_visibility_guard`, `quote53_alarm_review_cover_guard`, `alarm_metric_has_a_route_guard`, `aws_alarm_semantics_guard`, `breaching_alarms_are_gated_guard`, `weekend_false_page_guard`)
- `cargo test -p tickvault-storage --test critical_errcode_alarm_coverage_guard --test emf_loss_series_seeding_sweep --test emf_selector_producer_guard --test hot_path_02_rescued_filter_guard --test loss_writer_metrics_are_shipped_guard --test alarm_description_length_guard --test cw_agent_selector_lockstep_guard --test cloudwatch_dormant_alarms_guard --test ilp_overflow_bound_guard`
- `cargo test -p tickvault-app --test alarmed_counters_are_seeded_guard --test auth_failed_alarm_wiring_guard --test live_lane_alarm_baseline_guard --test log_drop_alarm_shipped_sinks_guard --test order_side_paging_wiring_guard --test seal_drop_paging_wiring_guard --test boot_completed_metric_guard --test no_ticks_alarm_gauge_guard --bin tv_guarantees`
- Repo guards (`plan-gate.sh`, `banned-pattern-scanner.sh`, `pub-fn-test-guard.sh`, `test-count-guard.sh`), `cargo fmt --all -- --check`, `cargo clippy --tests -- -D warnings`, and CI `Terraform plan` + `All Green`.

#### Rollback
Revert the single PR (`git revert`): restores `$62` cap, `INR_PER_USD = 85.0`, previous 23 EMF selectors, individual `= *` metric filters, Grafana panel queries, and 21 individual error-code alarms with zero schema, data, EC2, or QuestDB changes.

#### Observability
All 100% of metrics stay live on local `/metrics`; all 75 loss-group counters, all 6 persistence counters, all 21 `ErrorCode` filters, and all live-lane / persistence / durable-floor / SEBI audit / budget / liveness alarms continue paging SNS -> Telegram Webhook Lambda; Grafana Cloud operator dashboard queries live `Tickvault/Prod` metrics; daily budget digest reports real INR at `₹92.19/USD` against the `$54` (`₹4,978`) stop line.

### Wave-29 — 2026-12-15: Extreme-Permutation Financial/OMS/Risk/DB/Audit/Logging/O(1) Hardening, Live Mutation Kill Sweep, `mutation.yml` Fix & Post-Quote-66 Grafana Polish (`common`, `core`, `trading`, `storage`, `app`, `tickvault-logs-mcp`, `.github/workflows/mutation.yml`, `deploy/grafana-cloud`)

#### Design
- **Financial, OMS & Risk Extreme-Permutation Fixes (`crates/trading`):**
  - `indicator/` (§28 frozen boundary respected): `crates/trading/src/indicator/{engine,types}.rs` remain byte-identical to respect `operator_boundary_indicator_strategy_guard.rs` (§28); BUG-1 (SMA window eviction / `sma_period == 64` / `wilder_factor(0)` / all-NaN warmup) is documented explicitly for an operator-approved §28 lift, while non-frozen `crates/trading/tests/indicator_strategy_e2e.rs` adds boundary tests for `allocated_slots` and `warmup_from_candles`.
  - `risk/engine.rs`: widen `check_order_in_segment` position-limit check to `i64`, compute `record_fill_in_segment` weighted-average denominator without `i32` saturation distortion, fail closed when `capital * max_daily_loss_fraction` overflows to `+inf`, and halt on overflowing realized loss.
  - `oms/engine.rs`, `oms/engine/validation.rs`, `oms/exit_rules.rs`, `oms/margin_gate.rs`: fix non-terminal `reconcile()` overwriting `avg_traded_price` with `0.0`, stop `apply_verify_verdict` latching terminal `Traded` when fill price is invalid, short-circuit `resolve_fill_delta_price` when `old_qty == 0` (preventing `1e308` overflow swallow), validate `Limit` `Entry` brackets in `modify_super_order_leg` and `r.price > 0.0` in `validate_super_order_request`, reject `-0.0` consistently via `.to_bits()`, clamp `tenant_budget_percent.min(100)` in `decide_entry`, and power-of-two throttle `check_order_book_capacity` saturation logs.
  - `in_mem/spot_bar_store.rs` & `in_mem/day_ohlc_tracker.rs`: bound `SpotBarStore::latest_n` `Vec::with_capacity(n.min(ring.bars.len()))` after slot lookup, drop write lock before throttled saturation error logging in `find_or_create_slot`, reject implausible prices before slot insertion in `DayOhlcTracker::update_tick_with_exchange_open`, and power-of-two throttle `DayOhlcTracker` saturation logs.
- **Zero-Loss DB, Auditing, Logging, Notification & MCP Chaos Fixes (`crates/storage`, `crates/core`, `crates/app`, `crates/tickvault-logs-mcp`):**
  - `storage`: add `set_marker()`/`rewind_ilp_buffer_after_error` + fix `discard_pending()` when `pending == 0` in `day_repair_audit_persistence.rs` and `partition_archive.rs`; enforce `discard_if_overflowing` when `sender` is `None` across all 10 `ilp_overflow` writers; guard non-finite `f64` before `column_f64` in `dhan_live_crossverify_persistence.rs`, `option_contract_1m_rest_persistence.rs`, `tf_consistency_audit_persistence.rs`, `feed_scoreboard_persistence.rs`; fail-closed `wal_deferred_depth::prune_view` on `MarksFile::Rejected`; track `all_ok && keyed` across all 6 financial/audit `ensure_*_table` functions; drop empty sanitized labels in `candle_contract_labels::sanitize_labels` and sanitize-before-empty-check in `index_constituency_persistence.rs`; replace `ts - ts.rem_euclid(...)` with `.saturating_sub(...)` across all 9 persistence modules (`i64::MIN` abort fix); walk `replaying/` and `refused/` + `.ndjson.*` in `seal_dlq::dlq_bytes_at`.
  - `core/notification`: chunk >3,800-char single lines on char boundaries in `split_message_for_telegram`, rewrite `mask_phone` char-safely (eliminating UTF-8 byte-slice abort), and wrap unescaped `events.rs` string fields in `html_escape`.
  - `app`: fix `order_update_events_boot.rs` logging `discarded = 0` on flush failure; update `observability.rs` `LogCategory::Candles` and `LiveTicks` to live module paths with a source-tree test guard; power-of-two throttle `order_runtime.rs::can_admit_sid` `RISK-GAP-02` saturation logs and maintain `pending_paper` incrementally in `O(1)` where safe.
  - `tickvault-logs-mcp`: bound directory entries in `grep_walk` and `rglob_md_bounded`, roll backward across prior hour file in `tool_app_log_tail`, and fix stale `DESC_APP_LOG` UTC text.
- **Live Mutation Testing (`49364875067`) Kill Sweep & `.github/workflows/mutation.yml` Timeout Fix (`common`, `core`, `trading`, `.github/workflows/mutation.yml`):**
  - Kill all killable live surviving mutants from run `49364875067` across `operator_movers_wire.rs`, `operator_movers_universe.rs`, `moneyness.rs`, `price_precision.rs`, `multi_tf_aggregator.rs`, `pool_supervisor/cas.rs` (plus remove dead duplicate lines 317-319), `parser/cas.rs`, `frame_ring.rs`, `idle_watchdog.rs` (`.max(now)`), `market_hours_gate.rs`, `idle_probe.rs`, `order_update_connection.rs`, `notification/service.rs`, `summary_writer.rs`, and `instance_lock.rs`.
  - Fix `.github/workflows/mutation.yml` 350m timeout by setting `CARGO_PROFILE_DEV_DEBUG: "0"`, switching to `cargo-nextest@0.9.148` (`--test-tool=nextest`), and raising weekly shards `8 -> 32` (updating `crates/common/tests/github_workflow_guard.rs` in lockstep; keeping `shell_budget_guard.rs` <= 79 lines and `tool_install_pinning_guard.rs` green).
- **Post-Quote-66 Grafana Dashboard & Doc Honesty (`deploy/grafana-cloud`, `.claude/rules/project/aws-budget.md`, `docs/claude-rules-full/project/`):**
  - Update Panel 11 `noValue` from `"NO DATA (STALE)"` to `"0 (OK — sparse >0)"` so healthy days do not false-alarm visually, close gapped `refId`s (`F`, `B`, `C`), align Panel 9 (`Minimum` + `reduceOptions`), fix stale comment counts in `cloudwatch_metric_filter_quota_guard.rs`, `error-code-alarms.tf`, `loss-group-alarms.tf`, and record honest AWS `DataTransfer-Regional-Bytes` reality (no fake cross-zone Terraform lever; `s3_gateway` already deployed).
- **Financial Test Gap Burn-Down:** Add sync `#[test]` unit + boundary tests covering all 30 `NO_TEST` entries and high-risk `NO_BOUNDARY` entries, ratcheting `.claude/hooks/.financial-test-baseline` DOWN from `155` and `.claude/hooks/.test-count-baseline` UP from `19,356`.

#### Edge Cases
- `IndicatorEngine` SMA exact window transitions at `len == sma_period`, `sma_period == 1`, `sma_period == 64`, `period == 0`, and all-NaN warmup.
- `RiskEngine` at `i32::MAX`/`i32::MIN`, `f64::MAX`, `NaN`, `±Inf`, and overflowing realized P&L.
- `OMS` off-lot partial fills, `1e308` first fill, `0.0` non-terminal reconcile, invalid-price verify verdict, `-0.0` prices, inverted `Limit` super-order modifies, and `tenant_budget_percent > 100`.
- Storage ILP mid-row error at `pending == 0`, `sender == None` > `MAX_PENDING_ROWS` (100,000 rows) overflow, `NaN`/`±Inf` batch injection, `i64::MIN` midnight nanos, corrupt `deferred_depth.tvdd`, empty sanitized contract symbols, and `dlq/replaying/` + `dlq/refused/` byte accounting.
- Telegram single-line > 4096 chars, non-ASCII phone masking, HTML special chars, and MCP directory-walk flood / hourly log rollover.

#### Failure Modes
- Any regression in file-size ratchets (`source_size_ratchet_guard.rs`) is prevented by placing new OMS/storage/candle tests in sibling test files (`crates/trading/src/oms/engine/tests/extreme_permutations_tests.rs`, `crates/trading/tests/`, `crates/storage/tests/`).
- Any regression in `mutation.yml` guard pins (`github_workflow_guard.rs`, `shell_budget_guard.rs`, `tool_install_pinning_guard.rs`, `workflow_tee_pipefail_guard.rs`) is caught by `cargo test -p tickvault-common`.
- Any hot-path allocation regression is caught by CI `DHAT Zero-Alloc` (`43/43`) and `Coverage & Perf`.

#### Test Plan
- Targeted crate tests across `tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-logs-mcp`.
- `cargo fmt --all -- --check` and `cargo clippy --all-targets -- -D warnings` on touched crates.
- All repo hooks (`plan-gate.sh`, `banned-pattern-scanner.sh`, `pub-fn-test-guard.sh`, `pub-fn-wiring-guard.sh`, `test-count-guard.sh .`, `financial-test-guard.sh .`, `secret-scanner.sh`, `data-integrity-guard.sh`, `dedup-latency-scanner.sh`).
- Full GitHub Actions CI (`All Green` + `Terraform plan`).

#### Rollback
Single PR revert (`git revert`) cleanly restores all prior behavior with zero schema, data, or EC2/AWS state migrations.

#### Observability
Fixes dead `LogCategory::Candles` / stale `LiveTicks` log streams, restores real discarded counts in `ORDER-EVT-01`, restores `tv_seal_dlq_bytes` visibility across `replaying/` and `refused/`, throttles 5 saturation log storms (adding `code =` on `IndicatorEngine` so `ErrorCoalescer` protects `errors.jsonl`), fixes Panel 11 false `"NO DATA (STALE)"` on Grafana Cloud, and unblocks weekly `Mutation Testing` shards from timing out.

---

### Wave-30 Complete-Workspace O(1) Scalability, Extreme DB/Audit/OMS/WS/Lambda Chaos, Post-Close Deploy-Order Safety & Zero Financial Gaps (`27 -> 0`) (2026-12-15)

#### Design
Six parallel read-only specialist auditors scanned all 8 Rust crates, CI workflows, scripts, Terraform, and test baselines on clean `main @ 550d414` (excluding §28-frozen `crates/trading/src/{indicator,strategy}/`). Wave-30 implements every verified CRITICAL, HIGH, and MEDIUM fix in 5 disjoint parallel implementation lanes and burns down the final 27 remaining financial test gaps to **0**:
- **Lane A (CI/Deploy Ordering, Scripts, `common`, `core`, `api`):**
  - Eliminate the post-close Quote-66 blind-window race where `deploy-aws-after-close.yml` (15:53 IST) pushes trimmed `cloudwatch-agent.json` before `terraform-apply.yml` (15:56 IST) deploys replacement sparse `> 0` filters: move `terraform-apply.yml` first post-close cron to `22 10 * * 1-5` (15:52 IST), add fail-fast scheduled market-hours/Muhurat skip in `preflight` (saving ~80 runner-min per delayed cron, strictly matching `muhurat_workflow_freeze_guard.rs`), and add Mon-Fri non-holiday/non-Muhurat `[15:52, 16:30) IST` window guard + Terraform-before-App SHA gate in `deploy-aws-after-close.yml` via `gh api --template` (0 extra `jq`, within `58/58` line budget).
  - Fix `scripts/auto-fix-drain-spill.sh:69` QuestDB 9.3.5 `301` keep-alive hang (`/exec?query=SELECT%201`), `.github/workflows/claude-triage-loop.yml:110` empty `head_commit.timestamp` on schedule/dispatch, `scripts/aws-upgrade-instance.sh` `REGION`/`IID`/`VOL_ID` validation before `eval`/SSM, and `scripts/auto-fix-refresh-instruments.sh` `mktemp` + `-K -` + `000` fallback fix (all within `shell_budget_guard.rs` ceilings).
  - `common`: guard `round_to_2dp` against `|v| >= 2^52` `f64` overflow into `±Inf`; eliminate per-stock double `to_uppercase()`, pre-pagination clones, and double full-reply JSON serialization in `operator_stock_movers_wire.rs` / `operator_movers_universe.rs`; add unit test for `covered_calendar_session_day`.
  - `core`: migrate `websocket/tls.rs:154` to `builder_with_provider(...)` (`rustls 0.23.49`-ready); fix `TokenManager::renewal_loop` counting mint-cooldown deferrals as permanent CB death + stamp `last_mint_attempt` after `generate_totp_code()`; add 48h upper plausibility bound in `load_token_cache`; add `atp`/`bid`/`ask` NaN/Inf/negative checks in `TradeSanity::check` and `is_finished() && !is_malformed()` checks in `decode_bidask_json`/`decode_greeks_json`; escape `<` (`&lt;`) in CRITICAL `BootClockSkewExceeded` and `html_escape` `failed` in `SelfTest*` (`events.rs`, keeping `<script` == 4); clear `message_id`/`explained`/`last_render_hash` on escalation (`episode.rs`); fix `SendNewFallback` `Recovering` rendering and `enable_coalescer` `Arc::try_unwrap`-before-`tokio::spawn` (`service.rs`); fix `errors.summary.md` `"unknown"` timestamp corruption, Markdown cell escaping, and `discover_jsonl_files` `is_file()` + entry cap (`summary_writer.rs`); strengthen assertion-free tests & untested `pub fn`s (`token_cache`, `totp_generator`, `ip_monitor`, `service`, `order_update_connection`, `activity_watchdog`, `master_download`, `mid_session_watchdog`).
  - `api`: O(1) 1/s atomic throttle on 401 `warn!` arms + downgrade 401/404/429/503 and drop `format!` alloc in `request_tracing` (`middleware.rs`); reuse single serialized JSON in `stock_movers.rs`; bound debug endpoint concurrency, remove 3× 30 MiB peak amplification in `read_tail`/`logs_jsonl_latest_in`, offload `cross_verify_latest` CPU work to `on_blocking_pool` (`debug.rs`); size `fno_stocks.rs` `Vec` from `content_length`; allow bounded browser clock skew (`age < -5000` + `Math.max(0, age)`) in `dashboard_page.rs` within `275` lines / `10,953` bytes; fix assertion-free test in `lib.rs`.
- **Lane B (`crates/trading` — `27 -> 0` Financial Gaps + OMS/Risk/BruteX Chaos; ZERO edits to §28-frozen `src/{indicator,strategy}/`):**
  - Bound `place_order_sliced` server response count by remaining `MAX_TRACKED_ORDERS` book capacity (eliminating `CorruptSafetyState` reboot bricking); prevent premature `OrderStatus::Traded` terminalization when `traded_qty == 0` on initial placement response; stop multi-slice `correlation_id` aliasing onto slice 0; iterate only `active_orders_iter()` in `reconcile_orders_with_aliases`.
  - Migrate `OrderCircuitBreaker` and `OrderBudget` rolling windows to monotonic `Instant` clocks (plus unconditional `half_open_probe_sent = false` in `release_probe()` and 1/s throttle on `OrderRateLimiter::report`); make `evaluate_order_readiness` fail-closed on backward clock skew.
  - Replace `TickGapTracker::pending_warn_gaps: Vec` + `O(W log W)` sort with a 48-byte `Copy` O(1) incremental top-3 aggregator and cap per-instrument `error!` storms (`detect_stale_instruments` & >90s branch).
  - Prevent `brutex_host::loader::load` from leaving live `StrategyEngine` mutated on refusal or `SwapRefused`; replace O(max) `gaps.push` enumeration in `select::pick_version` with O(1) gap ranges (preventing 16 GiB OOM on `v4294967295`); enforce per-`(key, tf)` monotonicity in `check_files::parse_candles`.
  - Close ALL **27/27** remaining `financial-test-guard.sh` gaps (`22` `api_client.rs` async methods via sync `#[test]` + `block_on_test`, `4` sync fns in `brutex_host` / `fold_warm_up` / `orphan_position_watchdog`, and #27 `StrategyInstance::reset_state` + `reset_vwap_daily`/`reset_bollinger_daily` externally in `crates/trading/tests/indicator_strategy_e2e.rs`), plus top trading assertion-free tests & untested `pub fn`s.
- **Lane C (`crates/storage` — 10 Storage Chaos Bugs + O(1) Storage Fixes + Tests):**
  - Downcast `TickIlpError` in `classify_replay_flush_failure` + typed `Own` reconnect error in `ShadowCandleWriter` (fixing permanent quarantining of valid spilled candles); pass 4 MiB/s min throughput into `RawIlpSender` so `Own` encoder meets the 45s/75s shutdown budget.
  - Add `set_marker()` + `rewind_ilp_buffer_after_error` (+ `discard_pending` guard) to ALL **13** remaining stateful ILP writers (`ws_event_audit`, `ws_connection_daily`, `feed_gap_audit`, `feed_episode_audit`, `feed_scoreboard`, `expiry_scope_audit`, `live_fill_report`, `network_rtt_session`, `tick_conservation_audit`, `table_storage_probe`, `dhan_live_crossverify`, `option_contract_1m_rest`, `tf_consistency_audit`).
  - Close Wave-28 DB-C2 `partition_archive_audit` WAL-suspension guard bypass on the `snapshot_gate` hour-path; make `SealDlqRecord` survive non-finite `f64` NDJSON round-trips; fix `AppliedWatermark::note_unapplied` top-bucket shift-wrap (`bucket_top` helper); guard all 4 `Option<f64>` fields in `host_capacity_minute.rs` with `.filter(|v| v.is_finite())`; unfreeze `AppliedWatermark` & `DeferredDepth` `persist_if_due` on backward wall-clock jumps; fix `ws_frame_spill::replay_all_with_report_guarded` `*next_kept >= consumed` & defer archiving `pending_skips` past `restore_failures`; sanitize `feed` with `sanitize_audit_string` in `build_index_constituency_expiry_sql`.
  - Eliminate lock-held `stat()` + `O(M × L)` scans in `cas_dlq.rs`, lock-held `O(N²)` disk book rewrites & per-healthy-segment reads in `ws_frame_spill/replay_retry.rs`, and blocking `std::fs`/`fsync` in `async fn S3Cold::get_to_path` (`tokio::fs`); fix top storage assertion-free tests & untested `pub fn`s.
- **Lane D (`crates/app` — O(1) Depth/Order-Runtime + `rustls` + Clock-Skew/`tv-doctor`/Live-Fill/Audit Fixes):**
  - Eliminate quadratic `O(U × C)`/`O(M × C)` scans, 20k struct clones, and 4M `String` allocs across `depth_rebalance.rs`, `depth20_layout.rs`, and `dhan_depth_universe.rs` via single-pass `CandidateIndex<'a>` / `BTreeMap` grouping.
  - Replace remaining `O(N)` `pending_paper` rebuilds in `order_runtime_live_fill.rs`, `order_runtime_tracker.rs`, and no-op unknown-order updates in `order_runtime.rs` with O(1) `sync_pending_paper_order`.
  - Fix `LiveFillChain::late_bucket` overwriting earlier late-price markers across multiple queued buckets; reject non-finite `chronyc` offsets in `infra.rs` (`parse_chronyc_tracking` + fail-closed `ClockSkewSample::exceeds`); preserve `systemctl is-active` stdout on exit code 3 + escape RFC 8259 control chars `0x00..=0x1F` in `tv_doctor.rs`; exclude log-sink-only Cluster F `OmsAlert`s from `OrderSideMsg::produces_order_audit_row` (`order_observability.rs`); migrate all 10 `rustls` `builder()` test sites; fix assertion-free tests (`order_runtime`, `dhan_order_push_observability`, `subsystem_memory`).
- **Lane E (`crates/aws-lambdas` & `crates/tickvault-logs-mcp` — O(1) Scalability, Portal SQL, Prom Sort & MCP Fixes):**
  - `operator_control.rs`: O(1) amortized FIFO `VecDeque` expiry in `AuthFailureGuard::record_failure`; fix SQL `TooLarge` detection (separate HTTP status & byte-size check without truncating trailer or triggering SIGPIPE) + `MAX_SQL_LEN` pre-quote cap (strictly within `console_embedded_shell_never_grows` ceiling); reject non-finite Prometheus values in `prom_value`/`avg_ns` and use `total_cmp` in `parse_ws_lag_rows`; add unit tests for `cap_sql_rows_with`, `qdb_console_proxy::read_capped`, and `qdb_console_front::build_sql_raw_query`.
  - `tickvault-logs-mcp/src/tools.rs`: eliminate `out.remove(0)` via stack `[u8; 1]` probe, replace double forward scan + `Vec::drain` with reverse byte scan returning slice offset in `keep_last_lines`, and parse CloudWatch SigV4 payload once.

#### Edge Cases
- `place_order_sliced` returning 5 server slices with 2 book slots free; immediate REST `orderStatus = "TRADED"` with `traded_qty == 0` followed by WS `PART_TRADED` -> `TRADED` or crash-restart; backward NTP step during `HalfOpen` probe release, `OrderBudget` rolling window, `evaluate_order_readiness`, and `AppliedWatermark`/`DeferredDepth` persistence.
- `ShadowCandleWriter::flush()` failing with `TickIlpError::Library` / `TickIlpError::Send` on both `Library` and `Own` encoders; all 13 stateful ILP writers receiving `-1` / `i64::MIN` timestamps at `pending == 0` and `pending == 1`; `AppliedWatermark::note_unapplied(u64::MAX)` collision; `SealDlqRecord` with `NaN`/`±Inf`; `round_to_2dp(f64::MAX)`.
- `BootClockSkewExceeded` Telegram HTML rendering; High/Critical episode escalation when first-page POST fails; `chronyc` returning `NaN`/`inf`; `tv-doctor --json` when `tickvault` is `failed` (exit 3) with ANSI ESC bytes; `/dashboard` with client clock lagging EC2 by 10 ms; Operator Portal SQL returning >20,482 B / >64 KiB CSV; `parse_ws_lag_rows` with `le="NaN"`; `errors.summary.md` missing timestamp (`"unknown"`) and `|`/`\r`/`\n` cells.
- Delayed GitHub cron firing mid-market or weekend; `deploy-aws-after-close.yml` running while `terraform-apply.yml` has not yet applied latest TF commit on `main`.

#### Failure Modes
- `shell_budget_guard.rs` (`WORKFLOW_RUN_LINE_BUDGET`, `AWK_JQ_BUDGET`, `CONSOLE_SHELL_SOURCES`, `SHELL_OPS_FILES`), `browser_surface_and_toolchain_guard.rs` (`SCRIPT_BUDGET`, `JS_VOLUME_BUDGET`, `JS_BYTE_BUDGET`), `muhurat_workflow_freeze_guard.rs`, `github_workflow_guard.rs`, `source_size_ratchet_guard.rs`, and `operator_boundary_indicator_strategy_guard.rs` (§28) are verified locally via `cargo test -p tickvault-common` and `cargo test -p tickvault-storage`.
- All 4 baselines (`.financial-test-baseline` `27 -> 0`, `.test-count-baseline`, `.untested-pubfn-baseline`, and `ASSERTION_FREE_BUDGET`) are ratcheted strictly to exact measured values after all 5 lanes converge.

#### Test Plan
- Crate-by-crate `cargo test` and `cargo clippy --tests -- -D warnings` across all 8 workspace crates (`CARGO_PROFILE_DEV_DEBUG=0`).
- Exact CI `Repo Guards` invocations (`banned-pattern-scanner.sh "$PWD" "$ALL_RS"`, `dedup-latency-scanner.sh "$PWD" "$ALL_RS"`, `pub-fn-test-guard.sh "$PWD" all`, `GITHUB_BASE_REF=main pub-fn-wiring-guard.sh "$PWD"`, `financial-test-guard.sh`, `test-count-guard.sh`, `data-integrity-guard.sh`, `boot-symmetry-guard.sh`, `plan-gate.sh`, `secret-scanner.sh`, `cargo fmt --all -- --check`).
- 3-agent hostile diff review before PR creation, followed by full GitHub Actions CI (`All Green` + `Terraform plan`).

#### Rollback
Single PR revert (`git revert`) restores all code, workflow, script, and baseline states with zero schema or AWS state migration.

#### Observability
Closes the post-close Quote-66 alarm blind window, fixes dropped CRITICAL BOOT-03 Telegram pages and stranded High/Critical episodes, fixes `tv-doctor` outage reporting and `/dashboard` clock-skew `UNKNOWN`, eliminates false `OMS-GAP-02` EOD mismatches for Cluster F alerts, protects `errors.summary.md` timestamps/tables, and throttles unauthenticated HTTP 401/404/429/503, `TickGapTracker`, and `OrderRateLimiter` log storms.





---

### §28.8 Narrow Lift — `IndicatorEngine` `BUG-1` O(1) Repair (2026-12-15)

**Authorization:** Operator verbatim `"yes fix and resolve evryhting dude okay?"` (2026-12-15), recorded in `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` §28.8 and `.claude/rules/project/daily-universe-scope-expansion-2026-05-27.md` prior to code edits.

#### Design
- **`crates/trading/src/indicator/types.rs`:**
  - Add O(1) bitmask `RingBuffer::push_windowed(&mut self, value: f64, window: u16) -> Option<f64>` (zero heap allocation, preserves existing `RingBuffer::push` verbatim). Reads `(write_idx.wrapping_sub(effective_window)) & MASK` *before* overwriting `data[write_idx]`, handling all windows `1..=64` (`INDICATOR_RING_BUFFER_CAPACITY`) including exact full-capacity wrap at `window == 64`.
  - Clamp `period.max(1)` in `IndicatorParams::ema_alpha` and `IndicatorParams::wilder_factor` so `period == 0` yields bounded `1.0` instead of diverging `alpha = 2.0` or `+Inf` / `NaN` poisoning.
- **`crates/trading/src/indicator/engine.rs`:**
  - Preserve `states: Vec<IndicatorState>,` and all existing `IndicatorState`/`IndicatorSnapshot` layouts verbatim.
  - Replace `state.sma_ring.push(price)` + `if state.sma_ring.len() <= sma_period` in `IndicatorEngine::update` with `sma_period = self.params.sma_period.min(INDICATOR_RING_BUFFER_CAPACITY as u16)` and `state.sma_ring.push_windowed(price, sma_period)`, skipping accumulation when `sma_period == 0`.
  - Pre-compute `atr_wilder_factor = IndicatorParams::wilder_factor(params.atr_period)` in `IndicatorEngine::new` and use it in ATR smoothing so custom `atr_period != rsi_period` is honored (bit-identical for default `14 == 14`).
  - Clamp only finite negative `bb_variance` (`<= 0.0`) to `0.0` before `.sqrt()` to guard tiny negative Welford rounding while preserving `NaN`/`±Inf` for `sanitize_nan_inf()`.
- **`crates/storage/tests/operator_boundary_indicator_strategy_guard.rs`:** Re-bless ONLY `crates/trading/src/indicator/engine.rs` and `crates/trading/src/indicator/types.rs` in `BOUNDARY_FILES`; all 10 other frozen file pins stay unchanged.
- **`crates/trading/tests/indicator_strategy_e2e.rs`:** Update `test_engine_sma_slides_window` (which previously encoded the unwrapped-ring bug `150 / 3 = 50.0`) to assert exact sliding SMA `(30 + 40 + 50) / 3 = 40.0`, and add boundary tests for `sma_period ∈ {0, 1, 3, 20, 64, 200}`, `wilder_factor(0)`, `ema_alpha(0)`, and distinct `atr_period != rsi_period`.

#### Edge Cases
- `sma_period == 0` over 1,000 ticks (returns `0.0`, `sma_running_sum` stays `0.0`).
- `sma_period == 1` across wraparound past tick 64 (always equals latest tick price).
- `sma_period == 3` and default `sma_period == 20` across ticks `1..=200` (matches brute-force sliding window mean at every tick).
- `sma_period == 64` (exact `INDICATOR_RING_BUFFER_CAPACITY`) at ticks `64, 65, 66, 128, 129, 200` (previously grew unboundedly after tick 64).
- `sma_period == 200 > 64` (clamped cleanly to 64-tick window without unbounded growth or panic).
- `IndicatorParams { ema_fast_period: 0, ema_slow_period: 0, macd_signal_period: 0, rsi_period: 0, atr_period: 0, adx_period: 0, .. }` (all finite, bounded, non-poisoned across 50 ticks).
- Distinct `atr_period: 4` vs `rsi_period: 14` (ATR reacts faster than `atr_period: 14`).

#### Failure Modes
- `operator_boundary_indicator_strategy_guard` (`3/3`), `error_code_tag_guard` (preserving the 1 allowlisted `tracing::error!` in `engine.rs`), `rule_cited_guard_exists_guard`, `assertion_free_test_ratchet`, `financial-test-guard.sh` (stays `0`), `pub-fn-test-guard.sh` (`<= 272`), `pub-fn-wiring-guard.sh`, and `banned-pattern-scanner.sh` are verified locally.

#### Test Plan
- `cargo test -p tickvault-trading`, `cargo test -p tickvault-storage --test operator_boundary_indicator_strategy_guard`, `cargo test -p tickvault-common --test error_code_tag_guard --test rule_cited_guard_exists_guard --test assertion_free_test_ratchet`, `cargo clippy -p tickvault-trading -p tickvault-storage --no-deps --tests -- -D warnings`, all CI `Repo Guards`, hostile diff review, and full GitHub Actions CI (`All Green` + `Terraform plan`).

#### Rollback
Single PR revert (`git revert`) restores `engine.rs`, `types.rs`, the §28.8 lift doc, and the prior `BOUNDARY_FILES` hashes cleanly.

#### Observability
No new alarms, log lines, or EMF metrics; preserves `tv_indicator_nan_guard_fired_total`, `tv_indicator_tick_rejected_total`, and `tv_indicator_slot_exhausted_total` untouched while preventing silent `3.2×` SMA corruption and zero-period `NaN` poisoning.


---

### Wave-31 — Zero Legacy Ratchets, Extreme Chaos Permutations & Full-Stack O(1) Hardening (2026-12-16)

**Scope:** All 8 workspace crates (`common`, `core`, `trading` non-§28 only, `storage`, `api`, `app`, `aws-lambdas`, `tickvault-logs-mcp`) plus `scripts/notify-telegram.sh`, `deploy/aws/terraform/user-data.sh.tftpl`, and `.github/workflows/{terraform-apply,postmerge-catchup,deploy-aws-after-close}.yml`. **ZERO edits** to frozen §28 paths (`crates/trading/src/{indicator,strategy}/`), IAM policies (`oidc.tf`), or S3 lifecycle rules (`main.tf`).

#### Design
- **Lane 1 (`crates/common`, `crates/core`, `crates/api`):**
  - `trading_calendar.rs` + `order_update_connection.rs`: fix `secs_until_next_market_open()` returning 24h/72h during `[09:00, 16:00)` IST and handle `chosen?` cleanly; return immediately on `sleep_secs == 0`.
  - `operator_movers_universe.rs` + `operator_stock_movers_wire.rs`: finite check on `pct` in `change_against` (preventing single extreme `prev_close` from DoSing all 1,000 movers); total `f64::total_cmp` comparator in `ordered_values`.
  - `sanitize.rs`: replace `prev_was_dash` with `out.ends_with('-')` so stripped chars (`-;-`, `-\n-`) cannot bypass SQL `--` removal.
  - `silent_swap.rs`: CAS `CLEARING_SENTINEL` in `store()` to close lock-free lost-update race against `note_packet_with`.
  - `token_manager.rs`: short-circuit `RESILIENCE-03` lock-loss in `renew_or_mint()` and stop `renewal_loop` on lock loss to prevent 60s CRITICAL SMS storms.
  - `notification/{coalescer,service,episode}.rs`: drive elapsed window/throttle/stability/GC timers from monotonic clock (`Instant`) so backward NTP steps cannot stall alerts.
  - `api/src/handlers/debug.rs` & `health.rs`: gate `logs_summary` & `spill_status_in` with `DEBUG_HEAVY_SEMAPHORE` + offload `read_text_file` UTF-8; fix `SubsystemStatus::serialize` field count `7 → 8`.
  - `assertion_free_test_ratchet.rs`: mask `ByteClass::Str` during `#[test]` / closer detection (eliminating 11 scanner false positives); fix all 63 `common`/`core`/`api` assertion-free tests and cover all 48 untested `pub fn`s.
- **Lane 2 (`crates/trading` non-§28 ONLY):**
  - `oms/engine.rs`: move downward `traded_qty` guard BEFORE `order.status` mutation + enforce `is_valid_transition`.
  - `risk/engine.rs`: enforce `MAX_PLAUSIBLE_MARK_PRICE` on `record_fill_in_segment` and trigger `MaxDailyLossExceeded` halt on non-finite unrealized P&L / running-sum overflow in `refresh_unrealized`.
  - `brutex_host/gates.rs`: reject non-finite/negative `max_param_change_fraction`, non-finite `previous.params`, and non-finite `change`.
  - `risk/tick_gap_tracker.rs`: cap `detect_timestamp_backwards_jump` insertions at `MAX_TRACKED_INSTRUMENTS`.
  - `in_mem/day_ohlc_tracker.rs`: atomic `get_or_insert_with` on first-tick insert.
  - Fix all 5 touchable `trading` assertion-free tests and cover all 23 non-§28 untested `pub fn`s (`0` touches in `indicator/` or `strategy/`).
- **Lane 3 (`crates/storage`):**
  - `tick_spill_replay.rs`: defer `held-*` / `.below-floor-lines` side-file appends until chunk commit (2xx or empty) + `pre_len` rollback + quarantine dir sync.
  - `seal_writer_task.rs`, `tick_spill_replay.rs`, `audit_spill.rs`, `cas_dlq.rs`, `wal_applied_watermark.rs`: drive DA-13b `WATERMARK_DURABILITY_LAG_SECS` and `SEAL_REPLAY_PARK_SECS` from monotonic seconds (immune to backward/forward NTP jumps).
  - `depth_persistence.rs` & `shadow_candle_writer.rs`: guard ILP v1 `column_f64` with `is_finite()` to prevent single-row HTTP 400 batch poisoning.
  - `wal_clock_step.rs`, `ws_frame_spill/replay_retry.rs`, `seal_writer_loop.rs`: `write_fresh` + atomic rename + `sync_directory(parent)`.
  - `cas_dlq.rs` & `tick_persistence.rs`: `pre_len` torn-write rollback, `sync_data` + dir sync on rotation/below-floor, coded `CAS-CAPTURE-01` logging without forgetting resume offset on open/seek errors.
  - `audit_spill.rs`: per-file chunk high-water offset preventing duplicate quarantine appends + dir sync in `quarantine()`.
  - `s3_cold.rs`, `strategy_recipe_fetch.rs`, `raw_frame_fetch.rs`: atomic sibling temp write + `sync_all` + rename + dir sync; sibling temp-dir swap; `spawn_blocking` `gunzip_to`.
  - `depth_spill_frame.rs`: bounded total resync verification budget + 4-byte magic check across window boundaries.
  - `dhan_live_crossverify_persistence.rs`, `option_contract_1m_rest_persistence.rs`, `day_repair_audit_persistence.rs`: `sanitize_ilp_symbol` (with non-empty fallback) + `sanitize_ilp_string`.
  - `index_constituency_persistence.rs` & `shadow_persistence.rs`: `off_worker` + `write_fresh` + atomic rename + dir sync for migration markers.
  - Fix all 8 non-A1 `storage` assertion-free tests and cover all 25 untested `pub fn`s.
- **Lane 4 (`crates/app` excluding `dhan_feed_stack.rs`):**
  - `infra.rs`: 5s timeout + `kill_on_drop(true)` on `chronyc`; async `is_service_reachable` resolving `(host, port)` with timeout.
  - `dhan_feed_stack/deferred_depth_pass.rs`: clear sink pending rows on failed/disk_stop/cancelled + separate `cancelled` flag + 1s cancel-aware settle slices.
  - `bin/tv_doctor.rs`: loopback-only `--metrics-url` validation + `--` + `--max-filesize`; clamp `--journal-lines` `1..=5_000`.
  - `live_fill/mod.rs`: spawn `tv-live-fill` BEFORE publishing `TAP_SLOT`/`PAPER_SLOT`; record `BootOutcome::Off` on failure.
  - `depth_rebalance.rs`: store heartbeat before post-15:40 branch + `off_worker` around `read_contract_artifact`.
  - `observability.rs`: call `set_global_recorder` BEFORE spawning exporter/tally/upkeep.
  - `order_runtime.rs`: use explicit `today_date` for `calendar.is_trading_day(d)` instead of wall-clock `is_trading_day_today()`.
  - `calendar_staleness.rs` & `depth_book_since.rs`: guard empty `parent()` (`""` -> `"."`) before `File::open(dir)?.sync_all()`.
  - `order_prewarm.rs` & `network_rtt.rs`: iterate all resolved DNS `addrs` up to `deadline`.
  - Fix all 20 non-A1 `app` assertion-free tests and cover all 44 untested `pub fn`s outside `dhan_feed_stack.rs`.
- **Lane 5 (`crates/app/src/dhan_feed_stack.rs`):**
  - Fix partial offload spawn in `LiveIngest::spawn_offload_writer` and `DepthIngest::spawn_offload_writer` so rescue spawn failure never orphans the running primary writer thread or skips final drain.
  - Strengthen `report_unfolded_wal_frames_is_silent_on_an_empty_batch` via `with_local_recorder` and cover all 25 untested `pub fn` hits in `dhan_feed_stack.rs`.
- **Lane 6 (`crates/aws-lambdas`, `crates/tickvault-logs-mcp`, `scripts/notify-telegram.sh`, `deploy/aws/terraform/user-data.sh.tftpl`, `.github/workflows/`):**
  - `tickvault-logs-mcp`: bounded `nextToken` pagination in `cloudwatch_via_sigv4` + `"truncated"` flag; `.trim()` `aws_credentials` + strict `region_ok`; cover all 44 untested `pub fn`s.
  - `aws-lambdas`: NSE-holiday gating in `hard_stop_guard::in_up_window` & `start_watchdog::is_within_operating_hours`; persist updated `line` in SSM ping-state on ceiling cut; `operator_control::firing_alarms()` `max_records(100)` + bounded pagination; `muhurat_window.rs` midnight-IST rollover `today - 1 day`; fix `logging.rs:89` assertion-free test; cover all 62 untested `pub fn`s.
  - `scripts/notify-telegram.sh` (HTML-safe + `curl -K -` within 84-line/2-jq budget), `deploy/aws/terraform/user-data.sh.tftpl` (drop unmanaged `/system` Never-Expire block + `drop_device: true` + `aggregation_dimensions` within 266-line/16KB budget), and `.github/workflows/{terraform-apply,postmerge-catchup,deploy-aws-after-close}.yml` (watch the 4 cross-crate Lambda wire files in `crates/common/src/`).

#### Edge Cases
- Stale OMS `reconcile` snapshot (`PartTraded` + `Pending/Cancelled` with `traded_qty: 0`); Order-Update WS exhaust at `08:59:59.95 IST`; `RiskEngine` `1e308` unrealized P&L overflow; `SilentSwapRegister` concurrent `store` vs `note_packet_with`; `prev_close = 1e-308` movers; `NaN` in `brutex_host::gates::sanity()`; `RESILIENCE-03` lock loss; `sanitize_audit_string("-;- DROP")`; backward & forward NTP steps across coalescer/episodes and all 4 DA-13b spill confirmers; `NaN`/`Inf` in `DepthWriter` & `ShadowCandleWriter`; partial rescue-thread spawn failure; hung `chronyd`; mid-bucket `deferred_depth_pass` failure + cancel; `tv_doctor --metrics-url --config=...`; bare filename `depth_book_since`; AAAA-first IPv4-only DNS; CloudWatch `FilterLogEvents` >1 MiB sparse log page 1; weekday NSE holiday (`2026-12-25`); 60 firing CloudWatch alarms; Muhurat `23:00 IST` midnight rollover; Quote-66 `\$62 → \$54` SSM ping-state line update.

#### Failure Modes
- Verify `operator_boundary_indicator_strategy_guard` (`3/3`, ZERO §28 touches), `shell_budget_guard`, `user_data_size_guard`, `github_workflow_guard`, `muhurat_workflow_freeze_guard`, `rust_only_guard`, `error_code_tag_guard`, `assertion_free_test_ratchet` (`106 → 3`), `pub-fn-test-guard.sh` (`271 → 0`), `financial-test-guard.sh` (`0`), `banned-pattern-scanner.sh`, `dedup-latency-scanner.sh`, `test-count-guard.sh`, and `plan-gate.sh`.

#### Test Plan
- Crate-by-crate `cargo test` and `cargo clippy --tests -- -D warnings` across all 8 workspace crates (`CARGO_PROFILE_DEV_DEBUG=0`), full `Repo Guards` suite, 3-agent hostile diff review, and full GitHub Actions CI (`All Green` + `Terraform plan`).

#### Rollback
Single PR revert (`git revert`) restores all 8 crates, workflow path filters, scripts, templates, and ratchets cleanly with zero destructive AWS or schema migration.

#### Observability
Closes the `operator_control` >20-alarm blind spot, MCP `FilterLogEvents` `nextToken` empty-result blind spot, `depth_rebalance` post-15:40 stale-heartbeat false alarm, `chronyc` hang false-GREEN clock-skew alarm, `notify-telegram.sh` HTML-400 silent alert drops, `TokenManager` `RESILIENCE-03` 60s SMS storm, `cas_dlq` silent open/seek error swallowing, and `user-data.sh.tftpl` unmanaged `/system` log group leak.

### Wave 34 (2026-12-24): live coverage gap, 2027 calendar, stock expiry roll, flaky nightly

- [x] W34-1 Late-priced stocks use every free main-feed slot, and dialed windows never slide
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/app/src/dhan_contract_universe.rs
  - Tests: test_regression_late_contracts_use_the_spot_sockets_free_slots_last, test_regression_held_dialed_spots_make_late_stocks_the_only_delta, the_late_top_up_offers_the_spot_socket_and_freezes_dialed_prices, an_unopened_connection_is_used_before_the_spot_socket, a_drifted_selection_is_refused_and_not_owed, the_attempt_before_the_hard_stop_is_the_last, test_regression_a_truncated_late_top_up_returns_its_room, returned_room_finds_its_socket_or_is_dropped, the_settle_wait_is_bounded_and_starts_over, late_prices_are_chased_after_a_midday_restart_too
- [x] W34-2 Stock options roll to the next expiry on their expiry day (scope lock 2026-12-24)
  - Files: crates/app/src/dhan_contract_universe.rs, crates/app/src/expiry_scope_check.rs
  - Tests: stock_options_roll_to_the_next_expiry_on_their_expiry_day_and_index_does_not, proptest_selector_output_always_passes_the_expiry_scope_check
- [x] W34-3 NSE 2027 holidays (circular NSE/FAOP/78112)
  - Files: config/base.toml, crates/aws-lambdas/src/nse_calendar.rs
  - Tests: test_regression_2027_weekday_holidays_are_not_trading_days, compiled_holidays_equal_config_base_toml
- [x] W34-4 Flaky ARM nightly tests wait out neighbour tests
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/aux_repeat_tests.rs
  - Tests: test_production_filter_writes_the_repeat_after_a_wal_record_loss, test_drain_main_feed_frame_folds_one_copy_of_a_backup_packet_from_two_sockets
- [x] W34-5 Saved tables to Glacier Instant after 1 day, raw recordings to Deep Archive after 120 (Quote 68, steps 1 and 2)
  - Files: deploy/aws/terraform/main.tf, crates/common/tests/aws_infra_wiring.rs
  - Tests: test_terraform_tv_cold_lifecycle_never_expires_and_tiers_down, test_terraform_cold_bucket_keeps_everything
- [x] W34-6 Raw recordings packed tighter before their gzip, read back and compared before any marker (Quote 68, step 4)
  - Files: crates/storage/src/raw_frame_pack.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/raw_frame_fetch.rs, crates/storage/src/s3_cold.rs, crates/storage/src/lib.rs, crates/common/src/config.rs, config/base.toml, crates/app/src/main.rs, crates/app/src/bin/tv_raw_unpack.rs, crates/app/src/live_fill/replay/source.rs, docs/architecture/raw-frame-pack-format.md, .github/workflows/deploy-aws.yml
  - Tests: proptest_pack_unpack_is_identity, proptest_output_is_independent_of_write_chunking, proptest_damaged_packed_input_errors_and_never_panics, every_cut_file_is_refused, golden_packed_file_still_unpacks, a_live_written_segment_packs_with_no_literal_block, a_wrong_byte_inside_a_record_is_caught_without_gzip, a_bad_read_back_writes_no_marker_and_the_prune_refuses_the_file, the_same_recording_in_the_other_form_is_reused_with_no_second_copy, different_content_still_goes_to_the_sidecar_key, a_pass_that_runs_into_the_session_stops_packing_there, a_failing_packer_falls_back_to_plain_gzip, test_gunzip_to_and_is_packed_recording_read_both_forms, test_get_bytes_capped_tells_an_archived_object_from_a_refusal, test_read_main_feed_segment_takes_a_packed_gz_and_refuses_it_half_unpacked, test_raw_frame_archive_pack_segments_defaults_off_and_base_keeps_it_off_until_the_day_proof, an_unreadable_object_in_the_other_form_waits_and_never_becomes_a_second_copy, three_hung_comparisons_mark_the_store_unreachable, a_plain_pass_asks_twice_and_then_uses_the_sidecar_key, an_object_that_can_never_be_compared_goes_to_the_sidecar_key, the_comparison_budget_is_sized_by_the_stored_object, an_object_without_a_whole_checksum_is_still_compared, test_release_builds_and_stores_the_raw_unpack_tool
  - Ships with `pack_segments = false`: the reader goes out first and no packed file is written
- [ ] W34-7 Turn the packing on, in a change of its own (`pack_segments = true` and its test), only after these are written in the rule file's "Switch" row: `real_segments_round_trip` over every segment of one recorded day with 0 differences, one healthy session of the release that has the reader, and the owner's answer on whether Brutex reads `raw-frames/`. That evening read `tv_raw_frame_upload_backlog_segments` just before 16:30; not 0 means switch it off again
  - Files: config/base.toml, crates/common/src/config.rs
  - Tests: test_raw_frame_archive_pack_segments_defaults_off_and_base_keeps_it_off_until_the_day_proof
- [x] W34-8 Fixed address, stage A1: automatic fallback live and proven while the address stays attached (Quote 68, step 3)
  - Files: crates/app/src/feed_address_proof.rs, crates/app/src/ws_audit_consumer.rs, crates/core/src/websocket/audit_drop_latch.rs, crates/aws-lambdas/src/address_check.rs, crates/aws-lambdas/src/start_watchdog.rs, crates/aws-lambdas/src/waste_check.rs, deploy/aws/terraform/main.tf, deploy/aws/terraform/variables.tf, deploy/aws/terraform/start-watchdog-lambda.tf, deploy/aws/terraform/waste-check-lambda.tf, .github/workflows/terraform-apply.yml, docs/runbooks/eip-release.md
  - Tests: proptest_refused_needs_real_failures_and_no_socket_up, test_the_real_november_and_december_failures_never_read_as_refused, test_a_connect_takes_back_refused_at_once, test_contract_sockets_refused_after_ok_read_as_refused_partial, test_a_lost_event_stops_every_later_claim, test_wait_to_retry_ends_at_once_on_a_newer_state_or_the_lane_end, test_lifecycle_audit_drops_counts_every_lost_event, test_decide_never_swaps_a_proven_or_unproven_address_in_session, test_a_proof_that_changes_before_the_attach_stops_it, test_a_partial_refusal_is_reported_and_never_acted_on, test_an_address_held_elsewhere_is_an_error_once_a_day_and_never_taken, test_sdk_associate_never_takes_an_address_over, test_without_kept_address_hides_one_address_until_its_date, the_role_can_attach_that_one_address_to_that_one_server_and_nothing_else, the_eip_attachment_is_its_own_resource_and_the_address_cannot_be_destroyed, the_rules_and_the_runbook_say_what_the_code_does

#### Design
Measured live 2026-12-24: 218 stocks priced, 23,051 contracts selected, 20,000 subscribed, 3,181 refused as "universe no longer fits" while the spot socket had 3,736 free slots; it was offered only when the first dial had already overflowed. The late top-up now offers the live contract sockets first, then connections nobody opened, and the spot socket last, and seeds what it placed into the silence detector. The attach keeps the price each underlying was dialed at and hands it to later selections, so the only new contracts are those of stocks that had no price (21 to 23 Dec: the slide refused every late stock). After review: late contracts beyond the live sockets open connections the first dial left unused, a truncated top-up returns its slots to its own socket, the attach waits up to 180 s for acknowledgements before it finishes, and a midday restart looks for prices for 15 minutes.

Fixed address (W34-8): the app turns the existing main-feed lifecycle events into one small SSM value (`ok` after a socket held 30 s, `refused` after 3 failed dials in a row over 2 minutes with none up). The start watchdog reads it every 5 minutes on weekdays and may only attach the kept address. Terraform moves the attachment to its own resource through an `import`, so AWS does not change. The detach and the release are later changes, in the order of docs/runbooks/eip-release.md.

W34-6: gzip looks back 32 KiB and misses that a contract's packet is almost its previous one. Each packet is XORed with the last packet of the same header and only the changed 2-byte pieces are stored, in columns, inside the same `.wal.gz` key. One reader takes both forms by the first bytes. zstd was refused (C code; no pure-Rust encoder with a long window) and is larger on the same files.

#### Edge Cases
Overflow day (the spot room already sits in the live list: not offered twice); a full command channel (retried, no longer reported as a capacity limit); no later real expiry (today's chain kept); index expiry day (unchanged); a year with no listed holidays (2028, still fails open and still paged by the coverage warning).

Fixed address: a proof older than this launch never counts; the address already attached (all of stage A1) means nothing is done; held by something else is an error and it is never taken; a lost reply is settled by reading back; a depth or order socket, a shutdown, or a dial that never left the app is never counted.

W34-6: torn tails, damaged stretches, older record versions, depth and order frames and unknown packet types are kept byte for byte; an empty segment; a pass that crosses 09:00; a crash between an upload and its marker with the other form on the retry; an object already in Deep Archive; a hand-gunzipped file given to the replay.

#### Failure Modes
A truncated subscribe frees its tail and its slots through the acknowledgement, and the attach now runs until it arrives (bounded at 180 s). A socket that answers `Refused` gets no room back. Connections opened for late contracts obey the 805 gate and the five-connection cap. Fewer backup copies when contracts need the slots, as the 2026-10-02 rule orders.

Fixed address: a crashed app or a failed status write gives no proof, so the kept address goes back at 08:46 to 08:57 IST, a reconnect of about 30 to 45 s before the open. Open gap: `ok` proves one main-feed socket, so if Dhan refuses the four contract sockets at about 09:09 IST the app reports `refused_partial` and nothing is attached (an automatic attach in session needs the owner's decision); a person watches 09:09 to 09:15 on the first detached morning. If Dhan refuses the account and not the address, the fallback does not help and the morning behaves as today. A stale import id makes every plan fail: read it again just before the merge.

W34-6: a packer fault stores plain gzip in the same pass; a panic in the packer would stop the app (release builds abort), none is known; a download that fails, is wrong or hangs writes no marker and, for a packed segment, no second copy, the segment stays on disk and is tried again, and the existing cold-backup page covers a lasting failure.

#### Test Plan
`cargo test -p tickvault-app`, `-p tickvault-aws-lambdas`, `-p tickvault-common`; full CI on the pull request.

#### Rollback
Revert the pull request; no schema or table change. The storage rules only move files to cheaper classes; reverting stops further moves and deletes nothing.

Fixed address: the app and Lambda code revert freely while the address is attached. The Terraform part does NOT: once applied, a plain revert destroys the attachment, so it goes with a `removed` block (docs/runbooks/eip-release.md §2). Once detached, `attach_eip = true` is the undo; never revert the app or Lambda code then.

W34-6: nothing to undo while `pack_segments` is `false`; after W34-7, set it back to `false`, packed files stay readable. Do not go back to a program older than this change if packed days must be read.

#### Observability
Existing lines carry it: `late_topped_up`, `WS-GAP-02` with a truthful cause, `contract universe resolved`, the 15:50 `expiry_scope_audit` row, `tv_calendar_coverage_days_remaining`. No new alarm.

Fixed address: app log lines `feed address proof` and `feed address status written`; Lambda log `address_check — decided` and `fixed-address fallback ready` once an hour; a failed attach uses the existing `start-watchdog-errors` alarm, a standing problem uses it once a day.



### Wave 35 (2026-12-24): fixes for the confirmed audit findings

Status of this wave: approved by the owner 2026-12-24 ("go ahead", "do everythign now dude okay?").

- [x] W35-1 Stock options survive a bad index-website morning
  - Files: crates/app/src/dhan_contract_universe.rs, crates/app/src/dhan_contract_universe/symbol_map_fallback.rs, crates/app/src/dhan_universe.rs
  - Tests: test_write_fno_underlying_set_keeps_stock_options_without_a_mapping, choose_uses_todays_mapping_whenever_it_reads, choose_prefers_todays_fno_list_to_an_earlier_mapping, choose_takes_the_newest_earlier_day_that_names_a_stock, choose_reports_unavailable_past_the_kept_days, test_refuse_unproven_prices_only_judges_an_earlier_days_map, drop_prices_outside_strikes_keeps_a_price_on_the_edge_strike, carried_spot_labels_keeps_spot_names_and_no_derivative
- [x] W35-2 Late contract refusals are counted
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/tests/late_contract_slots_tests.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/src/websocket/pool_supervisor/cov_part1_tests.rs, crates/core/src/websocket/pool_supervisor/park_notice.rs
  - Tests: test_regression_late_topup_refusals_are_counted_by_reason, the_unsubscribed_gauge_counts_unsent_and_unanswered_contracts, the_late_top_up_offers_the_spot_socket_and_freezes_dialed_prices, test_regression_an_805_park_line_says_the_app_redials_by_itself
- [x] W35-3 Start retried every 5 minutes until 09:15; capacity refusals recognised
  - Files: crates/aws-lambdas/src/start_watchdog.rs, crates/aws-lambdas/src/waste_check.rs, crates/aws-lambdas/tests/stop_window_lockstep_guard.rs, crates/common/tests/aws_infra_wiring.rs, deploy/aws/terraform/market-open-readiness-lambda.tf, deploy/aws/terraform/start-watchdog-lambda.tf, docs/error-runbooks/lambda-ops-error-codes.md
  - Tests: test_regression_sdk_capacity_refusal_is_classified, test_sdk_permission_refusal_is_not_capacity_and_names_its_code, test_is_start_retry_covers_0850_to_0915_ist_only, test_regression_every_check_until_0915_ist_starts_a_box_still_down, test_regression_refused_retry_does_not_page_again, test_regression_retry_leaves_a_box_the_first_check_started_alone, test_retry_respects_the_budget_stop_and_holiday_marker_silently, start_check_retry_slots_match_the_cron
- [x] W35-4 Liveness alarms re-arm on a late start
  - Files: crates/aws-lambdas/src/market_hours_gate.rs, crates/aws-lambdas/src/market_hours_gate/rearm.rs, crates/aws-lambdas/tests/liveness_rearm_wiring_guard.rs, deploy/aws/terraform/market-hours-liveness-alarm.tf, docs/error-runbooks/lambda-ops-error-codes.md
  - Tests: test_regression_a_box_up_after_0920_is_armed_later_in_the_session, test_armed_alarms_are_never_touched, test_a_failed_alarm_read_arms_nothing, test_not_ready_reason_window_edges, test_not_ready_reason_needs_a_running_box_with_a_known_start, test_is_rearm_only_on_a_literal_true, test_regression_the_gate_re_arms_during_the_session, test_the_gate_may_read_which_alarms_are_disarmed
- [x] W35-5 Open-position page says the true times
  - Files: .claude/triage/error-rules.yaml, crates/app/src/orphan_position_watchdog_boot.rs, crates/app/tests/orphan_position_watchdog_wiring_guard.rs, crates/core/src/notification/events.rs, crates/core/src/notification/mod.rs, crates/core/src/notification/position_check.rs, crates/core/tests/event_formatting_coverage.rs, docs/error-runbooks/phase-0-item-20-error-codes.md
  - Tests: test_regression_position_pages_carry_the_time_they_are_sent_at, test_special_session_keeps_the_same_lead_and_names_its_own_close, test_exit_advice_says_what_still_trades_and_until_when, test_wave28_orphan_watchdog_muhurat_no_double_fire_and_weekday_preceding_muhurat
- [x] W35-6 One outage is one drop in the audit
  - Files: crates/app/src/dhan_rest_stack.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/ws_audit_consumer.rs, crates/common/src/ws_event_types.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/src/websocket/pool_supervisor/outage_rows.rs, crates/storage/src/ws_connection_daily_persistence.rs, docs/error-runbooks/ws-event-audit-error-codes.md
  - Tests: test_regression_failed_redials_write_one_disconnected_row_per_outage, next_close_kind_opens_once_and_recovered_re_arms, test_regression_one_outage_with_many_failed_redials_is_one_episode, test_outage_continued_keeps_the_gap_start_and_reads_as_a_shutdown_close, the_supervisor_reports_connect_and_loss_to_the_sink
- [x] W35-7 Cleanup does not re-hash verified segments; seal catch-up at the documented rate
  - Files: crates/app/src/dhan_universe.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/seal_writer_loop.rs, crates/storage/src/seal_writer_runner.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/wal_segment_move.rs, crates/storage/src/ws_frame_spill.rs, docs/error-runbooks/ws-frame-spill-error-codes.md
  - Tests: test_regression_an_unchanged_segment_is_deleted_without_hashing_it_again, test_a_segment_without_a_matching_identity_is_still_hashed_before_delete, test_a_marker_without_a_file_identity_still_reads, test_regression_replay_keeps_its_rate_while_live_seals_are_held, test_remove_verified_wal_reuploads_a_same_size_replacement_before_deletion
- [x] W35-8 Docker commands bounded at boot; fatal boot errors reach the journal and error files
  - Files: crates/app/src/boot_fatal.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/infra.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/app/src/observability.rs, crates/app/tests/boot_fatal_before_logging.rs, docs/error-runbooks/audit-m3-error-codes.md
  - Tests: test_regression_compose_up_within_gives_up_on_a_stuck_docker, test_regression_every_host_command_in_infra_has_a_time_limit, test_write_stderr_line_names_the_code_and_the_reason, test_regression_record_returned_boot_error_writes_a_config_failure_to_the_error_files, test_regression_every_exit_before_logging_records_its_reason
- [x] W35-9 Portal: unknown is not down, buttons gated to 15:52, QuestDB restart really restarts
  - Files: crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/aws-lambdas/src/operator_control_commands.rs, crates/aws-lambdas/src/operator_control_console.html
  - Tests: test_view_reports_an_unread_box_as_unknown, test_is_capture_window_boundaries, test_data_destructive_lock_holds_outside_market_hours_edges, test_restart_questdb_calls_the_binary_only_behind_the_version_check, test_view_commands_query_live_tables_grouped_by_feed, console_html_content_pin
- [x] W35-10 Cost forecast uses the age of the figure; month checked before the kill
  - Files: crates/aws-lambdas/src/budget_digest.rs, crates/aws-lambdas/src/budget_killswitch.rs, crates/aws-lambdas/src/budget_spend.rs, crates/aws-lambdas/tests/budget_stop_latch_wiring_guard.rs
  - Tests: test_regression_forecast_divides_by_the_age_of_the_figure_not_todays_date, test_forecast_days_elapsed_known_unknown_and_month_start, test_stop_line_crossing_date_only_before_month_end, test_digest_stop_line_wording_past_future_and_absent, test_days_elapsed_at_update_counts_from_the_month_start_to_the_stamp, test_regression_a_late_notice_for_last_month_never_stops_the_box, test_a_notice_for_the_current_month_still_stops_latches_and_pages, test_an_ended_month_notice_that_cannot_be_reported_is_an_error
- [x] W35-11 Paper trading recovers from a failed safety-file write; refusal streak kept across rounds
  - Files: crates/app/src/order_runtime.rs, crates/app/tests/wave12_app_hardening.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/tick_spill_replay/refusal_streak.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/safety_snapshot.rs, crates/trading/src/risk/engine.rs, crates/trading/src/safety_state.rs, docs/error-runbooks/tick-spill-replay-error-codes.md
  - Tests: test_regression_has_write_failure_clears_on_recovery_and_publish_waits_for_backoff, test_halt_safety_state_write_failed_repeats_change_nothing_and_clear_ends_it, test_clear_safety_state_write_failed_restores_the_halt_it_covered, test_enforce_safety_writer_halt_on_disk_failure_preserves_open_orders, test_regression_a_table_wide_refusal_never_sets_aside_more_than_three_files, test_group_name_splits_by_table_and_keeps_an_odd_name_whole
- [x] W35-12 High and Critical pages retried for minutes; data-plan end read and logged
  - Files: crates/core/src/auth/data_plan_validity.rs, crates/core/src/auth/mod.rs, crates/core/src/auth/token_manager.rs, crates/core/src/auth/types.rs, crates/core/src/notification/mod.rs, crates/core/src/notification/service.rs, crates/core/src/notification/urgent_redelivery.rs, crates/core/src/notification/urgent_redelivery_tests.rs, crates/core/src/test_support.rs, crates/core/src/test_support/metric_totals.rs, docs/error-runbooks/wave-3-error-codes.md
  - Tests: test_regression_high_page_is_resent_after_the_short_ladder_and_only_once, test_regression_high_episode_first_page_is_resent_without_a_next_event, test_next_episode_message_replaces_the_waiting_page, test_low_page_keeps_the_short_ladder_only, test_long_page_keeps_every_part_after_the_first_failure_in_order, test_retimed_queue_resends_a_page_until_accepted_then_never_again, test_accepted_part_of_a_long_page_is_never_sent_again, test_spent_budget_gives_up_and_counts_each_page_once
- [x] W35-13 The morning replay no longer hides a silent subscribe from the silence checks
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/seed_step_tests.rs, crates/core/src/pipeline/tick_gap_detector.rs
  - Tests: test_regression_a_replay_never_hides_an_ignored_subscribe_from_the_silence_checks, test_forget_replayed_ticks_keeps_slots_and_the_refusal_count
- [x] W35-14 A build that never becomes ready is replaced by the last proven one, with its config and units
  - Files: .github/workflows/deploy-aws.yml, crates/app/src/bin/smoke_test.rs, crates/app/src/bin/smoke_test/deploy_backup.rs, crates/app/src/bin/smoke_test/deploy_restore.rs, crates/app/tests/host_tuning_boot_wiring_guard.rs, crates/common/tests/aws_deploy_safety_guard.rs, crates/common/tests/shell_budget_guard.rs, deploy/systemd/tickvault-holiday-gate.service, deploy/systemd/tickvault-host-tuning.service, deploy/systemd/tickvault.service, docs/runbooks/aws-deploy.md, docs/runbooks/aws-disaster-recovery.md
  - Tests: test_regression_failed_build_is_replaced_by_the_proven_binary_config_and_units, test_regression_build_dead_after_ten_minutes_never_becomes_the_last_good, test_arm_does_not_prove_files_the_running_app_never_loaded, test_first_use_or_damaged_last_good_falls_back_to_the_previous_build, test_regression_deploy_failing_before_the_restart_leaves_the_running_app_alone, test_regression_second_run_never_puts_the_crash_looping_build_back, test_restored_config_keeps_its_time_so_the_build_can_still_be_proven, test_restore_that_cannot_stage_changes_nothing
- [x] W35-15 The after-close install waits for its slot, follows the infrastructure apply, and shows red when nothing was installed
  - Files: .claude/rules/project/market-hours.md, .github/workflows/deploy-aws-after-close.yml, .github/workflows/deploy-aws.yml, .github/workflows/terraform-apply.yml, crates/common/tests/aws_deploy_safety_guard.rs, crates/common/tests/aws_infra_wiring.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/shell_budget_guard.rs
  - Tests: test_regression_after_close_run_that_starts_early_waits_for_its_window, after_close_slots_cover_every_scheduler_delay_up_to_ten_hours, test_regression_app_deploy_follows_terraform_instead_of_stopping_there, test_regression_deploy_and_terraform_wait_out_the_end_of_the_band, test_regression_no_install_starts_in_the_minutes_before_the_market, deploy_reuses_the_binaries_of_the_same_commit

#### Design
Each item is the smallest change that closes one fault a second agent confirmed in the code (Wave 34 audit, 2026-12-24). No table, endpoint, instance or order-path change. The start retry and the alarm re-arm add timer slots to Lambdas that already exist.

#### Edge Cases
Reused ids on an earlier day's symbol map (a price outside today's strikes is refused); a lost or repeated page send; a Muhurat or holiday morning; a disk that fails, recovers and fails again; a segment replaced by one of the same size.

#### Failure Modes
Every fallback logs a coded line. A check that cannot decide keeps the old, safer behaviour: hash before delete, stop on an unreadable mid-month budget notice, leave alarms as they are when their state cannot be read.

#### Test Plan
Regression tests named above; full CI on the pull request.

#### Rollback
Revert the pull request; nothing stored changes shape.

#### Observability
Local counters `tv_dhan_late_topup_refused_total{reason}` and `tv_dhan_contracts_not_subscribed`, a gauge of data-plan days left, and coded log lines. No new page, alarm, filter or EMF name.

### Wave 36 (2026-12-24): every remaining confirmed audit finding that needs no owner decision

Status of this wave: approved by the owner 2026-12-24 ("everythign eneeds to be enmtirley fixed and resolved now and today", "Yes to all three"). The numbers are the finding ids of the 2026-12-24 audit (294 confirmed).

- [x] W36-1 Helper programs: start, cost and token checks say what they really found (findings 173, 177, 178, 179, 211, 183, 100; already fixed: 181, 182, 200)
  - Files: crates/aws-lambdas/src/budget_digest.rs, crates/aws-lambdas/src/budget_spend.rs, crates/aws-lambdas/src/hard_stop_guard.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control_console.html, crates/aws-lambdas/src/start_watchdog.rs, crates/aws-lambdas/src/waste_check.rs, crates/common/tests/browser_surface_and_toolchain_guard.rs, docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md, docs/claude-rules-full/project/no-rest-except-live-feed-2026-06-27.md
  - Tests: test_regression_digest_says_how_old_the_figure_is, test_figure_age_line_hours_unknown_and_future, test_regression_guard_sdk_errors_name_the_aws_code, test_danger_zone_says_the_wipes_are_switched_off, test_regression_refused_danger_zone_click_keeps_the_server_reason, test_regression_overview_alarms_and_feeds_are_read_again_every_minute, test_regression_quick_aws_status_skips_the_database_size_walk, test_regression_latency_headline_counts_only_pools_in_use
- [x] W36-2 Late contracts go to a line with room; the closing-auction receipt says partial when it is (findings 5, 8, 10; already fixed: 26, 27, 236, 237, 28, 29, 107, 108, 253)
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/cas.rs, crates/app/src/dhan_feed_stack/cas/coverage.rs, crates/app/src/dhan_feed_stack/subscribe_reconcile_tests.rs, crates/app/src/dhan_feed_stack/tests/late_contract_slots_tests.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/app/src/subscribe_reconcile.rs, crates/storage/src/cas_persistence.rs, crates/storage/src/cas_session_audit_persistence.rs, docs/error-runbooks/cas-capture-error-codes.md
  - Tests: test_regression_classify_cas_session_verdict_with_db_needs_every_staged_row, test_regression_refine_reports_an_incomplete_overlay, test_count_until_landed_waits_for_the_rows_but_not_for_ever, test_regression_a_parked_socket_is_offered_late_contracts_last
- [x] W36-3 Database writers: refused and late rows are counted, never silent (findings 11, 13, 64, 68, 72, 73, 74, 92, 210; already fixed: 71)
  - Files: crates/api/src/handlers/cas_debug.rs, crates/api/src/handlers/speed_health.rs, crates/app/src/dhan_universe.rs, crates/app/src/index_constituency_boot.rs, crates/app/src/main.rs, crates/app/tests/alarmed_counters_are_seeded_guard.rs, crates/storage/src/audit_spill.rs, crates/storage/src/cas_persistence.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/index_constituency_persistence.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/tick_spill_replay/refusal_streak.rs, crates/storage/src/tick_torn_spill_line_tests.rs, crates/storage/tests/error_level_meta_guard.rs, crates/storage/tests/spill_rescue_sync_guard.rs
  - Tests: the_daily_writers_discard_counters_are_seeded_in_main, test_regression_probe_past_the_head_moves_on_to_reach_the_good_files, test_probed_past_head_cursor_wraps_after_the_last_file, test_regression_quarantine_reports_the_move_when_the_directory_sync_fails, test_regression_unsaved_rows_is_not_hidden_by_refolded_rows, test_regression_book_flush_due_waits_for_another_span_after_a_full_queue, test_regression_a_running_round_stops_when_the_in_session_hold_begins, test_hold_has_begun_reads_the_clock_for_a_live_view_only, test_regression_a_torn_spill_fragment_never_reads_as_a_whole_row, test_racing_spill_appends_never_add_a_torn_marker, the_drain_inline_cas_fallback_is_not_synced
- [x] W36-4 Paper orders: exits kept, limits and restarts read honestly (findings 117, 133, 123, 134, 160, 132, 136, 138, 139, 140, 141; already fixed: 129, 131)
  - Files: crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/event_loss.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/paper_rows.rs, crates/app/src/live_fill/replay/out.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/live_fill_report/build_tests.rs, crates/app/src/live_fill_report/mod.rs, crates/app/src/live_fill_report/upload.rs, crates/app/src/live_order_events_boot.rs, crates/app/src/main.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/orphan_position_watchdog_boot.rs, crates/app/tests/cov_live_fill_report.rs, crates/app/tests/http_client_fallback_guard.rs, crates/core/src/notification/events.rs, crates/storage/src/live_fill_report_persistence.rs, docs/error-runbooks/http-client-error-codes.md, docs/error-runbooks/live-fill-report-error-codes.md, docs/error-runbooks/phase-0-item-20-error-codes.md
  - Tests: test_regression_counters_report_orders_past_the_intent_sink, test_event_row_loss_new_note_on_counts_per_day, test_note_event_rows_lost_shows_in_event_rows_lost_on, test_regression_counter_publisher_publish_exports_every_chain_loss_kind, test_hand_off_wait_us_is_sent_minus_handed_off, test_regression_a_rebuilt_day_never_takes_its_reason_from_todays_boot, test_regression_lost_event_rows_are_never_complete_or_green, test_quarantined_files_on_counts_the_days_files_only, test_regression_write_report_files_never_leaves_two_builds_in_a_complete_folder, test_regression_market_close_sweep_closes_more_orders_than_the_rate_limit, test_regression_sent_row_carries_the_hand_off_wait_us, test_regression_exit_waits_out_a_failed_safety_write_retry_live_fill_exits, test_regression_degraded_fetch_failed_message_escapes_an_html_error_body, test_regression_every_open_position_is_named_in_the_log, test_regression_build_positions_http_client_never_follows_a_redirect, every_order_api_client_site_refuses_redirects
- [x] W36-5 Installs refuse a failed commit and the last minutes before the market; nightly red lanes open an issue (findings 221, 217, 287, 245, 222, 223, 248, 290, 148, 277, 187, 212; already fixed: 207, 215, 216)
  - Files: .github/CODEOWNERS, .github/dependabot.yml, .github/workflows/claude-mobile-command.yml, .github/workflows/dep-freshness-nightly.yml, .github/workflows/deploy-aws.yml, .github/workflows/emergency-fs-recover.yml, .github/workflows/mutation.yml, .github/workflows/postmerge-catchup.yml, crates/aws-lambdas/src/telegram_webhook.rs, crates/aws-lambdas/src/telegram_webhook/resend.rs, crates/common/tests/aws_deploy_safety_guard.rs, crates/common/tests/aws_infra_wiring.rs, crates/common/tests/emergency_recovery_state_guard.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/live_fill_logs_iam_guard.rs, crates/common/tests/muhurat_workflow_freeze_guard.rs, crates/common/tests/postmerge_catchup_trading_day_guard.rs, crates/common/tests/shell_budget_guard.rs, crates/common/tests/tickvault_logs_mcp_guard.rs, deploy/aws/terraform/main.tf, deploy/aws/terraform/oidc.tf, deploy/aws/terraform/telegram-webhook-lambda.tf, docs/architecture/aws-indices-only-locked-architecture.md, docs/claude-rules-full/project/merge-gate-lock-2026-07-04.md, docs/error-runbooks/lambda-ops-error-codes.md, scripts/aws-upgrade-instance.sh, scripts/mcp-servers/tickvault-logs-launch.sh
  - Tests: test_regression_post_until_accepted_delivers_after_a_short_telegram_fault, test_retry_after_secs_is_the_wait_telegram_asked_for, test_can_be_resent_stops_at_a_final_refusal_and_at_the_deadline, test_resend_deadline_window_fits_the_lambda_timeout, test_regression_a_commit_whose_own_all_green_failed_is_not_deployed, test_regression_emergency_recovery_retries_a_refused_connection_and_a_failed_key_push, test_regression_mobile_command_without_write_gets_a_read_only_token, test_regression_every_merge_gets_its_own_mutation_run, test_regression_scheduled_lanes_that_end_red_open_an_issue, test_regression_strategy_recipes_are_read_only_for_the_box, test_regression_resize_script_refuses_a_muhurat_date_and_an_unreadable_calendar
- [x] W36-6 Telegram relay re-reads its key after a change; helper messages say the true state (findings 281, 282, 283, 185, 278, 175; already fixed: 174, 176, 180)
  - Files: crates/aws-lambdas/src/hard_stop_guard.rs, crates/aws-lambdas/src/muhurat_window.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/qdb_console_front.rs, crates/aws-lambdas/src/telegram_webhook.rs, crates/aws-lambdas/src/telegram_webhook/credentials.rs, crates/aws-lambdas/src/telegram_webhook/relay_tests.rs, crates/aws-lambdas/tests/muhurat_window_wiring_guard.rs, crates/core/tests/telegram_lambda_house_style_guard.rs, deploy/aws/terraform/operator-control-lambda.tf, docs/error-runbooks/lambda-ops-error-codes.md
  - Tests: test_regression_last_months_figure_is_not_paged_as_a_failed_cost_check, test_reworded_ping_reason_every_case, test_is_muhurat_date_raw_covers_the_whole_ist_date, test_regression_wipe_cannot_be_switched_on_while_it_skips_market_tables, test_regression_relay_failure_is_not_reported_as_box_offline, test_regression_unreadable_key_store_is_not_reported_as_a_wrong_key, test_regression_stale_cookie_after_a_key_rotation_is_deleted_on_the_first_401, test_regression_request_log_says_who_asked_how_long_and_what_came_back, test_current_credentials_are_read_again_after_the_time_limit, test_reread_credentials_replaces_fresh_values, test_a_hung_reread_falls_back_to_the_last_values, test_credentials_refused_only_for_a_refused_token_or_chat, test_regression_a_rotated_token_is_read_again_and_the_page_still_goes_out, test_a_rate_limit_never_reads_the_credentials_again, the_operator_portal_receives_the_sessions_and_holds_that_date
- [x] W36-7 Frame log and candle files: crash windows, unreadable files and same-day skipped frames (findings 268, 61, 62, 63, 56, 58, 50, 53, 54, 55, 41, 66, 52, 89, 90, 227, 270; already fixed: 49, 86)
  - Files: CLAUDE.md, crates/app/src/evening_drain.rs, crates/app/src/instrument_snapshot_upload.rs, crates/app/src/live_fill_report/upload.rs, crates/common/src/session_window.rs, crates/storage/src/boot_log_defer.rs, crates/storage/src/lib.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/seal_absorption.rs, crates/storage/src/seal_spill_ledger.rs, crates/storage/src/seal_writer_runner.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/shadow_candle_writer.rs, crates/storage/src/wal_applied_watermark.rs, crates/storage/src/wal_auto_resume.rs, crates/storage/src/wal_clock_step.rs, crates/storage/src/wal_deferred_depth.rs, crates/storage/src/wal_suspension_watcher.rs, crates/storage/src/wal_unapplied_ranges.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/ws_frame_spill/full_disk.rs, crates/storage/src/ws_frame_spill/tests/l10_tests.rs, crates/storage/tests/chaos_combined_wal_clock_crash.rs, crates/storage/tests/chaos_ws_frame_wal_disk_io_failure.rs, crates/storage/tests/muhurat_candle_writer_window.rs
  - Tests: test_bucket_holds_second_of_day_at_both_edges, test_bucket_holds_muhurat_open_is_false_on_an_ordinary_day, test_log_now_or_after_init_keeps_a_line_until_write_deferred_lines, test_kept_lines_are_bounded, test_regression_boot_bind_lines_are_deferred, test_regression_unreadable_old_files_do_not_block_newer_ones, test_quiet_since_accepts_a_time_left_ahead_by_a_clock_set_back, test_holds_less_than_only_for_a_recorded_less_full_copy, test_regression_alternating_bar_times_share_one_disk_probe, test_regression_staged_spill_file_is_streamed_in_batches, test_regression_torn_tail_left_by_a_crash_is_counted_by_the_boot_drain, test_regression_dead_lettered_original_never_replaces_an_amend_archived_mid_session, test_keep_copies_fuller_than_dead_letters_skips_a_file_with_a_refused_seal, test_regression_s1_summary_is_written_when_the_watcher_confirms_the_file, test_refund_unsent_gives_back_only_the_last_attempt, test_first_give_up_is_true_once_per_episode, test_regression_a_rejected_marks_file_is_still_kept_after_a_quick_restart, test_persist_if_dirty_writes_only_a_changed_table, test_exec_resume_tells_a_refused_connection_from_an_answer, test_regression_span_has_unapplied_mark_counts_frames_shed_today, test_regression_flush_waiting_for_space_loses_no_byte_on_a_full_disk, test_flush_waiting_for_space_gives_up_on_a_stop_or_another_error, test_sync_wal_dir_reports_only_a_real_failure, test_flush_waiting_for_space_and_sync_wal_dir_are_wired, test_regression_high_water_probe_reads_every_record_of_a_segment, test_regression_a_corrupt_sequence_never_seeds_the_counter, test_first_frame_seq_refuses_a_corrupt_first_record, s3_regression_crash_after_the_first_range_from_an_empty_set_still_replays_it
- [x] W36-8 Contract lists: renamed companies and bad files are named, never dropped silently (findings 101, 93, 103, 104, 102, 274, 275, 257, 258, 259, 260)
  - Files: .claude/plans/active-plan-feed-hardening.md, .claude/rules/project/no-rest-except-live-feed-2026-06-27.md, crates/app/src/contract_name_repair_boot.rs, crates/app/src/dhan_contract_universe.rs, crates/app/src/dhan_contract_universe/symbol_map_fallback.rs, crates/app/src/dhan_live_crossverify.rs, crates/app/src/dhan_live_crossverify_boot.rs, crates/app/src/dhan_universe.rs, crates/core/src/instrument/master_csv.rs, crates/storage/src/archive_quiesce.rs, crates/storage/src/contract_name_repair.rs, crates/storage/src/dhan_live_crossverify_persistence.rs, crates/storage/src/index_constituency_persistence.rs, crates/storage/tests/wave30_storage_chaos_tests.rs, docs/claude-rules-full/project/no-rest-except-live-feed-2026-06-27.md, docs/error-runbooks/dhan-live-crossverify-error-codes.md
  - Tests: test_regression_a_day_without_its_name_files_does_not_end_clean, test_add_master_tickers_prices_a_renamed_stock_by_dhans_ticker, test_vendor_tape_is_short_when_it_stops_part_way_through_the_day, test_xverify_http_timeout_secs_never_cuts_the_live_read_short, test_past_day_is_settled_only_by_the_missing_historical_proof, test_ntm_list_joined_decides_whether_a_refused_join_still_writes_spots, test_master_not_published_on_names_an_old_or_unknown_file, test_expiry_exemptions_cover_failed_lists_and_unresolved_members, test_blank_rows_left_sums_the_tables_and_never_guesses_zero, test_build_index_constituency_expiry_sql_keeps_a_failed_lists_members
- [x] W36-9 Price lines and the one-computer lock: slow answers, late writes and clean stops (findings 4, 3, 95, 9, 153, 154, 155, 157, 7, 14, 17, 18, 16, 19, 20, 106; already fixed: 96)
  - Files: .claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md, .claude/triage/error-rules.yaml, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/dhan_universe.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/main.rs, crates/aws-lambdas/src/telegram_webhook.rs, crates/core/src/instance_lock.rs, crates/core/src/instrument/master_csv.rs, crates/core/src/parser/dispatcher.rs, crates/core/src/parser/order_update.rs, crates/core/src/websocket/connection.rs, crates/core/src/websocket/connection/peer_words.rs, crates/core/src/websocket/order_update_connection.rs, crates/core/src/websocket/order_update_connection/unreadable_frames.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/src/websocket/pool_supervisor/cas.rs, crates/core/src/websocket/pool_supervisor/topup_audit.rs, crates/core/tests/adversarial_order_update_properties.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/tests/capacity_and_exit_tests.rs, deploy/aws/terraform/live-lane-alarms.tf, docs/architecture/websocket-complete-reference.md, docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md, docs/error-runbooks/cas-capture-error-codes.md, docs/error-runbooks/dual-instance-lock-2026-07-04.md, docs/error-runbooks/order-update-events-error-codes.md
  - Tests: test_regression_renew_instance_lock_until_stop_ends_the_settle_early, test_regression_parse_detailed_master_reports_the_rows_it_skipped, test_first_sighting_is_true_once_per_code, test_regression_note_unknown_main_feed_packet_marks_a_new_code, test_regression_blank_hides_identity_gets_a_verdict, peer_text_keeps_the_words_and_never_a_token, text_messages_are_logged_first_then_at_powers_of_two, test_regression_refused_upgrade_body_is_read, test_regression_the_read_path_reports_what_the_peer_said, test_regression_auth_error_code_reads_a_number_and_an_error_type, test_excerpt_due_logs_the_first_hundred_then_powers_of_two, test_regression_binary_as_text_reads_json_and_counts_the_rest, test_regression_note_oversize_read_error_counts_only_a_capacity_refusal, test_regression_subscribe_cas_overlay_sends_the_unsent_tail_once_more, budget_outcome_is_held_only_when_nothing_was_cut, topup_reason_names_every_outcome, emit_topup_runs_once_per_topup_before_the_answer, test_regression_a_late_topup_batch_stays_in_the_guard, test_regression_a_topup_whose_last_batch_is_late_is_held, test_regression_traded_without_quantity_is_flagged_and_still_recovers
- [x] W36-10 Start-up: early lines kept, short outages ridden out, checks at their true times (findings 232, 242, 51, 88, 163, 235, 198, 203, 233, 234, 292; already fixed: 231)
  - Files: crates/app/src/boot_fatal.rs, crates/app/src/boot_log_capture.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/infra.rs, crates/app/src/lib.rs, crates/app/src/log_write_errors.rs, crates/app/src/main.rs, crates/app/src/market_ram_store_boot.rs, crates/app/src/observability.rs, crates/app/tests/boot_fatal_before_logging.rs, crates/app/tests/cov_feed_scoreboard_boot.rs, crates/core/src/notification/mod.rs, crates/core/src/notification/service.rs, crates/core/src/notification/strict_init_retry.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/seal_writer_loop.rs, crates/storage/src/seal_writer_runner.rs, deploy/aws/terraform/error-code-alarms.tf, deploy/systemd/tickvault.service, docs/error-runbooks/wave-2-error-codes.md, docs/error-runbooks/ws-frame-spill-error-codes.md, docs/runbooks/aws-docker-daemon-dead.md, docs/runbooks/dual-feed-scoreboard.md, docs/runbooks/troubleshooting.md
  - Tests: test_flush_logs_after_failed_boot_and_send_alerts_before_refusing_boot_return, test_start_early_log_and_stop_early_log_hold_coded_lines_with_their_fields, test_early_lines_past_the_limit_are_counted_not_kept, test_regression_write_early_lines_reaches_the_real_subscriber_and_logging_is_on, test_regression_failed_log_lines_counts_lines_a_full_disk_refused, test_a_line_refused_whole_adds_no_blank_line, test_counted_writer_on_a_real_log_thread_counts_what_the_library_does_not, test_regression_fold_catchup_days_is_zero_while_the_fold_is_off, test_regression_publish_log_drop_counters_counts_lines_a_full_disk_refused, test_regression_early_lines_are_held_from_the_config_load_to_the_subscriber, test_regression_a_refused_boot_waits_for_its_page_and_its_log_lines, test_regression_log_scoreboard_skip_tells_an_unconfigured_session_day_from_a_closed_one, test_regression_shutdown_flush_waits_for_a_page_already_being_sent, test_wait_until_idle_ends_with_the_last_send_or_at_the_limit, test_regression_initialize_strict_with_retry_outlives_a_two_minute_outage, test_a_lasting_outage_still_refuses_the_boot_inside_the_budget, test_a_first_success_waits_for_nothing, test_regression_a_pressure_pass_begun_before_0900_stops_when_the_window_closes, test_upload_pass_gate_reads_the_clock_for_every_file, test_escalation_seals_lost_moves_with_every_counted_loss, test_regression_seals_dropped_and_seals_dropped_below_floor_count_rescue_losses
- [x] W36-11 Candles and risk: limits checked, edges tested (findings 125, 116, 144, 226, 115; already fixed: 118, 126, 127)
  - Files: .claude/plans/active-plan-audit-2026-10-20.md, crates/app/src/order_observability.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/order_runtime_tracker.rs, crates/common/tests/hot_path_no_blocking_guard.rs, crates/core/src/notification/events.rs, crates/storage/src/strategy_recipe_fetch.rs, crates/trading/src/brutex_host/loader.rs, crates/trading/src/brutex_host/manifest.rs, crates/trading/src/brutex_host/tests.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/types.rs, crates/trading/src/risk/engine.rs, crates/trading/tests/seal_no_fetch_guard.rs, docs/error-runbooks/order-readiness-error-codes.md
  - Tests: test_regression_exit_refused_by_a_failed_safety_write_is_sent_after_it, test_regression_restart_never_compares_with_a_refused_snapshot, test_verify_files_checks_only_the_named_files, test_regression_record_fill_after_a_close_never_uses_the_old_mark
- [x] W36-12 Login and phone pages: failures named, skipped SMS counted (findings 149, 150, 151, 47, 162, 164, 195; already fixed: 193, 45, 159, 161)
  - Files: .claude/rules/project/gap-enforcement.md, .claude/triage/error-rules.yaml, crates/app/src/dhan_rest_stack.rs, crates/app/src/tf_consistency_boot.rs, crates/aws-lambdas/src/dhan_token_minter.rs, crates/common/src/constants.rs, crates/core/src/auth/dhan_token_publisher.rs, crates/core/src/auth/secret_manager.rs, crates/core/src/auth/token_manager.rs, crates/core/src/auth/totp_generator.rs, crates/core/src/notification/events.rs, crates/core/src/notification/position_check.rs, crates/core/src/notification/service.rs, crates/core/tests/event_formatting_coverage.rs, crates/core/tests/telegram_body_format_guard.rs, crates/trading/src/orphan_position_watchdog.rs, docs/error-runbooks/phase-0-item-20-error-codes.md, docs/error-runbooks/wave-3-error-codes.md
  - Tests: test_regression_dhan_rest_rate_limited_wait_secs_clears_the_limit_once, test_regression_ssm_failure_text_names_the_code_and_never_the_token, test_regression_ssm_failure_text_names_the_aws_code_and_never_the_value, test_is_parameter_not_found_only_for_a_missing_parameter, test_regression_fetch_dhan_access_token_retries_a_failed_read, test_regression_renew_or_mint_retries_once_with_the_next_totp_code, test_renew_or_mint_sends_at_most_two_logins, test_totp_refused_by_dhan_needs_dhans_own_verdict, test_regression_first_login_returns_a_rate_limit_at_once, test_is_mint_rate_limited_reads_only_our_own_prefix, test_first_login_waits_for_the_next_totp_step_between_codes, test_fresh_code_wait_secs_waits_only_when_the_code_is_nearly_spent, test_next_code_wait_secs_always_reaches_a_new_step, test_wait_for_code_and_take_code_waits_record_each_wait_once, test_code_life_rule_matches_the_scheduled_minter, test_clock_12h_wraps_at_midnight_and_drops_the_seconds, test_regression_count_skipped_sms_counts_only_urgent_copies_when_unavailable, test_a_skipped_sms_copy_is_counted_on_the_page_and_the_episode_path
- [x] W36-13 Daily checks and archives: late, partial and failed runs are told apart (findings 262, 37, 76, 97, 114, 158, 194, 230, 244, 263, 265, 266, 273)
  - Files: crates/app/benches/support/full_frame_fixture.rs, crates/app/src/bin/smoke_test.rs, crates/app/src/boot_helpers.rs, crates/app/src/depth_switch.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/disk_pressure_boot.rs, crates/app/src/ensure_questdb.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/main.rs, crates/app/src/spot_price_store.rs, crates/app/src/tf_consistency_boot.rs, crates/app/src/tf_consistency_readiness.rs, crates/app/src/tf_consistency_readiness_tests.rs, crates/app/src/tick_conservation.rs, crates/app/src/ws_audit_consumer.rs, crates/app/src/ws_connection_rollup.rs, crates/app/tests/bin_subprocess_reports.rs, crates/app/tests/cov_feed_scoreboard_boot.rs, crates/app/tests/cov_tf_consistency_readiness.rs, crates/common/src/feed_blame.rs, docs/error-runbooks/dual-feed-scoreboard-error-codes.md, docs/error-runbooks/dual-instance-lock-2026-07-04.md, docs/error-runbooks/tf-consistency-error-codes.md, docs/runbooks/dual-feed-scoreboard.md
  - Tests: smoke_gate_reads_the_production_settings, test_http_date_drift_secs_reads_a_real_date_header, test_layered_production_config_loads_and_validates, publish_switched_off_never_claims_a_steering_age, test_parse_instance_id_accepts_only_an_instance_id, test_regression_contended_polls_never_escalate_below_emergency, test_scoreboard_row_ts_secs_of_day_ist_keeps_the_stamp_of_older_days, test_flush_failed_note_says_lost_only_when_the_app_is_stopping, test_regression_pool_close_rows_are_blamed_from_their_reason, test_regression_wait_for_episode_rows_applied_never_trusts_a_lagging_table, smoke_fails_on_a_broken_production_file, test_regression_scoreboard_counts_both_tick_tables, test_regression_scoreboard_never_completes_over_a_lagging_tick_table, test_tf_consistency_readiness_wait_today_without_progress_is_never_final, test_tf_consistency_readiness_wait_uses_a_sweep_that_finishes_while_waiting, test_classify_episode_with_reason_reads_the_pool_cause
- [x] W36-14 Safe storage: uploads, clean-up and audit tables (findings 77, 78, 79, 80, 82, 83, 84, 269, 12, 87, 225, 205, 206, 285)
  - Files: crates/app/src/brutex_export_boot.rs, crates/app/src/main.rs, crates/storage/src/cas_dlq.rs, crates/storage/src/contract_name_repair.rs, crates/storage/src/host_capacity_minute.rs, crates/storage/src/host_capacity_minute/coverage.rs, crates/storage/src/host_capacity_minute/coverage_tests.rs, crates/storage/src/hot_path_telemetry.rs, crates/storage/src/oom_monitor.rs, crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/copy_order.rs, crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/partition_archive/drop_settle.rs, crates/storage/src/partition_archive/sliced_export.rs, crates/storage/src/partition_archive/snapshot_gate.rs, crates/storage/src/partition_archive/stub_integration_tests/daily_export_stub_tests.rs, crates/storage/src/partition_archive/stub_integration_tests/unsigned_payload_stub_tests.rs, crates/storage/src/s3_cold.rs, crates/storage/tests/chaos_disk_full_ulimit.rs, docs/error-runbooks/hot-path-stall-error-codes.md, docs/error-runbooks/wave-4-error-codes.md
  - Tests: test_wal_wait_open_ends_with_the_soft_wait_or_the_force, test_streak_stopped_file_never_regrows_its_below_floor_lines, test_day_verdict_counts_ticks_lost_first_seen_in_the_minute_after_the_session, test_take_missed_names_a_rate_limited_stall_and_its_length, test_starting_baseline_reports_the_kill_that_took_the_previous_process, test_slice_memory_events_path_is_the_cgroup_above_the_unit, test_unsorted_first_copies_record_contains_and_forget, test_copy_cause_and_copy_detail_name_the_unsorted_exports, test_drop_activity_sql_matches_the_drop_statement, test_drop_got_no_answer_only_after_the_request_was_sent, test_stale_object_outcome_reports_a_refused_delete, test_read_wal_rows_retried_and_the_recount_survive_one_busy_moment, test_recheck_and_drop_unquiesced_never_retries_the_recount, test_export_stops_for_a_lagging_wal_while_the_wait_is_open, test_retry_after_a_disk_stop_exports_nothing_while_the_disk_stays_short, test_retry_after_a_withheld_drop_keeps_the_first_copys_row_order, test_settle_unanswered_drop_waits_until_the_drop_ended, test_put_if_absent_outlasts_the_clients_read_timeout, test_put_read_timeout_secs_grows_with_the_body_in_few_steps
- [x] W36-15 Candles held back after a mid-day start are logged; the lowest price is exact (findings 249, 229, 39, 40, 43, 119)
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/withheld_bars.rs, crates/trading/src/candles/aggregator_cell.rs, crates/trading/src/candles/live_candle_state.rs, crates/trading/src/candles/low_counter.rs, crates/trading/src/candles/mod.rs, crates/trading/src/candles/multi_tf_aggregator.rs, crates/trading/src/candles/multi_tf_aggregator_l3_tests.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/reconciliation.rs, crates/trading/src/oms/types.rs, crates/trading/tests/fold_golden_digest.rs, docs/architecture/brutex-strategy-contract.md, docs/error-runbooks/order-readiness-error-codes.md
  - Tests: test_regression_judge_reports_live_held_back_bars_as_they_double, test_judge_a_clean_day_writes_nothing, test_observe_and_since_read_the_folds_own_total, test_note_counts_only_new_later_trade_seconds, test_note_fires_once_at_the_limit_and_starts_over, test_note_an_accepted_packet_ends_the_run, test_regression_a_bar_opened_by_a_stale_packet_closes_where_every_frame_closes, test_the_first_accepted_packet_takes_over_a_bar_a_stale_one_opened, test_a_stale_opened_first_bar_never_closes_at_yesterdays_close, test_regression_a_counter_that_stays_low_is_re_anchored, test_withheld_bars_total_counts_bars_held_back_live, test_regression_the_1980_marker_proves_no_trade_yet, test_regression_positions_reply_with_a_null_option_type_parses, test_null_quantity_or_id_in_a_position_is_refused, test_order_holding_and_trade_labels_accept_null_but_quantities_do_not
- [x] W36-16 Documents and comments match the code (first part) (findings 6, 70, 81, 276, 166, 168, 67, 91, 113, 137, 152, 186, 219, 241, 252, 271, 284, 294)
  - Files: .claude/hooks/data-integrity-guard.sh, .claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md, CLAUDE.md, crates/api/src/lib.rs, crates/api/src/middleware.rs, crates/api/tests/wave12_api_hardening.rs, crates/app/src/bin/tv_doctor.rs, crates/app/src/day_repair/mod.rs, crates/app/src/dhan_feed_stack/deferred_depth_pass.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/taint.rs, crates/app/src/live_fill/timing.rs, crates/app/src/main.rs, crates/common/src/constants.rs, crates/common/tests/data_integrity_guard_behavior.rs, crates/core/src/auth/dhan_token_publisher.rs, crates/core/src/auth/mid_session_watchdog.rs, crates/core/src/auth/token_cache.rs, crates/core/src/auth/token_manager.rs, crates/storage/src/cas_persistence.rs, crates/storage/src/contract_name_repair.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/depth_spill_frame.rs, crates/storage/src/depth_stage_golden_tests.rs, crates/storage/src/depth_stage_oracle_tests.rs, crates/storage/src/feed_aux_repeat.rs, crates/storage/src/held_days.rs, crates/storage/src/partition_archive/stub_integration_tests/tg4_export_contention_tests.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/shadow_candle_writer.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/wal_auto_resume.rs, crates/storage/src/ws_frame_spill.rs, crates/trading/src/candles/tf_index.rs, deploy/aws/terraform/budget-guards.tf, deploy/aws/terraform/live-lane-alarms.tf, docs/architecture/websocket-complete-reference.md, docs/audits/2026-10-alarm-review.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md, docs/claude-rules-full/project/websocket-connection-scope-lock.md, docs/runbooks/aws-access-from-anywhere.md, docs/runbooks/websocket-offhours-disconnects.md, scripts/questdb-tunnel.sh
  - Tests: test_inflight_limit_counts_each_route_separately, select_metrics_keeps_nonzero_loss_series_wherever_they_are_and_counts_the_rest, select_metrics_says_how_many_lines_the_limit_cut, every_price_corruption_check_blocks_its_own_bad_line, clean_exempted_and_test_only_lines_pass
- [x] W36-17 Odd message sizes and unknown message types are named (findings 21, 22, 23, 32, 33, 34, 36, 38, 59, 111, 239, 251, 254; already fixed: 30)
  - Files: crates/app/src/candle_ddl_boot.rs, crates/app/src/depth_book_since.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/catchup_stop.rs, crates/app/src/dhan_feed_stack/deferred_depth_pass.rs, crates/app/src/dhan_feed_stack/feed_time_page.rs, crates/app/src/dhan_feed_stack/frame_tally_tests.rs, crates/app/src/dhan_feed_stack/replay_pace.rs, crates/app/src/dhan_feed_stack/silence_sweep.rs, crates/app/src/dhan_feed_stack/tests/late_contract_slots_tests.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/app/src/dhan_feed_stack/wire_drift.rs, crates/app/src/dhan_live_universe.rs, crates/app/src/main_feed_backup.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/ws_frame_spill/tests/k2_tests.rs, crates/storage/tests/error_level_meta_guard.rs, docs/architecture/websocket-complete-reference.md, docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md, docs/claude-rules-full/project/websocket-connection-scope-lock.md
  - Tests: test_regression_forget_depth_book_since_makes_the_next_boot_record_its_own, test_ensure_book_table_before_dial_retries_only_a_failed_create, test_regression_settle_frameless_pass_retires_only_the_segments_it_names, test_regression_persist_one_writes_the_hold_before_the_latch, test_regression_wal_replay_pace_until_on_is_unpaced_inside_a_muhurat_session, test_budget_near_muhurat_only_ever_shortens, test_muhurat_today_is_none_without_a_calendar, test_regression_never_ticked_growth_after_the_page_is_logged_once, test_regression_note_length_mismatch_names_each_code_and_stamp_once, test_note_length_mismatch_is_bounded_by_the_table, test_regression_note_abandoned_logs_at_powers_of_two, test_regression_is_ahead_of_receipt_packet_never_blocks_the_honest_ones, test_regression_persist_and_publish_backup_set_counts_a_failed_save
- [x] W36-18 Documents and comments match the code (third part) (findings 15, 85, 44, 204, 35, 60, 75, 110, 128, 147, 172, 213, 228, 247, 267, 279, 293)
  - Files: .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md, .claude/rules/project/no-rest-except-live-feed-2026-06-27.md, .claude/rules/project/websocket-connection-scope-lock.md, .github/workflows/chaos-nightly.yml, CLAUDE.md, SECURITY.md, crates/api/src/handlers/dashboard_page.rs, crates/api/src/handlers/fno_stocks.rs, crates/app/src/bin/tv_guarantees.rs, crates/app/src/brutex_export_boot.rs, crates/app/src/depth200_candidates.rs, crates/app/src/depth_rebalance.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/close_seal.rs, crates/app/src/dhan_feed_stack/feed_time_page.rs, crates/app/src/dhan_feed_stack/mid_session_exit.rs, crates/app/src/dhan_live_crossverify.rs, crates/app/src/dhan_live_crossverify_boot.rs, crates/app/src/expiry_scope_check.rs, crates/app/src/main.rs, crates/app/src/tick_conservation.rs, crates/app/tests/bin_subprocess_reports.rs, crates/aws-lambdas/src/market_open_readiness.rs, crates/common/src/constants.rs, crates/common/src/session_window.rs, crates/core/src/websocket/order_update_connection.rs, crates/core/src/websocket/order_update_connection_run_loop_cov_tests.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/ltt_correction.rs, crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/shadow_candle_writer.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/tests/wave_2d_s3_lifecycle_guard.rs, crates/trading/src/brutex_host/manifest.rs, crates/trading/src/brutex_host/tests.rs, crates/trading/tests/restart_differential.rs, deploy/aws/s3-lifecycle-audit-tables.json, deploy/aws/terraform/app-alarms.tf, deploy/aws/terraform/order-side-alarms.tf, docs/architecture/brutex-strategy-contract.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/dhan-rest-only-noise-lock-2026-07-14.md, docs/claude-rules-full/project/no-rest-except-live-feed-2026-06-27.md, docs/claude-rules-full/project/websocket-connection-scope-lock.md, docs/error-runbooks/dhan-feed-time-error-codes.md, docs/error-runbooks/tick-conservation-error-codes.md, docs/error-runbooks/tick-spill-replay-error-codes.md, docs/error-runbooks/wave-2-error-codes.md, docs/runbooks/dual-feed-scoreboard.md
  - Tests: test_held_is_guaranteed_only_while_the_check_holds, test_fuzz_targets_declared_counts_bins_not_files, test_regression_guaranteed_rows_break_in_a_tree_without_their_proof, test_persist_window_text_names_the_window_the_gate_applies
- [x] W36-19 Documents and comments match the code (second part) (findings 289, 25, 256, 2, 48, 69, 94, 124, 142, 156, 201, 220, 246, 261, 272, 288; already fixed: 218)
  - Files: .claude/hooks/boot-symmetry-guard.sh, .claude/hooks/secret-scanner.sh, .claude/plans/active-plan-feed-hardening.md, .claude/rules/project/no-rest-except-live-feed-2026-06-27.md, .claude/rules/project/websocket-connection-scope-lock.md, .github/workflows/aws-control.yml, .github/workflows/terraform-apply.yml, CLAUDE.md, crates/app/src/candle_ddl_boot.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/silence_sweep.rs, crates/app/src/infra.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/live_fill_report/mod.rs, crates/app/src/subscribe_reconcile.rs, crates/app/src/tick_conservation.rs, crates/app/src/ws_audit_consumer.rs, crates/app/tests/cov_audit_ddl_slow_boot.rs, crates/aws-lambdas/src/dhan_token_minter.rs, crates/aws-lambdas/src/telegram_webhook.rs, crates/common/tests/aws_control_capture_guard.rs, crates/common/tests/aws_infra_wiring.rs, crates/common/tests/scanner_behavior_guard.rs, crates/common/tests/shell_budget_guard.rs, crates/core/src/auth/token_manager.rs, crates/core/src/auth/types.rs, crates/core/src/instance_lock.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/feed_gap_audit_persistence.rs, crates/storage/src/wal_suspension_watcher.rs, crates/storage/src/ws_connection_daily_persistence.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/rate_limiter.rs, deploy/aws/terraform/app-alarms.tf, deploy/aws/terraform/error-code-alarms.tf, deploy/aws/terraform/live-lane-alarms.tf, docs/claude-rules-full/project/no-rest-except-live-feed-2026-06-27.md, docs/claude-rules-full/project/websocket-connection-scope-lock.md, docs/error-runbooks/dhan-live-crossverify-error-codes.md, docs/error-runbooks/dual-instance-lock-2026-07-04.md, docs/error-runbooks/live-fill-report-error-codes.md, docs/error-runbooks/tick-spill-replay-error-codes.md, docs/error-runbooks/wal-suspension-error-codes.md, docs/operator/mobile-dashboard-setup.md, docs/runbooks/aws-deploy.md, docs/runbooks/aws-deployment.md, docs/runbooks/aws-disaster-recovery.md, docs/runbooks/aws-go-live-guide.md, docs/runbooks/eip-release.md, docs/runbooks/hot-path-capacity-proof.md, docs/standards/testing-tooling.md
  - Tests: test_rotate_ip_refuses_a_box_with_an_eip_and_releases_only_its_own, test_regression_secret_scanner_knows_the_broker_and_provider_token_shapes, test_regression_boot_symmetry_guard_fails_on_an_unpolled_state_machine
- [x] W36-20 Web pages, shared limits and the log server (findings 169, 46, 171, 165, 167, 170, 105, 240, 202, 196, 199, 197, 188, 189, 190, 191)
  - Files: config/base.toml, config/local.toml, config/production.toml, crates/api/src/handlers/dashboard_page.rs, crates/api/src/handlers/speed_health.rs, crates/api/src/lib.rs, crates/api/src/listener.rs, crates/api/src/public_guard.rs, crates/app/src/boot_helpers.rs, crates/app/src/dhan_universe.rs, crates/app/src/main.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control_console.html, crates/common/src/config.rs, crates/common/src/constants.rs, crates/common/src/error_code.rs, crates/common/src/trading_calendar.rs, crates/common/tests/browser_surface_and_toolchain_guard.rs, crates/common/tests/config_key_has_a_reader_guard.rs, crates/common/tests/dead_const_ratchet.rs, crates/common/tests/doctor_read_only_guard.rs, crates/common/tests/nse_holiday_calendar_guard.rs, crates/common/tests/production_config_wiring.rs, crates/common/tests/shell_budget_guard.rs, crates/core/src/instrument/master_download.rs, crates/core/src/notification/events.rs, crates/tickvault-logs-mcp/Cargo.toml, crates/tickvault-logs-mcp/src/tools.rs, deploy/aws/terraform/variables.tf, docs/architecture/claude-cowork.md, docs/architecture/guarantees.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/operator-charter-forever.md, docs/runbooks/claude-mcp-access.md, docs/runbooks/troubleshooting.md, scripts/doctor.sh
  - Tests: test_regression_dashboard_page_bounds_every_read_and_never_claims_an_update_when_all_fail, test_in_continuous_trading_and_every_socket_due_edges, test_regression_http2_preface_is_refused_and_releases_its_permit, test_register_rate_limit_counters_covers_every_endpoint_label, no_new_config_field_is_loaded_and_never_read, has_field_read_needs_a_field_access, doctor_refuses_an_old_error_summary, doctor_runtime_mode_skips_the_compile_and_guard_checks_and_says_so, test_every_year_with_holidays_lists_its_muhurat_date, test_local_config_cannot_override_a_production_lock, test_dotted_keys_names_nested_sections, test_csv_body_near_cap_warns_well_before_the_refusal, test_regression_signature_history_keeps_the_newest_and_reports_the_limit, test_regression_error_tools_fail_when_there_is_no_log_file, test_regression_a_timeout_keeps_the_output_and_kills_the_children
- [x] W36-21 One phone message a day when the Dhan plan has 14 days or less left (owner: "Yes to all three")
  - Files: crates/app/src/daily_task_marker.rs, crates/app/src/data_plan_message.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/lib.rs, crates/core/src/auth/data_plan_validity.rs, crates/core/src/auth/mod.rs, crates/core/src/notification/data_plan.rs, crates/core/src/notification/events.rs, crates/core/src/notification/mod.rs, crates/core/src/notification/service.rs, docs/runbooks/auth.md
  - Tests: test_message_due_at_each_days_left, test_message_due_once_a_day_across_a_restart, test_message_due_again_after_midnight_from_a_new_reading_only, test_claim_day_sends_nothing_when_the_marker_cannot_be_kept, test_claim_day_sends_nothing_over_a_damaged_marker, test_run_sends_one_message_per_day_of_readings, test_run_judges_the_reading_taken_before_it_started, test_spawn_data_plan_message_keeps_running, test_note_on_hands_on_every_readable_date_and_no_unreadable_one, test_days_left_counts_calendar_days_and_goes_negative, test_note_data_plan_validity_reaches_subscribe_data_plan_readings, test_data_plan_severity_is_high_from_three_days_left, test_data_plan_body_says_when_it_ends_and_how_many_days_are_left, test_data_plan_body_is_short_and_plain, test_data_plan_message_is_sent_on_its_own_and_never_batched, test_copies_to_sms_skips_only_the_data_plan_message
- [x] W36-22 Recording goes on while Parameter Store gives no answer (owner: "Yes to all three")
  - Files: .claude/plans/active-plan-audit-fixes-2026-09-26.md, .claude/triage/error-rules.yaml, crates/app/src/dhan_rest_stack.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/infra.rs, crates/app/src/main.rs, crates/core/src/instance_lock.rs, crates/core/tests/wave33_core_extreme_tests.rs, docs/error-runbooks/dual-instance-lock-2026-07-04.md
  - Tests: test_ssm_lock_retry_secs_and_should_log_over_a_long_outage, test_the_held_flag_is_raised_only_by_an_acquired_lock, test_renew_failure_tracker_lapse_edge_fires_once_per_episode, test_heartbeat_tick_outage_of_seconds_minutes_or_hours_keeps_the_lock, test_heartbeat_tick_permission_refusals_still_stop_after_a_ttl, test_is_ssm_refusal_only_for_permission_answers, test_spawn_instance_lock_heartbeat_from_after_a_freeze_reads_first, test_renew_lock_at_path_slow_foreign_read_back_is_lost_and_own_late_put_is_not, test_renew_lock_at_path_foreign_read_back_is_lost_at_any_version, test_renew_lock_at_path_writes_nothing_on_an_old_read, test_renew_lock_at_path_version_gap_after_a_failure_is_not_coded, test_renew_lock_at_path_ignores_a_clock_step, test_try_acquire_lock_at_path_with_clock_own_future_value_is_reverified, test_try_acquire_instance_lock_first_start_in_an_outage_acquires_nothing
- [x] W36-23 brutex's own Greeks and strike-ladder code, pinned and read only, switched off (owner: "Yes to all three")
  - Files: .github/dependabot.yml, Cargo.lock, Cargo.toml, config/base.toml, crates/app/Cargo.toml, crates/app/src/brutex_tools.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/common/src/config.rs, crates/common/tests/brutex_pin_guard.rs, deny.toml, docs/architecture/brutex-shared-tools.md, scripts/dep-freshness/src/main.rs
  - Tests: test_known_answer_mismatches_is_empty_at_the_pinned_commit, test_option_greeks_units_are_the_ones_a_screen_prints, test_option_greeks_refuses_what_it_cannot_answer, test_strike_steps_refuses_an_off_grid_or_impossible_strike, test_same_greeks_catches_a_change_in_any_field, test_start_known_answer_check_runs_only_when_switched_on, proptest_strike_steps_agrees_with_our_own_classifier, proptest_option_greeks_is_finite_or_refused, test_brutex_tools_config_is_off_by_default_absent_and_in_base_toml, brutex_dependencies_are_locked_to_one_exact_commit, deny_toml_allows_brutex_and_no_other_git_source, dependabot_never_moves_the_pin, brutex_types_stay_behind_one_module, the_pin_checks_bite

Not in this wave, waiting for the owner: finding ids 1, 109, 110, 112, 120, 121, 122, 130, 135, 146, 153, 161, 164, 184, 192, 193, 208, 209, 214, 238, 24, 243, 250, 255, 286, 289, 31, 42, 45, 57, 98, 99. Skipped with a reason (no owner decision needed): 65, 280, 224, 143, 145, 264, 291, 228, 35.

#### Design
Twenty-three separate groups, each written in its own checkout by one agent and attacked by a second, then joined by hand; where two groups fixed one fault, one fix and both tests were kept (the exit kept through a failed safety write, the unknown message type, the Parameter Store retry). Parameter Store giving no answer never stops recording; an answer naming another holder still does.

#### Edge Cases
A slow lock write that did land counts as a renewal; a version gap after a failed attempt is our own late write; a stop during the lock wait releases the lock inside its budget; a file nobody can read no longer blocks the files behind it; a page refused for a changed key is sent again once.

#### Failure Modes
Each fix logs or counts the case it used to hide. No fix drops received data. Where a check cannot decide, it keeps the data, keeps recording, or refuses the install.

#### Test Plan
The tests named above; full CI on the pull request.

#### Rollback
Revert the pull request. New columns are added with ADD COLUMN IF NOT EXISTS and are ignored by an older build. The brutex tools are off by config.

#### Observability
New counters are local `/metrics` series registered at 0, plus coded log lines. The one new page is the daily plan-end message (noise lock section 2.25). No new alarm, metric filter or EMF name.

### Wave 37 (2026-12-24): 84 small gaps found stage by stage

Status of this wave: approved by the owner 2026-12-24 ("each and every nook and corner", "everythign eneeds to be enmtirley fixed and resolved now and today"). The numbers are the gap ids of the stage-by-stage check (107 found).

- [x] W37-1 Safe log: frozen writers seen, one row per file copied to the cloud (gaps 6, 8, 23, 30, 87, 26, 27, 33, 34, 36, 37, 39, 40, 46)
  - Files: crates/api/src/handlers/debug.rs, crates/app/src/main.rs, crates/app/src/order_update_events_boot.rs, crates/storage/src/audit_spill.rs, crates/storage/src/host_capacity_minute.rs, crates/storage/src/hot_path_telemetry.rs, crates/storage/src/lib.rs, crates/storage/src/order_update_events_persistence.rs, crates/storage/src/position_update_events_persistence.rs, crates/storage/src/raw_frame_receipt.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/seal_absorption.rs, crates/storage/src/seal_recent.rs, crates/storage/src/seal_writer_loop.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/wal_suspension_watcher.rs, crates/storage/src/wal_suspension_watcher/apply_stall.rs, crates/storage/src/wal_suspension_watcher/backlog_detail.rs, crates/storage/src/wal_worker_watch.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/tests/wave32_storage_extreme_tests.rs, docs/error-runbooks/order-update-events-error-codes.md, docs/error-runbooks/wal-suspension-error-codes.md
  - Tests: test_append_host_row_names_the_slowest_table_and_the_resume_attempts, test_order_update_events_server_reject_spills_instead_of_discarding, test_order_update_events_database_off_keeps_every_record_once, test_position_update_events_server_reject_spills_instead_of_discarding, test_position_update_events_database_off_keeps_every_record_once, test_read_segment_contents_counts_every_record_and_its_ranges, test_read_segment_contents_reads_a_real_segment, a_copy_row_names_the_file_its_range_and_its_copy, test_write_batch_puts_rows_back_when_the_database_is_off, the_queue_is_bounded, test_note_copied_and_note_removed_queue_one_row_each, test_encode_keeps_every_timeframe_but_one_second, a_machine_that_went_down_gets_its_last_candles_back, test_machine_went_down_needs_an_unclean_stop_and_another_boot, a_clean_stop_writes_nothing_again, the_two_files_always_cover_the_window, a_failed_write_drops_everything_kept, a_missed_commit_drops_what_was_waiting, test_note_committed_is_called_after_both_kinds_of_commit, test_apply_lag_reading_is_unknown_when_any_number_is_missing, test_apply_lag_gauge_value_shows_minus_one_when_unknown, a_reply_without_the_two_numbers_is_unknown_and_not_clean, test_resume_disk_evidence_waits_when_the_probe_reads_another_disk, test_exec_resume_reads_yes_no_slow_and_gone, test_resume_suspended_tables_stops_after_its_budget, an_unsafe_table_name_is_never_sent, test_observe_names_a_small_stuck_table_once, test_log_stall_delta_accepts_every_shape, a_suspended_or_unreadable_table_is_never_named, a_partial_poll_keeps_the_count_and_a_complete_one_drops_a_gone_table, proptest_observe_matches_a_simple_model, test_slowest_table_names_the_largest_lag_and_nothing_when_level, test_table_label_new_and_as_str_round_trip_and_cut_on_a_boundary, test_note_resume_attempt_and_take_resume_attempts_count_once_each, test_publish_slowest_table_and_published_slowest_table_round_trip, test_judge_reports_each_helper_once_per_episode, test_register_queued_bytes_and_queued_bytes_now_need_no_writer, test_writer_beat_and_watch_syncer_leave_their_marks, the_wal_threads_and_the_telemetry_thread_are_wired
- [x] W37-2 Minute and day rows also carry safe-log health and unreadable messages (gaps 7, 14, 56, 113)
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/decode_day.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/lib.rs, crates/app/src/tf_consistency_boot.rs, crates/app/src/tf_consistency_run_row.rs, crates/app/src/tick_conservation.rs, crates/app/src/ws_audit_consumer.rs, crates/app/src/ws_audit_consumer/held_set.rs, crates/app/src/ws_connection_rollup.rs, crates/app/tests/cov_tf_consistency_boot.rs, crates/common/src/ws_event_types.rs, crates/common/tests/ignored_test_guard.rs, crates/core/src/websocket/held_set_audit.rs, crates/core/src/websocket/mod.rs, crates/core/src/websocket/pool_supervisor.rs, crates/storage/src/decode_day_tally.rs, crates/storage/src/host_capacity_minute.rs, crates/storage/src/host_capacity_minute/wal_health.rs, crates/storage/src/lib.rs, crates/storage/src/tf_consistency_audit_persistence.rs, crates/storage/src/tick_conservation_audit_persistence.rs, crates/storage/src/wal_frame_fate.rs, crates/storage/src/ws_event_audit_persistence.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/tests/fixtures/tick_conservation_catalog.json, crates/storage/tests/questdb_real_roundtrip.rs, crates/storage/tests/wave29_chaos_and_financial_boundaries.rs, crates/storage/tests/wave30_storage_chaos_tests.rs, docs/error-runbooks/tf-consistency-error-codes.md, docs/error-runbooks/tick-conservation-error-codes.md, docs/error-runbooks/ws-event-audit-error-codes.md, docs/runbooks/hot-path-capacity-proof.md
  - Tests: test_note_sums_the_session_and_maps_every_count, test_regression_the_frame_drain_tallies_every_live_message_for_its_day, test_changes_writes_arrivals_and_leavers_and_nothing_on_a_replayed_set, test_regression_run_held_set_audit_writes_one_row_per_contract, test_not_a_contract_row_sql_names_both_kinds, test_persist_run_row_lands_once_and_gives_up_bounded, test_send_held_set_carries_the_whole_set_and_never_blocks, test_install_held_set_audit_keeps_the_first_and_publish_held_set_reaches_it, test_note_message_and_counts_on_sum_one_day, test_a_new_day_starts_at_zero_and_an_older_message_never_wipes_it, test_decode_day_tally_is_one_instance, test_regression_host_row_carries_the_safe_log_failures_of_the_minute, test_note_wal_queue_depth_and_take_wal_queue_peak_reach_the_minute_row, test_note_wal_write_error_note_wal_records_lost_note_wal_sync_error_raise_wal_health_totals, test_regression_every_lost_record_report_reaches_the_lost_total, test_regression_append_run_row_records_the_answer_under_one_key_per_day, test_write_run_row_errors_without_a_sender_and_never_touches_pending_findings, apply_load_probe_finds_where_the_backlog_starts_growing
- [x] W37-3 Replay and live give a broken message up at the same place; candle save delay counted (gaps 16, 17, 22, 47, 48, 49, 52, 91, 101)
  - Files: crates/api/src/handlers/speed_health.rs, crates/app/src/bin/smoke_test.rs, crates/app/src/bin/smoke_test/deploy_backup.rs, crates/app/src/bin/smoke_test/deploy_prune.rs, crates/app/src/bin/smoke_test/deploy_restore.rs, crates/app/src/dhan_contract_universe.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/contract_attach_tests.rs, crates/app/src/dhan_feed_stack/deferred_depth_pass.rs, crates/app/src/dhan_feed_stack/dialed_centres.rs, crates/app/src/dhan_feed_stack/tests/late_contract_slots_tests.rs, crates/app/src/dhan_feed_stack/tick_quotes_route_tests.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/app/src/observability.rs, crates/app/src/shutdown_loss_carryover.rs, crates/app/tests/shutdown_budget_fits_systemd_guard.rs, crates/app/tests/shutdown_loss_carryover_wiring.rs, crates/app/tests/source_scan_budget_guard.rs, crates/app/tests/wal_receipt_threading_guard.rs, crates/common/tests/aws_deploy_safety_guard.rs, crates/storage/src/candle_save_delay.rs, crates/storage/src/lib.rs, crates/storage/src/seal_writer_loop.rs, crates/storage/src/seal_writer_task.rs, deploy/systemd/tickvault.service
  - Tests: test_candle_save_delay_tile_adds_the_boxes_up_and_gives_no_verdict, test_regression_prune_old_snapshots_keeps_the_named_two_and_the_newest_five, a_large_pile_goes_over_several_deploys_oldest_first, nothing_is_removed_once_the_step_ran_long, an_unreadable_pointer_removes_nothing, the_source_reference_goes_with_its_snapshot, test_regression_a_same_day_restart_gets_the_dialed_centres_back, a_damaged_file_is_an_error_and_a_worthless_price_is_dropped, save_if_grown_leaves_an_unchanged_set_alone, restore_reads_beside_the_other_daily_files, attach_retry_secs_stays_quick_until_every_stock_has_a_price, the_price_wait_is_noted_only_when_it_starts_and_ends, the_finish_names_stocks_that_never_got_a_price, proptest_live_and_replay_walk_the_same_frame_the_same_way, losses_in_reads_each_writer_apart_and_ignores_longer_names, test_regression_a_stops_losses_reach_the_next_starts_counters_once, a_clean_stop_and_a_damaged_file_add_nothing_and_are_removed, test_save_at_stop_runs_after_the_frame_log_is_closed, test_remember_metrics_and_add_previous_stop_losses_run_from_the_metrics_tally, save_delay_boxes_use_the_candle_end_and_inclusive_edges
- [x] W37-4 Paper holdings known after a restart; one row for everything still open at the daily reset (gaps 68, 69, 72, 74, 77, 78, 79, 80, 81, 82, 83, 85)
  - Files: crates/app/src/dhan_contract_universe.rs, crates/app/src/leg_identity.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/fill_window.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill_report/rows.rs, crates/app/src/main.rs, crates/app/src/order_leg_pnl_boot.rs, crates/app/src/order_observability.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_book_watch.rs, crates/app/src/order_runtime_halt_audit.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/tests/leg_identity_publish_wiring_guard.rs, crates/storage/src/order_leg_pnl_persistence.rs, crates/storage/tests/wave29_chaos_and_financial_boundaries.rs, crates/trading/src/risk/engine.rs, crates/trading/src/risk/types.rs, crates/trading/src/safety_state.rs, crates/trading/tests/risk_extreme_permutations.rs, crates/trading/tests/wave11_trading_hardening.rs
  - Tests: test_publish_leg_identities_names_every_option_and_keeps_the_old_table_on_an_empty_file, test_shared_leg_identity_index_is_the_one_publish_leg_identities_fills, test_regression_refuse_held_at_shutdown_writes_a_row_per_held_order, test_regression_on_position_report_of_a_restored_position_marks_and_sells_it, test_take_held_empties_the_book_one_order_at_a_time, test_register_metrics_shows_the_runtime_counters_at_zero, test_wait_event_writer_waits_within_its_budget, test_refresh_blocks_new_risk_after_the_price_goes_quiet_and_clears_on_a_price, test_note_restored_blocks_until_priced_even_outside_the_session, test_note_price_is_due_once_a_minute_and_checkpoint_due_once_a_minute_while_holding, test_set_books_disagree_blocks_until_they_agree, test_regression_a_failed_reconcile_blocks_new_risk_until_it_agrees, test_prices_expected_only_in_continuous_trading, test_regression_reset_day_writes_down_every_open_position, test_change_reports_each_stop_and_each_end_once, test_risk_halt_change_row_says_stopped_or_ended_with_the_profit, test_regression_report_restored_positions_then_a_mark_and_an_exit_work, test_regression_a_mark_writes_a_profit_line_at_most_once_a_minute, test_regression_drain_at_shutdown_books_and_refuse_waiting_exits_writes_rows, the_contract_attach_publishes_and_main_reads_the_shared_index, test_regression_restored_position_keeps_its_price_and_the_loss_limit_still_stops, test_position_snapshot_without_a_price_still_reads, test_last_mark_in_segment_is_per_segment_and_keeps_the_last_good_price, test_set_entry_block_refuses_new_risk_only_and_open_position_keys
- [x] W37-5 1-second candles checked against 1-minute; archived hours counted in the day check (gaps 21, 29, 44, 54, 55, 60, 61, 89, 90, 95, 96, 97, 114)
  - Files: crates/api/src/handlers/speed_health.rs, crates/app/src/bin/smoke_test/deploy_restore.rs, crates/app/src/build_note.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/app/src/tf_consistency_boot.rs, crates/app/src/tf_consistency_seconds.rs, crates/app/src/tick_conservation.rs, crates/app/src/tick_conservation/archived_rows.rs, crates/app/src/tick_conservation/open_socket_gaps.rs, crates/app/src/tick_conservation/restart_rows.rs, crates/app/src/ws_audit_consumer.rs, crates/app/src/ws_audit_consumer/gap_tracker_proptests.rs, crates/app/src/ws_audit_consumer/quiet_time.rs, crates/app/src/ws_connection_rollup.rs, crates/app/tests/cov_xvs_tick_conservation_spawn.rs, crates/app/tests/wave32_app_extreme_tests.rs, crates/storage/src/feed_gap_audit_persistence.rs, crates/storage/src/lib.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/raw_upload_watch.rs, crates/storage/src/ws_connection_daily_persistence.rs, crates/storage/tests/wave29_chaos_and_financial_boundaries.rs, crates/storage/tests/wave30_storage_chaos_tests.rs, deploy/aws/terraform/main.tf
  - Tests: test_restore_does_not_call_an_app_over_a_dead_database_running, test_answers_needs_a_200_from_the_database, test_log_starting_names_the_exact_build, test_spawn_installed_version_note_starts_nothing_for_a_test_binary, test_is_installed_build_refuses_a_developer_copy_and_an_unknown_build, test_compare_seconds_finds_a_minute_its_seconds_do_not_add_up_to, test_seconds_sql_and_busiest_sql_read_one_bounded_day, test_run_seconds_sample_gives_up_when_http_get_text_finds_no_database, test_whole_dataset_refuses_a_cut_reply, test_moved_rows_sql_names_the_partition_day_and_never_caps_the_receipt_time, test_rows_moved_off_box_adds_only_partitions_that_are_gone, test_rows_moved_off_box_is_unknown_for_a_recreated_partition_or_a_bad_reply, test_classify_with_archive_never_calls_an_excess_a_mismatch, test_open_gap_rows_writes_the_first_drop_of_a_line_that_never_came_back, test_open_gap_rows_never_touches_a_gap_that_has_its_row, test_open_gap_rows_writes_nothing_past_the_last_message_or_on_a_bad_reply, test_write_open_socket_gaps_sql_reads_one_bounded_day, test_missed_session_gap_row_covers_a_return_after_the_close, test_missed_session_gap_row_is_none_for_a_normal_stop_or_a_running_session, test_rewrite_at_first_price_ends_the_row_when_messages_come_back, test_receipt_waiting_finds_only_the_row_of_that_day, test_first_main_feed_message_ms_is_a_past_instant_or_none, test_note_quiet_time_stores_the_silence_before_the_hang_up, proptest_gap_tracker_writes_one_row_per_outage_from_its_first_drop, test_quiet_secs_counts_only_seconds_inside_the_session, test_session_of_and_last_message_ist_nanos_answer_without_a_calendar_or_a_socket, test_add_open_outages_counts_a_line_that_never_came_back, test_quiet_secs_starts_at_the_latest_of_work_start_and_opening, test_quiet_secs_is_silent_while_copies_are_not_allowed, test_spawn_raw_upload_watch_starts_nothing_when_no_copy_is_required, test_note_upload_progress_stamps_now
- [x] W37-6 Dropped lines name their cause; health page shows the raw message copy (gaps 4, 9, 12, 13, 24, 51, 58, 59, 62, 64, 65, 66, 112, 116)
  - Files: crates/api/src/handlers/debug.rs, crates/api/src/handlers/debug/cross_verify.rs, crates/api/src/handlers/health.rs, crates/api/src/handlers/speed_health.rs, crates/api/src/handlers/speed_health/daily_checks.rs, crates/api/src/handlers/speed_health/pipeline.rs, crates/api/src/lib.rs, crates/api/tests/debug_spill_and_health_detail.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/drain_thread_tests.rs, crates/app/src/dhan_feed_stack/tests/late_contract_slots_tests.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/feed_scoreboard_boot.rs, crates/app/src/ws_audit_consumer.rs, crates/app/src/ws_audit_consumer/order_update_gaps.rs, crates/app/tests/cross_verify_1m_visibility_guard.rs, crates/core/src/auth/data_plan_validity.rs, crates/core/src/auth/mod.rs, crates/core/src/auth/token_install_record.rs, crates/core/src/auth/token_manager.rs, crates/core/src/notification/events.rs, crates/core/src/websocket/connection.rs, crates/core/src/websocket/order_update_connection.rs, crates/core/src/websocket/order_update_connection/outage.rs, crates/core/src/websocket/order_update_connection_run_loop_cov_tests.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/src/websocket/pool_supervisor/outage_rows.rs, crates/core/tests/order_update_ws_audit_wiring_guard.rs, crates/core/tests/ws_event_audit_wiring_guard.rs, crates/storage/src/feed_gap_audit_persistence.rs, crates/storage/src/lib.rs, crates/storage/src/seal_writer_loop.rs, crates/storage/src/seal_writer_loop/saved_minute.rs, crates/storage/src/wal_sync_health.rs, crates/storage/src/ws_frame_spill.rs, docs/runbooks/cross-verify-1m.md
  - Tests: test_regression_cross_verify_latest_reads_the_saved_daily_row, test_cross_verify_latest_tells_no_run_from_an_unreadable_database, test_newest_check_body_keeps_a_missing_count_null, test_token_detail_shows_the_data_plan_end_or_says_unknown, test_a_good_day_reads_green_on_all_four_checks, test_no_saved_answer_and_no_database_are_grey_never_green, test_bad_answers_are_red_and_an_old_good_answer_is_amber, test_long_candles_use_the_newer_of_findings_and_pass, test_newest_marker_day_reads_only_this_checks_markers, test_cross_verify_sql_and_the_other_queries_are_one_bounded_row, test_ist_now_secs_is_five_and_a_half_hours_ahead_of_utc, test_query_rows_reads_a_closed_port_as_unreachable, test_the_pass_marker_name_matches_the_app, test_a_healthy_app_reads_green_on_every_pipeline_tile, test_no_metrics_page_and_an_empty_one_read_grey_never_green, test_reading_and_log_counts_leave_green_above_zero, test_log_sync_tile_judges_age_only_while_trading, test_candle_saver_is_red_only_when_nothing_is_saved_during_trading, test_options_section_shows_wanted_confirmed_missing_and_unpriced, test_every_metric_name_read_here_is_published, test_regression_off_hours_order_outage_with_failed_tries_is_one_episode, test_on_row_writes_one_gap_row_per_order_line_outage, test_on_row_writes_no_gap_for_off_hours_closes_or_the_sleep_to_the_next_open, test_note_token_obtained_counts_the_current_trigger_and_starts_at_boot, test_current_trigger_set_reads_back_every_trigger, test_regression_initialize_warnings_are_coded_and_their_outcomes_registered, test_regression_every_obtained_token_is_counted_with_who_asked_and_how, test_regression_read_errors_leave_their_own_last_close_detail, test_next_close_kind_opens_once_and_connected_returns_the_dark_seconds, test_next_close_kind_counts_an_off_hours_outage_once_when_the_market_opens, test_regression_run_loop_reconnect_row_carries_the_real_down_seconds, test_regression_close_reason_names_the_read_error_that_closed_the_socket, test_note_sums_the_last_sixty_seconds_only, test_saved_in_cycle_counts_nothing_when_the_flush_failed, test_the_writer_loop_publishes_the_figure_every_cycle, test_last_good_wal_sync_unix_secs_reads_back_the_noted_sync, test_note_good_sync_is_called_only_for_a_good_sync
- [x] W37-7 Phone texts name the right folder; the money message checks AWS own stop (gaps 10, 105, 106, 109, 110, 111)
  - Files: crates/aws-lambdas/src/alarm_gate.rs, crates/aws-lambdas/src/budget_digest.rs, crates/aws-lambdas/src/budget_killswitch.rs, crates/aws-lambdas/src/budget_native_stop.rs, crates/aws-lambdas/src/budget_spend.rs, crates/aws-lambdas/src/clients.rs, crates/aws-lambdas/src/deploy_watchdog.rs, crates/aws-lambdas/src/hard_stop_guard.rs, crates/aws-lambdas/src/lib.rs, crates/aws-lambdas/src/market_hours_gate.rs, crates/aws-lambdas/src/market_hours_gate/rearm.rs, crates/aws-lambdas/src/market_open_readiness.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/telegram_webhook.rs, crates/aws-lambdas/src/waste_check.rs, crates/aws-lambdas/tests/alarm_phrase_coverage_guard.rs, crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs, crates/aws-lambdas/tests/wave33_lambdas_extreme_tests.rs, deploy/aws/terraform/app-alarms.tf, deploy/aws/terraform/budget-guards.tf, deploy/aws/terraform/error-code-alarms.tf, deploy/aws/terraform/loss-and-retention-alarms.tf, deploy/aws/terraform/loss-group-alarms.tf, docs/error-runbooks/lambda-ops-error-codes.md, docs/error-runbooks/ws-frame-spill-error-codes.md
  - Tests: test_inr_rate_line_dates_the_rate_and_flags_an_old_one, test_digest_adds_one_line_only_when_the_aws_stop_is_not_ready, test_regression_a_refused_stop_logs_the_aws_reason, test_read_native_stop_and_native_stop_from_actions_for_every_status, test_no_stop_action_reads_missing, test_a_refused_read_is_unknown_never_ready, test_native_stop_note_is_silent_only_when_ready, test_figure_date_ist_is_the_india_date_and_unknown_is_none, test_aws_error_text_names_the_aws_refusal, test_aws_error_text_of_an_error_with_no_cause_is_its_own_text, test_regression_a_failed_spend_read_is_logged_with_its_code, test_regression_format_mtd_cost_reading_names_the_stop_line_and_the_figures_date, test_month_to_date_total_usd_sums_every_service_and_needs_a_read, test_regression_safe_log_alarms_name_the_folder_the_code_writes, test_regression_safe_log_messages_say_backup_copy_not_lost_prices, the_digest_may_read_the_budgets_actions_and_nothing_may_change_them
- [x] W37-8 Weekly Mac test of the safe log; help page for unreadable messages (gaps 11, 18, 31, 32, 67, 71, 76, 92, 98, 99, 100, 102)
  - Files: .github/workflows/deploy-aws-after-close.yml, .github/workflows/deploy-aws.yml, .github/workflows/safety.yml, config/base.toml, config/local.toml, config/production.toml, crates/app/src/bin/smoke_test.rs, crates/app/src/bin/smoke_test/deploy_restore.rs, crates/app/src/bin/smoke_test/restore_log.rs, crates/app/tests/cloudwatch_agent_glob_guard.rs, crates/app/tests/order_side_paging_wiring_guard.rs, crates/aws-lambdas/tests/stop_window_lockstep_guard.rs, crates/common/tests/aws_deploy_safety_guard.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/grafana_dashboard_wiring.rs, crates/common/tests/production_config_wiring.rs, crates/common/tests/runbook_cross_link_guard.rs, deploy/aws/terraform/order-side-alarms.tf, deploy/grafana-cloud/README.md, deploy/grafana-cloud/tickvault-operator-dashboard.json, deploy/systemd/tickvault.service, docs/error-runbooks/ws-frame-spill-error-codes.md, docs/runbooks/README.md, docs/runbooks/auth.md, docs/runbooks/aws-deploy.md, docs/runbooks/feed-messages-unreadable.md
  - Tests: test_regression_say_and_record_append_to_the_newest_app_log, test_record_creates_nothing_and_follows_no_link, test_the_log_names_are_the_ones_the_app_writes, test_regression_app_unit_stops_before_the_log_agent, test_regression_orders_storm_text_names_the_table_with_the_paper_orders, test_regression_a_commit_that_failed_twice_on_the_server_is_not_sent_again, test_regression_an_automatic_install_is_refused_close_to_the_daily_stop, test_regression_deploy_job_outlasts_its_own_waits_and_reports_a_timeout, weekly_macos_job_runs_the_frame_log_tests, test_regression_local_config_saves_data_the_way_production_does, test_regression_every_counter_named_in_a_runbook_exists_in_the_code, metric_names_reads_labels_and_patterns

Not closed: 2, 3, 41 (owner), 42 (owner), 38, 43 (owner), 50 (owner), 53, 57, 73 (owner), 84 (owner), 86 (owner), 15, 20, 28, 93 (owner), 94, 115 (owner), 118, 63 (owner), 35 (owner), 104 (owner), 108.

#### Design
Eight groups, each written in its own checkout by one agent and attacked by a second, then joined by hand. They add a stored row, a log line, a screen value or a test where one of the four was missing; what the app captures does not change.

#### Edge Cases
A restart in the day: per-process counts say so. A minute nobody measured stays empty, never zero. An unclear archive receipt leaves the day unverified.

#### Failure Modes
A failed write of a new record is counted and logged and never blocks the feed or the order path.

#### Test Plan
The tests named above; full CI on the pull request.

#### Rollback
Revert the pull request. New columns use ADD COLUMN IF NOT EXISTS.

#### Observability
Coded log lines, stored rows and local `/metrics` series registered at 0. No new page, alarm, metric filter or EMF name.

### Wave 38 (2026-12-24): the missing features, paper only, every switch that could change trading off

Status of this wave: approved by the owner 2026-12-24 ("everythign eneeds to be enmtirley fixed and resolved now and today", "implement buidle verythign entirley"). Practice trading only: `dry_run`, the exit lockout and `[live_fill] enabled` are unchanged and no strategy logic is touched.

- [x] W38-1 Exchange ban list read every day; blocking new entries is off
  - Files: config/base.toml, crates/api/src/handlers/dashboard_page.rs, crates/api/src/handlers/fno_ban.rs, crates/api/src/handlers/fno_stocks.rs, crates/api/src/handlers/mod.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/dhan_universe.rs, crates/app/src/fno_ban/job.rs, crates/app/src/fno_ban/mod.rs, crates/app/src/instrument_snapshot_upload.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/order_runtime_tracker.rs, crates/app/tests/fno_ban_wiring_guard.rs, crates/common/src/config.rs, crates/common/src/fno_ban_list.rs, crates/common/src/lib.rs
  - Tests: test_load_ban_view_shows_the_record_and_says_when_there_is_none, test_get_fno_stocks_adds_the_ban_list_beside_the_prices, test_day_numbers_agree_with_the_gates, test_look_a_hand_placed_file_is_checked_matched_saved_and_enforced, test_look_reports_missing_only_from_the_deadline_and_recovers, test_look_without_contracts_is_not_usable, test_look_an_unknown_name_is_named_and_new_contracts_clear_it, test_accept_keeps_a_valid_list_over_a_bad_file_and_every_valid_version, test_open_after_a_restart_uses_the_saved_list_at_once, test_note_fetch_backs_off_then_rechecks_hourly, test_read_capped_shows_a_longer_file_as_longer, test_download_reads_the_dated_file_name, test_day_constant_is_the_day_named, test_refuses_listed_stock_and_never_an_index, test_refuses_unknown_list_for_stocks_only, test_set_blocking_is_blocking_off_refuses_nothing_and_empty_refuses_when_on, test_refuses_never_uses_another_days_list, test_publish_mid_day_list_applies_from_the_next_minute, test_match_names_exact_alias_and_unknown, test_build_table_one_unknown_name_leaves_no_stock_clear, test_build_table_skips_expired_rows_and_marks_a_reused_id, test_build_table_bse_names_never_vouch_for_the_nse_list, test_next_minute_is_the_first_whole_minute_after, test_runtime_reason_is_as_str_with_the_runtime_prefix, test_ist_secs_of_nanos_rounds_down_and_count_refusal_takes_every_reason, proptest_refuses_matches_the_list, test_fno_ban_refuses_only_new_positions_in_a_listed_stock, test_fno_ban_backstop_refuses_the_entry_and_passes_the_exit, test_plan_send_asks_the_ban_list_for_entries_only, the_switch_is_armed_before_the_paper_chain_boots, every_check_asks_only_for_entries, the_ban_list_never_pages_and_never_places_an_order, test_fno_ban_config_defaults_off_and_job_needed, test_base_toml_fno_ban_downloads_and_never_blocks, test_ban_file_name_and_ban_record_file_name, test_parse_ban_csv_and_normalise_symbol_read_names_exactly, test_parse_ban_csv_nil_is_the_only_empty_list, test_parse_ban_csv_refuses_every_doubt, test_parse_ban_record_round_trips_and_refuses_another_day, test_screen_text_and_is_usable_never_call_an_unusable_list_clear, proptest_parse_ban_csv_empty_only_with_nil, proptest_parse_ban_csv_cut_file_is_never_nobody
- [x] W38-2 After-close page that names every contract we did not get
  - Files: config/base.toml, crates/api/src/handlers/coverage.rs, crates/api/src/handlers/debug.rs, crates/api/src/handlers/mod.rs, crates/api/src/lib.rs, crates/api/tests/debug_auth_gate.rs, crates/app/src/contract_coverage.rs, crates/app/src/contract_coverage_tests.rs, crates/app/src/coverage_names.rs, crates/app/src/coverage_names_tests.rs, crates/app/src/coverage_report.rs, crates/app/src/coverage_report_boot.rs, crates/app/src/coverage_report_boot_tests.rs, crates/app/src/coverage_report_tests.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/topup_slots.rs, crates/app/src/dhan_universe.rs, crates/app/src/lib.rs, crates/app/src/main.rs, crates/app/tests/cov_coverage_report_spawn.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/common/src/config.rs, crates/core/src/instrument/master_csv.rs, crates/storage/src/instrument_coverage_persistence.rs, crates/storage/src/lib.rs, crates/storage/src/partition_manager.rs
  - Tests: test_coverage_latest_serves_the_page_as_text_and_404s_without_one, test_insert_get_len_is_empty_sorted_and_the_cap, test_merge_restart_keeps_the_early_second_and_names_what_was_dropped, test_file_round_trip_and_every_refusal, test_dated_path_write_atomic_sweep_dated_and_dated_files_touch_only_their_own, test_read_bounded_refuses_a_file_over_its_limit, test_note_attempt_and_note_finished_record_a_day_and_ignore_an_evening_start, test_read_contract_day_record_is_none_for_a_day_nobody_recorded, proptest_merge_restart_never_loses_a_contract_that_was_sent, test_lost_more_than_a_quarter_at_its_edges, test_judge_lists_names_every_expected_list, test_isin_check_digit_ok_on_real_and_broken_isins, test_name_issues_gives_every_reason_once_and_keeps_the_match, test_name_issues_says_nothing_about_the_spot_list_when_it_never_came, test_needs_attention_and_new_today_come_from_the_day_before, test_check_lists_and_check_names_across_days, test_read_names_record_refuses_a_broken_file, proptest_lost_more_than_a_quarter_matches_the_fraction, proptest_isin_check_digit_ok_accepts_exactly_one_digit, proptest_members_to_add_only_adds_what_is_missing, test_secs_until_report_waits_and_then_runs_at_once, test_the_worst_case_waits_fit_the_run_limit, test_parse_keys_reads_good_rows_and_refuses_the_rest_whole, test_whole_packets_needs_the_morning_and_quotes_need_the_close, test_regression_packets_are_read_from_both_tables_that_hold_them, test_the_reads_are_bounded_to_one_day_and_one_feed, test_spot_list_paths_follow_the_live_set_choice, test_read_spot_list_takes_the_first_list_that_has_something, test_build_coverage_reads_clean_only_when_all_of_it_was_recorded, test_build_coverage_names_each_kind_of_miss, test_evidence_outranks_the_subscribe_record, test_silence_is_never_judged_when_an_answer_is_missing, test_every_missing_input_is_named_and_never_clean, test_unanswered_is_a_miss_only_when_both_answers_are_in, test_options_read_and_spots_read_keep_zeros_off_the_page, test_no_record_and_no_option_candle_reads_every_chain_missing, test_an_underlying_with_no_contract_and_a_stock_with_no_price_are_named, test_a_wanted_stock_never_subscribed_and_a_cut_list_read_short, test_a_contract_the_file_does_not_list_is_still_named_by_its_id, test_render_page_says_the_verdict_the_names_and_what_was_left_out, test_table_rows_never_write_a_zero_for_something_not_read, test_name_state_keeps_every_known_reason_apart, test_as_str_is_named_and_missed_agree, proptest_build_coverage_counts_and_names_agree, test_spawn_coverage_report_writes_a_trading_day_and_skips_the_others, test_dedup_key_instrument_coverage_carries_ts_segment_and_feed, test_instrument_coverage_create_ddl_lists_every_column_and_the_key, test_instrument_coverage_ddl_statements_heal_every_column_and_never_drop, test_instrument_coverage_ilp_conf_pins_protocol_and_timeout, test_bounded_coverage_text_never_empty_and_cuts_on_a_char_boundary, test_append_row_writes_every_column_under_the_run_instant, test_trading_date_ist_nanos_is_midnight_of_the_day, test_flush_without_a_sender_reports_and_drops_the_rows, test_write_instrument_coverage_rows_reports_a_dead_database, test_ensure_instrument_coverage_table_is_false_when_unreachable
- [x] W38-3 Lot, tick and expiry facts kept per contract
  - Files: config/base.toml, crates/app/src/contract_facts.rs, crates/app/src/contract_facts_boot.rs, crates/app/src/contract_facts_boot_tests.rs, crates/app/src/contract_facts_tests.rs, crates/app/src/leg_identity.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_order_events_boot.rs, crates/app/src/lot_trade_check.rs, crates/app/src/main.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/tests/contract_facts_wiring_guard.rs, crates/app/tests/fixtures/lf8_golden/expected_events.csv, crates/app/tests/fixtures/lf8_golden/expected_summary.txt, crates/common/src/config.rs, crates/common/src/contract_facts_config.rs, crates/common/src/lib.rs, crates/common/tests/loss_counter_visibility_guard.rs, crates/storage/src/live_order_events_persistence.rs, crates/trading/src/brutex_host/contract_sheet.rs, crates/trading/src/brutex_host/engine.rs, crates/trading/src/brutex_host/live_candles_tests.rs, crates/trading/src/brutex_host/mod.rs, crates/trading/src/brutex_host/tests.rs, docs/architecture/brutex-strategy-contract.md
  - Tests: test_sheet_rows_gives_every_contract_and_skips_spot, test_sheet_rows_names_every_problem, test_hand_over_contract_sheet_needs_the_file_only_for_contracts, test_checked_sheet_refusal_names_the_contracts, test_look_says_missing_for_a_day_with_no_file, test_labels_are_stale_on_another_day_only, test_secs_until_lot_check_and_next_day, test_sessions_left_skips_holidays_and_counts_muhurat, test_sessions_left_is_unknown_past_the_calendar, test_build_contract_facts_reads_options_futures_and_monthly, test_build_contract_facts_counts_unusable_rows_and_contracts_without_lot, test_lookup_prefers_the_live_twin_and_ambiguous_ids_answer_nothing, test_build_contract_facts_marks_only_the_suspect_group, test_moved_expiries_names_the_move_and_nothing_else, test_event_contract_answers_known_contracts_only, test_publish_contract_facts_and_contract_facts_on_are_keyed_by_day, test_paper_order_expiry_off_changes_nothing, test_paper_order_expiry_on_without_a_table, test_paper_order_expiry_on_a_table_dates_entries_and_refuses_bad_ones, test_tally_rows_groups_by_contract_and_counts_the_unknown, proptest_lookup_never_picks_between_live_twins, test_on_tap_hands_the_engine_the_best_quote, test_observe_and_verdict_find_a_lot_that_is_too_small, test_verdict_finds_a_lot_that_is_too_big, test_verdict_needs_enough_volumes_and_forgives_a_few_cut_ones, proptest_verdict_never_blames_the_true_lot, test_sample_sql_names_one_minute_and_stops_after_the_last, test_parse_volume_rows_skips_what_it_cannot_read, test_next_suspects_keeps_what_today_could_not_judge, test_save_suspects_and_load_suspects_round_trip, test_entry_checks_refuse_an_unknown_contract_and_never_its_exit, test_main_calls_spawn_with_the_label_index, test_order_rows_and_paper_orders_read_the_facts, test_the_sheet_is_handed_over_before_the_chain_starts, test_an_absent_or_empty_section_checks_nothing, test_base_toml_ships_the_entry_checks_off, test_append_with_contract_writes_the_known_facts_and_leaves_the_rest_null, test_from_master_class_and_is_option, test_days_left_filter_parse_and_allows_match_the_published_buckets, check_entry_returns_the_expiry_of_a_good_entry, check_entry_refuses_each_reason_on_its_own, check_entry_applies_the_days_left_filter_to_index_options_only, test_entry_refusal_as_str_is_distinct, proptest_check_entry_never_accepts_a_wrong_contract, test_quote_side_from_feed_reads_an_empty_side_as_unknown, test_load_contracts_default_accepts_a_sheet
- [x] W38-4 Contract dates checked against the calendar
  - Files: config/base.toml, crates/app/src/contract_clock_book.rs, crates/app/src/contract_clock_book_tests.rs, crates/app/src/contract_clock_check.rs, crates/app/src/contract_clock_check_tests.rs, crates/app/src/contract_clock_watch.rs, crates/app/src/dhan_contract_universe.rs, crates/app/src/expiry_scope_check.rs, crates/app/src/expiry_scope_check_tests.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/contract_close_gate_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/order_runtime.rs, crates/app/tests/source_scan_budget_guard.rs, crates/common/src/config.rs, crates/common/src/contract_clock.rs, crates/common/src/lib.rs, crates/storage/src/expiry_scope_audit_persistence.rs, crates/storage/tests/wave29_chaos_and_financial_boundaries.rs, crates/storage/tests/wave30_storage_chaos_tests.rs, docs/error-runbooks/expiry-scope-error-codes.md
  - Tests: test_clock_answers_per_contract_and_keeps_both_segments_of_one_id, test_clock_is_unknown_before_publish_and_on_another_day, test_publish_skips_an_unchanged_day_and_replaces_a_changed_one, test_kind_of_class_and_clock_of_row_refuse_what_they_do_not_know, test_entry_refusal_needs_the_whole_window_before_the_close, test_is_contract_segment_covers_every_derivative_segment, test_reason_and_as_str_texts_group_before_the_minutes, test_without_a_close_counts_only_contracts, test_soonest_end_picks_the_contract_that_ends_first, test_publish_for_attach_fills_the_global_book_with_session_kind_of_the_day, test_the_contract_attach_publishes_the_book, proptest_entry_refusal_matches_the_contracts_own_close, test_judge_last_trades_is_clean_when_every_group_trades_to_its_close, test_judge_last_trades_reports_an_expiring_index_trade_after_15_30, test_judge_last_trades_judges_quietness_by_group_only, test_judge_last_trades_never_reads_nothing_as_clean, test_audit_columns_carry_the_closes_used_and_the_latest_offender, test_not_judged_and_as_str_names, test_of_groups_a_contract_by_its_own_expiry_day, test_last_trade_sql_reads_one_bounded_hour_of_the_day, test_parse_last_trades_keeps_the_segment_and_refuses_a_damaged_answer, test_check_closing_times_says_why_it_could_not_judge, test_the_evening_check_stores_the_clock_columns, proptest_judge_last_trades_finds_exactly_the_late_contracts, test_findings_follow_each_contracts_own_close, test_findings_say_nothing_with_no_open_position, test_finding_for_an_unknown_close_waits_until_15_00, test_tick_repeats_the_finding_after_a_restart_and_on_a_new_day, test_findings_survive_a_clock_stepped_back, test_the_order_runtime_ticks_the_watch, proptest_finding_for_agrees_with_the_close, test_set_contract_clock_refuses_an_entry_whose_window_outlives_its_contract, test_contract_close_gate_off_changes_nothing, test_contract_close_gate_refuses_an_unknown_close_and_ignores_a_stock, test_contract_close_gate_never_touches_an_exit, proptest_contract_close_gate_opens_until_the_window_no_longer_fits, test_contract_close_expiring_index_stops_at_15_30_and_the_rest_at_15_45, test_contract_close_reads_the_row_of_that_day_on_both_sides_of_each_change, test_contract_close_refuses_what_it_does_not_know, test_from_muhurat_answer_never_reads_a_missing_calendar_as_ordinary, test_close_row_on_names_a_source_for_every_row, test_ist_midnight_secs_is_a_whole_day, test_stamp_gives_todays_close_and_the_expiry_close, test_time_left_whole_minutes_and_whole_days_around_the_close, test_left_today_and_left_to_expiry_at_15_00_on_expiry_day, test_close_refusal_as_str_labels_are_distinct, proptest_contract_close_is_total_and_ordered, proptest_time_left_falls_with_time_and_never_reaches_zero, proptest_stamp_instants_stay_inside_their_days, test_expiry_scope_clock_default_never_reads_as_clean
- [x] W38-5 Brokerage and taxes on every paper trade
  - Files: config/base.toml, crates/app/src/lib.rs, crates/app/src/order_charges.rs, crates/app/src/order_leg_pnl_boot.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_live_fill.rs, crates/common/src/charges_config.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/tests/paper_fees_dashboard_guard.rs, crates/storage/src/order_leg_pnl_persistence.rs, crates/storage/tests/wave29_chaos_and_financial_boundaries.rs, crates/trading/src/charges/bill.rs, crates/trading/src/charges/ledger.rs, crates/trading/src/charges/mod.rs, crates/trading/src/charges/rates.rs, crates/trading/src/lib.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/order_book.rs, crates/trading/src/oms/engine/validation.rs, crates/trading/src/oms/types.rs, crates/trading/src/risk/engine.rs, crates/trading/src/risk/engine/net_pnl.rs, crates/trading/src/risk/types.rs, crates/trading/src/safety_state.rs, crates/trading/tests/risk_extreme_permutations.rs, crates/trading/tests/wave11_trading_hardening.rs, crates/trading/tests/wave12_trading_hardening.rs, crates/trading/tests/wave33_trading_extreme_tests.rs, deploy/grafana-cloud/tickvault-operator-dashboard.json
  - Tests: test_arm_off_leaves_the_engine_without_books, test_book_fill_and_leg_columns_say_unknown_for_an_unnamed_contract, test_book_fill_charges_zero_for_the_index_self_test, test_names_an_option_never_a_future_or_a_cut_name, test_a_known_option_is_priced_and_leg_columns_show_the_net, test_fill_value_paise_boundaries, test_absent_and_empty_sections_are_off, test_a_card_missing_a_rate_is_refused_not_priced_at_zero, test_base_toml_reports_charges_and_leaves_the_loss_stop_alone, paper_profit_panels_read_real_columns, test_order_leg_pnl_charge_columns_known_and_unknown, test_day_bill_matches_the_captured_calculator_lines, test_day_bill_total_paise_of_a_flat_trade_is_a_loss, test_with_fill_and_is_sane_refuse_zero_negative_and_overflow, test_exit_estimate_paise_flat_long_short_and_bad_price, proptest_fill_shares_since_sum_to_the_day_bill, proptest_day_bill_never_wraps, test_add_moves_booked_paise_exit_estimate_total_paise_contract_paise_and_deduction_rupees, test_parts_of_one_order_pay_the_fee_once_and_separate_orders_each, test_sold_first_pays_stt_on_the_opening_order, test_refused_fills_move_only_last_outcome_and_last_fill_paise_until_reset_daily, test_is_unknown_keeps_a_contract_unknown_after_one_refused_fill, test_same_id_in_two_segments_never_share_a_row, test_snapshot_and_restore_bring_back_the_books_or_say_unknown, test_a_checkpoint_without_charges_still_reads, proptest_totals_equal_the_sum_of_the_contracts, test_check_card_names_the_first_bad_field, test_check_cards_keeps_the_good_and_names_the_rest, test_resolve_picks_the_newest_started_card_and_never_falls_back, test_rate_warnings_say_old_missing_and_future_checked, test_loss_basis_stops_on_fees_only_when_the_switch_is_on, test_net_pnl_if_closed_takes_booked_and_exit_charges_off, test_set_charge_ledger_is_what_turns_book_fill_charge_and_charge_ledger_on, test_entry_blocked_by_unknown_charge_never_blocks_an_exit, test_charges_survive_a_restart_and_a_file_without_them_reads_unknown, proptest_net_loss_stop_off_is_the_old_engine_and_on_is_net
- [x] W38-6 Paper exits watched every second (off)
  - Files: config/base.toml, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_exits.rs, crates/app/src/live_fill/chain_exits_tests.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/exit_rules.rs, crates/app/src/live_fill/exit_watch.rs, crates/app/src/live_fill/fill_window.rs, crates/app/src/live_fill/mod.rs, crates/common/src/config.rs, docs/architecture/brutex-strategy-contract.md
  - Tests: test_enable_exit_watch_sells_when_the_entry_stop_is_touched_and_off_changes_nothing, test_a_stop_that_fills_short_is_sent_again_until_closed_and_exit_counters_count_it, test_an_exit_the_runtime_gave_up_is_sent_again, test_a_strategy_part_exit_that_fills_short_is_finished_and_no_more, test_a_strategy_exit_raised_on_a_tick_is_sent, test_an_owed_exit_waits_out_an_untrusted_stretch_without_rows, test_square_off_and_a_position_that_never_closes_is_written_down, test_an_entry_with_no_stop_is_refused_and_a_recipe_rule_it_cannot_read_stops_the_chain, test_a_recipe_time_exit_closes_the_position, test_a_strategy_exit_overlapping_the_stop_never_starts_an_exit_the_other_way, test_rules_from_settings_reads_every_rule_and_refuses_what_it_cannot_use, test_on_second_stop_wins_when_stop_and_target_are_touched_together, test_on_second_trail_tests_the_old_level_before_the_new_best, test_on_second_breakeven_arms_from_the_next_second_and_timed_stop_from_its_time, test_on_clock_time_exit_and_go_positive_is_judged_once, test_add_averages_against_the_position_and_replaces_only_the_order_levels, proptest_on_second_and_on_clock_equal_the_whole_window_walk, proptest_on_second_never_panics_on_extreme_prices, test_plan_keeps_sending_until_the_position_is_flat_and_then_frees_the_slot, test_plan_squares_off_and_writes_an_unclosed_position_down_once, test_entry_filled_replays_the_seconds_traded_while_the_entry_was_filling, test_owe_a_part_exit_stops_at_what_should_remain_and_a_stop_takes_over, test_plan_never_sends_an_exit_against_a_count_on_the_other_side, test_entry_filled_reads_the_side_off_the_fill_not_the_count, test_plan_drops_the_rules_of_a_position_the_runtime_refused, test_exit_window_ended_thin_asks_for_the_full_window_within_the_day, test_begin_round_runs_a_second_once_and_clear_forgets_positions, test_exit_publisher_publish_takes_the_totals, proptest_plan_never_over_closes_and_never_forgets, test_insert_for_gives_one_order_its_own_window_and_has_held_exit_sees_it, test_live_fill_exit_watch_ships_off_and_validate_refuses_bad_values
- [x] W38-7 Session bells: a strategy hears each candle end and the close (off)
  - Files: config/base.toml, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_bells.rs, crates/app/src/live_fill/chain_bells_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/paper_rows.rs, crates/app/src/live_fill/replay/mod.rs, crates/app/src/live_fill/session_bells.rs, crates/app/src/live_fill/session_bells_tests.rs, crates/app/src/live_fill/taint.rs, crates/app/src/live_fill/timing.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/live_fill_report/build_tests.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/order_runtime_square_off.rs, crates/app/src/order_runtime_square_off_tests.rs, crates/app/tests/fixtures/lf8_golden/expected_report.json, crates/app/tests/fixtures/lf8_golden/expected_summary.txt, crates/app/tests/fixtures/live_fill_report/2026-11-12/latency-2026-11-12.csv, crates/app/tests/fixtures/live_fill_report/2026-11-12/report-2026-11-12.json, crates/common/src/config.rs, crates/trading/src/brutex_host/candle_end_replay.rs, crates/trading/src/brutex_host/candle_end_replay_tests.rs, crates/trading/src/brutex_host/engine.rs, crates/trading/src/brutex_host/live_candles.rs, crates/trading/src/brutex_host/loader.rs, crates/trading/src/brutex_host/mod.rs, crates/trading/src/brutex_host/recipe.rs, crates/trading/src/brutex_host/replay.rs, crates/trading/src/brutex_host/session_grid.rs, crates/trading/src/brutex_host/session_grid_tests.rs, docs/architecture/brutex-strategy-contract.md
  - Tests: test_ring_candle_ends_after_everyone_is_in_and_when_nobody_traded, test_sixty_minute_candles_start_at_0915, test_no_session_block_changes_nothing, test_ring_candle_ends_one_time_at_a_time_after_a_stalled_pass, test_entry_at_a_candle_end_needs_the_recipes_coverage, test_entry_at_a_candle_end_without_a_candle_is_refused, test_no_entry_from_the_last_own_order_time, test_ring_clock_every_second_and_exits_without_a_candle, test_square_off_closes_the_position_at_1510, test_square_off_of_a_contract_that_stopped_trading_is_tried_again, test_square_off_after_a_restart_with_a_position_kept_by_the_runtime, test_square_off_after_a_restart_still_sees_a_feed_gap, test_no_bells_marks_a_kept_position_and_orders_nothing, test_take_clock_repeats_nothing_and_recovers_from_a_step_back, test_from_setup_refuses_sizes_that_are_not_the_recipes, test_note_late_take_late_and_hand_over, proptest_ring_candle_ends_never_before_a_candle_of_its_time, test_sod_text, test_session_gate_off_runs_only_what_the_midnight_grid_cuts_right, test_session_gate_on_needs_the_block_an_ordinary_day_and_a_calendar, test_date_of_day, test_taint_except_leaves_out_one_reason_and_still_finds_the_others, test_with_opening_ends_gives_each_opening_candle_the_opening_wait, test_worst_close_table, proptest_note_cmd_worst_close_is_never_flattering, test_note_cmd_keeps_nothing_without_a_plan_or_a_price, test_tick_closes_leftovers_at_the_worst_price_after_the_backstop, test_tick_never_makes_up_a_price_and_before_daily_reset_writes_the_leftover, test_tick_after_a_late_start_waits_for_the_chain, test_tick_reports_kept_positions_to_the_chain_once, test_replay_with_candle_ends_rings_after_the_last_row_of_each_candle_time, test_replay_with_candle_ends_refuses_an_engine_that_does_not_wait, test_replay_with_candle_ends_refuses_rows_off_the_grid_or_out_of_order, proptest_replay_with_candle_ends_accepts_the_true_winner_only, test_plan_reads_the_block_and_refuses_what_it_cannot_honour, test_timeframe_secs_reads_whole_sizes_only, test_grids_agree_only_where_the_midnight_grid_was_right, test_candle_at_starts_where_the_stored_candles_start, test_schedule_new_pop_peek_next_end_ring_the_hour_at_1015_and_the_short_last_candle, test_configure_in_session_cuts_from_the_open_and_keeps_the_second_whole_day, test_trusted_bps_never_reads_high, proptest_configure_in_session_equals_the_brutex_fold, proptest_candle_at_cuts_the_session_with_no_gap_and_no_overlap, proptest_schedule_pop_is_complete_and_ordered
- [x] W38-8 Past candles checked before a strategy may start (off)
  - Files: .claude/rules/project/historical-candles-cross-verify.md, config/base.toml, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/replay/mod.rs, crates/app/src/live_fill/warm_gate.rs, crates/app/src/live_fill/warm_source.rs, crates/app/src/live_fill/warm_start.rs, crates/app/src/live_fill/warm_start_tests.rs, crates/app/src/main.rs, crates/common/src/config.rs, crates/storage/src/candle_history_fetch.rs, crates/storage/src/lib.rs, crates/trading/src/brutex_host/engine.rs, crates/trading/src/brutex_host/history_need.rs, crates/trading/src/brutex_host/mod.rs, crates/trading/src/brutex_host/recipe.rs, docs/architecture/brutex-strategy-contract.md
  - Tests: test_off_is_not_active_requires_warm_is_false_and_switches_and_counts_are_empty, test_entry_refusal_needs_set_history_and_note_ready_on_every_timeframe, test_mark_dirty_is_per_instrument_and_mark_all_dirty_is_not, proptest_counts_and_entry_refusal_match_a_plain_model, test_day_status_of_names_every_kind_of_day, test_candles_sql_asks_one_session_and_one_row_over_the_cap, test_parse_candles_keeps_wanted_rows_and_refuses_damage, test_warm_light_tick_logs_once_a_day_from_0914_and_publish_light, test_write_report_makes_one_readable_file, test_both_switches_ship_off, test_plan_history_days_counts_regular_sessions_only_and_day_text, test_warm_up_feeds_history_discards_orders_and_lights_each_instrument, test_candles_per_session_turns_a_candle_count_into_sessions, test_warm_up_refusals_leave_a_clean_engine_and_red_lights, test_warm_up_with_nothing_needed_asks_only_the_engine, test_warm_up_feeds_a_special_session_or_refuses, test_a_damaged_duplicate_or_misplaced_candle_reddens_only_its_instrument, test_a_price_jump_between_sessions_is_reported, test_with_warm_gate_refuses_cold_entries_and_never_an_exit, test_warm_counts_follow_the_engine_on_live_candles, test_a_late_price_keeps_the_instrument_dirty_for_the_day, test_a_lost_stretch_keeps_every_instrument_dirty, test_a_start_after_the_open_is_dirty_and_reload_for_day_keeps_the_switches, proptest_history_candles_equal_a_plain_fold, proptest_warm_up_never_panics_on_any_rows, test_segment_code_of_round_trips_every_segment, test_single_day_copy_refuses_none_and_two, test_read_history_csv_keeps_wanted_rows_and_volume_magnitude, test_read_history_csv_refuses_damage, proptest_read_history_csv_never_panics, proptest_split_record_round_trips, test_check_wants_exactly_one_bounded_row_per_timeframe, test_need_of_finds_the_row_of_a_timeframe, test_parse_recipe_reads_and_checks_history_needed, test_history_needed_json_has_no_defaults
- [x] W38-9 Price-limit report for each order
  - Files: config/base.toml, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/dhan_universe.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_price_tests.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/price_bands/job.rs, crates/app/src/price_bands/mod.rs, crates/app/src/price_bands/nse_file.rs, crates/app/src/price_bands/paper.rs, crates/app/src/price_bands/stock_watch.rs, crates/app/tests/price_bands_wiring_guard.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/price_bands_config.rs, crates/storage/src/gz_text.rs, crates/storage/src/lib.rs, crates/trading/src/brutex_host/mod.rs, crates/trading/src/brutex_host/price_limits.rs
  - Tests: test_paper_buy_never_fills_at_or_above_the_highest_legal_price, test_paper_entry_with_no_band_is_refused_with_its_reason, test_built_row_says_which_band_was_used, test_previous_session_matches_brutex_file_days, test_load_day_good_file_then_each_problem, test_spawn_starts_the_loader_only_when_something_needs_it, test_default_gate_is_private_per_call_under_test, test_day_number_is_the_date_the_tests_say, test_configure_sets_checks_daily_band_checks_recent_trades_checks_stock_move_once, test_recent_trades_rule_from_config_or_none, test_band_of_and_publish_day_only_answer_for_their_day, test_stock_refusal_names_each_reason_after_set_spot_prices, test_note_stock_close_keeps_the_first_close_of_each_day, test_nse_file_name_is_the_exchange_name, test_expiry_ymd_reads_the_1980_clock, test_parse_nse_contract_file_and_match_bands, test_match_bands_drops_an_id_on_two_contracts, test_parse_nse_contract_file_refuses_wrong_and_damaged_files, test_parse_nse_contract_file_same_contract_twice, proptest_parse_nse_contract_file_never_panics, test_all_switches_off_is_the_plain_limit_and_keeps_nothing, test_price_keeps_an_entry_inside_the_band_on_its_own_step, test_price_refuses_an_entry_with_no_moved_or_reached_band_on_second_and_new_day, test_price_sends_every_exit_and_names_what_it_saw, test_price_recent_trades_refuses_entries_and_pulls_exits_back, test_price_recent_trades_without_numbers_and_off_nse, test_price_stock_check_asks_entries_only, proptest_an_exit_is_always_priced, proptest_an_accepted_entry_is_inside_the_band, test_stock_watch_from_master_keeps_marked_and_unreadable, test_stock_watch_from_master_refuses_a_file_it_cannot_read, test_read_stock_watch_only_answers_for_its_own_day, the_drain_shares_its_prices_and_each_stocks_previous_close, test_spawn_is_called_before_the_paper_chain_boots, test_save_stock_watch_is_called_before_the_master_text_is_dropped, the_chain_prices_every_order_through_the_price_rules, test_price_bands_config_absent_and_empty_are_all_off, test_job_needed_when_something_must_be_loaded, test_recent_trades_rule_on_picks_the_row_in_force, test_base_toml_price_bands_checks_ship_off, test_read_gz_text_round_trip_and_refusals, test_contract_band_checked_limits_tick_paise_and_holds, test_band_state_unknown_holds_moved_and_day_range_widen, test_locked_for_is_the_last_tick_on_our_side_only, test_recent_trades_rule_checked_refuses_an_unfilled_rule, test_recent_trades_empty_push_second_and_check_match_brutex, test_recent_trades_low_price_uses_rupees_and_edges_of_the_window, test_stock_step_rule_checked_and_near_stock_step_edges, proptest_recent_trades_check_equals_the_full_list_model, proptest_near_stock_step_never_panics_and_is_symmetric, proptest_locked_for_and_band_state_survive_any_i64
- [x] W38-10 Orders above the exchange size limit split (off)
  - Files: config/base.toml, crates/app/src/freeze_limits.rs, crates/app/src/freeze_limits_tests.rs, crates/app/src/lib.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/order_runtime_tracker.rs, crates/common/src/config.rs, crates/common/src/freeze_limits_config.rs, crates/common/src/lib.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/freeze_gate.rs, crates/trading/src/oms/engine/tests/freeze_gate_tests.rs, crates/trading/src/oms/freeze.rs, crates/trading/src/oms/mod.rs, crates/trading/src/oms/rate_limiter.rs
  - Tests: test_ist_clock_turns_over_at_ist_midnight, test_csv_day_and_is_dated_table_read_only_their_own_names, test_assemble_builds_the_day_from_both_kinds_of_file, test_assemble_keeps_the_last_good_file_and_marks_it_old, test_assemble_refuses_when_nothing_is_usable, test_read_files_takes_the_newest_and_leaves_other_names, test_start_and_tick_do_nothing_while_off, test_tick_retries_each_minute_and_starts_over_at_midnight, test_entry_block_names_the_reason_and_keeps_orders_for_exits, test_place_in_pieces_cuts_only_above_the_limit, test_piece_of_shares_the_fill_out_in_order, test_tracker_puts_every_piece_of_a_cut_resend_on_the_pending_book, test_freeze_limit_cuts_a_big_exit_and_refuses_a_big_entry, test_freeze_limit_unknown_or_part_filled_exit_still_goes_out, test_freeze_limits_default_is_off_and_matches_an_empty_section, test_validate_names_each_field_out_of_range, test_base_toml_ships_freeze_limits_off, test_set_freeze_book_makes_place_order_refuse_above_the_limit, test_needs_pieces_one_lot_above_the_limit_still_goes_out, test_modify_order_refuses_only_a_raise_above_the_limit, test_place_paper_in_pieces_and_order_budget_left_count_to_the_limit, test_place_paper_in_pieces_refuses_a_live_oms, test_place_order_sliced_uses_the_smaller_limit, test_parse_dated_table_reads_columns_by_name, test_parse_dated_table_refuses_anything_malformed, test_parse_qtyfreeze_csv_reads_nse_padding_and_refuses_other_files, test_from_rows_dates_newest_from_changes_between_and_conflicts, test_build_limit_and_day_key_on_id_and_segment, test_one_order_max_and_exit_piece_units_boundaries, test_compute_lot_slices_keeps_every_piece_whole_lots, test_entry_refusal_names_each_reason, proptest_compute_lot_slices_adds_up_in_whole_lots, proptest_entry_refusal_agrees_with_the_cut, proptest_total_on_any_input, proptest_from_rows_ignores_order, test_check_many_charges_every_piece_up_to_the_limit, test_would_admit_many_matches_one_by_one, test_try_consume_many_now_and_left_now_count_to_the_limit, test_left_at_and_a_request_bigger_than_the_minute
- [x] W38-11 Market-wide halt seen and recorded; pausing paper orders is off
  - Files: config/base.toml, crates/api/src/handlers/market_halt.rs, crates/api/src/handlers/mod.rs, crates/api/src/lib.rs, crates/app/src/dhan_feed_stack/feed_time_page.rs, crates/app/src/dhan_feed_stack/ltt_feed.rs, crates/app/src/dhan_feed_stack/silence_sweep.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_halt.rs, crates/app/src/live_fill/chain_halt_tests.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/market_halt/mod.rs, crates/app/src/market_halt/watcher.rs, crates/app/src/market_halt/watcher_tests.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/app/tests/market_halt_wiring_guard.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/market_halt.rs, crates/common/src/market_halt_tests.rs, crates/core/src/websocket/silence_calendar.rs, crates/storage/src/lib.rs, crates/storage/src/market_halt_events_persistence.rs, crates/storage/src/partition_manager.rs
  - Tests: test_command_from_reads_the_three_actions_and_refuses_the_rest, test_answer_needs_a_running_look_out, test_view_at_shows_the_halt, test_get_market_halt_and_set_market_halt_with_no_look_out, test_send_owed_exits_sends_a_caught_exit_once_at_the_new_price, test_send_owed_exits_does_not_wait_for_the_rule_table, test_owe_refused_exit_is_inert_with_the_guard_off, test_send_owed_exits_checks_the_position_again, test_send_owed_exits_drops_an_exit_no_halt_touched, test_settle_owed_exits_at_close_records_the_open_position_once, test_owe_unfilled_exit_keeps_whole_lots_of_what_is_left, test_halt_refuses_entry_while_halted_or_unknown, test_halt_refuses_entry_changes_nothing_with_the_guard_off, test_halt_refuses_entry_only_on_the_candle_the_halt_touched, test_refuse_held_entry_in_halt_stops_a_held_entry_and_never_the_exit, test_is_halt_refusal_knows_its_own_reasons_only, test_turn_on_note_tick_index_reading_and_last_trades, test_silence_checks_paused_now_ist_secs_and_default_switch_start_inert, test_close_latch_believes_a_repeated_value_only, test_second_drives_a_halt_from_feed_ticks_and_keeps_the_rows, test_second_takes_the_owners_command, test_save_and_load_round_trip_and_a_torn_file_is_an_error, test_clock_and_log_event_read_every_state, test_checked_rules_needs_a_filled_table, test_send_rows_keeps_everything_when_the_database_is_down, entries_only_and_after_the_feed_time_gates, the_watcher_boots_before_the_chain_and_is_fed_by_live_packets_only, only_the_silence_checks_stand_down, no_page_no_order_and_off_in_the_tracked_config, test_parse_hhmm_accepts_only_two_digit_times, test_from_config_refuses_a_table_nobody_checked_or_with_holes, test_outcome_follows_the_time_of_day, test_crosses_highest_crossed_and_move_bps_are_exact_both_ways, test_step_a_ten_percent_fall_halts_reopens_and_does_not_halt_twice, test_step_a_twenty_percent_fall_closes_the_day_until_midnight, test_step_a_late_ten_percent_fall_does_not_halt, test_step_a_bad_print_is_suspected_for_ten_seconds_only, test_step_silence_alone_never_halts_and_is_reported_once, test_step_a_holiday_showing_yesterdays_trades_is_not_reported_quiet, test_step_a_gap_open_past_the_level_waits_for_the_quiet_after_it, test_step_records_the_owners_clear_as_the_owners, test_step_trades_back_in_an_owners_halt_turns_the_feed_checks_on_again, test_step_only_options_frozen_is_not_a_halt, test_step_the_feed_dying_with_the_crossing_still_halts, test_step_sensex_alone_can_halt, test_step_with_no_rules_or_no_close_stays_unknown, test_drill_2021_02_24_outage_is_the_owners_to_mark, test_drill_march_2020_halts, test_step_clear_uses_up_the_level, test_new_restores_a_halt_after_a_restart, test_code_label_and_entry_refusal_cover_every_state, test_publish_is_fresh_state_at_trading_from_touches_halt_and_halt_windows, test_overlaps_does_not_count_either_end, test_set_effects_guards_orders_and_entry_refusal, test_pauses_silence_checks_ends_after_the_expected_restart, proptest_step_keeps_windows_ordered_and_a_quiet_crash_shut, proptest_crosses_is_symmetric, test_market_halt_events_ddl_statements_key_and_self_heal, test_encode_market_halt_event_ilp_writes_known_values_only, test_ensure_market_halt_events_table_and_write_market_halt_event_report_a_dead_database
- [x] W38-12 A strategy rule picks its strike and contract (off)
  - Files: config/base.toml, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain/rule_orders.rs, crates/app/src/live_fill/chain/rule_orders_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/strike_rules_boot.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/moneyness.rs, crates/common/src/strike_rules_config.rs, crates/trading/src/brutex_host/check_files.rs, crates/trading/src/brutex_host/engine.rs, crates/trading/src/brutex_host/loader.rs, crates/trading/src/brutex_host/mod.rs, crates/trading/src/brutex_host/recipe.rs, crates/trading/src/brutex_host/replay.rs, crates/trading/src/brutex_host/strike_quiz.rs, crates/trading/src/brutex_host/strike_rule.rs, crates/trading/src/brutex_host/strike_rule_tests.rs, crates/trading/src/brutex_host/tests.rs, crates/trading/tests/wave33_trading_extreme_tests.rs, docs/architecture/brutex-strategy-contract.md, docs/error-runbooks/rest-1m-pipeline-error-codes.md
  - Tests: test_decide_by_rule_buys_the_named_contract_at_its_own_price, test_decide_by_rule_exit_closes_the_contract_it_opened, test_decide_by_rule_exit_with_nothing_open_is_a_named_refusal, test_decide_by_rule_refuses_each_unknown_by_name, test_decide_by_rule_refuses_a_silent_or_stale_contract, test_decide_by_rule_picks_by_premium_from_the_live_quotes, test_decide_by_rule_skips_a_signal_candle_that_took_a_late_price, test_set_strike_book_and_the_cap_on_contracts_opened_by_rule, test_decide_by_rule_never_closes_another_rules_contract, test_decide_by_rule_feed_time_alarm_stops_entries_not_exits, test_build_strike_book_uses_the_streamed_expiry_of_each_underlying, test_build_strike_book_leaves_out_what_the_file_does_not_settle, test_build_strike_book_ignores_the_bse_chain_of_the_same_share, test_strike_book_for_is_none_when_off_and_empty_without_a_file, test_compare_lists_names_gaps_lost_strikes_and_lost_chains, test_an_absent_or_empty_section_is_off_with_no_limits, test_base_toml_ships_the_rules_off, test_check_strike_answers_passes_the_written_cases, test_check_strike_answers_refuses_the_first_difference, test_check_strike_answers_refuses_a_malformed_file, test_check_folder_is_run_by_the_loader, test_check_folder_needs_the_file_when_signals_name_rules, test_push_by_rule_and_rule_of_keep_each_rule_with_its_intent, proptest_check_strike_answers_never_panics, test_pick_gives_the_fixed_nifty_answers, test_pick_names_the_leg_the_expiry_and_the_atm, test_pick_counts_listed_strikes_where_there_is_no_fixed_grid, test_pick_refuses_where_a_missing_index_strike_moves_the_answer, test_pick_refuses_a_spot_that_is_missing_or_off_the_list, test_new_keeps_a_doubtful_leg_as_a_strike_that_cannot_be_picked, test_parse_reads_only_the_written_forms, test_as_str_is_distinct_for_every_refusal, test_pick_by_premium_buys_on_the_ask_and_sells_on_the_bid, test_pick_by_premium_refuses_when_the_nearer_strike_has_no_usable_price, test_pick_by_premium_refuses_until_both_limits_are_set, test_strike_book_insert_ladder_limits_and_underlyings, proptest_pick_equals_the_fixed_grid_on_a_full_chain, proptest_pick_at_the_money_is_the_nearest_listed_strike, proptest_pick_by_premium_answers_only_within_its_limits, proptest_parse_never_panics_and_round_trips
- [x] W38-13 Each strategy keeps its own book (off)
  - Files: config/base.toml, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/paper_rows.rs, crates/app/src/live_fill/strategy_books.rs, crates/app/src/live_fill/strategy_books_state.rs, crates/app/src/live_fill/strategy_books_tests.rs, crates/app/src/live_fill/strategy_desk.rs, crates/app/src/live_fill/strategy_desk_tests.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/live_fill_report/build_tests.rs, crates/app/src/order_runtime_live_fill.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/strategy_books_config.rs, crates/trading/src/brutex_host/engine.rs, crates/trading/src/brutex_host/tests.rs, docs/architecture/brutex-strategy-contract.md
  - Tests: test_encode_books_and_decode_books_round_trip_and_refuse_every_flipped_byte, test_store_books_then_load_books_today_other_day_absent_and_unreadable, test_books_writer_start_publish_lands_and_failing_clears_when_the_disk_returns, test_recipe_of_score_total_paise_and_group_reading, test_entry_stop_for_no_limit_owner_off_and_stop_cause_as_str, test_on_held_on_sent_on_report_answer_what_was_really_booked, test_on_refused_and_on_ended_leave_the_book_as_it_was, test_on_mark_loss_limit_stops_one_strategy_and_held_entry_stop_never_an_exit, test_on_report_a_change_no_order_explains_stops_only_the_owner, test_saved_restore_and_stop_all_carry_owners_scores_and_stops, test_restore_judges_the_whole_score_once_and_the_limit_of_today, test_restore_keeps_what_an_absent_strategy_lost_and_an_unreadable_day, test_on_count_a_position_the_runtime_lost_is_never_told_as_a_fill, test_on_mark_shares_found_without_a_price_show_no_invented_profit, test_stop_cause_is_stop_reason, test_with_writer_end_of_pass_saves_changes_and_a_failed_save_stops_entries, proptest_score_equals_cash_plus_open_shares, proptest_two_strategies_never_touch_each_other, test_build_desk_chain_one_strategy_cannot_open_or_close_anothers_trade, test_loss_limit_stops_one_strategy_while_its_exit_and_the_other_go_on, test_order_ended_unbooked_tells_the_strategy_its_entry_never_went_out, test_no_limit_set_opens_nothing, test_attach_strategy_books_after_a_restart_keeps_the_owner_and_lets_the_exit_through, test_build_desk_and_book_members_order_by_priority_and_leave_out_by_name, test_desk_gives_each_strategy_its_own_bars_and_sends_exits_first, test_desk_configure_leaves_out_only_the_one_that_refuses, test_strategy_stop_reject_is_worked_out_share, test_defaults_are_off_and_a_missing_limit_reads_zero, test_entry_finds_by_exact_name_and_keeps_the_order, test_validate_refuses_too_many_empty_padded_and_repeated_names, test_intent_sink_set_owner_and_owner_follow_each_push
- [x] W38-14 A strategy gets its holdings back after a restart (off)
  - Files: config/base.toml, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_restart.rs, crates/app/src/live_fill/chain_restart_tests.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/taint.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/live_fill_report/build_tests.rs, crates/app/src/live_fill_report/rows.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_restart.rs, crates/app/src/order_runtime_restart_tests.rs, crates/app/src/restart_holding.rs, crates/app/src/restart_holding_tests.rs, crates/app/tests/trade_safety_wiring_guard.rs, crates/common/src/config.rs, crates/storage/src/live_order_events_persistence.rs, crates/trading/src/risk/engine.rs, docs/error-runbooks/order-readiness-error-codes.md
  - Tests: test_enable_restart_apply_handback_lets_a_strategy_exit_through_the_cut_candle, test_entries_wait_for_the_check_and_for_the_held_trade_to_close, test_a_blocked_entry_is_written_down_and_not_held, test_a_passed_stop_closes_the_handed_over_trade_with_a_silent_strategy, test_new_holding_closes_a_contract_outside_the_list_the_engine_never_sees, test_a_passed_stop_is_not_replaced_by_a_part_exit, test_a_strategy_exit_refused_while_held_is_owed, test_an_unbooked_exit_is_asked_again, test_a_refused_strategy_exit_of_a_held_trade_is_owed, test_new_day_forgets_handed_over_trades, proptest_a_handed_over_trade_never_over_closes_and_obeys_its_stop, test_taint_of_except_skips_one_reason_only, test_held_positions_are_signed_shares_per_segment_without_flat_rows, test_held_outside_skips_listed_flat_and_older_day_contracts, test_begin_hands_over_the_book_and_opens_entries_only_after_the_reset, test_note_open_at_reset_and_open_with_marks_write_one_row_per_open_position, test_note_not_carried_names_positions_only_of_an_older_day, test_begin_run_publish_pushed_and_take_keep_only_the_newest_run, test_install_handback_and_current_handback_share_one_mailbox, test_load_held_outside_without_a_readable_file_names_nothing, test_entry_note_exit_note_and_parse_note_round_trip, test_read_records_follows_a_trade_through_adds_part_exits_and_a_flip, test_compare_finds_every_way_a_book_and_its_rows_differ, test_levels_for_owes_a_lost_exit_only_when_it_closes_the_trade, test_judge_waits_for_late_rows_before_it_calls_an_order_lost, test_passed_long_and_short_stop_before_target, test_look_back_sql_and_parse_look_back_use_a_new_day_low_only_when_it_moved, test_bare_row_lost_row_restored_row_and_send_rows_are_writable, test_ist_date_is_the_ist_day, test_run_records_check_never_opens_entries_when_rows_cannot_be_read, proptest_read_records_and_compare_agree_with_a_plain_sum, test_last_mark_in_segment_is_per_segment_and_none_before_a_mark
- [x] W38-15 Quality score per contract per day; the gate is off
  - Files: config/base.toml, crates/app/src/contract_quality/evening.rs, crates/app/src/contract_quality/evening_tests.rs, crates/app/src/contract_quality/gate.rs, crates/app/src/contract_quality/grade.rs, crates/app/src/contract_quality/grade_tests.rs, crates/app/src/contract_quality/live.rs, crates/app/src/contract_quality/live_tests.rs, crates/app/src/contract_quality/mod.rs, crates/app/src/contract_quality/needs.rs, crates/app/src/contract_quality/quiet.rs, crates/app/src/contract_quality/report.rs, crates/app/src/contract_quality/report_tests.rs, crates/app/src/contract_quality/socket_log.rs, crates/app/src/contract_quality/spans.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/silence_sweep.rs, crates/app/src/dhan_feed_stack/subscribe_reconcile_tests.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/main_feed_backup.rs, crates/app/src/subscribe_reconcile.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/common/src/config.rs, crates/common/src/contract_quality_config.rs, crates/common/src/lib.rs, crates/storage/src/contract_quality_persistence.rs, crates/storage/src/lib.rs, crates/storage/src/partition_manager.rs, crates/storage/tests/ilp_overflow_bound_guard.rs
  - Tests: test_may_start_run_never_reaches_the_session_or_the_scheduled_stop, test_session_of_a_trading_day_a_muhurat_day_and_a_holiday, test_session_day_before_skips_weekends_and_holidays, test_days_to_look_at_today_only_once_its_session_is_over, test_day_start_ist_nanos_is_the_wall_clock_midnight, test_write_day_without_a_database_or_out_of_time_is_an_error, test_run_day_without_a_database_writes_nothing_and_says_later, test_finish_run_a_failed_day_leaves_its_attempts_to_the_loop, test_entry_block_is_none_while_the_gate_is_off_as_default_gate_ships, test_entry_block_with_the_gate_on_and_nothing_known_refuses_and_register_gate_metrics, test_judge_marks_and_the_owners_choice_for_unknown, test_publish_marks_and_has_marks_for_another_day_read_as_unknown, test_grade_of_a_reused_derivative_id_is_unknown_and_a_share_keeps_its_mark, test_publish_live_a_dead_socket_is_a_hole_unless_the_backup_delivers, test_note_live_checked_an_old_check_is_not_trusted, test_publish_needs_below_the_minimum_or_from_another_day_refuses, test_sockets_now_judge_delivering_reaches_and_read_connected, test_entry_block_as_str_is_distinct, proptest_judge_passes_only_when_everything_is_known_and_good, test_session_new_minute_of_and_minute_span, test_minute_set_insert_contains_count_ignores_a_minute_past_the_end, test_candle_day_add_takes_the_magnitude_and_skips_a_bar_with_no_tick, test_grade_as_str_and_from_stored_round_trip, test_mark_day_full_day_is_ok, test_mark_day_socket_gap_with_a_whole_minute_is_bad_and_names_the_socket, test_mark_day_a_short_gap_that_loses_no_whole_minute_is_usable, test_mark_day_a_backup_copy_covers_the_gap_unless_its_socket_is_down_or_unknown, test_mark_day_a_restart_is_process_down_then_not_subscribed, test_mark_day_a_hole_filled_later_is_still_a_hole_and_says_so, test_mark_day_silence_is_a_hole_only_between_two_busy_minutes, test_mark_day_a_thin_option_is_unknown_never_bad, test_mark_day_a_late_contract_is_judged_from_its_own_start, test_mark_day_an_app_that_was_not_up_at_the_open_lost_those_minutes, test_mark_day_a_silence_beside_a_halt_is_not_judged, test_mark_day_missing_inputs_are_unknown_and_named, test_mark_day_a_proved_loss_is_bad_even_when_an_input_is_missing, test_open_market_minutes_a_halt_shortens_the_day_and_a_dead_socket_does_not, test_hole_source_as_str_is_distinct_and_only_silence_is_not_live_blind, proptest_mark_day_never_overclaims, proptest_a_backup_copy_only_ever_shrinks_the_blind_time, test_poll_writes_the_day_record_and_publishes_the_live_map, test_poll_over_midnight_starts_a_new_day_with_everything_held, test_poll_a_failed_write_is_written_whole_later, test_watch_book_is_dropped_with_its_lane, test_judge_says_each_change_once, test_newly_quiet_names_only_the_strategys_own_and_only_once, test_name_keys_is_bounded, test_poll_keeps_the_gate_from_trusting_an_unsubscribed_instrument, test_secs_of_day_wraps_at_ist_midnight, test_register_needed_and_needed_now_keep_each_instrument_once_by_segment, test_check_needed_names_the_missing_and_enough_rounds_against_the_entry, proptest_enough_matches_the_exact_share, test_note_slot_keeps_the_longest_stretch_and_the_one_now, test_note_slot_starts_again_for_a_new_day_or_instrument, test_publish_quiet_book_hands_the_newest_book_to_live_quiet_book, proptest_note_slot_read_day_round_trips, test_candles_sql_reads_whole_minutes_and_one_row_past_the_cap, test_gaps_sql_and_marks_sql_cover_the_day_and_a_gap_that_reaches_into_it, test_parse_rows_refuses_a_cut_read_and_a_wrong_shape, test_candle_days_add_keys_by_segment_and_index_minutes, test_day_gaps_claims_only_whole_seconds_inside_the_day, test_build_day_marks_every_instrument_and_lists_each_hole, test_build_day_a_socket_that_never_came_back_counts_from_the_record_alone, test_build_day_an_app_that_died_and_never_came_back_is_not_an_early_close, test_build_day_without_a_socket_record_nothing_is_ok_or_bad, test_marks_for_gate_reads_the_stored_words, proptest_day_gaps_never_claims_more_than_the_gap, test_lines_for_writes_only_changes_and_parse_socket_log_reads_them_back, test_lines_for_a_down_socket_is_only_claimed_while_it_was_seen_down, test_process_line_ends_what_the_earlier_process_held, test_alive_line_and_again_line_show_when_no_process_was_running, test_parse_socket_log_counts_every_line_it_cannot_read, test_append_socket_log_then_read_socket_log_then_sweep_socket_logs_at_socket_log_path, proptest_parse_socket_log_never_panics_and_stays_run_forward, proptest_tidy_subtract_intersect_covered_secs_match_a_second_by_second_day, test_quality_gate_refuses_entries_and_never_changes_an_exit, test_note_wire_slot_and_assignments_if_moved_name_each_socket_once_per_change, test_contract_quality_config_absent_section_leaves_the_gate_off, test_contract_quality_config_validate_names_the_field, test_base_toml_contract_quality_gate_ships_off, test_dedup_keys_carry_ts_day_composite_id_and_feed, test_contract_quality_create_ddl_is_day_partitioned_with_its_key, test_contract_quality_ddl_statements_self_heal_both_tables_and_never_drop, test_append_quality_writes_every_column_stamped_at_the_day, test_append_hole_writes_every_column_stamped_at_the_start, test_flush_without_a_sender_reports_and_keeps_the_rows, test_ensure_contract_quality_tables_refuses_when_questdb_is_unreachable
- [x] W38-16 Overnight gap, split and bonus check before the open; blocking is off
  - Files: config/base.toml, crates/api/src/handlers/fno_stocks.rs, crates/api/src/handlers/mod.rs, crates/api/src/handlers/overnight_view.rs, crates/api/src/handlers/stock_movers.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/dhan_universe.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/operator_movers.rs, crates/app/src/overnight_changes/compare.rs, crates/app/src/overnight_changes/compare_tests.rs, crates/app/src/overnight_changes/job.rs, crates/app/src/overnight_changes/job_tests.rs, crates/app/src/overnight_changes/mod.rs, crates/app/tests/overnight_changes_wiring_guard.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/overnight_changes.rs, crates/trading/src/corporate_actions.rs, crates/trading/src/lib.rs
  - Tests: test_drop_previous_closes_touches_only_the_named_shares, test_note_names_the_shares_and_never_outgrows_the_wire, test_not_comparable_reads_only_a_whole_record_of_that_day, test_overnight_gate_refuses_only_new_positions_in_a_changed_name, test_compare_an_ordinary_morning_finds_nothing, test_compare_a_split_with_kept_ids_and_with_new_ids, test_compare_a_reverse_split_and_a_plain_lot_revision, test_compare_a_dividend_shift_is_proved_only_by_kept_ids, test_compare_judges_each_expiry_by_itself, test_compare_ids_reissued_and_reused, test_compare_an_expiry_that_vanished_or_moved, test_compare_new_gone_and_renamed_names, test_compare_lots_missing_mixed_and_doubled_rows, test_digest_counts_unusable_rows_and_segment_of_keeps_exchanges_apart, test_comparable_refuses_an_empty_or_cut_file, test_compare_shares_names_each_kind_of_change, test_compare_shares_a_missing_isin_is_not_a_changed_one, test_is_test_name_keeps_the_exchange_dummies_out, test_normalise_one_spelling, test_compare_a_whole_day_sized_file, proptest_compare_sees_every_ratio, proptest_compare_added_strikes_are_never_a_change, proptest_compare_never_panics_on_odd_rows, test_evaluate_a_split_is_named_and_the_quiet_name_is_not, test_evaluate_a_cleared_name_trades_again_and_stays_on_the_record, test_evaluate_prices_decide_what_may_be_shown, test_evaluate_without_an_earlier_session_nothing_is_called_clean, test_evaluate_falls_back_to_an_older_session_and_says_so, test_earlier_sessions_skips_a_weekend_file, test_ex_dates_a_refused_list_is_said_and_changes_nothing, test_ex_dates_marks_today_shows_what_comes_and_leaves_dividends_alone, test_look_saves_once_and_works_again_only_on_a_change, test_look_an_evening_rewrite_is_never_compared, test_keep_morning_files_takes_none_written_after_the_close, test_look_a_folder_it_cannot_write_is_tried_again, test_look_reports_a_day_not_compared_once_after_the_deadline, test_price_sql_is_bounded_and_parse_prices_reads_the_answer, test_fetch_prices_puts_both_answers_together_and_reports_a_dead_database, proptest_judge_follows_its_limits, proptest_judge_needs_three_real_prices, test_refuses_a_changed_name_everywhere_and_nothing_else, test_set_blocking_off_refuses_nothing_and_a_day_without_a_table_refuses_all, test_build_table_not_compared_passes_only_cleared_names, test_build_table_an_id_under_two_names_is_unchecked, test_publish_and_count_refusal_reasons_are_distinct, proptest_refuses_unknown_is_never_allowed, the_switch_is_armed_before_the_paper_chain_boots, the_chain_asks_only_for_entries, the_check_never_pages_and_never_places_an_order, test_parse_overnight_record_takes_only_this_format_and_this_date, test_overnight_record_file_name_carries_the_date, test_overnight_check_config_defaults_off_and_job_needed, test_base_toml_overnight_check_does_not_block_entries, test_blocks_and_rescales_price_by_kind, test_parse_action_list_reads_a_sourced_and_a_measured_row, test_parse_action_list_refuses_damage_and_unlawful_rows, test_as_str_reads_back_as_the_same_kind, proptest_parse_action_list_never_panics, proptest_parse_action_list_refuses_any_changed_byte
- [x] W38-17 Diary of every paper decision
  - Files: config/base.toml, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/mod.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/trade_diary/bars.rs, crates/app/src/trade_diary/journal.rs, crates/app/src/trade_diary/journal_tests.rs, crates/app/src/trade_diary/mod.rs, crates/app/src/trade_diary/mod_tests.rs, crates/app/src/trade_diary/store.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/trade_diary_config.rs, crates/storage/src/lib.rs, crates/storage/src/partition_manager.rs, crates/storage/src/strategy_diary_persistence.rs, docs/error-runbooks/wave-2-error-codes.md
  - Tests: test_push_keeps_the_values_and_the_decision, test_push_says_not_ready_for_an_instrument_without_a_candle, test_push_past_a_full_ring_is_counted_and_never_waits, test_from_recipe_labels_reach_the_row, test_take_stops_at_the_days_limit_and_starts_again_the_next_day, test_on_fill_opens_then_closes_one_trade_with_every_number, test_on_fill_short_trade_gains_when_the_price_falls, test_on_fill_unknown_charges_leave_charges_and_net_empty, test_on_fill_one_exit_closes_two_entries_oldest_first, test_on_fill_two_exits_close_one_entry_once, test_on_fill_an_entry_the_other_way_closes_and_opens, test_on_fill_an_exit_without_a_trade_is_never_a_new_trade, test_on_fill_other_strategies_and_segments_never_mix, test_on_fill_without_shares_or_a_price_marks_the_day_and_books_nothing, test_on_records_lost_marks_what_is_open_and_the_day_only, test_end_day_with_no_trades_no_strategy_and_no_session, test_end_day_a_trade_still_open_has_no_result, test_on_app_start_the_same_day_picks_the_open_trade_up, test_on_day_begun_says_when_the_app_was_first_up, test_end_day_a_loaded_strategy_that_never_ran_is_not_a_quiet_day, test_on_fill_trades_the_paper_book_does_not_hold_never_get_a_result, test_move_back_to_goes_on_with_today_and_says_so, test_take_rows_lost_counts_only_what_no_longer_fits, test_open_trades_and_decisions_are_bounded, test_average_rounds_to_the_nearest_paisa_and_refuses_no_shares, proptest_no_share_and_no_paisa_is_lost, proptest_extreme_amounts_saturate, test_note_decision_note_fill_note_mark_note_bar_do_nothing_before_boot, test_fill_of_copies_the_row_and_never_guesses_a_missing_amount, test_send_never_waits_and_counts_every_drop, test_open_diary_day_turns_a_minute_after_the_paper_book_is_emptied, test_close_days_writes_each_missed_session_day_once, test_close_days_jumps_a_very_long_gap, test_idle_reason_names_every_outcome, test_take_a_dropped_message_marks_the_open_trade, test_take_a_price_alone_waits_for_the_timer, test_save_and_send_keeps_rows_in_the_file_while_the_database_is_away, test_start_with_a_damaged_file_says_records_lost, test_start_with_a_file_from_a_later_day_goes_on_with_today, test_up_since_waits_for_the_date_and_nine_o_clock, test_every_second_never_counts_a_day_the_app_was_not_up, test_every_second_past_midnight_the_old_setup_is_not_running, test_boot_off_installs_nothing_and_the_shipped_config_is_on, test_recipe_version_and_labels_come_from_the_setup, test_save_diary_file_then_load_diary_file_round_trips, test_load_diary_file_sets_a_damaged_or_foreign_file_aside, test_save_diary_file_reports_a_folder_it_cannot_make, test_send_rows_saves_every_row_when_the_database_accepts, test_send_rows_gives_up_only_the_bad_row, test_send_rows_keeps_every_row_when_the_database_is_away, test_validate_and_default_off, test_strategy_trades_ddl_statements_create_heal_and_key, test_strategy_bar_values_ddl_statements_add_the_value_columns, test_value_column_names_refuses_what_would_mix_two_values, test_append_trade_writes_every_column_once, test_append_trade_leaves_unknown_amounts_null, test_append_bar_writes_values_and_skips_what_is_not_a_number, test_flush_without_a_database_is_an_error_and_discard_pending_empties, test_trade_state_as_str_is_distinct_for_every_state, test_blank_row_survives_the_diary_file, test_ensure_strategy_trades_table_and_ensure_strategy_bar_values_table_unreachable
- [x] W38-18 Owner stop, pause and close buttons for paper trading (off)
  - Files: config/base.toml, crates/api/src/handlers/mod.rs, crates/api/src/handlers/trading_control.rs, crates/api/src/handlers/trading_control_tests.rs, crates/api/src/lib.rs, crates/api/tests/debug_auth_gate.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill_report/build.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/order_runtime_owner.rs, crates/app/src/order_runtime_owner_tests.rs, crates/app/src/order_runtime_tracker.rs, crates/app/src/owner_trading.rs, crates/app/tests/owner_trading_wiring_guard.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control/telegram_route_tests.rs, crates/aws-lambdas/src/operator_control/trading_buttons.rs, crates/aws-lambdas/src/operator_control_console.html, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/owner_control.rs, crates/common/src/owner_control_tests.rs, crates/core/src/notification/events.rs, crates/storage/src/lib.rs, crates/storage/src/order_audit_persistence.rs, crates/storage/src/owner_action_audit.rs, crates/trading/src/risk/engine.rs
  - Tests: test_trading_control_stop_then_resume_round_trip, test_trading_control_a_silent_engine_is_never_confirmed, test_trading_control_switched_off_bad_action_and_bad_id_change_nothing, test_trading_control_raw_text_is_not_stored_and_a_mistyped_name_is_told, test_status_text_never_says_allowed_while_halted_or_silent, test_close_text_says_closed_only_when_flat, test_trading_buttons_always_need_the_key, test_owner_stop_and_pause_refuse_entries_and_another_strategys_pause_does_not, test_owner_stop_lets_the_strategys_exit_through, test_owner_resume_never_fires_an_entry_decided_before_it, test_owner_close_everything_exits_what_is_held_and_nothing_else, test_owner_close_everything_repeats_until_flat_when_volume_is_thin, test_owner_refusal_refuses_an_entry_and_never_an_exit, test_drive_owner_does_nothing_while_switched_off, test_drive_owner_stop_halts_cancels_entries_keeps_exits_and_resume_releases, test_resume_is_refused_while_the_loss_limit_is_broken_even_under_the_owners_stop, test_close_everything_is_flat_only_when_the_book_is_empty, test_close_everything_tells_the_chain_what_the_book_holds, proptest_close_outcome_never_claims_flat_wrongly, test_boot_with_reads_a_saved_stop_only_when_switched_on, test_chain_reason_runtime_reason_and_is_chain_owner_reason, an_exit_is_never_asked, the_saved_stop_is_read_before_the_engine_starts, the_runtime_acts_on_its_housekeeping_tick, the_buttons_ship_switched_off, test_request_accepts_each_button_and_refuses_anything_a_shell_could_read, test_accepted_is_never_true_without_the_apps_own_yes, test_app_post_commands_send_one_keyed_post, test_the_stop_button_is_on_the_page_and_never_blocked_in_market_hours, test_trading_control_config_defaults_off, test_is_enabled_off_entry_block_blocks_nothing_and_every_press_is_refused, test_apply_stop_is_stopped_until_resume_and_old_signals_never_fire, test_load_seq_and_snapshot_keep_a_stop_and_a_pause_across_a_restart, test_read_doc_unreadable_file_starts_stopped, test_write_doc_round_trips_and_one_flipped_byte_is_refused, test_resume_refused_for_every_other_cause, test_late_resume_never_releases_a_newer_stop_and_a_repeat_is_harmless, test_needs_save_unsaved_stop_holds_and_retry_save_writes_it_but_unsaved_resume_does_not_release, test_finish_close_ends_only_its_own_close_and_close_pending_clears, test_strategy_slot_full_table_blocks_unknown_names_only_while_enabled, test_register_strategy_and_is_running_tell_a_mistyped_name, test_apply_resume_says_when_it_ends_an_unfinished_close, test_valid_token_refuses_shell_and_path_characters, test_note_runtime_and_runtime_report_age_and_clock_step, test_action_as_str_scope_and_refusal_plain_have_words, proptest_presses_in_any_order_agree_with_a_simple_model, test_risk_halt_until_never_says_a_restart_clears_it, test_owner_action_event_and_owner_action_row, test_record_owner_action_keeps_the_row_on_disk_when_the_database_is_down, test_release_manual_halt_never_ends_another_cause
- [x] W38-19 Paper positions settled at expiry
  - Files: config/base.toml, crates/app/src/expiry_settlement/contract.rs, crates/app/src/expiry_settlement/mod.rs, crates/app/src/expiry_settlement/store.rs, crates/app/src/expiry_settlement/tests.rs, crates/app/src/expiry_settlement/traded.rs, crates/app/src/expiry_settlement/worth.rs, crates/app/src/lib.rs, crates/app/src/live_fill_report/rows.rs, crates/app/src/order_runtime.rs, crates/app/tests/source_scan_budget_guard.rs, crates/common/src/config.rs, crates/common/src/expiry_settlement_config.rs, crates/common/src/lib.rs, crates/storage/src/live_order_events_persistence.rs
  - Tests: test_find_contract_passes_over_an_expired_twin, test_find_contract_needs_exactly_one_complete_contract, test_next_step_for_every_kind_of_contract, test_label_keeps_a_half_rupee_strike_and_a_future, test_save_day_and_load_day_round_trip_every_state, test_saved_days_of_a_missing_folder_is_none, test_add_to_day_is_repeatable_and_keeps_segments_apart, test_save_progress_keeps_what_was_added_meanwhile, test_add_to_day_moves_an_unreadable_file_aside, test_load_day_refuses_a_file_naming_another_day, test_date_of_and_the_state_folder, test_leftover_of_keeps_only_open_options_and_futures, test_pass_allowed_only_outside_the_session_and_its_last_candles, test_note_reset_saves_the_book_before_it_is_wiped, test_note_not_carried_saves_an_unwiped_book_once, test_run_pass_waits_for_the_price_then_settles_after_a_restart, test_run_pass_settles_after_the_candles_are_gone, test_settle_day_refuses_an_unusable_entry, test_run_pass_keeps_a_row_the_writer_had_no_room_for, test_settle_day_waits_for_every_missing_fact, test_settle_row_is_always_storable, test_the_order_runtime_saves_before_it_forgets, test_read_traded_range_queries_name_the_contract_the_day_and_the_feed, test_range_of_an_empty_window_is_not_a_price, test_intrinsic_value_both_sides_and_one_point_either_way, test_exit_fees_by_hand, test_worth_at_expiry_books_the_worse_reading, test_worth_at_expiry_unknown_fees_are_named_never_zero, test_worth_at_expiry_of_a_sold_option, test_worth_at_expiry_refuses_what_it_cannot_know, proptest_worth_at_expiry_is_the_worse_reading, proptest_intrinsic_value_call_less_put_is_the_move, proptest_worth_at_expiry_never_panics, test_parse_day_ymd_takes_only_a_full_real_date, test_final_price_refuses_everything_but_one_sourced_price, test_exit_fee_rates_uses_the_newest_card_and_refuses_the_rest, test_an_absent_section_is_off_and_knows_nothing, test_base_toml_ships_no_price_and_an_unconfirmed_fee_card
- [x] W38-20 Special session days; order rules are off
  - Files: config/base.toml, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/feed_time_page.rs, crates/app/src/lib.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill/replay/mod.rs, crates/app/src/live_fill/special_day_gate.rs, crates/app/src/live_fill_report/mod.rs, crates/app/src/main.rs, crates/app/src/shutdown_class.rs, crates/app/src/special_day_report.rs, crates/app/src/tf_consistency_boot.rs, crates/app/tests/special_days_wiring_guard.rs, crates/aws-lambdas/src/muhurat_window.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/market_hours.rs, crates/common/src/special_days.rs, crates/common/src/special_days_tests.rs, crates/common/src/trading_calendar.rs, crates/common/tests/special_sessions_shipped_config.rs, crates/core/src/websocket/silence_calendar.rs, crates/trading/src/brutex_host/swap.rs, deploy/aws/terraform/variables.tf, docs/operator/nse-trading-calendar-2026.md
  - Tests: test_special_day_gate_refuses_entries_and_never_an_exit, test_gate_with_is_open_without_rules_or_with_the_rule_off, test_gate_with_refuses_a_mock_day_and_a_day_it_does_not_know, test_gate_with_asks_about_the_ist_date_of_the_day_number, test_gate_for_is_open_until_boot_installs_rules_that_are_on, test_compare_kinds_names_the_missing_stock_options_of_8_nov_2026, test_compare_kinds_never_reads_an_empty_side_as_fine, test_compare_kinds_never_lets_unnamed_options_stand_in_for_stock_options, test_look_at_secs_waits_for_the_last_candles, test_kind_counts_sql_reads_one_day_of_one_feed, test_parse_kind_counts_refuses_what_it_cannot_read, proptest_compare_kinds_matches_the_set_difference, test_summary_is_log_only_on_a_special_day_unless_forced, test_install_rules_runs_at_boot_before_the_chain_starts, test_spawn_special_day_report_is_called_once_at_boot, test_from_app_config_builds_every_boot_calendar, test_box_window_utc_never_stops_before_the_last_candles_are_written, trading_session_follows_the_special_days, test_day_kind_of_every_kind, test_is_regular_reference_and_is_special_session_split_the_kinds, test_with_special_days_makes_a_budget_sunday_an_ordinary_trading_day, test_full_market_days_and_is_full_market_day_name_only_the_full_day, test_dated_box_session_secs_covers_every_day_the_dated_rule_starts_the_box, test_build_refuses_a_row_it_cannot_trust, test_from_config_refuses_a_second_muhurat_row_for_one_date, test_special_windows_in_force_and_in_session_break_at_on_a_two_part_day, test_secs_until_next_market_open_in_the_break_waits_for_the_second_part, test_previous_regular_day_skips_short_days_and_never_guesses, test_next_special_day_looks_ahead_a_bounded_number_of_days, test_after_close_checks_apply_to_daytime_sessions_only, test_installed_order_day_and_installed_special_window_in_force_ask_the_installed_calendar, test_order_day_is_unknown_in_a_year_with_no_holiday_list, test_for_day_stays_out_unless_the_strategy_has_a_trade_rule, test_for_day_refuses_what_it_does_not_know_and_is_off_by_default, test_refusal_and_holds_keep_an_entry_inside_one_window, test_parse_session_hhmm_takes_exactly_two_digit_hours_and_minutes, test_new_session_windows_ignore_a_break_that_does_not_fit, test_the_section_reads_from_toml_and_refuses_an_unknown_key, proptest_refusal_matches_a_second_by_second_walk, proptest_in_force_and_in_break_agree, proptest_an_empty_section_changes_nothing, proptest_previous_regular_day_is_the_newest_one, test_from_app_config_builds_from_the_shipped_config, the_special_day_order_rule_ships_off, validate_refuses_a_bad_special_session_row, test_the_break_of_a_drill_day_is_shut_and_both_parts_are_open
- [x] W38-21 Restore drill for order records
  - Files: config/base.toml, crates/app/src/daily_archive_boot.rs, crates/app/src/lib.rs, crates/app/src/order_records_boot.rs, crates/common/src/config.rs, crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/order_records.rs, crates/storage/src/partition_archive/order_records_drill.rs, crates/storage/src/partition_archive/stub_integration_tests/order_records_stub_tests.rs, docs/error-runbooks/wave-2-error-codes.md, docs/runbooks/aws-capacity-error.md, docs/runbooks/aws-disaster-recovery.md
  - Tests: the_copy_never_runs_in_the_session_and_always_after_the_reset, days_to_check_takes_today_only_when_its_rows_are_final, each_evening_is_a_new_look_with_new_tries, clean_scratch_removes_files_and_accepts_a_missing_folder, restore_days_are_read_as_dates_and_added_after_the_newest_days, next_state_retries_a_failure_and_gives_up_once, a_drill_is_due_after_four_weeks_and_overdue_after_five, the_safety_file_is_copied_on_change_and_reported_once_when_stuck, read_state_tells_a_missing_file_from_an_unusable_one, spawn_order_records_starts_nothing_when_switched_off, proptest_pick_drill_day_is_always_an_old_sealed_day, every_order_table_is_sealed, keys_are_content_addressed_and_seal_numbers_round_trip, latest_seal_number_and_sealed_days_read_only_seals, a_thinner_day_never_replaces_a_fuller_seal, a_new_seal_is_written_only_when_it_says_something_new, a_waiting_spill_file_is_seen_and_a_quarantine_folder_is_not, a_seal_reads_back_as_written, parse_records_tells_null_from_an_empty_text, header_and_rows_refuses_what_is_not_a_table, head_sample_stops_at_a_record_end, sql_literal_knows_every_order_type_and_refuses_the_rest, insert_statements_stay_under_the_request_limit, a_saved_column_missing_from_the_live_table_fails_by_name, market_file_takes_the_latest_copy_of_the_smallest_partition, sealed_file_takes_only_known_table_names_into_sql, a_drill_that_read_nothing_does_not_pass, first_cell_date_reads_a_max_ts_answer, open_file_refuses_other_bytes_and_other_counts, proptest_any_text_survives_csv_and_sql, proptest_parse_records_never_panics, test_seal_day_copies_the_rows_and_sealed_days_lists_the_day, test_seal_day_again_with_the_same_rows_writes_nothing, test_seal_day_with_a_late_row_writes_the_next_seal, test_seal_day_never_replaces_a_fuller_record, test_seal_day_writes_no_seal_when_anything_is_uncertain, test_seal_day_with_no_rows_is_sealed_only_on_a_session_day, test_backup_state_is_found_again_by_latest_state_backup, test_backup_state_sends_no_audit_row_before_the_table_is_keyed, test_run_restore_drill_and_last_drill_pass_never_call_a_partial_read_a_pass, test_run_restore_drill_reports_a_database_that_disagrees, test_run_restore_drill_drops_its_scratch_table_after_a_failed_load, test_run_restore_drill_loads_the_sample_and_compares_it, test_restore_order_day_inserts_the_sealed_rows, test_restore_order_day_with_zero_rows_sends_nothing, test_restore_order_day_sends_nothing_when_a_file_is_wrong
- [x] W38-22 Diary of who joined and left each index
  - Files: crates/app/src/dhan_universe.rs, crates/app/src/dhan_universe/index_diary.rs, crates/app/src/dhan_universe/index_diary_run.rs, crates/app/src/dhan_universe/index_diary_run_tests.rs, crates/app/src/dhan_universe/index_diary_tests.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/common/src/instrument_types.rs, crates/storage/src/index_constituency_persistence.rs, crates/storage/src/index_membership_changes_persistence.rs, crates/storage/src/instrument_snapshot_fetch.rs, crates/storage/src/lib.rs, crates/storage/src/partition_manager.rs, docs/error-runbooks/wave-2-error-codes.md
  - Tests: test_state_save_and_load_round_trip_and_damage_is_an_error, test_read_capped_refuses_a_larger_file, test_days_to_read_is_sorted_bounded_and_prefers_the_later_folder, test_todays_expiry_scope_holds_a_short_list_and_refuses_a_damaged_place, test_run_days_catches_up_after_the_database_refused_a_day, test_run_days_leaves_out_an_unreadable_day_and_goes_on, test_rows_of_refuses_a_bad_date, test_process_day_first_list_is_the_starting_membership, test_process_day_records_a_swap_as_one_joined_and_one_left, test_regression_a_missing_list_is_not_everybody_leaving, test_a_new_ticker_is_a_rename_and_a_new_isin_is_not_a_departure, test_a_blank_isin_cell_keeps_the_known_isin, test_a_short_list_is_held_until_a_second_day_confirms_it, test_a_different_short_list_starts_the_wait_again, test_a_small_index_may_lose_one_member, test_reading_the_same_day_twice_adds_nothing_but_takes_a_late_list, test_lists_to_hold_names_only_the_short_ones, test_expiry_scope_keeps_unmatched_stocks_and_leaves_out_held_lists, test_expiry_scope_leaves_out_a_list_with_a_nameless_row, test_member_key_is_the_isin_or_the_ticker, test_lists_from_outcome_keeps_unmatched_stocks_as_members, test_parse_mapping_file_reads_what_the_real_writer_wrote, test_parse_mapping_file_refuses_what_it_cannot_read, test_diary_state_parse_round_trips_and_refuses_another_version, proptest_diary_read_back_equals_the_last_believed_list, proptest_parse_unmatched_never_panics, test_regression_a_missing_list_expires_nobody, test_regression_a_listed_but_unmatched_stock_is_not_expired, test_dedup_key_index_membership_changes_columns_exist, test_index_membership_changes_ddl_statements_create_heal_and_key, test_membership_change_as_str_labels_are_distinct, test_build_row_writes_every_filled_value, test_build_row_leaves_unknown_values_out_instead_of_zero, test_build_row_refuses_an_id_that_does_not_fit, test_append_index_membership_changes_is_ok_only_when_accepted, test_ensure_index_membership_changes_table_says_no_when_refused, test_mapping_file_date_takes_only_real_dates, test_mapping_snapshot_keys_are_dated_sorted_and_first_copies_only
- [x] W38-23 The daily tick receipt is taken after a restart that fell on the check, when the day has none yet
  - Files: crates/app/src/tick_conservation.rs, crates/app/tests/cov_xvs_tick_conservation_spawn.rs, docs/error-runbooks/tick-conservation-error-codes.md
  - Tests: N/A
- [x] W38-24 No automatic install in the minutes before the daily stop
  - Files: .github/workflows/deploy-aws.yml, crates/common/tests/aws_deploy_safety_guard.rs
  - Tests: N/A
- [x] W38-25 Server shell ceilings lowered to what is measured, and a test holds them there
  - Files: crates/common/tests/shell_budget_guard.rs
  - Tests: root_shell_ceilings_have_no_slack
- [x] W38-26 The feed loop remembers each contract name length instead of searching the day's name table on most packets
  - Files: crates/storage/src/depth_name_len.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/lib.rs
  - Tests: test_regression_a_repeated_instrument_is_looked_up_once_per_publish, test_segments_and_slot_sharers_never_answer_for_each_other, test_ids_and_lengths_it_cannot_hold_are_looked_up_every_time, proptest_resolve_equals_the_direct_lookup
- [x] W38-27 Stock movers and the database console answer repeated clicks without running the same large read again
  - Files: crates/api/src/handlers/stock_movers.rs, crates/aws-lambdas/src/qdb_console_proxy.rs
  - Tests: test_regression_settled_reuse_serves_a_past_minute_without_a_query, test_regression_route_reuses_a_settled_minute_for_a_bounded_time, test_regression_connect_timeout_is_an_offline_box_not_a_slow_one, test_live_client_bounds_the_connect_below_the_read_budget
- [x] W38-28 The archive waits a moment for a table that is only just behind instead of throwing a finished copy away
  - Files: crates/storage/src/partition_archive.rs
  - Tests: test_regression_stub_a_short_wal_lag_before_the_drop_is_waited_out, test_stub_wal_lag_that_outlasts_the_pre_drop_wait_still_withholds_the_drop
- [x] W38-29 Each stock's last candle ends at the official closing price (owner, 2026-12-24: "Official closing price")
  - Files: .claude/rules/project/websocket-connection-scope-lock.md, crates/trading/src/candles/aggregator_cell.rs, crates/trading/src/candles/multi_tf_aggregator.rs, crates/trading/src/candles/multi_tf_aggregator_official_close.rs, crates/trading/src/candles/multi_tf_aggregator_official_close_tests.rs, docs/claude-rules-full/project/websocket-connection-scope-lock.md
  - Tests: test_regression_official_close_ends_the_last_candle_of_every_size, test_regression_official_close_on_a_post_close_trade_ends_the_last_candle, test_official_close_equal_to_the_last_trade_changes_nothing, test_post_close_official_close_still_reads_out_of_session, test_official_close_replay_never_writes_another_bar_than_live, test_official_close_after_a_late_restart_writes_no_candle, test_official_close_of_a_stock_with_no_trade_today_makes_no_candle, test_official_close_rule_never_touches_an_option_or_an_index, test_official_close_ends_the_last_candle_of_a_muhurat_evening, test_is_post_close_official_matches_nothing_else, test_regression_index_bars_after_the_close_flip_keep_their_percentage, test_close_field_is_todays_only_once_the_auction_is_over

#### Design
Twenty-two groups, each written in its own checkout by one agent and attacked by a second, then joined by hand. Entry checks run in series, so an entry goes out only when every switched-on check allows it; an exit is never stopped by a check meant for entries. Where two features met, the safer behaviour was kept: a pause is judged per strategy, a doubt at the start of a chain is forgiven for exits only, and strategy books refuse to start together with session bells or strike rules.

#### Edge Cases
A missing, stale or cut ban, limit or facts file is unknown, never empty; a restart in the middle of a position; a special session day; a contract that leaves the list while it is held.

#### Failure Modes
With its switch off a feature only reads and reports. A switched-on check that cannot decide refuses the entry and says why.

#### Test Plan
The tests named above; full CI on the pull request.

#### Rollback
Set the feature switch off, or revert the pull request. New tables and columns are additive.

#### Observability
Each feature writes its own rows or a refused-order row with the reason, plus coded log lines and local `/metrics` series. No new page, alarm, metric filter or EMF name.

### Wave 39 (2026-12-24): two owner answers, "Yes to both"

Status of this wave: approved by the owner 2026-12-24 ("Yes to both", asked whether an options stock missing from the index website's list should still be watched from Dhan's own list, and whether practice trading should refuse new buys while an option's price is not updating). Practice trading only: `dry_run`, the exit lockout and `[live_fill] enabled` are unchanged and no strategy logic is touched.

- [x] W39-1 A stock that has options but is missing from the index website's list is still watched, from Dhan's own list
  - Files: crates/app/src/dhan_universe.rs, docs/claude-rules-full/project/websocket-connection-scope-lock.md, .claude/rules/project/websocket-connection-scope-lock.md
  - Tests: test_option_stocks_not_in_the_ntm_list_are_still_written_as_spots
- [x] W39-2 No new practice trade in an option whose price is not updating; an exit always goes out
  - Files: config/base.toml, crates/app/benches/live_fill.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain/option_updates.rs, crates/app/src/live_fill/chain/rule_orders_tests.rs, crates/app/src/live_fill/chain_bells_tests.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/option_updates_tests.rs, crates/app/src/live_fill/replay/replay_tests.rs, crates/app/src/live_fill/wake_tests.rs, crates/app/tests/dhat_live_fill.rs, crates/common/src/config.rs, docs/architecture/brutex-strategy-contract.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md
  - Tests: test_an_entry_goes_out_only_while_the_option_is_updating, test_the_two_limits_hold_to_the_millisecond, test_only_options_are_judged_whichever_side_opens_them, test_every_kind_of_packet_counts, test_a_thread_that_is_behind_does_not_read_as_a_silent_option, test_a_new_day_or_a_restart_waits_for_ten_seconds_of_packets, test_note_and_refusal_through_clock_steps_and_out_of_order_packets, test_chain_params_from_config_always_carry_the_check, test_an_order_already_held_is_not_judged_again, proptest_an_exit_is_never_refused_and_an_entry_follows_the_rule, test_decide_by_rule_refuses_an_option_that_is_not_updating, test_replay_refuses_a_buy_of_a_slow_option_and_still_sells, test_live_fill_config_defaults_off_and_validate_bounds

#### Design
W39-1 adds the missing stocks where the day's share list is written, by the id in Dhan's master. W39-2 keeps, per instrument, when its newest packet came and when its present run of packets began (one array store per tick), and reads both once per entry order in `LiveFillChain::decide`: newest packet at most 5 s old, run at least 10 s, no gap over 5 s.

#### Edge Cases
A slow option seconds after its burst, a restart, a new day, a lost packet, a clock step, two sockets slightly out of order, a chain thread that is behind, an option picked by a rule, an order already held, several entries on one candle of which one is refused, a stock whose options are only on BSE, a test share with futures only, two shares under one ticker.

#### Failure Modes
An option not proven to be updating refuses the entry and never the exit; a loss or clock step of 5 s or less is left to the taint check before it. Each order is judged alone, so one leg of several can be refused. With no Nifty Total Market stock matched the share list is not written, as before.

#### Test Plan
The tests named above; full CI on the pull request.

#### Rollback
Revert the pull request. The option check has no off switch on purpose; `[live_fill] enabled` stays false.

#### Observability
Each refusal writes its Decision and Reject rows with the reason and both times; each added stock is named in one coded log line. No new page, alarm, metric filter or EMF name.

### Wave 40 (2026-12-24): the common functions

Status of this wave: approved by the owner 2026-12-24 ("focus on coomon fucntionlaiites like lots greeks moneyness pcr greeks order flow data chart right dude even ban lost calendar brokerages that to oevrydya pre amrket check otself", "Even ban list check everyday", "we need the entire option chain even for this tickvbault also", "we shoudl not map any brutex cotract anme to tickvault right sicne one and only we will send all tehse tickvault data to brutex"). It only shows, reports and saves: nothing here changes, blocks or sizes a paper order, `dry_run`, the exit lockout and `[live_fill] enabled` are unchanged, and no strategy or indicator file is touched.

- [x] W40-1 The whole option chain in memory: every listed strike of every name and expiry we listen to, one picture a minute, with lot, steps from the money, price, bid, ask, open interest and volume
  - Files: CLAUDE.md, config/base.toml, crates/api/Cargo.toml, crates/api/src/handlers/mod.rs, crates/api/src/handlers/option_chain_page.rs, crates/api/src/handlers/plain_page.rs, crates/api/src/handlers/premarket_page.rs, crates/api/src/lib.rs, crates/api/tests/route_coverage.rs, crates/app/Cargo.toml, crates/app/benches/option_chain.rs, crates/app/src/contract_facts.rs, crates/app/src/contract_facts_tests.rs, crates/app/src/contract_quality/live.rs, crates/app/src/dhan_feed_stack/ltt_feed.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/lib.rs, crates/app/src/option_chain/fixture.rs, crates/app/src/option_chain/flow.rs, crates/app/src/option_chain/greeks.rs, crates/app/src/option_chain/history.rs, crates/app/src/option_chain/keeper.rs, crates/app/src/option_chain/keeper_tests.rs, crates/app/src/option_chain/layout.rs, crates/app/src/option_chain/mod.rs, crates/app/src/option_chain/save.rs, crates/app/src/option_chain/tap.rs, crates/app/src/option_chain/worker_tests.rs, crates/app/src/option_chain/yesterday.rs, crates/app/src/premarket/ban.rs, crates/app/src/premarket/calendar.rs, crates/app/src/premarket/charges_lots.rs, crates/app/src/premarket/mod.rs, crates/app/src/price_bands/mod.rs, crates/app/tests/dhat_option_chain_tap.rs, crates/app/tests/option_chain_isolation_guard.rs, crates/common/src/config.rs, crates/common/src/lib.rs, crates/common/src/option_chain/flow.rs, crates/common/src/option_chain/greeks.rs, crates/common/src/option_chain/mod.rs, crates/common/src/option_chain/pcr.rs, crates/common/src/option_chain_config.rs, crates/common/src/premarket.rs, crates/common/tests/config_key_has_a_reader_guard.rs, crates/trading/src/brutex_host/strike_rule.rs, crates/trading/src/brutex_host/strike_rule_tests.rs, quality/benchmark-budgets.toml, .claude/hooks/.test-count-baseline
  - Tests: test_escape_html_and_path_part_leave_nothing_live, test_ist_clock_and_ist_date_read_ist_seconds_as_they_are, test_now_ist_ns_is_five_and_a_half_hours_ahead_of_utc, test_plain_page_and_plain_page_html_escape_the_title_and_block_everything, test_check_html_shows_day_state_and_every_detail_escaped, test_chain_pages_answer_before_the_first_picture, test_known_contracts_leaves_out_an_ambiguous_id, test_note_minute_of_an_empty_group_shows_no_number, test_on_packet_then_reading_holds_what_arrived, test_on_packet_a_late_copy_changes_nothing, test_on_packet_yesterdays_trade_gives_no_price_and_no_volume, test_on_packet_missing_fields_are_unknown_never_zero, test_roll_to_a_new_day_forgets_and_another_days_packet_is_not_taken, test_picture_counts_steps_as_brutex_does_on_the_nifty_grid, test_picture_counts_listed_strikes_and_marks_where_the_grid_differs, test_picture_without_a_spot_or_off_the_list_places_nothing, test_picture_says_why_each_silent_contract_is_silent, test_picture_open_interest_change_needs_both_numbers, test_set_layout_replaces_the_shape_and_keeps_the_readings, test_picture_pauses_between_slices, test_ends_of_knows_the_expiring_index_and_refuses_the_rest, proptest_on_packet_and_picture_survive_anything, test_build_layout_takes_every_listed_strike_of_a_watched_group, test_build_layout_with_nothing_watched_is_empty, test_build_layout_one_strike_no_lot_and_no_owner_are_said_not_guessed, test_from_wire_reads_a_full_packet_as_the_core_parser_does, test_from_wire_never_invents_a_book_or_open_interest, test_offer_arm_and_missed, test_holds_options_is_the_two_derivative_segments, test_pass_makes_one_picture_a_minute_two_seconds_after_it_ends, test_pass_waits_for_the_contract_file_and_keeps_what_arrived_before_it, test_refresh_layout_follows_the_sockets_and_a_new_file, test_pass_over_midnight_starts_empty, test_live_sources_before_the_lane_know_nothing, test_tap_to_picture, test_publish_yesterday_then_yesterday_for_its_own_day_only, test_collect_names_every_subject_and_calls_nothing_good_unread, dhat_option_chain_tap_offer_zero_alloc, no_order_risk_or_strategy_file_reads_the_chain_or_the_morning_check, the_scan_bites, the_drain_offers_live_stamped_packets_only, test_spawn_of_both_is_called_once_and_the_switches_are_written_down, test_price_from_as_str, test_every_reason_has_its_own_label_and_words, test_from_wire_held_and_heard_keep_zero_apart_from_silence, test_age_secs_and_is_old_at_the_limit, test_group_named_takes_the_nearest_expiry_and_rows_of_never_panics, test_pcr_of_nothing_is_not_known_by_open_interest_or_by_volume, test_an_empty_section_is_the_default_and_off, test_validate_bounds, test_not_known_is_never_plain_ok, test_publish_morning_check_then_latest_morning_check, test_at_the_money_index_names_the_strike_pick_names
- [x] W40-2 Volatility and five Greeks for every option once a minute, by brutex's own pinned code, shown and saved in `option_greeks_1m`
  - Files: crates/app/src/brutex_tools.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/option_chain/greeks.rs, crates/app/src/option_chain/keeper.rs, crates/app/src/option_chain/save.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/app/tests/option_chain_isolation_guard.rs, crates/common/src/option_chain/greeks.rs, crates/common/src/option_chain/mod.rs, crates/common/tests/brutex_pin_guard.rs, crates/common/tests/ignored_test_guard.rs, crates/storage/src/lib.rs, crates/storage/src/option_greeks_persistence.rs, crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/partition_archive/sliced_export.rs, crates/storage/src/partition_manager.rs, crates/storage/src/shadow_persistence.rs, docs/architecture/brutex-shared-tools.md, docs/architecture/option-greeks-1m.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md
  - Tests: test_greeks_of_is_brutexs_answer_at_the_continuous_rate, test_greeks_of_uses_the_time_and_spot_of_the_packet, test_greeks_of_says_why_there_is_no_answer, test_greeks_of_refuses_a_spot_that_had_stopped, test_spot_had_stopped_counts_to_the_end_of_share_trading, test_price_to_use_takes_a_trade_of_the_same_moment_else_halfway, test_price_to_use_refuses_a_book_halfway_says_nothing_about, test_every_strikes_steps_are_brutexs_own_on_an_even_list, proptest_greeks_of_finds_the_volatility_a_price_was_made_with, proptest_greeks_of_never_gives_a_number_that_is_not_one, greeks_cost_of_the_whole_chain, test_rows_of_keeps_the_contracts_heard_in_the_minute, test_waiting_writes_in_order_keeps_a_few_and_counts_what_it_gave_up, test_run_tries_the_waiting_minutes_again_with_no_new_picture, test_write_never_sends_rows_before_the_table_is_accepted, test_save_minute_without_a_saver_does_nothing, test_option_greeks_ddl_statements_create_self_heal_and_key, test_append_row_writes_every_column_once, test_append_row_leaves_out_what_is_not_known, test_append_row_refused_keeps_the_rows_before_it, test_flush_without_a_sender_says_how_many_rows_and_starts_empty, test_to_places_at_the_edges, test_option_greeks_ilp_conf_is_one_bounded_request, test_ensure_option_greeks_table_and_write_option_greeks_rows_report_a_dead_database, retired_drop_list_never_names_a_live_table
- [x] W40-3 Puts against calls (PCR) by open interest, volume and added open interest, saved in `option_pcr_1m`
  - Files: .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, CLAUDE.md, crates/app/src/option_chain/history.rs, crates/app/src/option_chain/history/saved.rs, crates/app/src/option_chain/yesterday.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/common/src/option_chain/pcr.rs, crates/storage/src/lib.rs, crates/storage/src/option_pcr_persistence.rs, crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/partition_archive/sliced_export.rs, crates/storage/src/partition_manager.rs, crates/storage/tests/ilp_overflow_bound_guard.rs, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md
  - Tests: test_note_minute_of_an_empty_group_shows_no_number, test_note_minute_leaves_a_gap_while_the_whole_group_is_quiet, test_note_minute_keeps_one_line_a_group_and_one_point_a_minute, test_picture_carries_the_ratios_and_the_days_line, test_note_minute_never_grows_past_a_day, test_is_saved_takes_the_session_minutes_only, test_takes_each_session_minute_once, test_takes_no_minute_this_process_did_not_hear, test_retry_is_due_a_minute_after_a_try_that_left_something, test_save_keeps_the_rows_while_the_database_is_away, test_newest_open_interest_sql_reads_one_day_and_is_bounded, test_same_contracts_needs_the_same_name_not_only_the_id, test_options_close_follows_the_exchange_and_the_muhurat_hours, test_same_contracts_refuses_an_empty_day_and_one_that_stopped_early, test_read_is_due_every_quarter_hour_until_it_works_eight_times_at_most, test_read_yesterday_without_a_database_is_an_error, test_pcr_of_the_whole_chain_and_its_three_ratios, test_a_ratio_waits_for_ninety_percent_of_each_side, test_blank_open_interest_is_never_a_zero_ratio, test_by_volume_knows_not_traded_from_not_known, test_by_open_interest_change_refuses_a_fall_and_a_missing_yesterday, test_quiet_contracts_are_counted_behind_the_groups_newest_packet, test_is_quiet_at_the_end_of_the_minute, proptest_pcr_of_any_rows_keeps_its_counts_in_order, test_option_pcr_1m_ddl_statements_self_heal_and_never_drop, test_append_picture_writes_every_column_of_a_full_row, test_append_picture_leaves_unknown_numbers_out, test_flush_keeps_the_rows_when_it_cannot_send, test_rupees_is_exact_at_the_edges, test_new_then_ensure_option_pcr_1m_table_with_no_database
- [x] W40-4 Who started the trades: buyers, sellers or not known, minute by minute, with a drawing for each option (`/flow`)
  - Files: crates/api/src/handlers/flow_page.rs, crates/api/src/handlers/flow_page_tests.rs, crates/api/src/handlers/mod.rs, crates/api/src/lib.rs, crates/api/tests/route_coverage.rs, crates/app/src/option_chain/flow.rs, crates/app/src/option_chain/flow_tests.rs, crates/common/src/option_chain/flow.rs, crates/common/src/option_chain/flow/day.rs, crates/common/src/option_chain/mod.rs
  - Tests: test_list_html_offers_the_index_at_the_money_then_the_busiest, test_list_html_with_nothing_counted_shows_dashes_not_zeros, test_contract_html_draws_every_minute_and_says_what_is_not_known, test_counts_with_no_known_side_are_dashes_not_zeros, test_last_price_is_grey_with_its_age_when_the_option_had_gone_quiet, test_contract_html_says_why_there_is_no_drawing, test_the_drawing_stays_on_the_paper, test_grouped_signed_and_rupees_read_the_indian_way, test_flow_pages_answer_before_the_first_picture, test_note_judges_the_newest_trade_at_the_two_prices_to_the_paisa, test_note_gives_the_other_shares_no_side, test_note_with_no_fair_bid_and_ask_says_not_known, test_close_minute_with_no_packet_is_not_a_count_of_zero, test_the_first_packet_after_a_restart_only_marks_where_to_start, test_the_first_trade_of_the_day_is_counted_whole, test_a_ticker_has_no_volume_and_a_volume_that_went_back_starts_again, test_the_picture_carries_each_contracts_minute, proptest_every_share_is_counted_once, test_add_all_and_known_per_thousand, test_with_line_of_since_and_until_add_up_one_contract_and_skip_quiet_minutes, test_a_repeated_or_older_minute_changes_nothing_and_a_new_day_starts_empty, test_an_unknown_minute_or_a_price_that_does_not_fit_is_never_zero, test_is_full_stops_adding_and_keeps_what_is_there, test_since_and_until_leave_out_the_minutes_in_which_nothing_traded
- [x] W40-5 The chain pages (`/chain`, `/chain/{name}`)
  - Files: crates/api/src/handlers/dashboard_page.rs, crates/api/src/handlers/option_chain_page.rs, crates/api/src/handlers/option_chain_page_tests.rs, crates/api/src/handlers/plain_page.rs
  - Tests: test_dashboard_page_links_to_the_option_chain_and_the_morning_check, test_numbers_read_plainly_and_unknown_is_never_zero, test_steps_follow_brutex_spelling_and_star_an_uneven_list, test_lines_of_keeps_every_contract_once, test_group_html_prices_put_the_strike_in_the_middle, test_every_line_of_both_tables_has_the_same_width, test_group_html_greeks_show_numbers_or_the_reason, test_group_html_says_why_there_is_no_spot_and_when_the_spot_is_of_another_day, test_grey_is_judged_when_the_picture_was_made_not_when_it_is_read, test_heading_says_when_the_picture_is_of_an_earlier_day, test_two_contracts_on_the_strike_at_the_money_give_one_link_target, test_ban_html_never_reads_unknown_as_clear, test_list_html_escapes_names_and_marks_a_banned_one, test_expiries_html_links_the_others_and_not_this_one, test_pcr_html_says_not_known_and_how_much_was_heard, test_day_line_leaves_a_gap_and_needs_two_minutes, test_drawn_pages_are_kept_for_seconds_only_and_never_grow, test_chain_list_and_chain_of_serve_the_published_picture, test_pcr_html_shows_what_was_added_and_what_went_quiet, test_greek_cells_show_a_dash_when_no_side_is_known_and_link_to_the_day
- [x] W40-6 The morning check at `/premarket`: 14 subjects in green, amber or red, saved in `premarket_checks`
  - Files: config/base.toml, crates/api/src/handlers/premarket_page.rs, crates/app/src/dhan_universe.rs, crates/app/src/freeze_limits.rs, crates/app/src/freeze_limits_tests.rs, crates/app/src/premarket/contracts.rs, crates/app/src/premarket/contracts_tests.rs, crates/app/src/premarket/known_answers.rs, crates/app/src/premarket/last_prices.rs, crates/app/src/premarket/last_prices_tests.rs, crates/app/src/premarket/live.rs, crates/app/src/premarket/live_tests.rs, crates/app/src/premarket/master_notes.rs, crates/app/src/premarket/master_notes_tests.rs, crates/app/src/premarket/mod.rs, crates/app/src/premarket/save.rs, crates/app/tests/ensure_ddl_boot_wiring_guard.rs, crates/app/tests/price_bands_wiring_guard.rs, crates/aws-lambdas/src/operator_control_action_commands.rs, crates/common/tests/brutex_pin_guard.rs, crates/common/tests/shell_budget_guard.rs, crates/storage/src/lib.rs, crates/storage/src/partition_manager.rs, crates/storage/src/premarket_checks_persistence.rs
  - Tests: test_green_needs_a_fresh_look_of_today_with_nothing_left_unchecked, test_no_look_today_is_red_once_one_was_due, test_freshness_knows_the_minute_and_the_hourly_looks, test_freeze_morning_reports_and_refuses_like_the_order_path, test_file_line_is_good_only_for_todays_file_read_today, test_file_line_names_doubtful_and_unusable_rows, test_changed_line_follows_the_overnight_record, test_read_record_takes_only_the_days_own_record, test_freeze_line_is_good_only_when_every_contract_has_a_fresh_limit, test_kept_or_read_reads_the_limits_again_after_ten_minutes_or_a_failure, test_lines_answer_all_four_and_nothing_is_good_without_files, test_lines_are_good_on_this_machine_and_one_wrong_answer_is_not, test_judge_keeps_one_id_on_two_segments_apart, test_last_bars_sql_reads_one_day_and_a_muhurat_day_whole, test_parse_reads_pairs_and_refuses_anything_else, test_last_prices_line_is_not_known_without_a_list_or_a_database, test_answered_keeps_only_a_good_answer_of_the_same_day, test_from_chain_is_not_known_before_ten_past_nine_or_without_todays_picture, test_from_chain_a_missing_price_is_a_fault_only_after_the_open, test_from_chain_never_calls_a_stopped_feed_good, test_listening_line_finds_each_fault_and_ignores_unwatched_rows, test_doors_and_lines_follow_the_day_and_the_switch, test_step_of_and_step_words_are_exact_and_refuse_a_guess, test_notes_from_master_keeps_our_options_only, test_save_master_notes_keeps_the_day_before_through_a_second_list, test_steps_line_is_good_only_when_every_step_was_read_and_is_the_same, test_look_answers_every_subject_and_calls_nothing_good_unread, test_look_on_a_closed_day_asks_only_the_calendar, test_some_names_counts_what_it_leaves_out, test_next_look_is_each_minute_of_the_morning_and_after_a_start_then_hourly, test_rows_of_keep_one_key_per_line_and_the_day_as_time, test_saver_keeps_the_mornings_answer, test_saver_after_a_restart_leaves_what_the_morning_saved, test_save_due_with_no_database_keeps_the_look, test_save_master_notes_is_called_before_the_master_text_is_dropped, test_premarket_checks_ddl_statements_create_heal_and_key, test_build_row_is_one_line_with_every_value_and_a_bounded_text, test_ensure_premarket_checks_table_and_append_premarket_checks_report_a_refusal
- [x] W40-7 Expiry days, the ban list every session day, full charges and lot sizes in the morning check
  - Files: .claude/rules/project/no-rest-except-live-feed-2026-06-27.md, config/base.toml, crates/api/src/handlers/fno_ban.rs, crates/app/src/contract_facts.rs, crates/app/src/dhan_contract_universe.rs, crates/app/src/fno_ban/job.rs, crates/app/src/premarket/ban.rs, crates/app/src/premarket/calendar.rs, crates/app/src/premarket/charges_lots.rs, crates/common/src/config.rs, crates/common/src/expiry_days.rs, crates/common/src/fno_ban_records.rs, crates/common/src/lib.rs, crates/trading/src/charges/brutex_golden_tests.rs, crates/trading/src/charges/lot_cost.rs, crates/trading/src/charges/mod.rs, docs/claude-rules-full/project/no-rest-except-live-feed-2026-06-27.md
  - Tests: test_line_in_shows_today_or_the_old_list_as_old, test_answer_calls_only_a_usable_list_good, test_trading_day_line_says_what_today_is, test_trading_day_line_never_guesses_past_the_holiday_list, test_windows_text_with_and_without_a_break, test_expiry_line_answers_each_index_and_groups_shares, test_expiry_line_flags_an_odd_day_and_an_unread_file, test_expiry_line_keeps_a_share_of_both_exchanges_apart, test_money_and_percent_read_like_a_contract_note, test_rates_line_shows_every_rate_and_flags_the_old_and_the_unconfirmed, test_cost_line_is_an_example_until_there_is_a_price, test_cost_line_gives_no_cost_without_a_confirmed_rate_or_a_lot, test_share_range_covers_only_shares_with_a_price, test_lots_line_lists_index_lots_and_names_the_missing_and_the_mixed, test_date_of_ymd_refuses_what_is_not_a_date, test_current_and_next_after_index_keeps_today_and_share_rolls, test_current_passes_over_a_stray_thin_date_and_counts_it, test_is_monthly_and_monthly_from, test_sessions_left_skips_holidays_and_is_unknown_past_the_calendar, test_next_weekday_on_or_after_and_last_weekday_of_month_match_brutex, test_expiry_shift_names_the_holiday_that_moved_it, test_monthly_by_calendar_and_trading_day_on_or_before_step_over_closed_days, test_usual_weekday_needs_a_majority_of_real_dates, proptest_current_is_what_the_selector_answered_before, proptest_listed_answers_come_from_the_list, test_read_day_record_and_last_usable_before_skip_bad_days, test_old_list_text_says_nobody_only_for_a_nil_list, test_our_rates_with_brutex_rounding_give_brutex_lines_to_the_paisa, test_regression_brutex_gst_can_be_one_paisa_under_ours, proptest_brutex_differs_by_its_rounding_and_no_more, test_one_lot_cost_of_the_requirements_example, test_one_lot_cost_boundaries, test_gap_cost_paise_needs_both_sides_in_order, proptest_cover_move_is_the_smallest_that_pays_the_fees, proptest_one_lot_cost_never_panics

#### Design
The frame drain gives each live option packet's 56-byte copy to a pre-allocated ring (O(1), no lock, no allocation). One thread, `tv-option-chain`, keeps the newest reading of each contract and once a minute makes one read-only picture of every listed strike, which the pages, the two savers and the morning check read. brutex: the pinned `greeks` crate works out volatility and Greeks; its strike, moneyness and fee rules are held by golden cases copied from its `costs` tests, because `costs` needs Rust 1.97 and cannot be a dependency here. The nearest listed strike is at the money, a spot exactly halfway takes the higher one, and out of the money is positive for a call and a put: the tie is the same as `tickvault_common::moneyness`, which has no signed count. Where the listed strikes are uneven the count runs along the list, not the grid, and the page marks it with a star. No brutex contract name is used; every saved Greeks and put/call row carries our own name and Dhan's id.

Sizes, worked out: `option_greeks_1m` at most 8.6 million rows and 1.2 GB a day, on the box today and the day before (2.4 GB); `option_pcr_1m` about 90,000 rows and 23 MB a day, 15 days (under 1 GB); `premarket_checks` about 14 rows a day. Together about 3.4 GB, 3% of the 112 GB that 75% of 150 GB allows. Money: about 25 rupees a month at first and about 75 after a year, GST included (an estimate, nothing new is billed by the hour), so no strike and no minute is left out.

Ships ON, report only: `[option_chain] enabled`, `[option_chain] morning_lines`, `[fno_ban] fetch` (no-REST rule section 12.17). Unchanged and OFF: `[fno_ban] block_new_entries`, `[brutex_tools] enabled`, `[freeze_limits] enabled`.

#### Edge Cases
No packet yet, no trade today, blank open interest, a price that stopped while options move, a buyer and a seller far apart, an expired or new contract, two contracts on one strike, a restart in the middle of the day, a holiday, a Muhurat evening, a contract list of another day, a ban list that did not come. Each shows a dash or its reason in words, never 0, and a price over 5 seconds old is grey with its age.

#### Failure Modes
A full ring drops copies for the page only and the page says how many; ticks and candles are untouched. With the database down the pages still work; 5 minutes of Greeks and over a day of put/call rows wait and are tried again every minute. A thread that does not start is logged and the page stays empty. A wrong known answer from the Greeks code means no Greeks at all.

#### Test Plan
The tests named above, the DHAT gate and the bench budget of the drain's copy (`option_chain_tap`, 100 ns), the repository guards, and full CI on the pull request.

#### Rollback
Set `[option_chain] enabled` and `morning_lines` to false and `[fno_ban] fetch` to false, or revert the pull request. The three tables are new and additive.

#### Observability
The pages `/chain`, `/flow` and `/premarket`, the three tables, and coded log lines when a save fails. No new page to the phone, alarm, metric filter or EMF name.

### Wave 41 (2026-12-25): a restart's first trade in the paper chain, and a false order-record report

Status of this wave: approved by the owner 2026-12-25 ("fix the false alarm and the restart fault now dude"). Waves 39 and 40 are merged (#2401, #2403) and installed; their boxes are ticked here.

- [x] W41-1 The first trade after a restart whose first packet may be an old copy refuses its own candle in the paper chain and adds no volume to it, as the fold already withholds that candle (`tickvault-trading`, `tickvault-app`) — merged #2406 (`1a75198`)
  - Files: crates/trading/src/candles/multi_tf_aggregator.rs, crates/app/src/dhan_feed_stack/live_fill_tap.rs, crates/app/src/live_fill/chain.rs, crates/trading/tests/fold_golden_digest.rs
  - Tests: test_regression_the_first_trade_after_an_old_copy_adds_no_volume_and_no_order, test_an_untrusted_volume_refuses_its_own_candle_only, test_volume_missed_behind_an_old_copy_is_never_added, test_regression_a_late_first_frame_refuses_the_order_the_fold_has_no_candle_for
- [x] W41-2 A day with no order whose candles have already moved to S3 is sealed as a day without orders (`tickvault-storage`) — merged #2406 (`1a75198`)
  - Files: crates/storage/src/partition_archive/order_records.rs, crates/storage/src/partition_archive/stub_integration_tests/order_records_stub_tests.rs
  - Tests: test_regression_a_day_whose_candles_moved_to_s3_is_sealed_without_orders

#### Design
W41-1: the fold tells the tap that a tick's volume may have been traded while nobody listened (`ConsumeStats::untrusted_delta`). The chain then moves the instrument's first trusted second past that tick and adds none of its volume. W41-2: the proof that this database held the day is its candles, or its own archive record of them.

#### Edge Cases
Several such ticks in a row, an exit of a trade held across the restart (still goes out, on less volume, never more), a normal 08:30 start, a new or wiped box.

#### Failure Modes
W41-1 refuses more, never fewer. W41-2: an unreadable archive record keeps the day unsealed and reported, as before.

#### Test Plan
The tests named above; full CI on the pull request.

#### Rollback
Revert the pull request.

#### Observability
The refused order writes its row with `first_bar_partial`. No new page, alarm, metric filter or EMF name.

---

### Wave 42 (2026-12-25): Full-Stack O(1) p99, Concurrency/Calendar/Trading Correctness, DB/WAL Durability, Observability/Grafana/MCP & CI Green Hardening

Status of this wave: MERGED #2407 (`25bf89d`, 2026-12-25, 22/22 CI green, 23,055 tests, 0 warnings); approved by the owner 2026-12-25 ("continue and resume all the tasks processes or progresses which has been done by claude ... Always ensure saving into db and auditing logging tracking capturing debugging finding searching monitoring dashboard visualising ... Always achieve O(1) even with p99 everywhere ... Always work on everything parallely ... Especially cover all kinds of extreme permutations combinations"). Cross-references the mandatory 15-row and 7-row guarantee matrices in `.claude/rules/project/per-wave-guarantee-matrix.md`. Practice trading only: `dry_run`, the exit lockout, `[live_fill] enabled = false`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are untouched; zero new phone pages, CloudWatch alarms, metric filters, EMF names, or Terraform IAM changes.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (≤60s QuestDB outage absorbed by rescue→spill→DLQ; `SEAL_BUFFER_CAPACITY`; bench-gated O(1) hot path via Criterion median + per-call p99 tail gates; composite-key `(security_id, exchange_segment)` uniqueness; zero untested `pub fn`s; zero financial test gaps; 3-agent adversarial diff review passed with all 7 HIGH + 7 MEDIUM + 3 LOW findings fixed and regression-tested).

- [x] W42-1 Core & Common O(1) concurrency, calendar, halt, owner-control, redaction & auth hardening + killing 10 live missed mutants (`tickvault-common`, `tickvault-core`)
  - Files: crates/common/src/market_halt.rs, crates/common/src/market_halt_tests.rs, crates/common/src/special_days.rs, crates/common/src/special_days_tests.rs, crates/common/src/market_hours.rs, crates/common/src/trading_calendar.rs, crates/common/src/expiry_days.rs, crates/common/src/owner_control.rs, crates/common/src/owner_control_tests.rs, crates/common/src/option_chain/flow.rs, crates/common/src/option_chain/flow/day.rs, crates/common/src/expiry_settlement_config.rs, crates/common/src/price_bands_config.rs, crates/common/src/config.rs, crates/common/src/sanitize.rs, crates/common/src/bin/coverage_prod_report.rs, crates/core/src/websocket/silence_calendar.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/src/websocket/frame_ring.rs, crates/core/src/websocket/market_hours_gate.rs, crates/core/src/websocket/order_update_connection.rs, crates/core/src/auth/token_manager.rs, crates/core/src/auth/data_plan_validity.rs
  - Tests: test_wave42_halt_switch_snapshot_consistent_ordering_and_midnight_clamp, test_wave42_own_session_secs_boundary_1530_and_drill_break, test_wave42_owner_control_unknown_pause_does_not_exhaust_slots, test_wave42_expiry_days_lower_bound_and_o1_usual_weekday, test_wave42_token_manager_totp_local_fail_fast_and_rate_limit_preserves_refusals, test_wave42_silence_calendar_drill_break_and_gap_peak_day_reset, test_wave42_adversarial_numeric_json_multipair_headers_and_general_params, test_wave42_adversarial_unknown_pauses_survive_load_and_cap_at_max_paused_records, test_wave42_adversarial_regular_day_evening_muhurat_clears_suspected_at_1916
- [x] W42-2 Trading, OMS, Risk, Candles & Charges O(1) & financial extreme hardening — zero §28 touches (`tickvault-trading`)
  - Files: crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/validation.rs, crates/trading/src/oms/engine/order_book.rs, crates/trading/src/oms/engine/freeze_gate.rs, crates/trading/src/oms/reconciliation.rs, crates/trading/src/oms/rate_limiter.rs, crates/trading/src/oms/freeze.rs, crates/trading/src/oms/api_client.rs, crates/trading/src/candles/multi_tf_aggregator.rs, crates/trading/src/candles/aggregator_cell.rs, crates/trading/src/charges/bill.rs, crates/trading/src/charges/ledger.rs, crates/trading/src/charges/rates.rs, crates/trading/src/risk/engine.rs, crates/trading/src/risk/engine/net_pnl.rs, crates/trading/src/safety_state.rs, crates/trading/src/brutex_host/live_candles.rs, crates/trading/src/brutex_host/strike_rule.rs, crates/trading/src/brutex_host/strike_quiz.rs, crates/trading/src/brutex_host/worst_fill.rs, crates/trading/src/brutex_host/price_limits.rs, crates/trading/src/brutex_host/candle_end_replay.rs, crates/trading/src/in_mem/spot_bar_store.rs, crates/trading/tests/gap_enforcement.rs, crates/trading/tests/safety_layer.rs, crates/trading/tests/special_session_candles.rs, crates/trading/tests/wave42_trading_extreme_tests.rs
  - Tests: test_wave42_reconcile_emits_missed_fill_and_reports_fill_mismatch, test_wave42_volume_restart_clears_stale_and_updates_ltp, test_wave42_option_rates_validation_and_overflow_safety, test_wave42_candle_session_atomic_cache_and_muhurat_close, test_wave42_super_order_and_modify_freeze_lot_and_traded_qty_guards, test_wave42_restore_safety_state_evaluates_loss_halt_and_rejects_zero_avg_entry, test_wave42_snapshot_json_roundtrip_preserves_ledger_unknown_latch, test_wave42_terminal_sublot_cancelled_retains_baseline_for_late_reconcile, test_has_booked_baseline_boundary_empty_and_cleared, test_effective_candle_session_open_secs_with_boundary_zero_max_and_evening_gate, test_effective_candle_session_open_secs_of_day_boundary_zero_and_midnight
- [x] W42-3 Storage, DB durability, DA-13b WAL protection, extreme chaos/symlink/ENOSPC resilience, ILP hygiene, `.no_proxy()` & lock-free fsync hardening (`tickvault-storage`)
  - Files: crates/storage/src/token_event_audit_persistence.rs, crates/storage/src/feed_gap_audit_persistence.rs, crates/storage/src/ws_event_audit_persistence.rs, crates/storage/src/market_halt_events_persistence.rs, crates/storage/src/premarket_checks_persistence.rs, crates/storage/src/feed_unreadable_frames_persistence.rs, crates/storage/src/option_greeks_persistence.rs, crates/storage/src/option_pcr_persistence.rs, crates/storage/src/order_leg_pnl_persistence.rs, crates/storage/src/contract_quality_persistence.rs, crates/storage/src/instrument_coverage_persistence.rs, crates/storage/src/index_membership_changes_persistence.rs, crates/storage/src/index_constituency_persistence.rs, crates/storage/src/expiry_scope_audit_persistence.rs, crates/storage/src/strategy_diary_persistence.rs, crates/storage/src/tick_ilp.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/raw_frame_receipt.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/raw_upload_watch.rs, crates/storage/src/raw_only.rs, crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive/order_records.rs, crates/storage/src/partition_archive/order_records_drill.rs, crates/storage/src/ws_frame_spill/full_disk.rs, crates/storage/src/ws_frame_spill/replay_retry.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/ws_frame_spill/tests/power_cut_tests.rs, crates/storage/src/wal_segment_move.rs, crates/storage/src/wal_applied_watermark.rs, crates/storage/src/wal_suspension_watcher.rs, crates/storage/src/wal_suspension_watcher/apply_stall.rs, crates/storage/src/candle_sink_view.rs, crates/storage/src/seal_spill.rs, crates/storage/src/seal_writer_runner.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/seal_recent.rs, crates/storage/src/audit_spill.rs, crates/storage/src/copy_decisions.rs, crates/storage/src/http_client.rs, plus `.no_proxy()` internal QuestDB client unification across all 19 remaining persistence/probe modules
  - Tests: test_wave42_token_and_audit_writers_respect_da13b_sink_suspect, test_wave42_wave40_ilp_writers_guard_nonfinite_and_sanitize_symbols, test_wave42_raw_ilp_sender_rejects_truncated_2xx_and_charset_json, test_wave42_raw_frame_receipt_skips_poison_pill_row, test_wave42_wal_dir_sync_failure_raises_lost_mark_and_watermark_unlocks_fsync, test_wave42_candle_sink_view_unsafe_episodes_and_copy_decisions_holes, test_wave42_chaos_c1_c5_h2_escaped_newlines_symlinks_rollback_and_shrink, test_wave42_chaos_c3_prune_gen_reopens_unlinked_inode, test_wave42_chaos_c4_and_h1_seq_cap_and_unwritable_stop, test_wave42_chaos_m2_book_dirty_stays_true_on_write_failure, test_wave42_chaos_h3_dlq_fallback_skips_superseded_seal, test_wave42_chaos_h5_m3_backward_clock_clamp_and_symlink_rejection, test_wave42_k1_all_storage_questdb_clients_disable_proxy
- [x] W42-4 App runtime, OptionChain, MarketHalt, LiveFill special-session/Muhurat, Premarket, TradeDiary, SmokeTest symlink/hard-link & O(1) incremental hardening (`tickvault-app`, `deploy/systemd`)
  - Files: crates/app/src/market_halt/mod.rs, crates/app/src/market_halt/watcher.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/deferred_depth_pass.rs, crates/app/src/contract_clock_book.rs, crates/app/src/contract_quality/live.rs, crates/app/src/contract_quality/gate.rs, crates/app/src/contract_quality/evening.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/chain_bells.rs, crates/app/src/live_fill/chain_bells_tests.rs, crates/app/src/live_fill/chain_exits_tests.rs, crates/app/src/live_fill/chain_halt.rs, crates/app/src/live_fill/chain_halt_tests.rs, crates/app/src/live_fill/chain_restart.rs, crates/app/src/live_fill/chain_tests.rs, crates/app/src/live_fill/strategy_books.rs, crates/app/src/live_fill/exit_watch.rs, crates/app/src/live_fill/fill_window.rs, crates/app/src/live_fill/taint.rs, crates/app/src/live_fill/timing.rs, crates/app/src/live_fill/mod.rs, crates/app/src/live_fill_report/upload.rs, crates/app/src/expiry_settlement/mod.rs, crates/app/src/trade_diary/mod.rs, crates/app/src/trade_diary/bars.rs, crates/app/src/main.rs, crates/app/src/infra.rs, crates/app/src/evening_drain.rs, crates/app/src/raw_only_boot.rs, crates/app/src/coverage_report_boot.rs, crates/app/src/premarket/mod.rs, crates/app/src/premarket/save.rs, crates/app/src/overnight_changes/job.rs, crates/app/src/fno_ban/job.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_tracker.rs, crates/app/src/price_bands/mod.rs, crates/app/src/restart_holding.rs, crates/app/src/option_chain/mod.rs, crates/app/src/option_chain/flow.rs, crates/app/src/option_chain/keeper.rs, crates/app/src/option_chain/history/saved.rs, crates/app/src/dhan_universe/contracts_last_good.rs, crates/app/src/bin/smoke_test.rs, crates/app/src/bin/smoke_test/deploy_backup.rs, crates/app/src/bin/smoke_test/deploy_restore.rs, crates/app/src/bin/smoke_test/restore_log.rs, crates/app/tests/shutdown_budget_fits_systemd_guard.rs, crates/app/tests/muhurat_mid_session_exit.rs, deploy/systemd/tickvault.service
  - Tests: test_wave42_market_halt_day_stamped_close_and_previous_close_forward, test_wave42_contract_clock_reused_id_never_overwrites_live, test_wave42_contract_quality_muhurat_session_cache, test_wave42_uninstalled_calendar_does_not_poison_session_cache, test_wave42_regular_trading_day_plus_evening_muhurat_keeps_both_windows_active, test_wave42_strategy_books_accepts_futures_and_expiry_settlement_stat_memo, test_wave42_restart_holding_o1_filled_lookup_and_option_chain_minute_boundary, test_wave42_option_chain_in_window_passes_skip_carry_replay_and_trim_buffers, test_wave42_trade_diary_shutdown_drain_and_metrics_preregistration, test_wave42_stage_hard_link_fallback_restores_mode_and_refuses_extra_links, test_wave42_special_session_bells_uses_plan_open_sod_for_book_clock_and_start_taint
- [x] W42-5 API O(1) caching, MCP search/doctor & SQL-gate hardening, Grafana Wave 38–41 + O(1)/p99 panels & AWS Lambda safety (`tickvault-api`, `tickvault-logs-mcp`, `tickvault-aws-lambdas`, `deploy/grafana-cloud`)
  - Files: crates/api/src/handlers/flow_page.rs, crates/api/src/handlers/option_chain_page.rs, crates/api/src/handlers/option_chain_page_tests.rs, crates/api/src/handlers/coverage.rs, crates/api/src/handlers/market_halt.rs, crates/api/src/handlers/speed_health.rs, crates/api/src/handlers/board.rs, crates/api/src/handlers/board_page.rs, crates/api/src/handlers/fno_stocks.rs, crates/api/src/public_guard.rs, crates/api/src/response_cache.rs, crates/tickvault-logs-mcp/src/doctor.rs, crates/tickvault-logs-mcp/src/tools.rs, crates/tickvault-logs-mcp/src/sql_gate.rs, crates/aws-lambdas/src/budget_stop_latch.rs, crates/aws-lambdas/src/budget_killswitch.rs, crates/aws-lambdas/src/budget_digest.rs, crates/aws-lambdas/src/start_watchdog.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control_wave42_helpers.rs, crates/aws-lambdas/src/operator_control_wave42_tests.rs, crates/aws-lambdas/src/qdb_console_front.rs, crates/aws-lambdas/src/qdb_console_proxy.rs, crates/aws-lambdas/src/dhan_token_minter.rs, crates/aws-lambdas/src/budget_native_stop.rs, crates/aws-lambdas/src/market_hours_gate/rearm.rs, crates/aws-lambdas/tests/wave33_lambdas_extreme_tests.rs, deploy/grafana-cloud/tickvault-operator-dashboard.json
  - Tests: test_wave42_flow_page_bounded_cache_and_o1_contract_lookup, test_wave42_monotonic_shed_seen_never_rewinds_or_inserts_stale_html, test_wave42_coverage_semaphore_and_market_halt_muhurat, test_wave42_regular_trading_day_with_evening_muhurat_keeps_both_windows, test_wave42_mcp_doctor_degraded_health_is_not_green_and_sql_gate_files, test_wave42_budget_stop_latch_72h_and_digest_day3_and_holiday_watchdog, test_wave42_operator_control_muhurat_lock_and_pagination, test_wave42_capture_body_idempotence_control_split_cookies_digest_and_jwt_variants
- [x] W42-6 CI workflows, `[files]` + `[production]` coverage floors, O(1) bench/p99 budgets, test-count baseline ratchet & hook scanner hardening (`.github/workflows`, `quality`, `.claude/hooks`, `CLAUDE.md`)
  - Files: .github/workflows/mutation.yml, .github/workflows/dep-freshness-nightly.yml, .github/workflows/full-test-nightly.yml, quality/crate-coverage-thresholds.toml, quality/benchmark-budgets.toml, CLAUDE.md, crates/common/tests/coverage_threshold_lockdown.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/wave42_ci_and_hooks_guard.rs, .claude/hooks/dedup-latency-scanner.sh, .claude/hooks/hot-path-scanner-selftest.sh, .claude/hooks/per-item-guarantee-check.sh, .claude/hooks/pre-pr-gate.sh, .claude/hooks/plan-verify.sh, .claude/hooks/.test-count-baseline
  - Tests: test_wave42_dedup_scanner_braceless_cfg_test_and_workflow_guards

#### Design
Six strictly file-disjoint parallel lanes derived from 12 parallel read-only audits (6 crate/CI + 6 red-team chaos/financial/security/O(1)/inventory/parity) across all 8 workspace crates, Grafana, CI, and hooks, followed by a mandatory 3-agent adversarial diff review (Hot-Path/O(1), Security/Injection, General Correctness/Concurrency/Guards) with all 17 verified findings (7 HIGH, 7 MEDIUM, 3 LOW) fixed and regression-tested:
1. Lock-free / O(1) hot & warm paths: single-snapshot `HaltSwitch` (ARM64 Acquire/Release), packed `AtomicU64` session-open cache in `MultiTfAggregator`, packed `AtomicU64` dual-window `DaySessionCache` in `contract_quality/gate.rs`, packed `AtomicU64` day-stamped `IndexSlot.close`, O(1) `TradingCalendar` coverage bounds, O(1) stack-histogram `usual_weekday`, O(1) `TfRing::upsert` monotonic fast-path, O(1) `restart_holding` filled-signal lookup, O(1) `StrategyBooks` `active_pos`/`swap_remove`/`sent_count`/`open_contracts`, O(1) `OptionChain` in-window `carry_boundary_ns` skip + post-burst trim, O(1) `PriceBandGate::closes` lockstep-capped to `MAX_DAILY_UNIVERSE_SIZE`, O(1) bounded TTL + monotonic `shed_seen` + `spawn_blocking` caching for `/flow` & `/chain`, O(1) `ChargeLedger` `MAX_TRACKED_CONTRACTS = 4096` with persisted `ledger_unknown` latch, O(1) `wal_suspension_watcher` `HashSet` lookup, zero-alloc `Cow` ILP symbol helpers, and unlocking `wal_applied_watermark` `ranges` across synchronous `fsync`.
2. Financial, calendar & restart correctness: `OMS::reconcile` missed-fill emission + `fill_mismatch` reporting + authoritative segment preservation + terminal sub-lot `booked_baselines` preservation for late reconcile, volume-restart `effective_stale`, `OptionRates::is_sane()` + checked `i128` arithmetic, `FreezeBook`/lot/`traded_qty` validation across `place_super_order`/`modify_order`/`modify_super_order_leg`, `RiskEngine::restore_safety_state` daily-loss re-evaluation & `!shrinks` exit unblocking, `worst_fill::against` & `fill_window` ₹0.05 tick floor, 15:30 special-session & regular+Muhurat overlap fixes across calendar/halt/contract_quality/live_fill/expiry_settlement/API/Lambdas, `ContractClockBook` reused-ID protection, `strategy_books` futures support, `budget_stop_latch` 72h sync with `budget_spend`, and `OwnerControl` bounded `MAX_PAUSED_RECORDS = 64` consistent between `Action::Pause` and `load()`.
3. DB, audit, monitoring, security & debugging completeness: DA-13b `is_sink_suspect()` protection across all Wave 34–41 audit writers, finite `f64` & ILP symbol/string sanitization on Wave 40–41 persistence tables, `tick_ilp` truncated-2xx detection, `raw_frame_receipt` poison-pill isolation, `tick_spill_replay` escaped-newline/symlink/rollback/shrink fixes, `seal_spill` pre-open `PRUNE_GEN` TOCTOU + `nlink` reopen, `ws_frame_spill` unwritable-disk stop accounting & `base_ceiling` cap, `order_records` post-export WAL verification, `deferred_depth_pass` mid-pass suspension & clean-probe check, `trade_diary` graceful shutdown flush (with `TimeoutStopSec=167` preserving the 20s margin floor), `smoke_test` `O_NOFOLLOW`/hard-link/probe hardening, full SQL-gate parity across MCP + `operator_control` + `qdb_console_proxy` (double-quote desync, `files(...)` with VT/Unicode whitespace, `parquet_metadata`, bare `$`/tagged dollar-quotes, control chars, raw-query core DML/DDL scan), numeric JSON + multi-pair Cookie/Digest + control-split/JWT secret redaction in `sanitize.rs` and `dhan_token_minter.rs`, `.no_proxy()` on internal QuestDB/loopback clients, boot-time 0-registration for missing Prometheus series, MCP `doctor.rs` degraded-health detection, and 10 new $0 QuestDB PDC Grafana panels (Panels 30–39 covering +8 tables + `LIMIT 500` on Panel 29 + O(1) Panel 34 sort).
4. CI & quality-gate hygiene: sharded 8×90m `changed_lines_only` mutation runs with partial/cancel missed-mutant surfacing, `.updated_at` → `.created_at` zombie bug fix in `dep-freshness-nightly.yml`, ARM64 issue comment dedup in `full-test-nightly.yml`, populating 13 `[files]` coverage floors + ratcheting `[production]` floors UP in lockstep with `CLAUDE.md`, budgeting all 8 previously unbudgeted Criterion benches (64 keys total, Criterion median + per-call p99 tail gates), fixing `dedup-latency-scanner.sh`'s brace-less `#[cfg(test)]` swallow bug, ratcheting `.test-count-baseline` 22,929 → 23,055 (+126 tests), and killing all 10 live missed mutants from recent mutation logs.

#### Edge Cases
ARM64 weak-memory Acquire/Release reordering on `HaltSwitch` & monotonic `shed_seen`; backward/forward NTP clock jumps across IST midnight, `HaltMachine`, `OwnerControl`, `audit_spill`, `raw_upload_watch`, `evening_drain`, `seal_writer_task`; 15:30 exact special sessions, two-part drill breaks, weekend daytime Muhurat (`14:05–15:40`), and regular trading day + evening Muhurat (`09:15–15:45` + `18:00–19:15`); 9th halt window re-open; 33rd statutory rate card; negative/`i64::MAX` rates; `ChargeLedger` 4,096 overflow across restart; terminal cancelled sub-lot order receiving late REST reconcile; zero `avg_entry_price` with non-flat lots; reused Dhan `security_id` across expired/live contracts; `NaN`/`±Inf`/control-char/escaped-newline/empty symbols in ILP batches; truncated HTTP 2xx; poison-pill receipt row; `PRUNE_GEN` concurrent unlink during open; `ENOSPC` during WAL stop and `deploy_restore` hard-link fallback; `JoinError` in `OptionPcrWriter`; `[M+60s, M+62s]` next-minute carry window; UTC day-3 delayed AWS Budgets SNS notice; NSE holiday manual start; 65th strategy pause in `OwnerControl`; degraded `/health` returning HTTP 200; numeric JSON PIN/TOTP, multi-pair Cookie, control-split headers, percent-encoded JWTs, `$tag$` dollar-quotes, and `files\x0b('/')` SQL smuggling.

#### Failure Modes
Every new validation/guard fails closed with a coded error log and bounded counter/metric without dropping ticks or opening new order paths. No new phone pages, alarms, metric filters, EMF names, or Terraform changes. Every shrink-only budget (`shell_budget_guard`, `browser_surface_and_toolchain_guard`, `source_size_ratchet_guard`, `grafana_dashboard_wiring`, `rust_only_guard`, `pub-fn-test-guard`, `financial-test-guard`, `per_entity_ceiling_lockstep_guard`, `coverage_claim_honesty_guard`, `operator_boundary_indicator_strategy_guard`, `shutdown_budget_fits_systemd_guard`) passes green.

#### Test Plan
All 8 workspace crates passed 100% locally and on CI run `51834596290` (`tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-api`, `tickvault-app`, `tickvault-logs-mcp`, `tickvault-aws-lambdas`, including DHAT, property, chaos, and guard suites; 0 failures; 23,055 tests), `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo fmt --all -- --check`, all `.claude/hooks/*` guards, mandatory 3-agent adversarial parallel diff review, and 22/22 CI checks green.

#### Rollback
Single PR revert (`git revert 25bf89d`) restores all 8 crates, Grafana dashboard JSON, systemd `TimeoutStopSec`, workflows, thresholds, and hooks cleanly with zero destructive DB or AWS migration.

#### Observability
Local `/metrics` 0-seeded series for Wave 38–41 subsystems, `/chain`/`/flow`/`/premarket` per-route rate-limit labels, accurate MCP `doctor` & SQL search across Wave 38–41 tables, and read-only $0 Grafana PDC panels (Panels 30–39) covering Wave 38–41 tables + O(1)/p99 hot-path telemetry (`hot_path_latency_minute`, `host_capacity_minute`) + bounded `LIMIT 500` on Panel 29 + O(1) Panel 34 sort. Zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

---

### Wave 43 (2026-12-26): `DT1`/`DT2`/`PR34` Hot-Path & Drain Watchdog, `PR11`/`PR12`/`PR27`/`D5` Resilience, Trading/OMS/Candles Chaos Fixes, 52/52 `$0` Grafana PDC Live-Table Visibility & CI/Mutation Hardening

Status of this wave: MERGED #2409 (`9a1b4a1`, 2026-12-26T13:13:51Z, 23/23 CI green, 23,199 tests, 0 warnings, 6 parallel adversarial red-team reviewers with 56/56 findings fixed); approved by the owner 2026-12-25 ("go ahea dudde... Always achieve O(1) everywhere... cover all kinds of extreme permutations combinations... 100 percentage stricter hardening test cases... monitor it until it gets merged"). Cross-references the mandatory 15-row and 7-row guarantee matrices in `.claude/rules/project/per-wave-guarantee-matrix.md`. Practice trading only: `dry_run`, the exit lockout, `[live_fill] enabled = false`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are untouched; zero new phone pages, CloudWatch alarms, metric filters, EMF names, `Cargo.toml`/`Cargo.lock` dependency churn, `brutex/` edits, or Terraform IAM changes.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (Criterion median + per-call p99 tail gates; Loom-verified `WakeGate` parked-consumer protocol; DHAT zero-alloc hot-path proofs; composite-key `(security_id, exchange_segment)` uniqueness; 52/52 active live QuestDB tables visible in `$0` Grafana PDC; zero untested `pub fn`s; zero financial test gaps; 6-agent parallel adversarial diff review passed with 56/56 findings fixed and regression-tested).

- [x] W43-1 Hot-path O(1) & Drain Resilience (`DT1` parked-consumer `WakeGate` + Loom, `DT2` non-detached bounded drain & `OffloadQueue` mutex fix, `PR34` drain-tied watchdog & off-drain tick-age gauges, `PF-3`/`PR9`/`PR10` packed `RingByteBudget`, 1-packet `classify_frame`, load-before-`fetch_max`, cached hour boundary, persistent `RawIlpSender` reply channel, pre-sized `SpotPriceStore`) (`tickvault-core`, `tickvault-storage`, `tickvault-app`)
  - Files: crates/core/src/websocket/frame_ring_wake.rs, crates/core/src/websocket/frame_ring.rs, crates/core/src/websocket/connection.rs, crates/core/src/websocket/pool_supervisor.rs, crates/core/tests/loom_frame_ring.rs, crates/core/tests/wave43_hot_path_tests.rs, crates/storage/src/hot_path_telemetry.rs, crates/storage/src/tick_ts_placement.rs, crates/storage/src/tick_ilp.rs, crates/app/src/drain_thread.rs, crates/app/src/dhan_feed_stack/shutdown_residue.rs, crates/app/src/dhan_feed_stack/watchdog_liveness.rs, crates/app/src/infra.rs, crates/app/src/main.rs, crates/app/src/spot_price_store.rs
  - Tests: test_reader_wakes_the_drain_only_when_it_is_parked, test_wave43_dt2_drain_join_bounded_and_no_runtime_leak, test_wave43_offload_queue_abandoned_residue_never_starved_by_idle_worker, test_wave43_pr34_watchdog_detects_armed_drain_stall_and_disarms_on_shutdown, test_wave43_classify_frame_single_packet_o1_matches_legacy_walk, test_wave43_ring_byte_budget_packed_u64_exact_and_no_skew, test_wave43_tick_ts_placement_cached_hour_matches_div_euclid, test_wave43_raw_ilp_sender_reuses_persistent_reply_channel
- [x] W43-2 DB, WAL, Spill/DLQ Durability, `ingest_shed` & `PR11`/`PR12` Resilience (`tickvault-common`, `tickvault-storage`, `tickvault-app`)
  - Files: crates/common/src/ingest_shed.rs, crates/storage/src/wal_applied_watermark.rs, crates/storage/src/wal_unapplied_ranges.rs, crates/storage/src/partition_archive/snapshot_gate.rs, crates/storage/src/ws_frame_spill.rs, crates/storage/src/ws_frame_spill/full_disk.rs, crates/storage/src/ws_frame_spill/tests/wave43_wal_chaos_tests.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/depth_spill_frame.rs, crates/storage/src/seal_spill.rs, crates/storage/src/seal_dlq.rs, crates/storage/src/cas_dlq.rs, crates/storage/src/audit_spill.rs, crates/storage/src/partition_archive.rs, crates/storage/src/token_event_audit_persistence.rs, crates/app/src/disk_pressure_boot.rs, crates/app/src/host_tuning/disk_ballast.rs, crates/app/src/evening_drain.rs, crates/storage/tests/wave43_storage_extreme_tests.rs
  - Tests: test_wave43_ingest_shed_independent_signals_never_cross_latch, test_wave43_disk_ballast_auto_release_at_all_depth_and_nofollow, test_wave43_unapplied_ranges_empty_sidecar_retries_after_enospc, test_wave43_ws_frame_spill_torn_tail_sets_gap_and_resync_capped, test_wave43_full_disk_flush_beats_worker_watch, test_wave43_tick_spill_replay_defers_32mib_alloc_and_paces_chunks, test_wave43_depth_spill_frame_syncs_data_and_seal_dlq_locks_clear, test_wave43_cas_dlq_usage_cache_o1_and_snapshot_gate_single_pass
- [x] W43-3 Trading, OMS, Risk, `safety_state`, Charges, Candles, `owner_control` & `D5` Local `order_runtime` — zero §28 touches (`tickvault-common`, `tickvault-trading`, `tickvault-app`)
  - Files: crates/common/src/owner_control.rs, crates/common/src/owner_control_tests.rs, crates/app/src/dhan_rest_stack.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_owner.rs, crates/app/src/order_runtime_live_fill.rs, crates/app/src/order_runtime_book_watch.rs, crates/app/src/order_runtime_square_off.rs, crates/trading/src/oms/circuit_breaker.rs, crates/trading/src/oms/rate_limiter.rs, crates/trading/src/oms/api_client.rs, crates/trading/src/oms/reconciliation.rs, crates/trading/src/oms/types.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/safety_snapshot.rs, crates/trading/src/oms/engine/validation.rs, crates/trading/src/safety_state.rs, crates/trading/src/risk/engine.rs, crates/trading/src/risk/tick_gap_tracker.rs, crates/trading/src/charges/ledger.rs, crates/trading/src/charges/lot_cost.rs, crates/trading/src/charges/rates.rs, crates/trading/src/candles/multi_tf_aggregator.rs, crates/trading/src/candles/aggregator_cell.rs, crates/trading/tests/wave43_trading_extreme_tests.rs
  - Tests: test_wave43_d5_local_order_runtime_starts_before_ssm_lock_dry_run_only, test_wave43_owner_control_i64_max_bypass_i64_min_close_and_dedup_paused, test_wave43_order_runtime_restart_active_fold_union_and_negative_qty_sign_guard, test_wave43_oms_circuit_breaker_u32_max_saturation_and_api_path_traversal_blocked, test_wave43_oms_rate_limiter_give_back_idempotent_and_booked_baselines_persisted, test_wave43_safety_state_alert_outside_mutex_and_tick_gap_future_poison_guard, test_wave43_charges_recheck_day_and_lot_cost_i128_ceil, test_wave43_candles_negative_receipt_refused_widen_memo_reset_and_cache_gen
- [x] W43-4 `PR27` + `PR11` Token Recovery & `PR26` Pure-Rust AWS Lambda Hardening — zero Terraform (`tickvault-core`, `tickvault-aws-lambdas`)
  - Files: crates/core/src/auth/secret_manager.rs, crates/core/src/auth/token_manager.rs, crates/core/src/auth/dhan_token_publisher.rs, crates/aws-lambdas/src/clients.rs, crates/aws-lambdas/src/dhan_token_minter.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control_wave42_helpers.rs, crates/aws-lambdas/src/operator_control_wave43_helpers.rs, crates/aws-lambdas/src/operator_control_wave43_tests.rs, crates/aws-lambdas/src/qdb_console_front.rs
  - Tests: test_wave43_pr27_renew_or_mint_adopts_fresh_ssm_token_before_minting, test_wave43_pr11_token_breaker_recovers_via_ssm_poll_and_ist_rollover, test_wave43_token_publisher_bounded_timeout_and_refuses_stale_expiry_overwrite, test_wave43_lambda_clients_timeout_config_and_https_minter_url, test_wave43_unauth_empty_token_skips_ssm_and_qdb_front_headers_hardened
- [x] W43-5 `$0` Grafana PDC 52/52 Live-Table Expansion, HTTP API O(1) Single-Flight/Security & MCP Chaos Hardening (`deploy/grafana-cloud`, `crates/api`, `crates/tickvault-logs-mcp`, `crates/common/tests/grafana_dashboard_wiring.rs`)
  - Files: deploy/grafana-cloud/tickvault-operator-dashboard.json, crates/common/tests/grafana_dashboard_wiring.rs, crates/api/src/middleware.rs, crates/api/src/handlers/stats.rs, crates/api/src/handlers/board.rs, crates/api/src/handlers/quote.rs, crates/api/src/handlers/option_chain_page.rs, crates/tickvault-logs-mcp/src/doctor.rs, crates/tickvault-logs-mcp/src/triage.rs, crates/tickvault-logs-mcp/src/tools.rs
  - Tests: test_wave43_grafana_covers_all_52_active_live_questdb_tables_read_only, test_wave43_api_stats_and_quote_enforce_http_status_and_single_flight, test_wave43_api_chain_cache_includes_built_ist_ns_and_security_headers, test_wave43_mcp_doctor_nofollow_nonblock_and_cloudwatch_deadline_budget
- [x] W43-6 CI Mutation-Shard Stability, Coverage Floor Ratchets (`[files]` 13→16 + `[production]`), O(1) Criterion + Per-Call p99 Tail Gates, Mutant Kills & Automated Assurance Guards (`.github/workflows`, `quality`, `crates/common/tests`, `crates/trading/benches`, `CLAUDE.md`, `.claude/hooks/.test-count-baseline`)
  - Files: .github/workflows/mutation.yml, quality/crate-coverage-thresholds.toml, quality/benchmark-budgets.toml, CLAUDE.md, crates/common/tests/coverage_threshold_lockdown.rs, crates/common/tests/wave42_ci_and_hooks_guard.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/wave43_assurance_guard.rs, crates/common/tests/wave43_mutant_kills.rs, crates/trading/benches/oms.rs, .claude/hooks/.test-count-baseline
  - Tests: test_wave43_assurance_active_plan_cap_coverage_monotonicity_and_52_table_grafana, test_wave43_mutant_kills_common_and_trading

#### Design
Six strictly file-disjoint parallel implementation lanes across all 8 workspace crates, `$0` Grafana PDC, and CI/quality guards, derived from 6 deep read-only parallel audits on `main @ 25bf89d`:
1. Hot-path O(1) & Drain Resilience (`W43-1`): Dekker parked-consumer `WakeGate` (`DT1`) eliminating unconditional `Notify::notify_one()` RMWs when drain is awake; non-detached bounded-join drain thread (`DT2`) eliminating `std::mem::forget(runtime)` leaks & shutdown concurrency races + fixing `OffloadQueue` mutex-across-`recv()`; drain-tied `tv-watchdog-ping` & off-drain `tv-telemetry` tick-age gauges (`PR34`); 1-packet O(1) `classify_frame`, cache-line-padded 64-bit packed `RingByteBudget`, load-before-`fetch_max` + cached hour boundary in `tick_ts_placement`, persistent reply channel in `RawIlpSender`, and pre-sized `SpotPriceStore`.
2. DB, WAL, Spill/DLQ & Ingest-Shed Durability (`W43-2`): independent per-signal hysteresis fixing cross-signal permanent shed latch + `None`-bytes trap + Muhurat awareness + bounded `statvfs` timeout; `O_NOFOLLOW` + dir-fsync + auto-release disk ballast at `AllDepth` (`PR11`, local `/metrics` only); `unapplied_ranges.tvur` empty-sidecar ENOSPC retry + 1-pass `snapshot_gate` + amortized O(1) `DurabilityLag`; torn-tail gap preservation + 128 MiB `resync_from` DoS cap + `full_disk` `writer_beat()`; deferred 32 MiB `tick_spill_replay` allocation + chunk pacing (`PR12`) + mid-file suspect check; `depth_spill_frame` `sync_data()`; `seal_spill`/`seal_dlq` headroom floor + lock serialization; O(1) `cas_dlq` TTL usage cache.
3. Trading, OMS, Risk, Charges, Candles, `owner_control` & `D5` Local Mode (`W43-3`): dry-run `order_runtime` startup decoupled from Phase 1 SSM lock (`D5`, preserving all 3 single-spawn-site & `dry_run: true` guards); `owner_control` `i64::MAX`/`i64::MIN`/`seq==0`/dedup/`O_NOFOLLOW` + `order_runtime_owner` backward-NTP `>` & flip-order cancel fixes; `order_runtime` restart `active_fold` union, `saturating_add`, mark-price gate, negative-qty sign-flip guard, monotonic `HeldWatch`/`SquareOffArm`; OMS `circuit_breaker` `u32::MAX` saturation, `booked_baselines` snapshot persistence, `OrderApiClient` path-segment validation & body cap, `OrderBudget::give_back` idempotency, `DhanNumeric` finite guard; `safety_state` alert outside `Mutex` + `O_NOFOLLOW`; `TickGapTracker` future-poison guard + storm cap + I-P1-11 composite key; `ChargeLedger` day/known re-check + `lot_cost` `i128` ceil; `MultiTfAggregator` `received_at_nanos > 0` partition-poison guard + `widen_memo` day reset + calendar-generation atomic cache.
4. Token Recovery (`PR27`/`PR11`) & Pure-Rust Lambda Hardening (`W43-4`): single-shot bounded SSM re-read + `/v2/profile` probe before mint in `renew_or_mint`, slow SSM-poll recovery + IST-rollover reset on token circuit breaker, bounded timeout & expiry check in `dhan_token_publisher`; universal AWS SDK `TimeoutConfig` & bounded SSM retry (`PR26` pure-Rust half) in `clients.rs`, HTTPS-only `dhan_token_minter` auth URL, unauth SSM amplification fix on `operator_control` & `qdb_console_front`, `aws_error_text(&e)` replacing `{e:?}`, duplicate `Authorization` header fail-closed, CSP/`nosniff`/relative-only `Location` relay, and `command_id` validation + stdout secret scrubbing.
5. `$0` Grafana PDC 52/52 Live-Table Visibility, API & MCP Hardening (`W43-5`): expanding `$0` read-only Grafana PDC SQL panels from `15/52` to **`52/52` (100% of active live QuestDB tables)** with schema-column CI verification and zero new CloudWatch metrics/alarms; HTTP 2xx status validation + single-flight QuestDB queries on `/api/stats`, `/api/board/data`, `/api/quote`; `built_ist_ns` in `/chain` cache key; global `X-Content-Type-Options: nosniff` + `Referrer-Policy: no-referrer`; MCP `open_regular_nofollow` FIFO fix in `doctor.rs`/`triage.rs`, 45s cumulative CloudWatch pagination budget, portal token scrub, and 52-table `DESC_QUESTDB`.
6. CI, Mutation, Coverage & Benchmark Ratchets (`W43-6`): 16-shard `mutation.yml` fixing post-Wave-42 90m shard timeouts (zero added shell lines), killing live Wave 42 missed mutants, ratcheting `[files]` (`13→16` critical files) + `[production]` floors in 4-file lockstep (upgrading `wave42_ci_and_hooks_guard.rs` to parsed `>=` checks), adding deterministic O(1) Criterion median + per-call p99 tail gates for OMS validation/freeze gate & `HaltSwitch`/`SilenceCalendar`, and adding `wave43_assurance_guard.rs`.

#### Edge Cases
ARM64 Dekker ordering on `WakeGate` (`AWAKE`/`SLEEPING`, spurious wake, close-during-park); 2-producer + 1-consumer Loom interleavings; 70k-packet frames; `u32::MAX` circuit-breaker & `OrderBudget` wraparound; `i64::MAX`/`i64::MIN` timestamps in `OwnerControl`, `order_runtime_live_fill`, and `MultiTfAggregator`; `"../positions"` path-traversal `order_id`; torn non-newest WAL segment tails & repeated `TVW1..4` magic spray; transient ENOSPC when emptying `unapplied_ranges.tvur`; cross-signal `ingest_shed` latch under WAL-lag recovery; symlink/FIFO swap on `disk_ballast`, `owner_control`, `safety_state`, `evening_drain`, and MCP `doctor.rs`; empty-header unauth SSM DoS floods; case-variant duplicate `Authorization` headers; evening Muhurat sessions across `ingest_shed`, `tick_spill_replay`, and `operator_control`; backward NTP jumps across `CloseAll`, `HeldWatch`, and `SquareOffArm`; crash restarts with sub-lot `PART_TRADED` orders or flat active-fold positions.

#### Failure Modes
Every hardened path fails closed with coded `error!` logs and bounded local counters/gauges without dropping ticks, holding mutexes across blocking I/O/callbacks, or opening live-order paths. Zero new phone pages, CloudWatch alarms, metric filters, EMF names, `Cargo.toml` deps, or Terraform edits. Every shrink-only budget (`shell_budget_guard`, `source_size_ratchet_guard`, `shutdown_budget_fits_systemd_guard`, `grafana_dashboard_wiring`, `operator_boundary_indicator_strategy_guard`, `pub-fn-test-guard`, `financial-test-guard`, `coverage_claim_honesty_guard`) stays 100% green.

#### Test Plan
All 8 workspace crates + Loom + DHAT + Criterion benches + all `.claude/hooks/*.sh` guards + mandatory 3-agent adversarial parallel diff review (Hot-Path/O(1), Security/Injection, General Correctness/Concurrency/Guards) before PR open, followed by full 23/23 CI green and squash auto-merge to `main` (`9a1b4a1`).

#### Rollback
Single PR revert (`git revert 9a1b4a1`) cleanly restores all 8 crates, Grafana dashboard JSON, `mutation.yml`, thresholds, and guards with zero destructive DB or AWS state change.

#### Observability
`52/52` (100%) active live QuestDB tables observable in `$0` read-only Grafana PDC panels; off-drain `tv-telemetry` tick-age gauges + `tv-watchdog-ping` drain-stall detection (`BOOT-02`); local `/metrics` `tv_disk_ballast_released` gauge; all 52 live tables documented in MCP `DESC_QUESTDB`. Zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

---

### Wave 44 (2026-12-26): Deep Post-Wave-43 O(1)/p99, WAL/Spill/Ballast Chaos, OMS/Safety-State/Daily-Reset/Muhurat Correctness, Auth/Lambda Deadlines, `$0` Grafana PDC Query/Panel Polish & CI/Hook Hardening

Status of this wave: MERGED #2410 (`1c2172c`, 2026-12-26T21:02:42Z, 23/23 CI green, run `52004847305`, 23,316 tests, 0 warnings, 6 parallel adversarial red-team reviewers with 57/57 findings fixed); approved by the owner 2026-12-26 ("go ahead with the plan always ... parallel process ... cover all kinds of extreme permutations ... O(1) ... monitor the PR status and ensure to merge it"). Derived from 6 parallel read-only post-Wave-43 deep audits across all 8 workspace crates, `$0` Grafana PDC, hooks, and CI. Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md`. Practice trading only: `dry_run`, exit lockout, `[live_fill] enabled = false`, `config/`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (Criterion median + per-call p99 tail gates; Loom concurrency proofs; DHAT zero-alloc proofs; composite-key `(security_id, exchange_segment)` uniqueness; 52/52 partition-bounded `$0` Grafana PDC panels; zero untested `pub fn`s; zero financial test gaps; 6-agent parallel adversarial diff review passed with 57/57 findings fixed and regression-tested).

- [x] W44-1 Hot-path O(1) & Concurrency Hardening: direct bounded non-Clone `OffloadQueue` + separate `OffloadResidueHandle` (eliminating relay blind window, worker-drop deadlock, `rx_checked_out` race & 4 detached threads), `DepthFirstPacketTracker` `pending_count` CAS fix + zero-alloc atomic latency buckets + `silent_swap` Prometheus `# TYPE` collision fix + `ahash`, single-snapshot `DepthSubscriptionView`, `frame_ring_poll_only` skipping 2 `SeqCst` fences/tick (with cache-line-isolated `HotWakeState` & release panic guard), `PlacementTracker` hour-boundary tear fix, load-before-`fetch_max` in `#[repr(C, align(64))]` `DailyLagHistogram` & `record_ring_dwell` (`tickvault-core`, `tickvault-storage`, `tickvault-app`)
  - Files: crates/core/src/websocket/frame_ring_wake.rs, crates/core/src/websocket/frame_ring.rs, crates/core/src/websocket/silent_swap.rs, crates/core/tests/loom_frame_ring.rs, crates/core/src/pipeline/feed_lag_monitor.rs, crates/storage/src/tick_ts_placement.rs, crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/shutdown_residue.rs, crates/app/src/depth_first_packet.rs, crates/app/src/depth_subscription_view.rs, crates/app/src/depth_rebalance.rs, crates/app/src/option_chain/tap.rs, crates/app/src/dhan_feed_stack/live_fill_tap.rs, crates/app/src/live_fill/mod.rs, crates/app/src/trade_diary/bars.rs, crates/app/tests/wave44_hot_path_tests.rs
  - Tests: test_wave44_offload_queue_direct_bounded_zero_blind_window, test_wave44_depth_first_packet_no_underflow_and_zero_alloc_bucket, test_wave44_depth_subscription_view_single_snapshot_tear_free, test_wave44_poll_only_ring_skips_seqcst_fence_and_loom, test_wave44_placement_tracker_hour_boundary_linearizable
- [x] W44-2 DB, WAL, Spill/DLQ, Ballast, Muhurat & Disk-Pressure Chaos Hardening + `PR39` 6 Bounded ILP Audit Writers (`tickvault-common`, `tickvault-storage`, `tickvault-app`)
  - Files: crates/common/src/ingest_shed.rs, crates/app/src/disk_pressure_boot.rs, crates/app/src/host_tuning/disk_ballast.rs, crates/app/src/evening_drain.rs, crates/storage/src/wal_suspension_watcher.rs, crates/storage/src/wal_replay_settle.rs, crates/storage/src/depth_spill_frame.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/tick_spill_replay/hold_window.rs, crates/storage/src/partition_archive/sliced_export.rs, crates/storage/src/partition_archive/quarantine_copy.rs, crates/storage/src/cas_dlq.rs, crates/storage/src/raw_frame_upload.rs, crates/storage/src/archive_quiesce.rs, crates/storage/src/wal_unapplied_ranges.rs, crates/storage/src/wal_clock_step.rs, crates/storage/src/seal_spill.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/feed_scoreboard_persistence.rs, crates/storage/src/feed_episode_audit_persistence.rs, crates/storage/src/tick_conservation_audit_persistence.rs, crates/storage/src/table_storage_probe.rs, crates/storage/src/ws_connection_daily_persistence.rs, crates/storage/src/hot_path_latency_minute.rs, crates/storage/tests/wave43_storage_extreme_tests.rs, crates/storage/tests/wave44_storage_chaos_tests.rs
  - Tests: test_wave44_wal_lag_tracker_suspicious_empty_preserves_watermark_hold, test_wave44_depth_spill_frame_caller_controlled_sync_and_dspl_replay_parity, test_wave44_ingest_shed_reanchor_hysteresis_and_prev_free_bytes, test_wave44_sliced_export_raii_temp_cleanup_and_tick_replay_rollback, test_wave44_ballast_transient_retry_dirfd_walk_and_muhurat_gates, test_wave44_evening_drain_backward_ntp_and_cas_dlq_lock_free_fsync, test_wave44_pr39_six_audit_writers_bounded_ilp_timeouts
- [x] W44-3 Trading, OMS, Risk, Safety-State, Candles, Calendar & Order-Runtime P0/P1/P2 Fixes — zero §28 or `config/` touches (`tickvault-common`, `tickvault-trading`, `tickvault-app`)
  - Files: crates/trading/src/safety_state.rs, crates/trading/src/oms/engine/validation.rs, crates/trading/src/oms/engine.rs, crates/trading/src/oms/reconciliation.rs, crates/trading/src/oms/engine/tests/extreme_permutations_tests.rs, crates/trading/src/risk/engine.rs, crates/trading/src/brutex_host/live_candles.rs, crates/app/src/order_runtime_owner.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_book_watch.rs, crates/app/src/order_runtime_tracker.rs, crates/common/src/special_days.rs, crates/common/src/trading_calendar.rs, crates/trading/tests/wave44_trading_extreme_tests.rs
  - Tests: test_wave44_safety_state_allows_2x_positions_when_halted_capacity_exhausted, test_wave44_oms_all_fill_paths_reject_above_max_plausible_mark_price, test_wave44_owner_stop_survives_1600_ist_daily_reset, test_wave44_dual_session_muhurat_book_watch_reconcile_and_tracker, test_wave44_live_candles_stale_only_bar_never_emits_i64_min, test_wave44_ws_terminal_sublot_flags_needs_reconciliation_and_o_n_plus_m_boot
- [x] W44-4 Auth Watchdog, Boot/Pre-Market `dhanClientId` Verification & AWS Lambda Timeout/Redaction Hardening — zero Terraform (`tickvault-core`, `tickvault-aws-lambdas`)
  - Files: crates/core/src/auth/mid_session_watchdog.rs, crates/core/src/auth/token_manager.rs, crates/core/tests/telegram_lambda_house_style_guard.rs, crates/aws-lambdas/src/operator_control.rs, crates/aws-lambdas/src/operator_control_wave43_helpers.rs, crates/aws-lambdas/src/operator_control_wave43_tests.rs, crates/aws-lambdas/src/operator_control_wave44_tests.rs, crates/aws-lambdas/src/dhan_token_minter.rs, crates/aws-lambdas/src/telegram_webhook.rs, crates/aws-lambdas/src/telegram_webhook/resend.rs, crates/aws-lambdas/src/telegram_webhook/credentials.rs, crates/aws-lambdas/src/qdb_console_front.rs
  - Tests: test_wave44_mid_session_watchdog_transient_preserves_currently_failing, test_wave44_token_manager_boot_verifies_profile_dhan_client_id, test_wave44_operator_control_scrubs_logs_view_uses_git_ref_and_concurrent_aws_status, test_wave44_minter_and_telegram_invocation_deadlines_and_qdb_headers
- [x] W44-5 `$0` Grafana PDC `"merge"` & 100% Partition-Bounded Queries, Atomic `(ChainSnapshot, FlowDay, publish_seq)` / HTTP API O(1) Cache & Single-Flight, MCP Scan-Budget & Dirfd Hardening (`deploy/grafana-cloud`, `crates/common`, `crates/api`, `crates/tickvault-logs-mcp`)
  - Files: deploy/grafana-cloud/tickvault-operator-dashboard.json, crates/common/src/option_chain/mod.rs, crates/common/tests/grafana_dashboard_wiring.rs, crates/api/src/handlers/flow_page.rs, crates/api/src/state.rs, crates/api/src/handlers/quote.rs, crates/api/src/handlers/speed_health.rs, crates/api/src/handlers/debug.rs, crates/tickvault-logs-mcp/src/tools.rs, crates/tickvault-logs-mcp/src/doctor.rs, crates/tickvault-logs-mcp/src/triage.rs
  - Tests: test_wave44_grafana_candle_panels_merge_and_all_ts_panels_partition_bounded, test_wave44_flow_page_weak_snapshot_identity_and_quote_striped_single_flight, test_wave44_api_client_no_proxy_speed_health_off_worker_and_debug_nofollow, test_wave44_mcp_log_scan_charges_raw_bytes_and_triage_nofollow
- [x] W44-6 CI Workflows, Dev Hooks (`-C` fail-closed + quote/heredoc/multiline hardening), Equivalent-Mutant Proofs, Benchmark p99 Key Alignment (`70` keys), Coverage Ratchets & Assurance Guard (`.cargo`, `.claude/hooks`, `.github/workflows`, `quality`, `crates/*/benches`, `crates/common`, `CLAUDE.md`)
  - Files: .cargo/mutants.toml, .claude/hooks/pre-tool-dispatch.sh, .claude/hooks/pre-commit-gate.sh, .claude/hooks/pre-push-gate.sh, .claude/hooks/pre-merge-gate.sh, .claude/hooks/pre-pr-gate.sh, .claude/hooks/block-bypass.sh, .claude/hooks/pub-fn-test-guard.sh, .github/workflows/dep-freshness-nightly.yml, .github/workflows/secret-scan.yml, .github/workflows/mutation.yml, .github/workflows/full-test-nightly.yml, crates/core/benches/ws_reader_frame_handle.rs, crates/core/benches/instrument_registry.rs, crates/core/benches/tick_gap_detector.rs, crates/core/benches/tick_parser.rs, crates/common/benches/calendar.rs, crates/trading/benches/oms.rs, crates/trading/benches/obi.rs, crates/app/benches/spot_price_store.rs, crates/app/benches/backup_dedup.rs, crates/app/benches/order_path.rs, crates/common/src/bin/coverage_prod_report.rs, quality/benchmark-budgets.toml, quality/crate-coverage-thresholds.toml, CLAUDE.md, crates/common/tests/coverage_threshold_lockdown.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/wave43_assurance_guard.rs, crates/common/tests/wave44_assurance_guard.rs, crates/common/tests/pub_fn_test_guard_behavior.rs, .claude/rules/project/testing.md, docs/architecture/100-percent-compliance-audit.md, docs/architecture/guarantees.md
  - Tests: test_wave44_assurance_hooks_mutants_grafana_and_locks

#### Design
Six strictly file-disjoint parallel implementation lanes derived from 6 read-only post-Wave-43 scouts on `main @ 9a1b4a1`, followed by a mandatory 6-agent parallel adversarial red-team diff review with all 57/57 verified findings fixed and regression-tested, targeting verified P0/P1/P2 correctness, O(1)/p99, security, chaos-durability, observability, and CI/hook gaps while keeping every sacred lock untouched and respecting all `source_size_ratchet_guard` and `shell_budget_guard` ceilings.

#### Edge Cases
Forced shutdown race during offload relay wait, `rx_checked_out` blind window & monitor-clone drop deadlock; concurrent `DepthFirstPacketTracker` subscribe/forget/observe/sweep underflow & Prometheus `# TYPE` collision with `silent_swap`; cross-field `DepthSubscriptionView` snapshot tear; poll-only ring `SeqCst` barriers on ARM64/x86; staircase-released `WalLagTracker` across empty 2xx QuestDB restart polls & wedged `spawn_blocking` thread leak; inline depth drain sync stall vs writer double-fsync; `.dspl` mid-file suspicion/session-hold/shrink/ENOSPC; >8 GiB multi-poll reclaim re-anchoring hysteresis; `sliced_export` ENOSPC in `encoder.finish()`/`writer.flush()`; multi-side-file `tick_spill_replay` rollback; intermediate symlink & `..` traversal on `TV_DISK_BALLAST_PATH` & `evening_drain`; backward NTP >60s in `evening_drain`; `PositionCapacityExhausted` (>25,000 positions) checkpoint save/restore restricted to non-resumable halts; OMS wire & reconciliation fill price > `1e7`; owner `Stop` surviving 16:00 IST daily reset without duplicate Day-2 alerts; dual-session regular+Muhurat & 2-part Saturday drill tail windows; stale-only `ClosedBar` `i64::MIN`; WS/verify terminal sub-lot remainder; transient network blip during active `mid_session_watchdog` auth failure; boot & pre-market wrong-account JWT adoption; unscrubbed multi-line PEM & JSON-escaped secrets in `operator_control` `logs`/`view`; >1.2 MB `/commits/main` response; Lambda timeout cascades across `dhan_token_minter` (132s>120s, 10s publish headroom), `aws_status` (46s>30s), `telegram_webhook` (92s>90s including reread); atomic `(ChainSnapshot, FlowDay, publish_seq)` preventing torn pairs & `FLOW_DRAWN` lockout; Grafana `"concatenate"` 56-col join & 19 unbounded multi-year queries; newline-free >32 MiB MCP log budget bypass; `pre-tool-dispatch.sh`, `pre-commit-gate.sh -C`, `pre-push-gate.sh` Gate 10 `|| true`, `pre-merge-gate.sh` cross-quote/heredoc, and `block-bypass.sh` multiline bypasses.

#### Failure Modes
Every hardened path fails closed with coded `error!` logs and bounded counters without dropping ticks, holding mutexes across I/O, or opening live orders. Zero new phone pages, CloudWatch alarms, metric filters, EMF names, `Cargo.toml` edits, `config/` edits, or Terraform edits.

#### Test Plan
All 8 workspace crates + Loom + DHAT + Criterion median + per-call p99 tail gates + all `.claude/hooks/*.sh` guards + 6-agent parallel adversarial diff review (57/57 fixed) before PR open, followed by 23/23 CI green (`52004847305`) and squash auto-merge to `main` (`1c2172c`).

#### Rollback
Single PR revert (`git revert 1c2172c`) cleanly restores all changes with zero destructive DB or AWS state change.

#### Observability
All 52/52 active live QuestDB tables render cleanly in `$0` Grafana Cloud PDC (vertical `"merge"` on candle panels 44–45 + partition-bounded `WHERE ts >=` on all designated-`ts` panels), `coverage_prod_report` surfaces the top 25 largest production files, and `dep-freshness-nightly` monitors `security-audit` & `secret-scan`. Zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

---

### Wave 45 (2026-12-27): Deep Post-Wave-44 O(1)/p99 Cache-Line & Benchmarks, `day_repair`/`cas.rs`/WAL Chaos + Coverage Lift, `live_fill`/OMS Exit & NTP Fixes, `sanitize.rs`/Notification Lock/Auth/Lambda Hardening, `deploy_restore`/API/MCP/52-Table Schema Guard & Live `chaos-nightly` / 16-Mutant CI Fixes

Status of this wave: MERGED #2412 (a90b60c, 2026-12-27T12:55:09Z, 28/28 CI green, run 52108546258, 23,425 tests, 49/49 red-team findings fixed) on branch `fix/wave45-o1-chaos-livefill-notif-restore-ci` branched from `main @ 1c2172c`; approved by the owner 2026-12-27 ("go ahead with the plan always ... parallel process ... cover all kinds of extreme permutations ... O(1) ... monitor the PR status and ensure to merge it"). Derived from 6 parallel read-only post-Wave-44 deep audits + live `main` CI telemetry (`chaos-nightly` Issue #2411 + `Mutation Testing` 16 survived mutants), executed via 6 parallel build lanes (`W45-1`..`W45-6`), audited by 6 parallel adversarial Red-Team reviewers (`RedTeam-1`..`RedTeam-6`), and hardened by 6 parallel fix subagents (`Fix-1`..`Fix-6`, 49/49 findings fixed + Loom DPOR weak-memory race formally proven fixed in `SilentSwapRegister::try_take_elapsed`). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md`. Practice trading only: `dry_run`, exit lockout, `[live_fill] enabled = false`, `config/`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (Criterion median + per-call p99 tail gates across 76 keys; Loom concurrency proofs; DHAT zero-alloc proofs; composite-key `(security_id, exchange_segment)` uniqueness; 52/52 schema-verified `$0` Grafana PDC panels; 16/16 Wave 44 survived mutants resolved; zero untested `pub fn`s; zero financial test gaps; `23,421` ratcheted static tests; mandatory 6-agent parallel adversarial diff review before PR open).

- [x] W45-1 Hot-Path O(1)/p99, Cache-Line Isolation, `dhan_feed_stack.rs` Extraction (+1,144 lines headroom, ratcheted `33,737 -> 32,784`) & +6 O(1) Benchmarks (70 -> 76 keys, zero `Cargo.toml` edits) (`tickvault-core`, `tickvault-storage`, `tickvault-app`)
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/src/dhan_feed_stack/frame_walk_accounting_tests.rs, crates/app/tests/source_scan_budget_guard.rs, crates/app/src/spot_price_store.rs, crates/app/src/option_chain/mod.rs, crates/app/src/option_chain/flow.rs, crates/core/src/websocket/silent_swap.rs, crates/core/tests/loom_silent_swap.rs, crates/storage/src/hot_path_telemetry.rs, crates/app/src/dhan_feed_stack/live_fill_tap.rs, crates/app/src/depth_first_packet.rs, crates/storage/src/tick_ilp.rs, crates/storage/benches/depth_row_append.rs, crates/storage/benches/tick_conservation_ledger.rs, crates/core/benches/ws_reader_frame_handle.rs, crates/app/benches/option_chain.rs, crates/app/benches/spot_price_store.rs, crates/app/tests/wave45_hot_path_tests.rs
  - Tests: test_wave45_spot_price_store_repeat_word_midnight_and_tear_free_pair, test_wave45_silent_swap_align64_clearing_and_record_first_packet_mutant_kill, test_wave45_hot_path_telemetry_and_chain_wake_cache_line_isolation, test_wave45_option_chain_flow_midnight_skew_and_tick_ilp_exact_len, loom_try_take_elapsed_retries_clearing_without_losing_elapsed
- [x] W45-2 DB, WAL, Spill/DLQ, Archive, Root `day_repair`, `cas.rs` Shutdown/Coverage Lift & Large-File Ceiling Relief (`seal_writer_task`, `tick_spill_replay`, `tick_persistence`, `partition_archive`, `depth_persistence`) (`tickvault-common`, `tickvault-storage`, `tickvault-app`)
  - Files: crates/app/src/day_repair/mod.rs, crates/app/src/dhan_feed_stack/cas.rs, crates/storage/src/seal_writer_task.rs, crates/storage/src/tick_spill_replay.rs, crates/storage/src/tick_spill_replay/wave45_tests.rs, crates/storage/src/wal_applied_watermark.rs, crates/storage/src/wal_unapplied_ranges.rs, crates/storage/src/depth_persistence.rs, crates/storage/src/depth_persistence_wave45_tests.rs, crates/storage/src/tick_persistence.rs, crates/storage/src/tick_persistence_wave45_tests.rs, crates/storage/src/partition_archive.rs, crates/storage/src/partition_archive_wave45_tests.rs, crates/storage/src/partition_archive/order_records.rs, crates/storage/src/partition_archive/daily_export.rs, crates/storage/src/cas_dlq.rs, crates/storage/src/cas_persistence.rs, crates/storage/src/audit_spill.rs, crates/storage/src/seal_dlq.rs, crates/storage/src/seal_spill.rs, crates/storage/src/raw_frame_upload.rs, crates/common/src/ingest_shed.rs, crates/storage/tests/wave45_storage_chaos_tests.rs
  - Tests: test_wave45_day_repair_root_lchown_noreplace_and_fail_closed_readdir, test_wave45_cas_scheduler_drain_shutdown_halted_retry_and_coverage_lift, test_wave45_seal_writer_and_tick_spill_replay_margin_lift_and_cas_streak, test_wave45_wal_watermark_cas_dlq_audit_spill_and_ingest_shed_mutant_kills
- [x] W45-3 Trading, `oms/engine.rs` Test Extraction (+1,397 lines headroom), `ExitWatch`/`ChainStart` P0 Exit Fix, Backward-NTP/Drill/Muhurat Fixes, O(OPEN) Scans & Trading Survived-Mutant Kills — zero §28 or `config/` touches (`tickvault-common`, `tickvault-trading`, `tickvault-app`)
  - Files: crates/trading/src/oms/engine.rs, crates/trading/src/oms/engine/tests/exit_execution_tests.rs, crates/trading/src/oms/engine/tests/readiness_and_halt_tests.rs, crates/trading/src/oms/engine/validation.rs, crates/trading/src/oms/exit_rules.rs, crates/trading/src/risk/engine.rs, crates/trading/src/safety_state.rs, crates/trading/src/candles/aggregator_cell.rs, crates/trading/src/candles/multi_tf_aggregator.rs, crates/app/src/live_fill/chain_exits.rs, crates/app/src/live_fill/chain_restart.rs, crates/app/src/live_fill/chain.rs, crates/app/src/live_fill/timing.rs, crates/app/src/live_fill/special_day_gate.rs, crates/app/src/live_fill/taint.rs, crates/app/src/live_fill/chain_bells.rs, crates/app/src/live_fill/exit_watch.rs, crates/app/src/live_fill/strategy_books.rs, crates/app/src/order_runtime.rs, crates/app/src/order_runtime_square_off.rs, crates/app/src/order_runtime_owner.rs, crates/app/src/order_runtime_restart.rs, crates/app/src/expiry_settlement/mod.rs, crates/common/src/market_hours.rs, crates/common/src/trading_calendar.rs, crates/trading/tests/wave45_trading_and_mutant_tests.rs
  - Tests: test_wave45_exit_watch_fires_during_chain_start_and_restart_reowes_partial_exits, test_wave45_live_fill_backward_ntp_two_part_drill_and_strategy_books_owner, test_wave45_shortened_weekday_market_hours_oms_validation_and_square_off_dedup, test_wave45_trading_survived_mutant_kills_oms_risk_and_safety_state
- [x] W45-4 Multi-Vector `sanitize.rs` Redaction, Notification Per-Key Episode Locks + Coverage Lift (`service.rs` 77%->90%), `token_cache`/Auth/Watchdog & Pure-Rust Lambda Deadlines/SOS Fixes — zero Terraform (`tickvault-common`, `tickvault-core`, `tickvault-aws-lambdas`)
  - Files: crates/common/src/sanitize.rs, crates/core/src/notification/service.rs, crates/core/src/notification/urgent_redelivery.rs, crates/core/src/auth/token_cache.rs, crates/core/src/auth/token_manager.rs, crates/core/src/auth/mid_session_watchdog.rs, crates/core/src/auth/secret_manager.rs, crates/aws-lambdas/src/dhan_token_minter.rs, crates/aws-lambdas/src/operator_control_wave43_helpers.rs, crates/aws-lambdas/src/operator_control_wave44_tests.rs, crates/aws-lambdas/src/clients.rs, crates/aws-lambdas/src/waste_check.rs, crates/aws-lambdas/src/hard_stop_guard.rs, crates/aws-lambdas/src/telegram_webhook.rs, crates/aws-lambdas/src/market_hours_gate.rs, crates/aws-lambdas/src/start_watchdog.rs, crates/aws-lambdas/src/owner_stop.rs, crates/aws-lambdas/src/qdb_console_front.rs, crates/aws-lambdas/src/qdb_console_proxy.rs
  - Tests: test_wave45_sanitize_quoted_escaped_multiline_bot_token_and_sigv4, test_wave45_notification_per_key_locks_atomic_store_phone_scrub_and_coverage, test_wave45_token_cache_nofollow_mode_auth_validation_and_watchdog_cooldown, test_wave45_lambda_market_hours_gate_muhurat_single_sos_and_qdb_headers
- [x] W45-5 `$0` Grafana PDC + Universal 52-Table Schema Guard, API `option_chain_page` Atomic Seq & Bounded `spawn_blocking`, MCP Hardening, `dhan_live_crossverify_boot` Coverage Lift (65.8%->85%+) & Root `deploy_restore` Hardening (`deploy/grafana-cloud`, `crates/common`, `crates/api`, `crates/tickvault-logs-mcp`, `crates/storage`, `crates/app`)
  - Files: deploy/grafana-cloud/tickvault-operator-dashboard.json, crates/common/tests/grafana_dashboard_wiring.rs, crates/api/src/handlers/option_chain_page.rs, crates/api/src/handlers/debug.rs, crates/api/src/handlers/flow_page.rs, crates/api/src/handlers/fno_stocks.rs, crates/api/src/handlers/stock_movers.rs, crates/api/src/handlers/overnight_view.rs, crates/api/src/handlers/speed_health/daily_checks.rs, crates/api/src/response_cache.rs, crates/tickvault-logs-mcp/src/tools.rs, crates/tickvault-logs-mcp/src/doctor.rs, crates/tickvault-logs-mcp/src/config.rs, crates/storage/src/http_client.rs, crates/app/src/dhan_live_crossverify_boot.rs, crates/app/src/dhan_live_crossverify.rs, crates/app/src/coverage_report_boot.rs, crates/app/tests/off_worker_sweep_guard.rs, crates/app/src/bin/smoke_test/deploy_restore.rs, crates/app/src/bin/smoke_test/session_proof.rs, crates/app/src/bin/smoke_test/deploy_backup.rs, crates/app/src/bin/smoke_test/deploy_prune.rs, crates/app/src/bin/smoke_test/restore_log.rs, crates/app/src/bin/smoke_test/auto_restore.rs
  - Tests: test_wave45_grafana_52_table_full_schema_guard_and_panel_limits, test_wave45_option_chain_page_publish_seq_and_api_bounded_blocking_nofollow, test_wave45_mcp_nofollow_config_doctor_and_cloudwatch_partial_page_timeout, test_wave45_crossverify_coverage_lift_and_smoke_test_bounded_restore
- [x] W45-6 Live `chaos-nightly` Issue #2411 Fix (`sudo -E`), CI Supply-Chain & Concurrency Hardening, Dev/CI Hook Bypass Closure, `.cargo/mutants.toml` Hygiene, `CLAUDE.md` Header Fix, 76-Key Benchmark & Safe Coverage Ratchets & Wave 45 Assurance Guard (`.github/workflows`, `.claude/hooks`, `.cargo`, `quality`, `CLAUDE.md`, `docs/architecture`, `.claude/rules/project`, `crates/common/tests`)
  - Files: .github/workflows/chaos-nightly.yml, .github/workflows/secret-scan.yml, .github/workflows/ci.yml, .github/workflows/claude-code-review.yml, .github/workflows/fuzz.yml, .github/workflows/safety.yml, .github/workflows/security-audit.yml, .claude/hooks/block-bypass.sh, .claude/hooks/pre-commit-gate.sh, .claude/hooks/pre-tool-dispatch.sh, .claude/hooks/pre-pr-gate.sh, .claude/hooks/pre-merge-gate.sh, .claude/hooks/secret-scanner.sh, .claude/hooks/banned-pattern-scanner.sh, .claude/hooks/dedup-latency-scanner.sh, .claude/hooks/boot-symmetry-guard.sh, .claude/hooks/.test-count-baseline, .cargo/mutants.toml, quality/benchmark-budgets.toml, quality/crate-coverage-thresholds.toml, CLAUDE.md, docs/architecture/guarantees.md, docs/architecture/100-percent-compliance-audit.md, .claude/rules/project/testing.md, crates/common/tests/coverage_threshold_lockdown.rs, crates/common/tests/github_workflow_guard.rs, crates/common/tests/shell_budget_guard.rs, crates/common/tests/source_size_ratchet_guard.rs, crates/common/tests/wave45_assurance_guard.rs
  - Tests: test_wave45_assurance_hooks_workflows_mutants_benchmarks_and_locks

#### Design
Six strictly file-disjoint parallel implementation lanes derived from 6 read-only post-Wave-44 scouts on `main @ 1c2172c` plus live `main` CI failure telemetry (`chaos-nightly` Issue #2411 + 16 live survived mutants from run `52008236391`), followed by a mandatory 6-agent parallel adversarial red-team diff review before PR open. Every sacred lock (`crates/trading/src/{indicator,strategy}/`, `Cargo.toml`, `Cargo.lock`, `config/`, `deploy/aws/terraform/`, `brutex/`) stays 100% untouched and every shrink-only guard (`source_size_ratchet_guard`, `shell_budget_guard`, `browser_surface_and_toolchain_guard`, `coverage_threshold_lockdown`, `coverage_claim_honesty_guard`) stays 100% green.

#### Edge Cases
Repeat-word CAS cache-line ping-pong & midnight day-gate bypass in `spot_price_store`; torn `(paise, secs)` pair in `option_chain`; preemption-lost `silent_swap` `elapsed_nanos`; multi-core `Stage::SocketToWal` `max_nanos` MESI invalidation; root symlink `chown` & cycle stack-overflow in `day_repair`; `cas.rs` `drain_done` false `CAS-CAPTURE-01` & lost `HaltedRetry`; `seal_writer_task.rs` 90.03% coverage cliff & `tick_spill_replay.rs` CAS zero-accepted streak reset; boot FIFO/OOM on `AppliedSnapshot::load_quiet`; `cas_dlq` 256 KiB retry disk amplification; `ExitWatch` blocked during `ChainStart` post-restart taint; unfilled partial/zero handed-over exits in `chain_restart`; 2-part drill break poisoning `live_fill` Part 2 & admitting candle prints; backward NTP jump stalling `StreamWatch`/`SessionBells`/`ExitWatch`; shortened-weekday `market_hours`/`trading_calendar` contradiction; OMS `1e300` / `-0.0` / sub-lot submission gaps; `SquareOffWatch` same-microsecond QuestDB DEDUP collision; `StrategyBooks` `NO_OWNER` group poisoning; quoted/escaped-JSON/multiline/bot-token/SigV4 redaction bypasses in `sanitize.rs`; global `episode_dispatch_lock` 75–150s shutdown alert drop & E.164 SNS phone leak; `token_cache` symlink/mode/parent-fsync gaps; `market_hours_gate` 30s timeout overrun & `muhurat_check` 17-min duplicate SOS page; `option_chain_page` 60s cache brick; untimed `spawn_blocking` starving API semaphores; root `deploy_restore` untimed `systemctl` & `..` manifest traversal; Ubuntu 24.04 `sudo -E` breaking `chaos-nightly` Issue #2411; `block-bypass.sh` `{ ... }` / `-nm` / `core.hooksPath` & `pre-commit-gate.sh -am` bypasses.

#### Failure Modes
Every hardened path fails closed with coded `error!` logs and bounded counters without dropping ticks, holding locks across blocking I/O, or opening live orders. Zero new phone pages, CloudWatch alarms, metric filters, EMF names, `Cargo.toml` edits, `config/` edits, or Terraform edits.

#### Test Plan
All 8 workspace crates + Loom + DHAT + Criterion median + per-call p99 tail gates (76 keys) + all 12 full-tree `.claude/hooks/*.sh` guards (passing `ALL_RS` as `$2`) + `tv-guarantees` + 6-agent parallel adversarial diff review before PR open, followed by full CI green and squash auto-merge to `main`.

#### Rollback
Single PR revert (`git revert`) cleanly restores all changes with zero destructive DB or AWS state change.

#### Observability
All 52/52 live QuestDB tables schema-verified across function calls & `WHERE`/`GROUP BY`/`ORDER BY`/`LATEST ON` in `grafana_dashboard_wiring.rs`, Panel 9 `currencyINR`, Panel 19 `LIMIT 100`, Panel 74 `LIMIT 500`, `dhan_live_crossverify_boot` (`65.8%->85%+`), `notification/service.rs` (`77.3%->90%+`), `cas.rs` (`36.8%->70%+`), `day_repair/mod.rs` (`59.1%->75%+`), and `seal_writer_task.rs` (`90.03%->92%+`). Zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

---

### Wave 46 (2026-12-27): All NSE Index & Stock Futures (All Active Expiries, Option 2) + BSE SENSEX Spot (51) & SENSEX Futures (BSE_FNO)

Status of this wave: MERGED #2414 (`d24bcdf`, `2026-12-27T17:35:46Z`, `21/21` CI checks GREEN, `23,520` static tests) on branch `feat/wave46-futures-sensex-spot-option2` branched from `main @ a90b60c`; authorized verbatim by the owner 2026-12-27 (`Quote 70`: *"then subscribe all the indices and all the stocks entire futures expirires dude okay? even include sensex spot and futures also separately dude okay? see when the futures expiry gets expired on that aprticular day then that expired shodu lbe excldued unsusncribed and the vaia;bel futures expiru shdou leb contineud and subscirbed righgt dude am i right bro tell me dude okay?"* / Option 2 confirmation: *"2 dude"*). Supersedes ONLY the `2026-09-18 (THIRD)` futures removal and the `2026-08-20` / `2026-08-22` BSE SENSEX spot/futures exclusion inside the existing `5 × 5,000 = 25,000` MainFeed envelope (0 extra WebSockets, `$0` AWS delta). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `config/`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (existing `5 × 5,000 = 25,000` MainFeed capacity envelope, `AGGREGATOR_MAX_SLOTS × TF_COUNT` derived `SEAL_BUFFER_CAPACITY` in `crates/trading/src/candles/seal_ring.rs`, composite-key `(security_id, exchange_segment)` uniqueness across `NSE_FNO` (`2`), `BSE_FNO` (`8`), `IDX_I` (`0`), and `NSE_EQ` (`1`), Option 2 `expiry_ymd >= today_ymd` rollover & `NSETEST`/BSE-option refusal ratchets, Socket-0 CAS `BSE_ONLY_INDEX_IDS` isolation, `option_chain` non-option exclusion, `TickGapDetector` `BseFno` cadence-floor/attach-warmup parity, and mandatory 6-agent parallel adversarial diff review before PR open).

- [x] W46-1 Governance Rules (5 files, Quote 70 verbatim), Active Plan, `TickGapDetector` `BseFno` Parity & Wave 46 Assurance Guard (`docs/claude-rules-full`, `.claude/rules`, `.claude/plans`, `tickvault-core`, `tickvault-common`)
  - Files: docs/claude-rules-full/project/websocket-connection-scope-lock.md, .claude/rules/project/websocket-connection-scope-lock.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/operator-charter-forever.md, .claude/plans/active-plan-audit-2026-10-20.md, crates/core/src/pipeline/tick_gap_detector.rs, crates/common/tests/wave46_futures_sensex_guard.rs
  - Tests: test_wave46_bse_fno_cadence_floor_and_attach_warmup_while_idx_and_eq_stay_immediate, test_wave46_bse_fno_sensex_future_end_to_end_warmup_and_floor_vs_sensex_spot_immediate, test_wave46_all_five_rule_files_carry_verbatim_owner_authorization, test_wave46_dhan_contract_universe_futures_wiring_and_nse_only_options, test_wave46_cas_excludes_bse_sensex_and_option_chain_ignores_futures, test_wave46_tick_gap_detector_covers_bse_fno_and_keeps_spot_immediate, test_wave46_futures_sensex_governance_and_wiring_guard
- [x] W46-2 BSE SENSEX Spot (`IDX_I`, `51`, `index_name = "BSE_INDEX"`), `contracts_last_good` Futures Restoration Guard, `index_diary` / `dhan_live_universe` & Socket-0 NSE CAS `BSE_ONLY_INDEX_IDS` Exclusion (`tickvault-common`, `tickvault-core`, `tickvault-app`)
  - Files: crates/common/src/constants.rs, crates/core/src/websocket/pool_supervisor/cas.rs, crates/app/src/dhan_universe.rs, crates/app/src/dhan_universe/contracts_last_good.rs, crates/app/src/dhan_universe/index_diary.rs, crates/app/src/dhan_universe/index_diary_tests.rs, crates/app/src/dhan_live_universe.rs, crates/app/src/dhan_feed_stack/cas.rs, crates/app/tests/cov_live_universe_fs.rs, crates/app/tests/live_universe_properties.rs
  - Tests: test_bse_sensex_idx_i_excluded_from_cas_universe_and_cohorts, test_set_bse_only_index_ids_excludes_renumbered_sensex, test_wave46_dedup_cas_strips_bse_sensex_and_zero_id_while_passing_nifty, test_parse_mapping_file_skips_bse_index_sensex_and_rejects_bse_equity, test_wave46_future_row_predicates_enforce_authorized_scope, test_wave46_dropped_nse_futures_restored_without_reviving_expired, test_wave46_dropped_bse_sensex_futures_restored_when_nse_chains_intact, test_wave46_healthy_futures_produce_no_note
- [x] W46-3 Futures Contract Universe Selection & Labels: ALL NSE `FUTIDX` + ALL NSE `FUTSTK` (excl. `NSETEST`) + BSE SENSEX `FUTIDX` (`BSE_FNO` code `8`), Option 2 `expiry_ymd >= today_ymd`, Tier 0–3 Priority Ordering before `split_at(20_000)` & Local `/metrics` (`tv_dhan_contract_index_futures`, `tv_dhan_contract_stock_futures`) while keeping `derivative_segment` NSE-Only for Options (`tickvault-app`)
  - Files: crates/app/src/dhan_contract_universe.rs, crates/app/tests/contract_universe_properties.rs
  - Tests: test_wave46_dhan_contract_universe_futures_wiring_and_nse_only_options, test_option_labels_from_keys_exactly_as_a_candle_row_probes, derivative_segment_maps_nse_only_and_refuses_every_other_exchange, futures_order_independence_reversing_master_keeps_identical_instruments, priority_tier_invariant_all_futures_including_bse_sensex_precede_options, option2_futures_expiry_invariant_admits_today_and_refuses_past_within_capacity, wave46_extreme_permutations_cap_refusals_tiering_and_shuffle_determinism
- [x] W46-4 Contract Underlying Map, Futures Labelling, `expiry_scope_check` Option 2 Futures Admission (`NSE_FNO` + `BSE_FNO` SENSEX `expiry_ymd >= today_ymd`) & `contract_clock_book` / `contract_clock_check` BSE SENSEX `FUTIDX` Parity with Unchanged Option Expiry Rules (`tickvault-app`)
  - Files: crates/app/src/contract_underlying_map.rs, crates/app/src/expiry_scope_check.rs, crates/app/src/expiry_scope_check_tests.rs, crates/app/src/contract_clock_book.rs, crates/app/src/contract_clock_book_tests.rs, crates/app/src/contract_clock_check.rs
  - Tests: labels_from_artifact_covers_the_same_contracts_the_legs_do, legs_from_artifact_resolves_both_families, test_enforce_subscribe_expiry_scope_a_future_only_key_lowers_no_option_count, test_wave46_bse_sensex_futidx_resolves_valid_clock_and_other_bse_refused, test_wave46_nse_and_bse_sensex_futures_publish_in_book_with_cross_class_dedup, test_wave46_bse_sensex_and_nse_futures_pass_judge_last_trades_as_clean, test_wave46_unauthorized_bse_contracts_stay_not_judged
- [x] W46-5 Option-Chain Futures Isolation (`layout.rs` ignores known futures without `unplaced`; `keeper.rs` / `mod.rs` / `tap.rs` exclude & prune futures) + Coverage Report, Special-Day Report & API Pipeline Futures Visibility (`tickvault-app`, `tickvault-api`)
  - Files: crates/app/src/option_chain/layout.rs, crates/app/src/option_chain/keeper.rs, crates/app/src/option_chain/mod.rs, crates/app/src/option_chain/tap.rs, crates/app/src/coverage_report.rs, crates/app/src/special_day_report.rs, crates/api/src/handlers/speed_health/pipeline.rs
  - Tests: test_build_layout_skips_known_nse_and_bse_futures_without_unplaced, test_wave46_prune_known_non_options_evicts_futures_and_keeps_options, test_wave46_apply_packet_ignores_known_futures_once_facts_loaded, test_wave46_early_boot_futures_are_pruned_when_facts_load, test_wave46_futures_resolve_underlying_and_format_with_fut_suffix, test_wave46_bse_fno_only_candles_are_not_misread_as_nothing_traded, test_wave46_future_only_stock_flags_without_options_and_never_emits_contradictory_rows, test_wave46_missing_future_underlying_and_bse_option_cannot_mask_nse_options, test_kind_counts_sql_distinguishes_futures_options_and_unnamed_in_order, test_options_section_shows_futures_counts_when_present_without_greying_when_absent
- [x] W46-6 MainFeed Attach, Dynamic BSE CAS Exclusion Wiring, `split_at(20_000)` Tier Placement & End-to-End Wave 46 Extreme-Permutation Integration Suite (`tickvault-app`)
  - Files: crates/app/src/dhan_feed_stack.rs, crates/app/tests/wave46_futures_sensex_tests.rs
  - Tests: test_wave46_option2_expiry_day_kept_and_next_morning_dropped, test_wave46_strict_bse_and_dummy_refusal_and_composite_key_isolation, test_wave46_tiered_sort_places_bse_sensex_futures_ahead_of_options_and_overflow, test_wave46_corrupt_master_future_expiry_flood_capped_at_max, test_wave46_future_label_roundtrip_and_option_parser_isolation, test_wave46_expiry_scope_and_contract_clock_accept_sensex_and_reject_bankex, test_wave46_sensex_spot_cas_exclusion_chain_isolation_and_gap_detector

#### Design
Six strictly file-disjoint parallel implementation lanes executing owner Quote 70 (2026-12-27) inside the existing `5 × 5,000 = 25,000` MainFeed socket envelope (`0` extra sockets, `$0` AWS delta). Spot universe appends BSE SENSEX (`IDX_I`, `51`, `index_name = "BSE_INDEX"`) separately while keeping every other BSE index and all BSE equities refused. Contract universe adds Tier 0 Index Futures (ALL NSE `FUTIDX` + BSE SENSEX `FUTIDX` on `BSE_FNO` wire code `8`) and Tier 1 Stock Futures (ALL NSE `FUTSTK`, excluding vendor dummy `NSETEST` symbols) across ALL active expiries (`expiry_ymd >= today_ymd`, Option 2) ahead of Tier 2 Index Options (NIFTY/BANKNIFTY full chain) and Tier 3 Stock Options (NSE ATM ± window) before `split_at(20_000)`. `derivative_segment` remains NSE-only for options so BSE options, `BANKEX`, `SENSEX50`, BSE `FUTSTK`, MCX, and currency stay refused. Socket-0 NSE CAS excludes SENSEX (`51`) via `BSE_ONLY_INDEX_IDS`; `option_chain` ignores and prunes known non-option contracts instead of counting them `unplaced` or holding them in `ChainKeeper::held`; and `TickGapDetector` applies `LIVE_FNO_CADENCE_FLOOR_MILLIS` (60 s) and `LIVE_ATTACH_WARMUP_MILLIS` (600 s) symmetrically to both `ExchangeSegment::NseFno` and `ExchangeSegment::BseFno` while keeping `IdxI` (including SENSEX `51`) and `NseEquity` immediate.

#### Edge Cases
Expiry-day future (`expiry_ymd == today_ymd`) staying live through 15:30 IST close alongside next + far expiries while T+1 morning (`expiry_ymd < today_ymd`) auto-excludes expired futures and subscribes newly listed far-month expiries at the 08:00 IST Dhan master rebuild; vendor dummy `NSETEST` `FUTSTK` rows refused; BSE `FUTIDX` restricted strictly to `underlying == "SENSEX"` (`BANKEX`, `SENSEX50`, BSE `FUTSTK`, BSE `OPTIDX`/`OPTSTK` refused); composite `(security_id, exchange_segment)` collision between `NSE_FNO` (`2`) and `BSE_FNO` (`8`); SENSEX (`51`, `IDX_I`) arriving on Socket 0 without leaking into NSE CAS `RequestCode 23` or `index_diary` NSE equity validation; early-boot future packets arriving before `ContractFactsDay` loads into `option_chain` and getting pruned on facts load; `contracts_last_good` restoring dropped NSE or BSE SENSEX futures without reviving expired rows; sparse far-month `BSE_FNO` SENSEX futures avoiding false `RISK-GAP-03` pages while never-ticked `BSE_FNO` futures still count past the 10-minute warmup and `SENSEX` spot (`51`, `IDX_I`) reports immediately for dead-class rollup; saturation under `25,000` shrinking Tier 3 stock-option ATM window without ever truncating Tier 0/1 futures or Tier 2 index options.

#### Failure Modes
All unauthorized asset classes (BSE options, `BANKEX`, `SENSEX50`, BSE `FUTSTK`, non-SENSEX BSE indices/equities, MCX, currency, `NSETEST` dummies, expired futures `< today_ymd`) fail closed with explicit refusal counters and zero silent fallbacks. MainFeed connection count stays hard-capped at `≤ 5` (`25,000` instruments), `depth_sockets_enabled` stays `false`, `dry_run = true`, `[live_fill] enabled = false`, and zero new phone pages, CloudWatch alarms, metric filters, or EMF names are introduced.

#### Test Plan
Unit, property, and assurance-guard coverage across all 6 lanes (`tickvault-common`, `tickvault-core`, `tickvault-app`, `tickvault-api`), including `wave46_futures_sensex_guard.rs`, `TickGapDetector` `BseFno` vs `IdxI`/`NseEquity` tests, `contracts_last_good` restoration tests, `cas.rs` SENSEX exclusion tests, `option_chain` `layout`/`keeper`/`mod` isolation tests, `coverage_report`/`special_day_report`/`speed_health` futures tests, full workspace `cargo test` + `cargo clippy --all-targets -- -D warnings`, all `.claude/hooks/*.sh` guards (`plan-verify.sh`, `per-item-guarantee-check.sh`, `banned-pattern-scanner.sh`, `secret-scanner.sh`), and mandatory 6-agent parallel adversarial diff review before PR open.

#### Rollback
Single PR revert (`git revert`) cleanly restores pre-Wave-46 NSE-only spot + options-only subscription scope with zero destructive QuestDB, S3, or AWS Terraform state changes.

#### Observability
Local `/metrics` exposes `tv_dhan_contract_index_futures` and `tv_dhan_contract_stock_futures`, `/api` `speed_health/pipeline` surfaces live futures counts alongside options without greying when absent, `coverage_report` resolves futures underlyings with `FUT` formatting and recognizes `BSE_FNO`-only candles, and `special_day_report` distinguishes futures, options, and unnamed rows. Zero new phone pages, CloudWatch alarms, metric filters, or EMF names (`$0` AWS delta).

---

### Wave 47 (2026-12-27): MCX Commodities (20 Major Futures + 10 Major Option Chains, Tier 4), Choice B Full MCX Session (`09:00–23:30 / 23:55 IST`), Cross-Midnight Brutex Export/Archive, `$80/mo` Budget Lockstep & `00:35 IST` Weekday EC2 Stop

Status of this wave: MERGED (#2418, `main @ 81a968775f1bd96ef656300f2a92505b9b39e0c9`, 2026-12-28, 23/23 CI checks GREEN); authorized verbatim by the owner 2026-12-27 (`Quote 71`: *"i beleive as of now till this its fine right dude am i right dude tell me dude okay?All 20 Major MCX Futures + All 10 MCX Options (current expiry, ATM ±25)	~1,100 – 1,125	YES — tight fit (~450 spare left for backups; on peak index-strike days backups trim toward 0)	ZERO"* / *"ok now make it as max 80 dollar dude per month so can we expeat per motnh incldued gst around 7k inr right dide am i irght rbo tell me dude okay? i believe chocie b final 12.35 am closign roght dude am i right bro tell me dude okay?"* / *"see whatver or whichever is recommended do all of tehm everythgn dude okay? btu ensure to ahvieve everyhtign dude okay?"*). Supersedes ONLY the MCX exclusion in Quote 70, the `$54/$66` stop lines (Quotes 66/67), and the `16:30 IST` weekday EC2 stop (Quote 37) inside the existing `5 × 5,000 = 25,000` MainFeed socket envelope (`0` extra sockets). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `Cargo.toml`, `Cargo.lock`, `brutex/`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; zero new phone pages, CloudWatch alarms, metric filters, or EMF names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (existing `5 × 5,000 = 25,000` MainFeed capacity envelope, `AGGREGATOR_MAX_SLOTS × TF_COUNT` derived `SEAL_BUFFER_CAPACITY` in `crates/trading/src/candles/seal_ring.rs`, Criterion median + per-call p99 tail gates on hot-path benches, composite-key `(security_id, exchange_segment)` uniqueness across `MCX_COMM` (`5`), `NSE_FNO` (`2`), `BSE_FNO` (`8`), `IDX_I` (`0`), and `NSE_EQ` (`1`), strict 20-future / 10-option MCX allowlists, Choice B summer/winter US DST clocks keeping NSE/BSE `[09:00, 15:45)` untouched, cross-midnight Brutex export/archive ordering, `$80/mo` 4-way budget lockstep & `00:35 IST` EC2 stop honoring Quote 31 `drain-hold`, and mandatory multi-agent parallel adversarial diff review before PR open).

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 47 Specification |
|---|---|---|
| 1 | Typed event | Reuses existing feed, budget-digest, daily-export, and shutdown events (`ZERO` new Telegram pages; MCX counts & `$80/mo` / `00:35 IST` schedule surfaced in existing daily summaries) |
| 2 | ErrorCode | Reuses existing `ErrorCode` variants (no new `ErrorCode` variant; every existing `error!` site retains `code = ErrorCode::X.code_str()`) |
| 3 | tracing+code | Every failure path (MCX refusal/truncation, Choice B clock edge, cross-midnight export deferral, budget clamp) emits structured `tracing` fields with `code = ErrorCode::X.code_str()` on `error!` |
| 4 | Prom counter | Local `/metrics` gauges/counters only for MCX Tier 4 futures/options selection, ATM shrink, and cross-midnight export/archive status (`ZERO` new CloudWatch EMF metric names or log metric filters) |
| 5 | Grafana panel | Existing `$0` Grafana Cloud PDC operator dashboard queries `MCX_COMM` rows transparently via existing `segment` column (zero new paid CloudWatch dashboard widgets) |
| 6 | Alert rule | **ZERO** new CloudWatch alarms or phone pages; existing native AWS Budget 100% action (`limit_amount = "80"`), `hard_stop_guard`, `budget_digest`, feed-stall, and persistence-loss alarms protect Choice B runtime |
| 7 | Call site | Wired end-to-end across `tickvault-common` (allowlists + Choice B clocks), `tickvault-core` (WS/session/gap gates), `tickvault-trading` (segment-aware candle close/seal), `tickvault-storage` (cross-midnight Brutex export & archival), `tickvault-app` (Tier 4 MCX universe, ATM `±25` pricing off front-month `FUTCOM`, shutdown/drain-hold), `tickvault-aws-lambdas` (`$80` lockstep + `00:35 IST` schedule), and `deploy/aws/terraform` (`budget.tf` + EventBridge stop cron) |
| 8 | Triage YAML | Existing `.claude/triage/error-rules.yaml` rules remain valid with zero orphan codes or unmapped signatures |
| 9 | Ratchet test | `crates/common/tests/wave47_mcx_assurance_guard.rs`, `crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs`, plus unit & property suites across lanes `W47-1`..`W47-5` |

#### Granular Wave 47 Checklist

- [x] W47-1 Rule-File-First Quote 71 (7 rule files), Active Plan Wave 46 MERGED `#2414` + Wave 47 9-Box Plan, `daily_universe_scope_guard.rs` Verification & Wave 47 Assurance Guard (`docs/claude-rules-full`, `.claude/rules`, `.claude/plans`, `tickvault-common`)
  - Files: .claude/rules/project/websocket-connection-scope-lock.md, docs/claude-rules-full/project/websocket-connection-scope-lock.md, .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/aws-budget.md, .claude/rules/project/operator-charter-forever.md, docs/claude-rules-full/project/operator-charter-forever.md, .claude/plans/active-plan-audit-2026-10-20.md, crates/common/tests/wave47_mcx_assurance_guard.rs
  - Tests: test_wave47_quote71_verbatim_in_rule_files_and_active_plan, test_wave47_mcx_major_underlyings_sorted_unique_and_subset, test_wave47_choice_b_session_clocks_and_nse_bse_untouched, test_wave47_frozen_section28_and_live_order_safety_invariants
- [x] W47-2 Common MCX Allowlists (20 Major Futures + 10 Major Options), Choice B Session Clocks (`09:00–23:30 IST` summer US DST / `09:00–23:55 IST` winter, `+ grace < 86_400`, `SCHEDULED_DAILY_STOP_SESSION_SECS_IST = 88_500`) & Segment-Aware Window Helpers Keeping NSE/BSE `[09:00, 15:45)` Untouched (`tickvault-common`, `tickvault-core`, `tickvault-trading`)
- [x] W47-3 Tier 4 MCX Contract Universe Selection (20 Major `FUTCOM` All Active Expiries + 10 Major `OPTFUT` Current Expiry ATM `±25` Priced Off Front-Month `FUTCOM`, Graceful Tier 4 Option ATM Shrink Before NSE `±25`/Futures), MainFeed Attach, CAS Exclusion, `option_chain`, `TickGapDetector` & Coverage/Clock Parity (`tickvault-app`, `tickvault-api`)
- [x] W47-4 Cross-Midnight Brutex Daily Export, Segment-Aware Candle Final Seal, Partition Archive & Evening Drain-Hold Alignment Across Choice B `23:30`/`23:55 IST` Close to `00:35 IST` (`tickvault-storage`, `tickvault-app`)
- [x] W47-5 AWS `$80/mo` Budget Lockstep (Standing + Dec 2026 + `budget.tf` `limit_amount = "80"`), Weekday EC2 Auto-Stop `00:35 IST` Tue–Sat (`cron(5 19 ? * MON-FRI *)`) Honoring Quote 31 `drain-hold`, Lambda Watchdog/Curfew/Digest Schedule Lockstep & Terraform Guards (`tickvault-aws-lambdas`, `deploy/aws/terraform`)

#### Design
Five strictly file-disjoint parallel implementation lanes (`W47-1`..`W47-5`) executing owner Quote 71 (2026-12-27) inside the existing `5 × 5,000 = 25,000` MainFeed socket envelope (`0` extra WebSocket connections). `tickvault-common` pins the strictly sorted 20-element `MCX_MAJOR_FUTURE_UNDERLYINGS` and 10-element `MCX_MAJOR_OPTION_UNDERLYINGS` (strict subset of the 20 futures), Choice B summer/winter close constants (`84_600` / `86_100`) with US DST date calculation (2nd Sunday of March .. 1st Sunday of November), pre-midnight arrival grace (`MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS < 86_400`), and `SCHEDULED_DAILY_STOP_SESSION_SECS_IST = 88_500` (`00:35 IST`) while keeping NSE/BSE `TICK_PERSIST_END_SECS_OF_DAY_IST == 56_700` (`15:45 IST`) completely untouched. Contract selection places `MCX_COMM` (wire code `5`) at Tier 4 behind Tiers 0–3, pricing the 10 major `OPTFUT` chains (current expiry, ATM `±25`) off front-month `FUTCOM` prices and gracefully shrinking Tier 4 MCX option ATM windows first under capacity pressure (backups trimming toward `0` on peak index-strike days) so NSE `±25` stock options and all futures are never degraded. Cross-midnight candle sealing, Brutex daily export, and WAL/partition archival handle the `23:30`/`23:55 IST` → `00:35 IST` boundary cleanly without breaking Quote 60 canonical S3 keys or Quote 27 zero-loss guarantees. AWS budget lockstep raises standing + December 2026 ceilings and `deploy/aws/terraform/budget.tf` `limit_amount` to `$80/mo` (`₹7,375/mo` hard stop incl. 18% GST @ `₹92.19/USD`), and shifts weekday EC2 auto-stop from `16:30 IST` (`cron(0 11 ? * MON-FRI *)`) to `00:35 IST` Tue–Sat (`cron(5 19 ? * MON-FRI *)`) while continuing to honor Quote 31 `drain-hold`.

#### Edge Cases
US DST spring-forward (2nd Sunday of March, `23:55 → 23:30 IST`) and fall-back (1st Sunday of November, `23:30 → 23:55 IST`) transitions; winter close `23:55:00 IST` + arrival grace staying strictly `< 86_400` so arrival-clocked rows never wrap into the next IST date; cross-midnight session-date attribution between `00:00:00` and `00:35:00 IST` Tue–Sat for Brutex daily export, candle final seal, drain-hold, and EventBridge `cron(5 19 ? * MON-FRI *)` stop; MCX front-month `FUTCOM` arriving after boot so `OPTFUT` ATM `±25` selection attaches cleanly once priced; capacity saturation on peak index-strike days shrinking Tier 4 MCX options and trimming backup copies toward `0` without touching Tiers 0–3 or MCX futures; composite `(security_id, exchange_segment)` isolation between `MCX_COMM` (`5`) and NSE/BSE segments; non-allowlisted MCX contracts, expired MCX contracts (`expiry_ymd < today_ymd`), BSE options, and currency derivatives refused fail-closed; `MCX_COMM` excluded from Socket-0 NSE CAS `RequestCode 23`; NSE/BSE `[09:00, 15:45)` and `09:15–15:30` continuous/CAS behavior unchanged.

#### Failure Modes
Any unauthorized MCX underlying, expired contract, or non-allowlisted segment fails closed with zero silent admission. If MCX front-month `FUTCOM` is temporarily unpriced, `OPTFUT` selection defers safely without panicking or dropping futures. If post-close export or WAL drain runs past `00:35 IST`, Quote 31 `drain-hold` keeps the box up until drained (hard-capped at `07:30 IST`), while the `$80/mo` native AWS Budget action and `hard_stop_guard` still override everything on budget breach. `dry_run = true`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `≤ 5` MainFeed sockets, and frozen §28 `crates/trading/src/{indicator,strategy}/` stay mechanically locked.

#### Test Plan
Wave 47 governance & constant invariants (`crates/common/tests/wave47_mcx_assurance_guard.rs`), budget lockstep & schedule tests (`crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs` and Lambda schedule unit tests), Choice B US DST + segment-aware session window property/unit tests, Tier 4 MCX selection/shrink/isolation tests, cross-midnight Brutex export & archival tests, full workspace `cargo test` + `cargo clippy --all-targets -- -D warnings`, all `.claude/hooks/*.sh` guards (`plan-verify.sh`, `per-item-guarantee-check.sh`, `banned-pattern-scanner.sh`, `secret-scanner.sh`), Criterion median + per-call p99 tail gates on hot-path benches, and mandatory multi-agent parallel adversarial diff review before PR open.

#### Rollback
Single PR revert (`git revert`) restores pre-Wave-47 NSE+BSE scope, `16:30 IST` EC2 stop, and prior budget lockstep (`$54/$66`) cleanly with zero destructive QuestDB or S3 data loss (existing `MCX_COMM` rows remain safely partitioned by day/hour with `segment = 'MCX_COMM'`).

#### Observability
Local `/metrics` surfaces Tier 4 MCX futures/options counts, ATM shrink count, and cross-midnight export/drain state; daily Telegram budget digest reports spend against `$80/mo` (`₹7,375/mo` @ `₹92.19/USD`); Grafana Cloud `$0` PDC panels render `MCX_COMM` alongside NSE/BSE via existing `segment` column. **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

---

#### Wave 48 (2026-12-28): Post-Wave-47 Choice B MCX Parity & Starvation Fixes, Hot-Path O(1)/p99 & Memory Hardening, Red Safety-Net/Nightly Fixes (#2415/#2413/#2395) & Surviving Mutant Closure

Status of this wave: MERGED (#2419, `main @ b285393b9ec3445c72260910c92c67a237ca888c`, 2026-12-28, 23/23 CI checks GREEN on first push; deployed live to EC2 via `deploy-aws` `52275958461` and `terraform-apply` `52272268944`; closed `#2415`, `#2413`, `#2395`). Executes a 6-lane deep adversarial codebase audit across all 8 workspace crates (`tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, `tickvault-aws-lambdas`, `tickvault-logs-mcp`) plus Grafana, Alloy/Loki, Lambda Terraform, and CI safety workflows. Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `≤ 5` MainFeed sockets (`25,000` ceiling), `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/budget-guards.tf`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (existing `5 × 5,000 = 25,000` MainFeed capacity envelope, Criterion median + per-call p99 tail gates on hot-path benches, DHAT zero-alloc & Loom concurrency checks, `common`/`storage`/`api`/`trading` coverage-floor headroom rebuilt, TSan/ASan/aarch64-musl determinism restored, Wave 45 + Wave 47 surviving mutants killed, and mandatory multi-agent parallel adversarial diff review before PR open).

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 48 Specification |
|---|---|---|
| 1 | Typed event | Reuses existing feed, TF-consistency, silence, conservation, and shutdown events (`ZERO` new Telegram pages; eliminates daily false `TF-VERIFY-01` and `RISK-GAP-03` pages on MCX) |
| 2 | ErrorCode | Reuses existing `ErrorCode` variants (no new `ErrorCode` variant; every existing `error!` site retains `code = ErrorCode::X.code_str()`) |
| 3 | tracing+code | Every fixed failure path (MCX pool headroom/starvation, cross-midnight repair gate, Muhurat close-seal, Black-76 edge clamp, Lambda SSM timeout) emits structured `tracing` context with `code = ErrorCode::X.code_str()` on `error!` |
| 4 | Prom counter | Local `/metrics` gauges only for `tv_dhan_contract_commodity_futures`, `tv_dhan_contract_commodity_options`, `tv_dhan_contract_mcx_underlyings_without_futcom` + cached `OnceLock` metric handles on `tv-feed-drain` (`ZERO` new CloudWatch EMF metric names or log metric filters) |
| 5 | Grafana panel | Shifts existing `$0` Grafana Cloud PDC "today" panels to `07:30 IST` boundary (`dateadd('m', -120, now())`) so `00:00–00:35` closeout never zeroes out + adds 1 read-only per-segment MCX freshness/candle panel |
| 6 | Alert rule | **ZERO** new CloudWatch alarms or phone pages; fixes existing `HOT-PATH-STALL-01`, `CLOCK-SKEW-01`, `DHAN-FEED-TIME-01`, `LttController`, Alloy/Loki `errors.jsonl` double-counting, and `FlushErrorStorm` `| json` stage |
| 7 | Call site | Wired end-to-end across all 8 workspace crates (`tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, `tickvault-aws-lambdas`, `tickvault-logs-mcp`) plus `deploy/grafana-cloud/`, `deploy/docker/{alloy,loki}/`, `deploy/aws/terraform/{start-watchdog,budget-killswitch}-lambda.tf`, `scripts/aws-autopilot.sh`, and `.github/workflows/{safety,deploy-aws}.yml` |
| 8 | Triage YAML | Existing `.claude/triage/error-rules.yaml` rules remain valid with zero orphan codes; `tickvault-logs-mcp` `triage.rs` upgrades rule lookup to O(1) `HashMap` + O(k) dedup |
| 9 | Ratchet test | `crates/common/tests/wave48_common_tests.rs`, `crates/core/tests/wave48_core_mutants_tests.rs`, `crates/trading/tests/wave48_trading_mutants_tests.rs`, `crates/storage/tests/wave48_storage_mcx_tests.rs`, `crates/app/tests/wave48_mcx_hotpath_and_greeks_tests.rs`, `crates/app/tests/wave48_mcx_cross_midnight_and_ops_tests.rs`, plus updated guard checks |

#### Granular Wave 48 Checklist

- [x] W48-1 `tickvault-common`: Kill 69 Wave 45 `sanitize.rs` + 1 `market_hours.rs` + 17 Wave 47 `market_hours.rs`/`session_window.rs` surviving mutants, rebuild `common` coverage headroom above `99.4%` floor, and widen `ingest_shed.rs` burn-rate window to Choice B MCX persist end
- [x] W48-2 `tickvault-core`: Widen `mid_session_watchdog.rs` to Choice B MCX evening token protection, enforce composite dedup in `subscription_builder.rs::build_cas_subscription_messages`, and kill all 60 Wave 45 surviving mutants across `token_manager.rs`, `token_cache.rs`, `notification/service.rs`, and `silent_swap.rs`
- [x] W48-3 `tickvault-trading` (zero edits to frozen §28 `indicator/` & `strategy/`): Fix MCX Muhurat/special-day session open & drill-break handling in `aggregator_cell.rs` & `multi_tf_aggregator.rs`, admit `MCX_COMM` in `oms/freeze.rs`, and kill all 17 Wave 45 + Wave 47 surviving mutants across `candles/` and `oms/`
- [x] W48-4 `tickvault-storage`: Fix TSan Issue `#2415` (`tick_spill_replay.rs` deadline race) and `aarch64-musl` Issue `#2395` (`tick_persistence_wave45_tests.rs` global watermark race), align Choice B MCX windows across `hot_path_telemetry.rs`, `ltt_correction.rs`, `shadow_seal_columns.rs`, `archive_quiesce.rs`, `disk_health_watcher.rs`, `disk_pressure.rs`, `partition_archive/snapshot_gate.rs`, `raw_frame_upload.rs` + `raw_upload_watch.rs`, and `host_capacity_minute.rs`, and rebuild `storage` coverage headroom
- [x] W48-5 `tickvault-app` (Part 1 — Hot Path, MCX Starvation & Black-76): Fix fresh-boot MCX `OPTFUT` socket starvation (`topup_slots.rs` headroom + MCX-first partition + honest `free_slots`), evening-restart `unpriced_nse_stock_opt_reserve` starvation & `fut_expiry >= opt_expiry` pairing & trimmed/deduped scrip rows + `partition_point` `fit_atm_window` (`dhan_contract_universe.rs`), eliminate `SCHED_FIFO` priority inversion (`subscribe_reconcile.rs` + `silence_sweep.rs`) and `15:31 IST` false `RISK-GAP-03` page, fix MCX Muhurat `close_seal.rs`/`mid_session_exit.rs`, cache `McxContractsDay` + 11 SipHash → 1 `ahash` probe + chunked O(1) `DayHistory` (`option_chain/` + `contract_facts.rs`), cache `OnceLock` metrics on `tv-feed-drain` (`prev_close_store.rs`, `frame_ring_spin.rs`), fix `roll_trading_day()` `aux_repeat.clear()`, widen `feed_time_page.rs`, and harden Black-76 overflow/cancellation/convergence in `option_chain/greeks.rs`
- [x] W48-6 `tickvault-app` (Part 2 — Cross-Midnight, Readiness, TF-Consistency, Conservation, Restore & Audit Consumer): Fix `floor == 86_400` `< -> <=` readiness off-by-one (`dhan_live_crossverify_boot.rs`, `tf_consistency_readiness.rs`), fix MCX `09:00`-grid `TF-VERIFY-01` false pages & evening pass (`tf_consistency_boot.rs`), fix winter cross-midnight repair-gate inversion & archive/drain-hold ordering (`brutex_export_boot.rs`, `contract_name_repair_boot.rs`, `daily_archive_boot.rs`, `drain_hold.rs`, `evening_drain.rs`), fix `raw_only_boot.rs` `16:02` seal gap, fix `deferred_depth_pass.rs` Muhurat-weekend wait & `disk_pressure_boot.rs`, shift `tick_conservation.rs` post-MCX, align evening MCX clocks across `clock_offset_page.rs`, `ws_audit_consumer.rs`, `ws_connection_rollup.rs`, `feed_scoreboard_boot.rs`, `subsystem_memory.rs`, `order_observability.rs`, `order_runtime.rs`, trim `expiry_scope_check.rs`, fix `aarch64-musl` `deploy_restore.rs` RAII `flock` `unlock()`, and fix ASan/TSan `cov_ws_audit_consumer.rs` timing flake
- [x] W48-7 `tickvault-api`, `tickvault-logs-mcp`, `tickvault-aws-lambdas`, Grafana/Alloy/Loki & Ops/Safety Hardening: Fix `/api/feeds/health` & `/api/debug/speed-health` post-`15:40` false-OK/Grey + MCX universe gauges + cross-midnight `archive_session_day` + MCX `option_chain_page` NSE-ban exclusion, eliminate 4× memory amplification & `O(k^2)` triage + bound regex compile in `tickvault-logs-mcp`, fix `start_watchdog.rs` Muhurat `drain_hold` + 5s SSM timeouts + `hard_stop_guard.rs` `65m` interrupted-stop window, update Grafana `07:30 IST` boundary + MCX segment panel, fix Alloy/Loki `errors.jsonl.2*` double-counting & `FlushErrorStorm` `| json`, add surgical `seize` TSan suppression in `safety.yml`, fix `aws-autopilot.sh` `00:25` stop-war/SSM quoting, widen `start-watchdog` & `budget-killswitch` Lambda timeout `30→60s` + `address_check` to `00:26 IST`, and fix `deploy-aws.yml` Monday-holiday -> Tuesday `00:10 IST` rollover

#### Design
Seven strictly file-disjoint parallel implementation lanes (`W48-1`..`W48-7`) resolving every critical post-Wave-47 Choice B defect, hot-path `O(1)`/p99 bottleneck, live red CI safety/nightly issue (`#2415`, `#2413`, `#2395`), and surviving Mutation Testing mutant across all 8 workspace crates without touching any sacred boundary (`Cargo.toml`, `Cargo.lock`, `brutex/`, `budget-guards.tf`, or frozen §28 `crates/trading/src/{indicator,strategy}/`).

#### Edge Cases
Fresh morning boot where Sockets 1..4 pack 20,000 NSE contracts before MCX `FUTCOM` prices arrive; evening restart after `15:45 IST` when NSE quotes are >900s stale; MCX `OPTFUT` expiry 2–7 business days ahead of `FUTCOM` expiry (pairing `fut_expiry >= opt_expiry`); winter cross-midnight `[00:00, 00:35) D+1` attribution across `brutex_export_boot`, `contract_name_repair_boot`, `daily_archive_boot`, `drain_hold`, `dhan_live_crossverify_boot` (`floor == 86_400`), `tf_consistency_readiness`, `tick_conservation`, `board.rs`, `speed_health.rs`, and Grafana; Muhurat/special-day evening sessions vs regular MCX `[09:00, 23:30/23:55)`; Black-76 overflow (`vol = 1e200`, extreme `F/K`), deep-ITM cancellation (`d2 > 8.3`), and tiny-premium IV false convergence; parallel `fork`+`exec` holding `flock` across `close(fd)` on `aarch64-musl`; slow sanitizer runs (`10–20×`) on HTTP/spill tests; Monday NSE holiday rolling into Tuesday `00:10 IST`; slow AWS SSM calls competing against Lambda timeouts.

#### Failure Modes
Every fix fails closed on malformed scrip rows, untrimmed/duplicate keys, non-finite Greeks inputs, slow AWS SSM endpoints (bounded 5s timeouts so EC2 stop and SNS alert always complete within 60s), and invalid regex patterns (`<= 1,024` bytes, 256 KiB NFA/DFA caps). `tv-feed-drain` (`SCHED_FIFO`) never blocks on background `SubscribeReconcile` locks (`try_lock` deferral) and never performs uncached global metric registry lookups on the per-frame path.

#### Test Plan
Targeted unit, property, and regression tests in every lane (`wave48_common_tests.rs`, `wave48_core_mutants_tests.rs`, `wave48_trading_mutants_tests.rs`, `wave48_storage_mcx_tests.rs`, `wave48_mcx_hotpath_and_greeks_tests.rs`, `wave48_mcx_cross_midnight_and_ops_tests.rs`, API/MCP/Lambda tests), full 8-crate `cargo test` + `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check`, DHAT zero-alloc & Loom concurrency verification, all `.claude/hooks/*.sh` & `scripts/validate-deploy-ssm-quoting.sh` guards, and mandatory 4-lane parallel adversarial red-team review before PR open.

#### Rollback
Single PR revert (`git revert`) restores `main @ 81a9687` cleanly with zero destructive database, S3, or Terraform state loss.

#### Observability
Restores accurate live MCX evening visibility on `/api/feeds/health`, `/api/debug/speed-health` (including local `/metrics` MCX universe gauges), Grafana Cloud `$0` PDC (per-segment MCX freshness/candles + `07:30 IST` boundary), `tick_conservation`, `ws_event_audit`, `ws_connection_daily`, `feed_scoreboard_daily`, `capacity_verdict_daily`, `HOT-PATH-STALL-01`, `CLOCK-SKEW-01`, `DHAN-FEED-TIME-01`, and `LttController`, while fixing Alloy/Loki `errors.jsonl` double-counting. **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

---

### Wave 49 (2026-12-28): Winter Midnight Candle/Option-Chain Protection, `SCHED_FIFO` `OnceLock` Metrics, MCX Evening Pass-2 & 20s Deploy Recovery, Fuzz `#2420`, macOS FIFO Portability, 100% Mutation Kill & 4-Crate Coverage Headroom

Status of this wave: MERGED on main @ 11750cd (branch `feat/wave49-winter-midnight-mcx-o1-fuzz-macos-mutants` branched from `main @ b285393b`). Executes a 4-lane deep adversarial codebase audit across all 8 workspace crates + Fuzz + Safety Net + Mutation Testing (`52264459119`). Explicitly preserves operator-locked `08:00–15:52 IST` auto-deploy / Terraform / Quote 65 boundaries (which require a separate dated owner Quote to widen) while eliminating the 5-minute MCX evening deploy WAL blackout (`300s → 20s`). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `≤ 5` MainFeed sockets (`25,000` ceiling), `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/budget-guards.tf`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (eliminating winter cross-midnight candle overwrite and option-chain `23:59` minute loss including `Dec 31 -> Jan 1`, removing ~40 uncached `SCHED_FIFO` metric registry locks on `tv-feed-drain`, wiring daily MCX Pass-2 TF-consistency & readiness verification, restoring portable macOS FIFO builds across all 17 test sites, fixing Fuzz `#2420` with an independent repeat-quote oracle, killing all 5 remaining surviving mutants for 16/16 Mutation Testing green, rebuilding `common`/`storage`/`api`/`trading` coverage-floor headroom, and running mandatory 4-lane parallel adversarial diff review before PR open).

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 49 Specification |
|---|---|---|
| 1 | Typed event | Reuses existing TF-consistency, coverage, silence, order-runtime, and operator-status events (`ZERO` new Telegram pages; restores daily MCX multi-TF verification and evening `OMS-GAP-02` detection) |
| 2 | ErrorCode | Reuses existing `ErrorCode` variants (0 production `error!` sites missing `code =` verified workspace-wide) |
| 3 | tracing+code | Every fixed failure path (winter midnight rollover deferral, Pass-2 MCX TF-consistency/readiness, evening `withheld_bars` & `quiet_time`, evening `order_runtime` mark-channel death) emits structured `tracing` fields with `code = ErrorCode::X.code_str()` on `error!` |
| 4 | Prom counter | Pre-resolves ~40 existing local `/metrics` handles into `OnceLock` caches on `SCHED_FIFO` `tv-feed-drain` (`ZERO` new CloudWatch EMF metric names or log metric filters) |
| 5 | Grafana panel | Existing `$0` Grafana Cloud PDC panels benefit automatically from non-zero evening `silent_secs`, complete winter `23:58`/`23:59` candles & option-chain rows, and Pass-2 MCX TF consistency |
| 6 | Alert rule | **ZERO** new CloudWatch alarms or phone pages; fixes existing `tf_consistency` Pass-2 MCX coverage and `order_runtime` evening `OMS-GAP-02` visibility |
| 7 | Call site | Wired end-to-end across all 8 workspace crates (`tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, `tickvault-aws-lambdas`, `tickvault-logs-mcp`) + `fuzz/fuzz_targets/candle_fold.rs` |
| 8 | Triage YAML | Existing `.claude/triage/error-rules.yaml` rules remain valid with zero orphan codes |
| 9 | Ratchet test | `crates/common/tests/wave49_common_tests.rs`, `crates/trading/tests/wave49_mcx_muhurat_and_fuzz_regression_tests.rs`, `crates/storage/tests/wave49_storage_coverage_and_macos_tests.rs`, `crates/app/tests/wave49_midnight_rollover_and_hotpath_tests.rs`, `crates/app/tests/wave49_mcx_pass2_and_evening_ops_tests.rs`, plus `fold_properties.rs` 29-byte `#2420` regression |

#### Granular Wave 49 Checklist

- [x] W49-1 `tickvault-common`: Kill surviving mutant `session_window.rs:679` (`/` vs `*` summer dates), add zero-alloc `FlowDay::total_of`, remove dead test-helper branches in `operator_movers_universe.rs` & `market_hours.rs`, and add real production edge-case tests across `market_halt.rs`, `owner_control.rs`, `operator_movers_universe.rs`, `special_days.rs`, `operator_stock_movers_wire.rs`, `expiry_days.rs`, `trading_calendar.rs`, and `ingest_shed.rs` (lifting `common` gate headroom well above `99.4%`)
- [x] W49-2 `tickvault-trading` & `fuzz/fuzz_targets/candle_fold.rs` (zero edits to frozen §28 `indicator/` & `strategy/`): Fix Fuzz Issue `#2420` with independent repeat-quote oracle in `candle_fold.rs` + 29-byte crash regression in `fold_properties.rs`; kill all 4 remaining `aggregator_cell.rs` mutants (`L2312`, `L2394` `+` rewrite, `L2446` `store_candle_session_open_cache`, `L2578` isolated `init_muhurat_session(true)` integration binary `wave49_mcx_muhurat_and_fuzz_regression_tests.rs`); rebuild `trading` coverage headroom across `oms/{engine/validation,exit_rules,idempotency,reconciliation}.rs`, `in_mem/spot_bar_store.rs`, and `risk/tick_gap_tracker.rs`
- [x] W49-3 `tickvault-storage` & `tickvault-logs-mcp`: Fix Safety Net `Frame log on macOS` (`161625999413`) across all 17 `rustix::fs::mknodat` test sites (`crates/storage/src/test_fifo.rs` + `wave45_storage_chaos_tests.rs` + `crates/tickvault-logs-mcp/src/{lib,tools,triage,doctor}.rs` using portable `libc::mkfifo` / `PosixModeT` on Apple and zero-`unsafe` `mknodat` on Linux); rebuild `storage` crate + per-file coverage headroom across `tick_persistence.rs`, `depth_persistence.rs`, `wal_suspension_watcher.rs`, and `ws_frame_spill` (without growing `ws_frame_spill.rs` past `13,653` lines)
- [x] W49-4 `tickvault-core` & `tickvault-app` (Part 1 — Winter Midnight Safety, `SCHED_FIFO` `OnceLock` Metrics & 20s Evening Deploy Recovery): Gate `dhan_feed_stack.rs:8102` `roll_trading_day()` on Choice B session day (`07:30 IST` / post-`00:05` grace) to prevent winter `23:58` candle overwrite across midnight & `Dec 31 -> Jan 1`; defer `option_chain/mod.rs:422` rollover until winter `23:59` minute pictures after `00:00:02` + `greeks.rs:110` `.saturating_add`; pre-resolve ~40 uncached `tv-feed-drain` metric handles in `OnceLock` (`pool_supervisor.rs`, `spot_price_store.rs`, `live_fill_tap.rs`, `silence_sweep.rs`, new `dhan_feed_stack/drain_metrics.rs` keeping `dhan_feed_stack.rs <= 32,965` lines + deduping `L4718`); widen WAL catch-up budget/gate/pace (`dhan_feed_stack.rs:5624`, `catchup_stop.rs:204`, `replay_pace.rs:82`) from `15:45` to Choice B MCX persist end (`300s -> 20s` blackout on `15:53` deploys); widen `withheld_bars.rs` past `15:51` to Choice B MCX close
- [x] W49-5 `tickvault-app` (Part 2 — MCX Pass-2 Verification & Evening Observability): Schedule post-MCX Pass 2 in `tf_consistency_boot.rs` + MCX sealed target/deadline in `tf_consistency_readiness.rs` + `tf_secs == 0` infinite-loop/div-by-zero guards (`L520`, `L570`); widen `contract_coverage.rs` `inside_session_day` past `15:45` to Choice B MCX persist end; add MCX-aware Pass-2 readiness (`dhan_live_crossverify_boot.rs`, `coverage_report_boot.rs` `QUOTES_REACH_CLOSE_HOUR`, `expiry_scope_check.rs`); widen `ws_audit_consumer/quiet_time.rs` `session_of()` past `15:45` so evening `silent_secs` is accurate; widen `order_runtime.rs:2444` mark-channel-closed `OMS-GAP-02` guard past `15:45`; pass atomic `(date_ist, secs_ist)` snapshot in `drain_hold.rs:164`
- [x] W49-6 `tickvault-api` & `tickvault-aws-lambdas`: Eliminate `/flow` `std::sync::Mutex` stall on ~22k index rebuild (`flow_page.rs` build outside lock + `Arc` swap), upgrade `chosen()` to O(n) partial select + O(1) group lookup, use zero-alloc `FlowDay::total_of` in `table()`; fix unchecked `i64` sub in `option_chain_page.rs:308,324`; make `operator_control.rs::market_open_now()` Choice B MCX aware (preserving Quote 65 `DATA_DESTRUCTIVE_LOCK_CLOSE_SECS = 57_120`); rebuild `api` coverage headroom across `stock_movers.rs`, `trading_control.rs`, `response_cache.rs`, `quote.rs`, `feed_state.rs`, and `flow_page.rs`

#### Design
Six strictly file-disjoint parallel implementation lanes (`W49-1`..`W49-6`) fixing the P0 winter cross-midnight candle overwrite bug, P1 option-chain `23:59` minute loss, ~40 uncached `SCHED_FIFO` `tv-feed-drain` metric lookups, 5-minute MCX evening WAL deploy blackout (`300s -> 20s`), missing daily MCX multi-TF consistency Pass 2, evening observability blindspots (`contract_coverage`, `quiet_time`, `withheld_bars`, `order_runtime`, `operator_control`), Fuzz `#2420`, Safety Net macOS `mknodat` portability across all 17 sites, `/flow` lock contention, all 5 remaining surviving mutants, and 4-crate coverage headroom without violating any sacred boundary or operator lock.

#### Edge Cases
Winter cross-midnight late MCX trades (`ts = 23:58:55 D`, `rx = 00:01:30 D+1`, including `2026-12-31 -> 2027-01-01`) arriving during `mcx_midnight_grace` before `roll_trading_day()` clears slots; option-chain `23:59` minute scheduled at `00:00:02 D+1` vs 100ms poll at `00:00:00.100 D+1`; `15:53 IST` weekday auto-deploy restarting during live MCX evening with 20s unpaced WAL catch-up vs 300s off-hours budget; `tf_secs == 0` boundary on `bucket_grid_for_bounds`/`is_on_grid_for_bounds`; `i64::MIN`/`i64::MAX` timestamp arithmetic in `option_chain_page.rs` & `greeks.rs`; exact repeat quotes (`(ts, ltp, vol)` identical) in `candle_fold` fuzzer; macOS `libc::mkfifo` (`mode_t = u16`) vs Linux `rustix::fs::mknodat` (`mode_t = u32`) preserving `ErrorKind::InvalidInput` & `O_NONBLOCK` FIFO semantics; isolated `init_muhurat_session(true)` `OnceLock` process for weekday vs weekend fallback; concurrent `/flow/{contract}` reads during minute-boundary snapshot rollover.

#### Failure Modes
Every boundary guard fails closed without panicking or looping infinitely (`tf_secs == 0`, extreme `i64` timestamps, oversized/directory control files, non-2xx/malformed QuestDB HTTP WAL probes). `tv-feed-drain` (`SCHED_FIFO`) performs zero uncached global metric registry lock acquisitions on the per-frame or 30s drain paths. Operator-locked `08:00–15:52 IST` auto-deploy / Terraform / Quote 65 guards remain untouched unless explicitly widened by a future dated owner Quote.

#### Test Plan
Targeted unit, property, loopback-HTTP, and regression tests in every lane (`wave49_common_tests.rs`, `wave49_mcx_muhurat_and_fuzz_regression_tests.rs`, `fold_properties.rs` 29-byte `#2420` test, `wave49_storage_coverage_and_macos_tests.rs`, `wave49_midnight_rollover_and_hotpath_tests.rs`, `wave49_mcx_pass2_and_evening_ops_tests.rs`, API/Lambda tests), full 8-crate `cargo clippy --workspace --all-targets --no-deps -- -D warnings`, `cargo fmt --all --check`, all repo hooks & guards (`pub-fn-test-guard`, `pub-fn-wiring-guard`, `financial-test-guard`, `banned-pattern-scanner`, `dedup-latency-scanner`, `test-count-guard`, `source_size_ratchet_guard`, `browser_surface_and_toolchain_guard`), and mandatory 4-lane parallel adversarial red-team review before PR open.

#### Rollback
Single PR revert (`git revert`) restores `main @ b285393b` cleanly with zero destructive database, S3, or Terraform state changes.

#### Observability
Restores daily Pass-2 MCX multi-TF consistency verification (`tf-consistency-mcx-YYYY-MM-DD.marker`), accurate evening `silent_secs` in `feed_gap_audit`, evening `withheld_bars` logging, evening `OMS-GAP-02` mark-channel alerts, post-restart `contract-coverage-<date>.json` tracking, winter `23:59` `option_greeks_1m`/`option_pcr_1m` persistence, and live MCX evening status in Operator Control. **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

---

### 2026-12-29 Urgent Mend — `feed_time_page` `no_candles` `.hold` Gate & Live MCX Contract-Socket Check (Operator Points 8–12)

- [x] **9a (`feed_time_page.rs`)**: `Cause::NoCandles` writes a `.hold` marker **strictly inside `[09:15, 15:45)` IST** (`no_candles_may_hold_at(sod)`). Outside those hours (`09:00–09:15`, `15:45–23:55` MCX evening, or MCX holiday early closes such as 1 Jan 2027 17:00 IST), it emits its `DHAN-FEED-TIME-01` message (`day_held = false`) and daily latch only — never writing `data/state/held-days/<date>.hold` so a finished NSE day is never held out of archive/export.
- [x] **9b (`held_set_audit.rs`, `pool_supervisor.rs`, `feed_time_page.rs`)**: Replace `!MCX_FUTCOM_SPOT_IDS.load().is_empty()` in `FeedTimePage::scan` with wait-free O(1) `any_live_mcx_contract_socket()` backed by `LIVE_MCX_CONTRACT_SOCKETS_MASK` (`AtomicU64` bitmask of open `MainFeed` contract sockets `pool_index > 0` holding a confirmed `ExchangeSegment::McxComm` `SubscribeGuard`, cleared on disconnect/park/dial and via RAII `LiveMcxSocketGuard`). Eliminates both the `28 Dec 16:01:14` false hold (list refreshed while zero commodities were on sockets) and the `29 Dec 09:09:30` / `30–31 Dec` pre-dial near-miss (`09:00..09:10:08`). Also blocks weekend (`Sat | Sun`) MCX evening gate in `feed_time_gates`.
- **Day Note (Point 11)**: On Monday `2026-12-28`, commodity candles exist only for `23:36–23:55` IST (morning list had no commodities until the late restart); the NSE session was complete and `2026-12-28` is NOT held for missing earlier commodity bars.
- [x] **Point 12 (Separate PR before Friday `2027-01-08` STYLAMIND split — `master_csv.rs`, `coverage_names.rs`, `dhan_universe.rs`)**: When a constituent carries a valid ISO-6166 ISIN absent from Dhan's master (neither in `EQ`, nor in another NSE equity series like `BE`/`BZ`/`SM`/`ST`, nor ambiguous), `join_constituents` now falls back in O(1) to matching the unambiguous NSE `EQ` row by `nse_equity_ticker()` (`UNDERLYING_SYMBOL` fallback `SYMBOL_NAME`), carries the live master ISIN, stamps per-row `via_isin: false` into QuestDB `index_constituency`, records `symbol_fallbacks` in `dhan-nse-mapping-<date>.json` (omitted when empty), and emits structured `warn!(source = "isin_missing_eq_symbol_fallback", ...)` + `tv_dhan_universe_symbol_fallback_resolved_total`. Restores both cash-only (`KMEW`, `STYLAMIND`) and F&O (`BOSCHLTD` spot + options) shares on stock-split ex-dates automatically.
- **Deploy Rule**: **NEVER deploy during market hours** (`08:40–15:52 IST` Mon–Fri); merge lets `deploy-aws.yml` build & cache the binary and defer GREEN to `deploy-aws-after-close` (`15:52/15:53 IST`).
- **Rollback**: Single `git revert` cleanly restores `11750cd`. No schema, AWS, or alarm changes.

---

### 2026-12-29 Merged Status Ledger (PRs #2425–#2428)

- **Urgent Mend (Points 8–11):** MERGED #2425 (`cca2ddb2`, 2026-12-29) — `feed_time_page` `no_candles` `.hold` gate restricted to `[09:15, 15:45)` IST + wait-free `LIVE_MCX_CONTRACT_SOCKETS_MASK` check.
- **Point 12A (Stock-Split ISIN Fallback):** MERGED #2426 (`0070b849`, 2026-12-29) — O(1) NSE `EQ` symbol fallback on stock-split `IsinNotInMaster`.
- **Wave 50 (Hardening):** MERGED #2427 (`829bc117`, 2026-12-29) — O(1) hot-path locks, QuestDB HTTP-200 DDL reject surfacing, winter export & mutant shield.
- **Wave 51 (Calendar & Rollover):** MERGED #2428 (`b065a254`, 2026-12-29) — Choice B MCX midnight, Budget Saturday, and `07:30 IST` rollover sweep.

---

### Wave 52 (2026-12-29): SENSEX BSE_FNO Nearest-Weekly ATM ±25 Options (Quote 72)

Status of this wave: IN_PROGRESS on branch `feat/wave52-sensex-bse-fno-weekly-options` branched from `main @ b065a254`; authorized verbatim by the owner 2026-12-29 (`Quote 72`: *"Please record the SENSEX calls and puts as well, from the next trading day on. Only the nearest weekly expiry, the strike next to the price and 25 strikes on each side, call and put (about 102 contracts, segment BSE_FNO), with the same candles, prices and seconds in the bucket as the NIFTY options have. This widens my own words of 15 and 20 August 2026 (options only of NIFTY and BANKNIFTY in full, NSE alone) for SENSEX alone. BANKEX, SENSEX50 and the shares of BSE stay out. The 25,000 places are full, so let the strikes of the commodity options shrink for it (now 14 on each side, about 3 fewer). Places in the code: derivative_segment and FULL_CHAIN_INDEX_UNDERLYINGS in crates/app/src/dhan_contract_universe.rs, and the refusals of BSE options in expiry_scope_check.rs and option_chain/layout.rs. Never deploy it during market hours, nor while the export runs (from 00:01)."*). Supersedes ONLY the BSE `SENSEX` `OPTIDX` exclusion from 2026-08-15 / 2026-08-20 and Quotes 70/71 inside the unchanged `5 × 5,000 = 25,000` MainFeed socket envelope (`MAX_DAILY_UNIVERSE_SIZE = 25_000`, `0` extra sockets, `$0` AWS delta). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `BSE_FNO` permanently refused on `depth-20`/`depth-200`, `config/`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (unchanged `5 × 5,000 = 25,000` MainFeed capacity envelope, `AGGREGATOR_MAX_SLOTS × TF_COUNT` derived `SEAL_BUFFER_CAPACITY` in `crates/trading/src/candles/seal_ring.rs`, composite-key `(security_id, exchange_segment)` uniqueness across `BSE_FNO` (`8`), `NSE_FNO` (`2`), `MCX_COMM` (`5`), `IDX_I` (`0`), and `NSE_EQ` (`1`), strict `BSE_OPTION_INDEX_UNDERLYINGS = ["SENSEX"]` nearest-weekly ATM `± 25` admission with `derivative_segment` strictly NSE-only and `FULL_CHAIN_INDEX_UNDERLYINGS` locked at 2, cold-boot `unpriced_sensex_opt_reserve` + dynamic Tier-4 MCX `OPTFUT` shrink via `fit_atm_window`, `dhan_depth_universe.rs` refusing `BSE_FNO`, and mandatory multi-agent adversarial review before PR open).

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 52 Specification |
|---|---|---|
| 1 | Typed event | Reuses existing feed, expiry-scope, and daily-export events (`ZERO` new Telegram pages) |
| 2 | ErrorCode | Reuses existing `ErrorCode` variants (no new `ErrorCode` variant; every `error!` retains `code = ErrorCode::X.code_str()`) |
| 3 | tracing+code | Every refusal/truncation path (unauthorized BSE underlyings `BANKEX`/`SENSEX50`, BSE `OPTSTK`, far-weekly/monthly SENSEX expiries, Tier-4 MCX ATM shrink) emits structured `tracing` fields with `code = ErrorCode::X.code_str()` on `error!` |
| 4 | Prom counter | Reuses existing local `/metrics` universe, expiry-scope, and option-chain gauges/counters (`ZERO` new CloudWatch EMF metric names or log metric filters) |
| 5 | Grafana panel | Existing `$0` Grafana Cloud PDC operator panels query `BSE_FNO` SENSEX option ticks, candles, PCR, and Greeks transparently via existing `segment` column |
| 6 | Alert rule | **ZERO** new CloudWatch alarms or phone pages; existing persistence-loss, feed-stall, expiry-scope, and budget alarms protect SENSEX options |
| 7 | Call site | Wired end-to-end across `tickvault-app` (`dhan_contract_universe.rs`, `dhan_feed_stack.rs`, `expiry_scope_check.rs`, `option_chain/layout.rs`, `option_chain/*`), `tickvault-api`, `tickvault-storage`, `tickvault-core`, `tickvault-trading`, and `tickvault-common` |
| 8 | Triage YAML | Existing `.claude/triage/error-rules.yaml` rules remain valid with zero orphan codes |
| 9 | Ratchet test | `crates/common/tests/wave52_sensex_options_guard.rs` plus unit/property/integration tests across lanes `W52-1`..`W52-5` |

#### Granular Wave 52 Checklist

- [x] W52-1 Contract Universe & MainFeed Wiring (`tickvault-app`): add `BSE_OPTION_INDEX_UNDERLYINGS = ["SENSEX"]`, `SENSEX_OPTION_ATM_STRIKES_EACH_SIDE = 25`, and `authorized_equity_index_option_segment` in `crates/app/src/dhan_contract_universe.rs` (keeping `derivative_segment` strictly NSE-only and `FULL_CHAIN_INDEX_UNDERLYINGS` locked at `["NIFTY", "BANKNIFTY"]`), select nearest-weekly ATM `±25` SENSEX CE/PE options (up to 102 contracts on `BSE_FNO` code `8`), hold cold-boot `unpriced_sensex_opt_reserve` ahead of Tier-4 MCX `OPTFUT`, dynamically shrink Tier-4 MCX `OPTFUT` ATM window via `fit_atm_window` (~14 → ~11 strikes/side) inside unchanged `MAX_DAILY_UNIVERSE_SIZE = 25_000`, and wire MainFeed attach/top-up in `crates/app/src/dhan_feed_stack.rs`
- [x] W52-2 Expiry-Scope & Option-Chain Admission (`tickvault-app`): admit `BSE_FNO` `SENSEX` nearest-weekly `OPTIDX` in `crates/app/src/expiry_scope_check.rs` and `crates/app/src/option_chain/layout.rs` (plus live option chain / PCR / Greeks pipeline) while keeping `BANKEX`, `SENSEX50`, `BSE_EQ`, BSE `OPTSTK`, and far-weekly/monthly SENSEX expiries strictly refused
- [x] W52-3 Bucket, Candle, Export & API Parity (`tickvault-app`, `tickvault-api`, `tickvault-storage`, `tickvault-core`, `tickvault-trading`): verify full bucket parity with NIFTY options across `ticks`, `tick_quotes`, `feed_aux_packets`, all 8 candle timeframes including 1-second (`candles_{1s,1m,3m,5m,10m,15m,30m,60m}`), `option_pcr_1m`/`option_greeks_1m`, Brutex daily export, and API/dashboard views while `crates/app/src/dhan_depth_universe.rs` continues refusing `BSE_FNO` on `depth-20`/`depth-200`
- [x] W52-4 Governance Rules (5 files, Quote 72 verbatim), Active Plan Merged Ledger (`#2425`..`#2428`) + Wave 52 9-Box Plan & Wave 52 Scope/Governance Guard (`docs/claude-rules-full`, `.claude/rules`, `.claude/plans`, `tickvault-common`)
  - Files: docs/claude-rules-full/project/websocket-connection-scope-lock.md, .claude/rules/project/websocket-connection-scope-lock.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/operator-charter-forever.md, .claude/plans/active-plan-audit-2026-10-20.md, crates/common/tests/wave52_sensex_options_guard.rs
  - Tests: test_wave52_all_five_rule_files_and_active_plan_carry_quote72_authorization, test_wave52_dhan_contract_universe_sensex_options_wiring_and_refusals, test_wave52_depth_universe_still_refuses_bse_fno_and_sacred_locks_hold
- [x] W52-5 Extreme-Permutation Tests, Adversarial Review & Deploy-Window Discipline (`tickvault-common`, `tickvault-app`, `tickvault-api`): verify all Wave 46/47/52 guards, expiry-day rollover, cold-boot unpriced SENSEX spot reservation, Tier-4 MCX shrink determinism, and strict deploy ban during market hours (`08:40–15:52 IST`) and daily export (`00:01` onward)

#### Design
Five file-disjoint lanes (`W52-1`..`W52-5`) executing owner Quote 72 (2026-12-29) inside the existing `5 × 5,000 = 25,000` MainFeed socket envelope (`MAX_DAILY_UNIVERSE_SIZE = 25_000`, `0` extra sockets, `$0` AWS delta). `dhan_contract_universe.rs` adds `BSE_OPTION_INDEX_UNDERLYINGS = ["SENSEX"]`, `SENSEX_OPTION_ATM_STRIKES_EACH_SIDE = 25`, and `authorized_equity_index_option_segment` while keeping `derivative_segment` strictly NSE-only and `FULL_CHAIN_INDEX_UNDERLYINGS` locked at `["NIFTY", "BANKNIFTY"]` so BSE stock options (`OPTSTK`), `BANKEX`, `SENSEX50`, `BSE_EQ`, and unbounded SENSEX full chains stay unrepresentable. SENSEX `OPTIDX` (`BSE_FNO` code `8`) selects nearest weekly expiry ONLY and ATM `± 25` strikes (up to 102 contracts: 51 strikes × CE + PE), holding a cold-boot `unpriced_sensex_opt_reserve` ahead of Tier-4 MCX `OPTFUT` so Tier-4 MCX dynamically shrinks via `fit_atm_window` (~14 → ~11 strikes/side) to fund SENSEX options without touching NSE `± 25` stock options or any futures. `expiry_scope_check.rs` and `option_chain/layout.rs` admit BSE SENSEX nearest-weekly `OPTIDX` for full NIFTY-equivalent bucket, candle, second-bar, PCR, Greeks, and daily export parity while `dhan_depth_universe.rs` continues refusing `BSE_FNO` on `depth-20`/`depth-200`.

#### Edge Cases
Cold boot before SENSEX spot (`51`, `IDX_I`) ticks (`unpriced_sensex_opt_reserve` prevents Tier-4 MCX from consuming the 102 SENSEX option slots); SENSEX weekly expiry day keeping nearest weekly expiry (matching NIFTY/BANKNIFTY index options, not stock T-0 roll) while refusing far-weekly and monthly SENSEX expiries; composite `(security_id, exchange_segment)` isolation between `BSE_FNO` (`8`) and `NSE_FNO` (`2`); Tier-4 MCX `OPTFUT` ATM half-window trimming smoothly via `fit_atm_window` (~14 → ~11 strikes/side) under the 25,000 ceiling without shrinking NSE `± 25` or dropping any futures; `BANKEX`, `SENSEX50`, `BSE_EQ`, and BSE `OPTSTK` rejected fail-closed across contract selection, `expiry_scope_check`, and `option_chain/layout`; `dhan_depth_universe` and `subscription_builder::validate_depth_segment` refusing `BSE_FNO` on depth sockets.

#### Failure Modes
Any unauthorized BSE underlying (`BANKEX`, `SENSEX50`), BSE equity (`BSE_EQ`), BSE stock option (`OPTSTK`), or non-nearest SENSEX expiry fails closed with explicit refusal counters and zero silent admission. If SENSEX spot (`51`) is temporarily unpriced at boot, `unpriced_sensex_opt_reserve` preserves its slot budget without panicking or dropping futures, and SENSEX options attach cleanly once priced. `dry_run = true`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `≤ 5` MainFeed sockets (`25,000` cap), frozen §28 `crates/trading/src/{indicator,strategy}/`, and the deploy freeze (`08:40–15:52 IST` market hours and `00:01` onward daily export) remain mechanically enforced.

#### Test Plan
Governance & cross-crate assurance guards (`wave52_sensex_options_guard.rs`, `wave46_futures_sensex_guard.rs`, `wave47_mcx_assurance_guard.rs`, `daily_universe_scope_guard.rs`), `.claude/hooks/plan-gate.sh`, `.claude/hooks/plan-verify.sh`, `.claude/hooks/per-item-guarantee-check.sh`, `dhan_contract_universe` / `expiry_scope_check` / `option_chain` unit & property tests covering SENSEX ATM `±25`, cold-boot reserve, Tier-4 MCX shrink, and strict `BANKEX`/`SENSEX50`/`OPTSTK`/`BSE_EQ` refusals, plus workspace `cargo clippy --all-targets -- -D warnings` and multi-agent adversarial review before PR open.

#### Rollback
Single PR revert (`git revert`) restores pre-Wave-52 SENSEX-futures-only / NSE-options-only scope cleanly with zero destructive QuestDB, S3, or AWS Terraform state changes (any recorded `BSE_FNO` SENSEX option rows stay safely partitioned by day/hour with `segment = 'BSE_FNO'`).

#### Observability
`BSE_FNO` SENSEX options flow through existing local `/metrics` universe, expiry-scope, and option-chain gauges, `candles_{1s..60m}`, `ticks`, `tick_quotes`, `feed_aux_packets`, `option_pcr_1m`, `option_greeks_1m`, Brutex daily export, and `$0` Grafana Cloud PDC panels via the existing `segment` column. **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names (`$0` AWS delta).

---

### 2026-12-30 Merged Status Ledger (PR #2429)

- **Wave 52 (SENSEX `BSE_FNO` Nearest-Weekly ATM ±25 Options, Quote 72):** MERGED #2429 (`48104c8`, 2026-12-29) — `BSE_OPTION_INDEX_UNDERLYINGS = ["SENSEX"]`, `SENSEX_OPTION_ATM_STRIKES_EACH_SIDE = 25`, `authorized_equity_index_option_segment`, cold-boot `unpriced_sensex_opt_reserve`, Tier-4 MCX `fit_atm_window` shrink, and full NIFTY-equivalent bucket/chain/export parity.

---

### Wave 53 (2026-12-30): Quote 73 Non-Destructive Tier Pause Flags & All-Expiries NIFTY/BANKNIFTY

Status of this wave: IN_PROGRESS on branch `feat/wave53-quote73-nifty-banknifty-pause-flags` branched from `main @ 48104c8`; authorized verbatim by the owner 2026-12-30 (**Quote 73A:** *"dude see as of now can ypou subscribe one and only enitrely nifty and banknift alone only now dude all other subscriptiosn and evryhtign put it on hild ro paused dude okay dotn dleete or remove the code dude okay?"* / **Quote 73B:** *"but still keep all other indices spots as it is dude okay?"* / **Quote 73C:** *"even includign indiz vix gift nifty as well also dude okay?"* / **Quote 73D:** *"but we need all teh ocntarcts and all the expirires also ddude okay?"* / **Quote 73E:** *"yes approve both PR 1 and PR 2"*). PR 1 adds non-destructive O(1) `[dhan_universe]` pause booleans (`subscribe_nse_equities`, `subscribe_other_index_futures`, `subscribe_stock_futures`, `subscribe_stock_options`, `subscribe_sensex_options`, `subscribe_mcx`, `index_options_all_expiries`) keeping all-on Wave 52 defaults in `config/base.toml` while `config/production.toml` pauses non-core tiers (`subscribe_* = false`, `cas_feed_enabled = false`) and enables `index_options_all_expiries = true` (**zero code deleted**). Active production universe: ALL ~121 `IDX_I` index spots (all 120 NSE `IDX_I` spots incl. `NIFTY`, `BANKNIFTY`, `INDIA VIX` 21, `GIFT NIFTY` 5024 + BSE `SENSEX` spot 51) + `NIFTY`/`BANKNIFTY` futures (6) + ALL active expiries & EVERY strike of `NIFTY` (18 exp) & `BANKNIFTY` (6 exp) (`~5,461` normal / `~6,969` peak contracts across 3 MainFeed sockets inside the unchanged 5-socket / 25,000 cap). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, `sandbox_only_until = "2099-12-31"`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `.claude/rules/project/aws-budget.md`, `deploy/aws/terraform/`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched in PR 1 (infra/budget changes belong strictly to PR 2 / Wave 54); **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (unchanged `5 × 5,000 = 25,000` MainFeed capacity envelope, `AGGREGATOR_MAX_SLOTS × TF_COUNT` derived `SEAL_BUFFER_CAPACITY` in `crates/trading/src/candles/seal_ring.rs`, composite-key `(security_id, exchange_segment)` uniqueness across `IDX_I` (`0`), `NSE_EQ` (`1`), `NSE_FNO` (`2`), `MCX_COMM` (`5`), and `BSE_FNO` (`8`), non-destructive `UniverseSelectionPolicy` default parity with Wave 52, `GIFTNIFTY_INDEX_SECURITY_ID == 5024` & `INDIA VIX` (21) & `SENSEX` (51) spot preservation, zero stock/SENSEX/MCX code deleted, and mandatory multi-agent adversarial review before PR open). Honest non-claim: paused tiers (`subscribe_* = false`) intentionally emit zero live rows while paused in `config/production.toml`, and AWS cost/instance right-sizing is not claimed in PR 1 (deferred to PR 2 / Wave 54).

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 53 Specification |
|---|---|---|
| 1 | Typed event | Reuses existing feed, expiry-scope, and daily-export events (`ZERO` new Telegram pages) |
| 2 | ErrorCode | Reuses existing `ErrorCode` variants (no new `ErrorCode` variant; every `error!` retains `code = ErrorCode::X.code_str()`) |
| 3 | tracing+code | Every policy-selection, pause-skip, and all-expiries admission path logs structured `tracing` fields with `code = ErrorCode::X.code_str()` on `error!` |
| 4 | Prom counter | Reuses existing local `/metrics` universe, expiry-scope, and option-chain gauges/counters (`ZERO` new CloudWatch EMF metric names or log metric filters) |
| 5 | Grafana panel | Existing `$0` Grafana Cloud PDC operator panels display ALL ~121 `IDX_I` spots plus full all-expiries `NIFTY` & `BANKNIFTY` options/futures transparently |
| 6 | Alert rule | **ZERO** new CloudWatch alarms or phone pages; paused tiers stay silent without false dead-class or evening-MCX pages |
| 7 | Call site | Wired end-to-end across `tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, `config/base.toml`, and `config/production.toml` |
| 8 | Triage YAML | Existing `.claude/triage/error-rules.yaml` rules remain valid with zero orphan codes |
| 9 | Ratchet test | `crates/common/tests/wave53_quote73_pause_flags_guard.rs` plus unit/property/integration tests across lanes `W53-1`..`W53-6` |

#### Granular Wave 53 Checklist

- [x] W53-1 Common Config Pause Flags & Constants (`tickvault-common`, `config/base.toml`, `config/production.toml`): add `GIFTNIFTY_INDEX_SECURITY_ID = 5024`, `UniverseSelectionPolicy` (`Default` + `is_default()`), and the 7 `[dhan_universe]` booleans (`subscribe_nse_equities`, `subscribe_other_index_futures`, `subscribe_stock_futures`, `subscribe_stock_options`, `subscribe_sensex_options`, `subscribe_mcx`, `index_options_all_expiries`) keeping Wave 52 defaults in `base.toml` and pausing non-core tiers (`subscribe_* = false`, `cas_feed_enabled = false`, `index_options_all_expiries = true`) in `production.toml`, plus MCX-pause-aware window/halt/shed helpers
- [x] W53-2 Spot & Contract Universe Policy Wiring (`tickvault-app`, `tickvault-core`): preserve ALL ~121 `IDX_I` index spots (all 120 NSE `IDX_I` spots incl. `NIFTY`, `BANKNIFTY`, `INDIA VIX` 21, `GIFT NIFTY` 5024 + BSE `SENSEX` spot 51), gate paused tiers non-destructively via `UniverseSelectionPolicy` (zero code deleted), and admit ALL active expiries & EVERY strike of `NIFTY` (18 exp) & `BANKNIFTY` (6 exp) when `index_options_all_expiries = true` (~5,461 normal / ~6,969 peak contracts across 3 MainFeed sockets within the 5-socket / 25,000 cap)
- [x] W53-3 Expiry-Scope, Option-Chain, CAS & Downstream Paused-Tier Parity (`tickvault-app`, `tickvault-trading`, `tickvault-storage`, `tickvault-api`): align `expiry_scope_check`, `option_chain`, `feed_time_page`, `contract_coverage`, `tf_consistency`, `brutex_export`, and API views with paused tiers and all-expiries `NIFTY`/`BANKNIFTY` without false alarms, dead-class pages, or code deletion
- [x] W53-4 Reconnect, Backup-Copy & MCX-Paused Schedule Safety (`tickvault-core`, `tickvault-storage`, `tickvault-app`): ensure `subscribe_mcx = false` cleanly avoids evening MCX false silence/export/cross-midnight failures while keeping all Wave 47–52 MCX/SENSEX/stock paths intact for instant config-flip rollback
- [x] W53-5 Governance Rules (6 rule files, Quote 73A–E verbatim), Active Plan (`MERGED #2429` + Wave 53 9-Box & `W53-1`..`W53-6`) & Wave 53 Pause-Flags Guard (`docs/claude-rules-full`, `.claude/rules`, `.claude/plans`, `tickvault-common`)
  - Files: docs/claude-rules-full/project/websocket-connection-scope-lock.md, .claude/rules/project/websocket-connection-scope-lock.md, docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md, .claude/rules/project/daily-universe-scope-expansion-2026-05-27.md, docs/claude-rules-full/project/operator-charter-forever.md, .claude/rules/project/operator-charter-forever.md, .claude/plans/active-plan-audit-2026-10-20.md, crates/common/tests/wave53_quote73_pause_flags_guard.rs
  - Tests: test_wave53_all_rule_files_and_active_plan_carry_quote73_authorization, test_wave53_base_and_production_toml_pause_flags_and_sacred_locks, test_wave53_zero_code_deleted_non_destructive_invariants
- [x] W53-6 Extreme-Permutation Tests, Workspace Guards, Adversarial Review & PR 1 / PR 2 Separation (`tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-api`): verify all Wave 46/47/52/53 guards, `address_check_wiring_guard`, `budget_ceiling_lockstep_guard`, `instance_type_lock_guard`, and zero Terraform/EC2/budget edits in PR 1 (deferred to PR 2 / Wave 54)

#### Design
Six file-disjoint lanes (`W53-1`..`W53-6`) executing owner Quote 73 PR 1 (2026-12-30) via non-destructive O(1) `[dhan_universe]` booleans (`UniverseSelectionPolicy`). `config/base.toml` preserves all-on Wave 52 defaults (`subscribe_* = true`, `index_options_all_expiries = false`) so every existing test and full-universe rollback path works unchanged, while `config/production.toml` pauses `NSE_EQ`, non-NIFTY/BANKNIFTY index futures, stock futures, stock options, SENSEX options, MCX, and CAS (`subscribe_* = false`, `cas_feed_enabled = false`) and enables `index_options_all_expiries = true`. Active production keeps ALL ~121 `IDX_I` index spots (all 120 NSE `IDX_I` spots incl. `INDIA VIX` 21 and `GIFT NIFTY` 5024 + BSE `SENSEX` 51), `NIFTY` & `BANKNIFTY` monthly futures (6), and ALL active expiries & EVERY strike of `NIFTY` (18 exp) & `BANKNIFTY` (6 exp) (~5,461 normal / ~6,969 peak contracts across 3 MainFeed sockets inside the 5-socket / 25,000 cap). Zero stock/SENSEX/MCX code is deleted, and zero Terraform/EC2/budget files change in PR 1 (deferred to PR 2 / Wave 54).

#### Edge Cases
All 6 `subscribe_*` flags paused simultaneously (`NSE_EQ` empty, `FUTSTK`/`OPTSTK` empty, `BSE_FNO` empty, `MCX_COMM` empty) while ALL ~121 `IDX_I` spots (including `INDIA VIX` 21, `GIFT NIFTY` 5024, `SENSEX` 51) remain subscribed; `index_options_all_expiries = true` subscribing 18 `NIFTY` + 6 `BANKNIFTY` expiries across 3 MainFeed sockets without tripping single-expiry `expiry_scope_check` or exceeding `MAX_DAILY_UNIVERSE_SIZE = 25_000`; `cas_feed_enabled = false` skipping Socket-0 CAS overlay cleanly; `subscribe_mcx = false` avoiding evening MCX silence/export/cross-midnight false pages; `UniverseSelectionPolicy::default().is_default() == true` guaranteeing zero drift on Wave 52 defaults.

#### Failure Modes
Any accidental deletion of stock/SENSEX/MCX code, dropping of `INDIA VIX`/`GIFT NIFTY`/`SENSEX`/NSE `IDX_I` spots, config drift in `base.toml`/`production.toml`, or unauthorized flip of `dry_run`, `sandbox_only_until`, `[live_fill] enabled`, or `depth_sockets_enabled` fails closed in CI via `wave53_quote73_pause_flags_guard.rs` and existing Wave 46/47/52 guards. PR 1 never touches `aws-budget.md` or `deploy/aws/terraform/`, keeping `budget_ceiling_lockstep_guard` and `instance_type_lock_guard` green.

#### Test Plan
Wave 53 guard (`wave53_quote73_pause_flags_guard.rs`), Waves 46/47/52 guards, `error_code_rule_file_crossref`, `rule_cited_guard_exists_guard`, `claude_md_codebase_map_guard`, `daily_universe_scope_guard`, `address_check_wiring_guard`, `budget_ceiling_lockstep_guard`, `instance_type_lock_guard`, unit/property tests across `W53-1`..`W53-6`, `.claude/hooks/plan-gate.sh`, `.claude/hooks/per-item-guarantee-check.sh`, workspace `cargo clippy --all-targets -- -D warnings`, and multi-agent adversarial review before PR open.

#### Rollback
Flipping `[dhan_universe]` booleans back to Wave 52 values in `config/production.toml` (or `git revert` of PR 1) instantaneously restores full stock, SENSEX, and MCX capture with zero code restoration, zero schema migration, and zero Terraform or S3 state changes.

#### Observability
Existing local `/metrics`, `ticks`, `tick_quotes`, `feed_aux_packets`, `candles_{1s..60m}`, `option_pcr_1m`, `option_greeks_1m`, Brutex daily export, and `$0` Grafana Cloud PDC panels continue reporting ALL ~121 `IDX_I` spots plus full all-expiries `NIFTY` & `BANKNIFTY` contracts transparently. **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

---

### 2026-12-30 Merged Status Ledger (PR #2431)

- **Wave 53 (Quote 73 PR 1 — Non-Destructive Tier Pause Flags & All-Expiries NIFTY/BANKNIFTY):** MERGED #2431 (`ca47f68`, 2026-12-30) — O(1) `[dhan_universe]` tier pause booleans (`subscribe_* = false` in `config/production.toml`, all-on Wave 52 defaults preserved in `config/base.toml`), `index_options_all_expiries = true`, ALL ~121 `IDX_I` spots preserved (incl. `INDIA VIX` 21, `GIFT NIFTY` 5024, `SENSEX` 51), zero stock/SENSEX/MCX code deleted, and zero Terraform/EC2/budget diff in PR 1.

---

### Wave 54 (2026-12-30): Quote 73 Sub-₹2,500/mo Infra, 10-Alarm Free Tier & $27 Cap

Status of this wave: MERGED #2432 (bdbfbdd, 2026-12-30) on branch `feat/wave54-quote73-sub-2500-inr-infra` branched from `main @ ca47f68`; authorized verbatim by the owner 2026-12-30 (**Quote 73E:** *"yes approve both PR 1 and PR 2"*). Executes **PR 2 (Wave 54)** right-sizing AWS infrastructure for the Wave 53 PR 1 NSE-only paused-tier runtime while keeping WebSocket scope, pause flags, zero-code-deletion, zero-S3-expiration, and trading safety locks 100% intact. Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading only: `dry_run = true`, `sandbox_only_until = "2099-12-31"`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/budget.tf` (`limit_amount = "80"` preserved through 31 Dec 2026), and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (Terraform lockstep to `t4g.large` multi-AZ, `40 GB gp3` ceiling, `enable_eip = false` / `attach_eip = false` with constant drift-free outputs and `start_watchdog_address_check` disabled, weekday stop restored to `16:30 IST` [`cron(0 11 ? * MON-FRI *)`] honoring Quote 31 `drain-hold`, S3 `raw-frames/` direct `Standard → DEEP_ARCHIVE` at 30 days with zero expiration, exact `10` free-tier CloudWatch alarms [`$0.00/mo`, `disk-used-high` lowered `90% → 85%`, 53 removed alarms marked `REMOVE` in `docs/audits/2026-11-alarm-review.md`], EMF `metric_selectors` pruned `9 → 3` gauges, `QDB_MEM_LIMIT=3g` / `mem_reservation: 1g`, `STANDING_BUDGET_KILL_USD = 27.0` from Jan 2027 while `DECEMBER_2026_KILL_USD = 80.0` & `budget.tf` `limit_amount = "80"` stay intact through Dec 31, 2026, and mandatory multi-agent adversarial review before PR open). Honest non-claim: the sub-₹2,500/mo projection (incl. 18% GST @ `₹92.19/USD`) is an **estimate**, not a guarantee — the hard monthly cap from Jan 2027 is `$27` (`₹2,489.13`); `deploy/aws/terraform/budget.tf` intentionally remains `"80"` through 31 Dec 2026 so Dec 30–31 does not trip an instant AWS Budgets kill (flipped `"80" → "27"` in a 1-line Jan 1, 2027 PR); and because `aws_instance.tv_app` preserves `lifecycle.ignore_changes` & `disable_api_termination = true`, live EC2 resize (`r8g.large → t4g.large`) and fresh 40 GB root volume rebuild occur only when the operator dispatches `downsize-instance.yml` / rebuild outside market hours.

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 54 Specification |
|---|---|---|
| 1 | Typed event | Reuses existing lifecycle, stop-watchdog, and budget-digest events (`ZERO` new Telegram pages; copy aligned to `16:30 IST` / `t4g.large`) |
| 2 | ErrorCode | Reuses existing `ErrorCode` variants (all 21 free sparse coded-error log filters stay intact; every `error!` retains `code = ErrorCode::X.code_str()`) |
| 3 | tracing+code | All Rust Lambda & host-tuning paths retain structured `tracing` fields with `code = ErrorCode::X.code_str()` on `error!` |
| 4 | Prom counter | Local `/metrics` remains 100% intact; CloudWatch Agent EMF pruned `9 → 3` gauges read by kept alarms (`tv_questdb_disconnected_seconds`, `tv_questdb_wal_suspended_tables`, `tv_dhan_feed_last_tick_age_secs`) |
| 5 | Grafana panel | Existing `$0` Grafana Cloud PDC operator panels continue reading local `/metrics` and QuestDB unaffected |
| 6 | Alert rule | Exact **10** AWS Free-Tier CloudWatch alarms (`$0.00/mo`): `instance-status-failed`, `system-status-failed`, `disk-used-high` (85%), `questdb-disconnected`, `questdb-wal-suspended`, `dhan-no-ticks-flowing`, `errcode-data-loss`, `errcode-proc-01`, `hard-stop-guard-not-invoked`, `start-watchdog-not-invoked` |
| 7 | Call site | Wired end-to-end across `deploy/aws/terraform/*.tf` (excluding `budget.tf`), `deploy/aws/cloudwatch-agent.json`, `deploy/docker/docker-compose.yml`, `.github/workflows/`, `scripts/`, `crates/app`, `crates/aws-lambdas`, `crates/common`, `crates/core`, `crates/storage`, and `crates/trading` |
| 8 | Triage YAML | Existing `.claude/triage/error-rules.yaml` rules remain valid with zero orphan codes |
| 9 | Ratchet test | `budget_ceiling_lockstep_guard.rs`, `stop_window_lockstep_guard.rs`, `address_check_wiring_guard.rs`, `quote53_alarm_review_cover_guard.rs`, `cw_agent_selector_lockstep_guard.rs`, `error_code_paging_filter_drift_guard.rs`, `aws_deploy_safety_guard.rs`, `instance_type_lock_guard.rs`, `rule_cited_guard_exists_guard.rs`, and `wave53_quote73_pause_flags_guard.rs` |

#### Granular Wave 54 Checklist

- [x] W54-1 Terraform, CloudWatch Agent, Docker, Workflows, Scripts & Governance Docs (`deploy/aws/terraform/*.tf` excl. `budget.tf`, `deploy/aws/cloudwatch-agent.json`, `deploy/docker/docker-compose.yml`, `.github/workflows/{deploy-aws,downsize-instance,grow-ebs-volume,aws-control}.yml`, `scripts/{aws-upgrade-instance,aws-autopilot}.sh`, 9 governance/audit/plan docs): lock `t4g.large` multi-AZ, `40 GB gp3` ceiling, `QDB_MEM_LIMIT=3g` / `mem_reservation: 1g`, EIP release (`enable_eip = false`, `attach_eip = false`, constant drift-free outputs, `address_check` disabled), weekday stop `16:30 IST` (`cron(0 11 ? * MON-FRI *)`) + `stop_check` `16:45 IST` + sweeps `11:25,35,45,55` & `12:15,25` UTC, S3 `raw-frames/` direct `Standard → DEEP_ARCHIVE` at 30 days (zero expiration), exact **10** free-tier CloudWatch alarms (`disk-used-high` at `85%`, 53 removed alarms marked `REMOVE` in `docs/audits/2026-11-alarm-review.md`), EMF pruned `9 → 3` gauges, while leaving `budget.tf` `limit_amount = "80"` 100% untouched through 31 Dec 2026
- [x] W54-2 Host-Tuning, Disk-Ballast & App Runtime Sizing (`crates/app`, `crates/common`, `crates/core`, `config/base.toml`): retune `host_tuning` memory budgets for 8 GiB `t4g.large`, scale `disk_ballast` thresholds for 40 GB gp3, and align shutdown/notification schedule copy to `16:30 IST`
- [x] W54-3 AWS Lambdas Schedule & `$27` Jan-2027 Budget Clamp (`crates/aws-lambdas`): set `STANDING_BUDGET_KILL_USD = 27.0` from Jan 2027 while preserving `DECEMBER_2026_KILL_USD = 80.0` (and historical Oct `$185` / Nov `$140`), align `start_watchdog`, `drain_hold`, `hard_stop_guard`, `budget_digest`, `deploy_watchdog`, `operator_control`, `qdb_console_front`, and `telegram_webhook` to `16:30 IST` stop, disabled `address_check`, and 10-alarm Free Tier
- [x] W54-4 Workspace Guards, Alarm-Review Consistency & Adversarial Verification (`crates/aws-lambdas`, `crates/common`, `crates/storage`, `crates/trading`): update lockstep guards for `t4g.large`, `40 GB`, `16:30 IST`, `3` EMF gauges, exact `10` free-tier alarms, and `$27` Jan-2027 clamp; run full workspace test/clippy/hook verification and multi-agent adversarial review before PR open

#### Honest Per-Item Guarantee Rows (per `.claude/rules/project/per-wave-guarantee-matrix.md`)

| Item | Verified inside tested envelope | Honest limit / non-claim |
|---|---|---|
| `W54-1` Infra, CW Agent, Docker, Workflows, Scripts & Docs | Exact 9 Terraform `aws_cloudwatch_metric_alarm` blocks (= 10 live alarms), 0 dangling refs, `budget.tf` untouched (`"80"`), valid JSON (`cloudwatch-agent.json`), `bash -n` clean on both scripts, `KEEP`/`REMOVE` table 1:1 with live Terraform, all historical quotes & `$150..$80` ladder preserved | `terraform plan` / AWS apply does not run inside local unit tests; live EC2 resize (`r8g.large → t4g.large`) and 40 GB fresh-volume rebuild remain operator-dispatched out-of-band; `budget.tf` stays `"80"` until the 1-line Jan 1, 2027 PR; sub-₹2,500/mo is an estimate, not a guarantee |
| `W54-2` Host-Tuning, Disk-Ballast & App Sizing | Unit/property tests prove 8 GiB `t4g.large` (`~7.6 GiB` usable) memory allocation (`QDB 3g + shm 0.5g + MemoryHigh`) never overcommits RAM and 40 GB gp3 ballast floors stay bounded | Real live-session peak RSS and NVMe headroom on `t4g.large` / 40 GB gp3 are only measured on the first live session after the operator-dispatched downsize/rebuild |
| `W54-3` AWS Lambdas & `$27` Jan-2027 Clamp | Unit & lockstep tests verify `effective_budget_kill_usd` returns `$80` in Dec 2026 and `$27` from Jan 2027 onward, `16:30 IST` stop window honors `[16:25, 07:30 D+1)` Quote 31 `drain-hold`, and `address_check` stays safely disabled | AWS Budgets `ActualSpend` trails real-time spend by ~24–48h (documented in `aws-budget.md` 2026-11-16 note), and the native AWS Budget action stays `$80` until the 1-line Jan 1, 2027 `budget.tf` PR applies |
| `W54-4` Guards & Adversarial Review | All workspace guard tests, `cargo clippy --all-targets -- -D warnings`, `.claude/hooks/per-item-guarantee-check.sh`, and `rule_cited_guard_exists_guard.rs` pass | Static source-scan guards verify repo lockstep and rule consistency, not live AWS IAM / CloudWatch runtime evaluation |

#### Design
Four file-disjoint lanes (`W54-1`..`W54-4`) executing owner Quote 73 PR 2 (2026-12-30) to bring the paused-tier NSE-only stack under a `$27/mo` hard cap from 1 January 2027 (`₹2,489/mo` incl. 18% GST @ `₹92.19/USD`, targeting sub-₹2,500/mo). Terraform pins `t4g.large` (multi-AZ `ap-south-1{a,b,c}` preserved, `lifecycle.ignore_changes` & `disable_api_termination = true` preserved), `ebs_gp3_size_gb` `10..=40` (3,000 IOPS / 125 MiB/s untouched), `enable_eip = false` / `attach_eip = false` (removing `prevent_destroy` & association `import`, disabling `start_watchdog_address_check`, returning constant drift-free `outputs.tf` values), weekday EC2 stop restored to `16:30 IST` (`cron(0 11 ? * MON-FRI *)`) with `stop_check` at `16:45 IST` and sweeps at `11:25,35,45,55` & `12:15,25` UTC, S3 `raw-frames/` direct `Standard → DEEP_ARCHIVE` at 30 days (removing Day-1 `GLACIER_IR`, zero expiration), and exact **10** free-tier CloudWatch alarms (`$0.00/mo`, `disk-used-high` lowered `90% → 85%`, unified `errcode-data-loss` over all 20 non-`PROC-01` free sparse log filters + standalone `errcode-proc-01`) with `cloudwatch-agent.json` EMF pruned `9 → 3` gauges and `docker-compose.yml` `QDB_MEM_LIMIT=3g` / `mem_reservation: 1g`.

#### Edge Cases
Dec 30–31, 2026 safety: `budget.tf` `limit_amount` stays `"80"` and `DECEMBER_2026_KILL_USD = 80.0` so late-December spend accrued on `r8g.large` never triggers an instant AWS Budgets kill; dynamic public IP rotation on every EC2 start causes zero Terraform plan drift because `outputs.tf` emits constant strings when `!var.enable_eip` and `downsize-instance.yml` guards empty `EXPECTED_EIP`; AWS S3 rejects `<90d` Glacier IR → Deep Archive transitions, so Day-1 `GLACIER_IR` is removed completely for direct Day-30 `Standard → DEEP_ARCHIVE`; post-close sweeps omit `:50` (`11:50` UTC) and `12:05` UTC to stay cleanly disjoint from hourly `hard_stop_guard` (`:50`) and other windows; `disk-used-high` lowered `90% → 85%` preserves ~6 GB runway on 40 GB gp3; Quote 31 `drain-hold` remains honored from `16:25 IST` through `07:30 IST` next morning so late Brutex exports never get killed mid-flight.

#### Failure Modes
Any drift in alarm count (`!= 10`), EMF gauge count (`!= 3`), `budget.tf` prematurely lowered below `"80"` in December 2026, instance type outside `t4g.large` / single-AZ regression, EBS cap `> 40 GB`, missing `REMOVE` row in `docs/audits/2026-11-alarm-review.md`, kept alarm description pointing at a removed alarm, or nonexistent `*_guard.rs` doc citation fails closed in CI. On 1 January 2027 UTC, `budget_ceiling_lockstep_guard.rs` intentionally fails CI until the 1-line PR flips `budget.tf` `limit_amount` `"80" → "27"`.

#### Test Plan
`budget_ceiling_lockstep_guard.rs`, `stop_window_lockstep_guard.rs`, `address_check_wiring_guard.rs`, `quote53_alarm_review_cover_guard.rs`, `cw_agent_selector_lockstep_guard.rs`, `error_code_paging_filter_drift_guard.rs`, `aws_deploy_safety_guard.rs`, `instance_type_lock_guard.rs`, `rule_cited_guard_exists_guard.rs`, `wave53_quote73_pause_flags_guard.rs`, `jq . deploy/aws/cloudwatch-agent.json`, `bash -n scripts/aws-upgrade-instance.sh scripts/aws-autopilot.sh`, `.claude/hooks/per-item-guarantee-check.sh`, workspace `cargo test` & `cargo clippy --all-targets -- -D warnings`, and multi-agent adversarial review before PR open.

#### Rollback
`git revert` of PR 2 restores `r8g.large` / `150 GB` / `00:35 IST` / `$80` / 63-alarm Terraform & Rust configuration cleanly with zero data loss or schema rewrite (and because `aws_instance.tv_app` ignores `instance_type` and `volume_size`, reverting before an operator-dispatched resize requires zero EC2 downtime; after a live resize, `downsize-instance.yml` / `aws-upgrade-instance.sh` restores `r8g.large` outside market hours).

#### Observability
All 10 free-tier CloudWatch alarms route to existing SNS / Telegram alert delivery (`$0.00/mo`), all 21 free sparse coded-error log filters and all 75 loss counters remain live in CloudWatch Logs and local `/metrics`, and `$0` Grafana Cloud PDC panels continue querying QuestDB and `/metrics` unchanged.

---

### 2026-12-30 Merged Status Ledger (PR #2432)

- **Wave 54 (Quote 73 PR 2 — Sub-₹2,500/mo Infra, 10-Alarm Free Tier & `$27` Jan-2027 Cap):** MERGED #2432 (`bdbfbdd9773297f395110fb4c8b7f13e1c18db0f`, `2026-12-30T11:42:17Z`, `22/22` CI checks GREEN, run `52738281743`).
- **Live AWS & Post-Merge Verification:**
  - `terraform-apply` (`52742698973`): `0 added, 48 changed, 55 destroyed`; follow-up `terraform-apply` (`52744880166`): `0` drift.
  - `Mutation Testing` (`52742698920`): `16/16` shards PASS.
  - `Benchmarks & Perf Gate` (`52742698883`): PASS.
  - `deploy-aws` (`52761769756`): `bdbfbdd` installed live on `i-0c3fe906dad5492fc`, `tv-smoke-test` `2 ms`, QuestDB recreated, 3-gauge CloudWatch Agent loaded, 60 s readiness `NRestarts=0`, `LOG-INGESTION-SMOKE OK`, SSM provenance `v453`.

---

### Wave 55 (2026-12-30): Nightly/ASan/TSan/Chaos Regression Fixes, 7.5h/day MoversUniverse Rollover Fix & Live Downsize Hardening

Status of this wave: MERGED #2433 (`a17465f`, 2026-12-30) from branch `fix/wave55-nightly-chaos-downsize-hardening` (branched from `main @ bdbfbdd`). Eliminates the real 7.5 h/day production `MoversUniverse` rollover defect (`00:00–07:30 IST`), clears residual ASan/TSan/chaos/nightly test flakes (`#2430`, `#2423`, `#2424`, `#2411`), kills the missed `connection.rs:2093` mutant (`UnsubscribePayload` vs `Payload`), and hardens `.github/workflows/downsize-instance.yml` & `.github/workflows/safety.yml` ahead of the live `r8g.large → t4g.large` resize. Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading & sacred locks remain 100% intact: `dry_run = true`, `sandbox_only_until = "2099-12-31"`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `MAX_DAILY_UNIVERSE_SIZE = 25_000`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/`, `.claude/rules/project/aws-budget.md`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (`MoversUniverse::usable_at` & `snapshot_deadline` 24 h + `2026-12-31 → 2027-01-01` year-rollover matrix tests; ASan/TSan zero-stale-spill & stub-thread RAII drop-guard tests; deterministic IST-midnight & clock-drift-immune tests across `common`, `core`, `app`, `api`, `aws-lambdas`; `connection.rs:2093` mutant-kill unit test; workflow shell/SSM budget & YAML guards; and mandatory dual hostile red-team audit before PR open). Honest non-claim: live EC2 downsize (`r8g.large → t4g.large`) via `downsize-instance.yml` and scheduled GitHub Actions `full-test-nightly`, `chaos-nightly`, and `safety` (`wal-on-mac`, ASan/TSan) lanes execute on real AWS / GitHub runners post-merge rather than inside local unit tests.

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 55 Specification |
|---|---|---|
| 1 | Goal | Fix the real 7.5 h/day `MoversUniverse::usable_at` IST rollover bug (`00:00–07:30 IST`), resolve residual ASan/TSan/chaos/nightly issues (`#2430`, `#2423`, `#2424`, `#2411`) & repo-wide midnight/clock-drift flakes, kill missed mutant `connection.rs:2093`, and harden `downsize-instance.yml` & `safety.yml` (`wal-on-mac`) before the live `r8g.large → t4g.large` resize |
| 2 | Scope | `crates/common` (`operator_movers_universe.rs` / `UNIVERSE_ARCHIVE_ROLLOVER_SECS_IST`), `crates/api` (`stock_movers.rs`, `daily_checks.rs`), `crates/app` (`ws_audit_consumer.rs`, `cov_ws_audit_consumer.rs`, `deploy_real_systemd.rs`, `boot_helpers.rs`, `order_observability.rs`), `crates/core` (`silence_calendar.rs`, `connection.rs`, `order_update_connection_run_loop_cov_tests.rs`), `crates/aws-lambdas` (`start_watchdog.rs`), `.github/workflows/{downsize-instance,safety}.yml`, and `.claude/plans/active-plan-audit-2026-10-20.md` |
| 3 | Non-Goals | Zero changes to WebSocket subscription scope, `[dhan_universe]` Quote 73 pause flags, Terraform / EC2 / EBS / AWS budget ceilings (`budget.tf` stays `"80"` until Jan 1, 2027), `Cargo.toml` / `Cargo.lock`, `brutex/`, frozen §28 `crates/trading/src/{indicator,strategy}/`, or CloudWatch alarms/metric filters/EMF names/Telegram pages |
| 4 | Dependencies / Sacred Locks | Builds cleanly on `main @ bdbfbdd` (Wave 54 PR `#2432`); preserves `[strategy] dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `MAX_DAILY_UNIVERSE_SIZE = 25_000`, `SSM_WORKFLOW_SHELL_BUDGET` & `github_workflow_guard` ceilings, `source_size_ratchet_guard`, and all Wave 46–54 guards |
| 5 | Complexity / O(1) Budget | Strictly O(1) zero-allocation date/second arithmetic for `UNIVERSE_ARCHIVE_ROLLOVER_SECS_IST = 27_000` & `snapshot_deadline`; zero hot-path allocations or locks added; test-only / cold-path synchronization & RAII drop guards in `ws_audit_consumer` and `deploy_real_systemd` |
| 6 | Failure Modes | `MoversUniverse` rejecting valid previous-day snapshots during `00:00–07:30 IST` or across `2026-12-31 → 2027-01-01`; ASan/TSan stale spill files or leaked stub HTTP threads causing cross-test races; `throwaway_machine()` failing without naming which precondition (`GITHUB_ACTIONS`, `uid`, `/run/systemd/system`, existing paths) refused it; IST-midnight or wall-clock straddles flaking unit tests; `downsize-instance.yml` aborting on transient EC2 `stopping|pending` state, Compose v2.29.7 recreate race, false unplanned-restart alert, or truncated restart wait |
| 7 | Rollback | Single PR revert (`git revert`) restores `main @ bdbfbdd` cleanly with zero database schema, S3, or Terraform state change; `downsize-instance.yml` takes a pre-resize EBS snapshot for manual rollback, restores initial power state on `if: always()` (Step 9b), and pages actual end state on `failure() || cancelled()` (Step 10) |
| 8 | Verification | Targeted & full-crate tests across `tickvault-common`, `tickvault-core`, `tickvault-trading`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, `tickvault-aws-lambdas`, workflow/shell budget guards (`github_workflow_guard`, `shell_budget_guard`), `cargo clippy --workspace --all-targets -- -D warnings`, `.claude/hooks/{plan-gate,per-item-guarantee-check,plan-verify}.sh`, dual hostile red-team audit, and post-merge live `downsize-instance.yml` + scheduled `full-test-nightly`/`chaos-nightly`/`safety` runs |
| 9 | Status | `MERGED #2433 (a17465f, 2026-12-30)` |

#### Granular Wave 55 Checklist

- [x] W55-1 `MoversUniverse` 7.5 h/day Production Rollover Fix & Issue `#2430` (`crates/common`, `crates/api`): fix `MoversUniverse::usable_at` with `UNIVERSE_ARCHIVE_ROLLOVER_SECS_IST = 27_000` (`07:30 IST`) + `snapshot_deadline` `07:30 IST` boundary, resolve Issue `#2430` (`crates/api/src/handlers/stock_movers.rs:2753`) and 3 cache-boundary straddle flakes, and add 24-hour & year-rollover (`2026-12-31 → 2027-01-01`) matrix tests
- [x] W55-2 ASan/TSan `ws_audit_consumer` Race Fixes (Issues `#2423`/`#2424`) & Chaos Diagnostics (Issue `#2411`) (`crates/app`): eliminate residual ASan/TSan races in `ws_audit_consumer.rs` + `cov_ws_audit_consumer.rs` (zero stale spill files, sanitizer retry headroom, 20 s wait budgets, stub thread RAII drop guard) and make `deploy_real_systemd.rs::throwaway_machine()` report every failing precondition value (`GITHUB_ACTIONS`, `uid`, `/run/systemd/system`, existing paths)
- [x] W55-3 Repo-Wide IST-Midnight / Clock-Drift Flake Elimination & `connection.rs:2093` Mutant Kill (`crates/app`, `crates/core`, `crates/api`, `crates/aws-lambdas`): eliminate wall-clock & IST-midnight flakes in `boot_helpers.rs`, `order_observability.rs`, `silence_calendar.rs`, `order_update_connection_run_loop_cov_tests.rs`, `daily_checks.rs`, and `start_watchdog.rs`, and kill the missed mutant at `crates/core/src/websocket/connection.rs:2093` (`UnsubscribePayload` vs `Payload`)
- [x] W55-4 Live Downsize & macOS Safety Workflow Hardening (`.github/workflows/downsize-instance.yml`, `.github/workflows/safety.yml`): harden `downsize-instance.yml` strictly within existing shell/SSM budgets (`timeout-minutes: 120`, `failure() || cancelled()` on failure/actual-state Telegram alert, 2-min `stopping|pending` settle loop, Compose v2.29.7 recreate retry-once, `planned-restart.marker`, 750 s restart poll + 40-min SSM poll, accurate `vol_size`/`t4g.large`/`6 GB` strings) and add `Swatinem/rust-cache` & `75m` timeout to `safety.yml` `wal-on-mac`
- [ ] W55-5 Dual Hostile Red-Team Audit, Full Verification, Live Downsize Execution & Scheduled-Lane Proof (`crates/common`, `crates/core`, `crates/trading`, `crates/storage`, `crates/app`, `crates/api`, `crates/aws-lambdas`): complete dual hostile red-team review, pass full local + CI gates, execute live `downsize-instance.yml` (`r8g.large → t4g.large`) outside market hours, and verify scheduled `full-test-nightly`, `chaos-nightly`, and `safety` runs GREEN

#### Honest Per-Item Guarantee Rows (per `.claude/rules/project/per-wave-guarantee-matrix.md`)

| Item | Verified inside tested envelope | Honest limit / non-claim |
|---|---|---|
| `W55-1` `MoversUniverse` Rollover & `#2430` | Deterministic 24-hour (`00:00..23:59 IST`), `07:30 IST` (`27_000 s`) boundary, cache-boundary straddle, and `2026-12-31 → 2027-01-01` year-rollover unit/matrix tests prove O(1) rollover correctness without wall-clock flakiness | Tests exercise injected IST clocks and synthetic universe payloads rather than live S3 `tv-prod-live-view` reads across an actual midnight transition |
| `W55-2` ASan/TSan (`#2423`/`#2424`) & Chaos (`#2411`) | Isolated temp-dir zero-stale-spill checks, 20 s sanitizer wait budgets, retry headroom, and RAII stub-thread join guards pass locally; `throwaway_machine()` prints every failing precondition (`GITHUB_ACTIONS`, `uid`, `/run/systemd/system`, existing paths) on refusal | Full ASan/TSan instrumentation and Ubuntu systemd-container chaos execution are ultimately proven on the GitHub Actions `safety` and `chaos-nightly` runners |
| `W55-3` Midnight/Clock-Drift Flakes & Mutant Kill | Fixed-clock / deterministic-date tests across `boot_helpers`, `order_observability`, `silence_calendar`, `order_update_connection`, `daily_checks`, and `start_watchdog` remove wall-clock dependency; `connection.rs:2093` test explicitly distinguishes `UnsubscribePayload` from `Payload` | Killing the known `connection.rs:2093` mutant is verified by targeted test + post-merge `Mutation Testing` shards, not by claiming zero undiscovered mutants workspace-wide |
| `W55-4` Workflow Hardening (`downsize-instance`, `safety`) | `github_workflow_guard` and `shell_budget_guard` pin YAML structure, `failure() || cancelled()` failure-alert trigger, SSM/shell line & byte budgets, and accurate `t4g.large` / `6 GB` / `vol_size` copy | Live AWS EC2 stop/modify/start, Docker Compose v2.29.7 recreate, and macOS GitHub runner cache hit rate are only observed during live workflow execution |
| `W55-5` Red-Team Audit, Live Resize & Scheduled Lanes | Dual hostile red-team diff audit + all workspace clippy/test/hook gates pass before PR open | Post-merge scheduled `full-test-nightly`, `chaos-nightly`, `safety`, and operator-dispatched `downsize-instance.yml` (`r8g.large → t4g.large`) runs remain live external verification steps |

#### Design
Five file-disjoint lanes (`W55-1`..`W55-5`) targeting verified production and CI reliability defects surfaced across post-Wave-54 live/nightly telemetry without altering trading logic, WebSocket scope, or AWS Terraform/budget locks:
1. **`W55-1` (`MoversUniverse` 7.5 h/day rollover):** Align `MoversUniverse::usable_at` and `snapshot_deadline` to the canonical `UNIVERSE_ARCHIVE_ROLLOVER_SECS_IST = 27_000` (`07:30 IST`) trading-day boundary so overnight/early-morning readers between `00:00` and `07:29:59 IST` (including `2026-12-31 → 2027-01-01`) resolve the previous trading day's published movers universe instead of rejecting it as `OtherDay`, and close Issue `#2430` plus 3 cache-boundary straddle flakes in `stock_movers.rs`.
2. **`W55-2` (ASan/TSan & chaos reliability):** Harden `ws_audit_consumer.rs` and `cov_ws_audit_consumer.rs` against sanitizer slowdown and teardown races (Issues `#2423`/`#2424`) via clean spill isolation, serialized shared-dir locking across all 6 tests, sanitizer retry headroom, 20 s wait budgets, and an RAII drop guard joining stub server threads; enrich `deploy_real_systemd.rs::throwaway_machine()` to return `Result<(), String>` naming every failing precondition value (`GITHUB_ACTIONS`, `uid`, `/run/systemd/system`, existing paths) on refusal (Issue `#2411`).
3. **`W55-3` (Clock determinism & mutant kill):** Remove remaining wall-clock / IST-midnight dependencies across `boot_helpers.rs`, `order_observability.rs`, `silence_calendar.rs`, `order_update_connection_run_loop_cov_tests.rs`, `daily_checks.rs`, and `start_watchdog.rs`, and add an explicit discriminating test killing the missed `UnsubscribePayload` vs `Payload` mutant at `crates/core/src/websocket/connection.rs:2093`.
4. **`W55-4` (Workflow hardening):** Strengthen `.github/workflows/downsize-instance.yml` within existing `SSM_WORKFLOW_SHELL_BUDGET` ceilings (`timeout-minutes: 120`, failure/actual-state Telegram alert on `failure() || cancelled()`, 2-min EC2 `stopping|pending` settle loop, Docker Compose v2.29.7 scoped recreate retry-once with timeouts, `planned-restart.marker`, 750 s restart poll + 40-min SSM poll, accurate `vol_size`/`t4g.large`/`6 GB` strings) and add `Swatinem/rust-cache` + `75m` timeout to `.github/workflows/safety.yml` `wal-on-mac`.
5. **`W55-5` (Audit & live proof):** Execute dual hostile red-team review, full local + CI verification, live out-of-hours `downsize-instance.yml` (`r8g.large → t4g.large`), and scheduled nightly/chaos/safety lane verification.

#### Edge Cases
`00:00:00 IST`, `07:29:59 IST`, `07:30:00 IST`, and `23:59:59 IST` transitions in `MoversUniverse::usable_at` & `snapshot_deadline`, including Dec 31 → Jan 1 year rollover (`2026-12-31 → 2027-01-01`), forged pre-rollover `market_open: true`, leap day, negative epochs, weekends, and NSE holidays; cache TTL straddling minute/day boundaries in `stock_movers.rs`; 10–20× ASan/TSan slowdown causing `ws_audit_consumer` stub-thread panic leaks or spill-file leftovers across concurrent tests; EC2 instance lingering in `stopping` or `pending` state when `downsize-instance.yml` checks power state; timeout or operator cancellation of `downsize-instance.yml` mid-flight (`failure() || cancelled()` actual-state Telegram page + `if: always()` power-state restore for initially-stopped boxes); Compose v2.29.7 transient recreate failure on QuestDB startup; slow `wal-on-mac` cold builds approaching GitHub Actions timeout without `Swatinem/rust-cache`.

#### Failure Modes
Every hardened path fails closed with explicit diagnostics and bounded timeouts: `MoversUniverse::usable_at` never admits an expired, wrong-day, forged-open, or future-dated universe outside `[07:30 D, 07:30 D+1)` IST; `ws_audit_consumer` RAII drop guards guarantee deterministic thread join even on panic unwind; `throwaway_machine()` prints every failing precondition (`GITHUB_ACTIONS`, `uid`, `/run/systemd/system`, existing paths) instead of an opaque boolean refusal; `downsize-instance.yml` settles transient EC2 states before mutating, writes `planned-restart.marker` to prevent false unplanned-restart alerts, retries `tv-questdb` Compose recreate once with bounded timeouts, polls up to 750 s (40-min SSM outer poll), restores initial stopped power state via `if: always()`, and pages actual end state on either failure or cancellation without exceeding `SSM_WORKFLOW_SHELL_BUDGET`.

#### Test Plan
Targeted unit/matrix tests for `W55-1` (24 h + `07:30 IST` + `2026-12-31 → 2027-01-01` + forged-open mutant kill + `#2430` + cache-boundary straddles), `W55-2` (`ws_audit_consumer` + `cov_ws_audit_consumer` zero-stale-spill/20 s budget/drop-guard + `deploy_real_systemd` precondition diagnostics), `W55-3` (all 6 midnight/clock-drift test suites + `connection.rs:2093` `UnsubscribePayload` vs `Payload` mutant kill), `W55-4` (`github_workflow_guard` + `shell_budget_guard`), full workspace `cargo clippy --workspace --all-targets -- -D warnings`, `.claude/hooks/{plan-gate,per-item-guarantee-check}.sh`, dual hostile red-team diff audit, and post-merge live `downsize-instance.yml` + `full-test-nightly` / `chaos-nightly` / `safety` runs.

#### Rollback
Single `git revert` cleanly restores `main @ bdbfbdd` with zero QuestDB schema, S3, or Terraform state changes. For the live EC2 resize (`W55-5`), `downsize-instance.yml` snapshots the root volume beforehand to support manual rollback to `r8g.large` outside market hours.

#### Observability
Preserves all 10 free-tier CloudWatch alarms, all 3 EMF gauges, all 21 free sparse coded-error log filters, and `$0` Grafana Cloud PDC panels untouched (`ZERO` new alarms, filters, EMF names, or Telegram pages). Adds explicit precondition diagnostics in `deploy_real_systemd.rs::throwaway_machine()` and accurate `vol_size`/`t4g.large`/`6 GB` status messages plus `planned-restart.marker` suppression of false restart noise during `downsize-instance.yml`.

---

### 2026-12-30 Merged Status Ledger (PR #2433)

- **Wave 55 (Nightly/ASan/TSan/Chaos Regression Fixes, 7.5 h/day `MoversUniverse` Rollover Fix & Live Downsize Hardening):** MERGED #2433 (`a17465f`, `2026-12-30`, `22/22` CI checks GREEN, run `52779417818`).
- **Issue & Post-Merge Workflow Tracking:**
  - Issue `#2430` auto-closed on merge.
  - `Safety Net` (`52786308416`) auto-triggered on merge.
  - Live / scheduled verification runs dispatched post-merge: `downsize-instance` (`52786447215`), `chaos-nightly` (`52786451536`), `full-test-nightly` (`52786455727`).

---

### Wave 56 (2026-12-30): SCHED_FIFO O(1) Metric Cache, Spill-Replay Byte Accounting Fix, Persistent OptionGreeksWriter & 40 GB Clean-Recreate Runbook

Status of this wave: IN_PROGRESS on branch `feat/wave56-hotpath-o1-accounting-recreate-runbook` branched from `main @ a17465f`. Eliminates remaining global metrics-registry lookups on `SCHED_FIFO` / offload hot paths, fixes silent `bytes_replayed` under-counting when `tick_spill_replay::refusal_streak::reset` clears a pending quarantine, reuses a persistent `OptionGreeksWriter` across minute flushes on `tv-chain-save` (with `pool_supervisor::note_held_cleared` register-clearing regression coverage), and adds the operator runbook for shrinking `tv-prod-app` from `150 GB` to Quote 73's `40 GB gp3` root volume (`docs/runbooks/ebs-clean-recreate-40gb.md`). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane). Practice trading & sacred locks remain 100% intact: `dry_run = true`, `sandbox_only_until = "2099-12-31"`, exit lockout, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `MAX_DAILY_UNIVERSE_SIZE = 25_000`, `Cargo.toml`, `Cargo.lock`, `brutex/`, `deploy/aws/terraform/`, `.claude/rules/project/aws-budget.md`, and frozen §28 `crates/trading/src/{indicator,strategy}/` are 100% untouched; **ZERO** new phone pages, CloudWatch alarms, metric filters, or EMF metric names.

Honest 100% claim: 100% inside the tested envelope, with ratcheted regression coverage (O(1) pre-resolved metric handles keeping test-mode scoped recorders intact; `refusal_streak::reset` byte-credit preservation tests; persistent `OptionGreeksWriter` reuse & error-recreate tests; `pool_supervisor::note_held_cleared` MCX-mask and Depth200-register regression test; exact repo-verified runbook covering Traps A–D; and mandatory dual hostile red-team audit before PR open). Honest non-claim: live EC2 40 GB clean-recreate (`terraform apply -replace=aws_instance.tv_app` + `deploy-aws.yml` + orphan/snapshot deletion) is an operator-executed out-of-band procedure rather than a CI-executed test; stated USD/INR savings (`~$10/mo` / `~₹920/mo` incl. GST) are list-price estimates, not a fixed AWS billing guarantee; kernel `SCHED_FIFO` preemption jitter on live Graviton2 `t4g.large` is measured in production rather than proven by unit tests alone.

#### 9-Box Pre-Flight Header (per `stream-resilience.md` B8 & `per-wave-guarantee-matrix.md`)

| # | Box | Wave 56 Specification |
|---|---|---|
| 1 | Goal | Cache hot-path `metrics::Counter` handles on `SCHED_FIFO` & offload flush-retry paths (`tick_persistence.rs`, `depth_persistence.rs`), preserve landed bytes in `tick_spill_replay::refusal_streak::reset`, reuse a persistent `OptionGreeksWriter` & clamp weekend MCX windows in `option_chain/save.rs`, pin Quote 73's `16:30 IST` stop in `contract_quality/evening.rs`, kill the `pool_supervisor::note_held_cleared` mutant, tighten `offload_flush_retry_guard.rs` against comment vacuity, fix `chaos-nightly` `deploy_real_systemd` (`#2411`, run `52786451536`) unstripped debuginfo `> 256 MiB` overflow & surface `deploy_restore::arm` IO errors, and ship the 40 GB EBS clean-recreate operator runbook |
| 2 | Scope | `crates/storage` (`tick_persistence.rs`, `depth_persistence.rs`, `tick_spill_replay/refusal_streak.rs`, `tests/offload_flush_retry_guard.rs`), `crates/app` (`option_chain/save.rs`, `contract_quality/evening.rs`, `contract_quality/evening_tests.rs`, `src/bin/smoke_test/deploy_restore.rs`, `src/dhan_feed_stack.rs`, `src/dhan_feed_stack/topup_slots.rs`), `crates/core` (`websocket/pool_supervisor/cov_part1_tests.rs`), `.github/workflows/chaos-nightly.yml`, `docs/runbooks/ebs-clean-recreate-40gb.md`, `.claude/hooks/.test-count-baseline`, and `.claude/plans/active-plan-audit-2026-10-20.md` |
| 3 | Non-Goals | Zero changes to WebSocket subscription scope, Quote 73 pause flags, `deploy/aws/terraform/`, `.claude/rules/project/aws-budget.md` (`budget.tf:279` stays `"80"` until Jan 1, 2027), `Cargo.toml` / `Cargo.lock`, `brutex/`, frozen §28 `crates/trading/src/{indicator,strategy}/`, QuestDB schemas, or CloudWatch alarms/metric filters/EMF names/Telegram pages |
| 4 | Dependencies / Sacred Locks | Builds cleanly on `main @ a17465f` (Wave 55 PR `#2433`); preserves `[strategy] dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `MAX_DAILY_UNIVERSE_SIZE = 25_000`, `source_size_ratchet_guard`, `shell_budget_guard` (`chaos-nightly.yml` 0 shell lines added), existing metric names/labels (zero Prometheus type/label drift), and all Wave 46–55 guards |
| 5 | Complexity / O(1) Budget | Strictly O(1) lock-free atomic increment via pre-resolved `metrics::Counter` / `OnceLock<metrics::Counter>` handles (`TickSinkCounters`, `DepthSinkCounters`, `note_non_finite_optional_price`, pre-warmed at `register_drop_baseline`); O(1) `saturating_add` byte-credit carry in `refusal_streak::reset`; persistent `OptionGreeksWriter` removes per-minute HTTP client/sender construction on `tv-chain-save` and skips allocation on 0-row minutes; zero production change on `MCX_FUTCOM_SPOT_IDS` & `FAR_EXPIRY_OPTION_KEYS` (`#[cfg(not(test))]` lock-free `ArcSwap` preserved verbatim) |
| 6 | Failure Modes | `OnceLock` caching across `#[cfg(test)]` breaking per-test scoped metrics recorders; `offload_flush_retry_guard.rs` passing via comments alone; `refusal_streak::reset` clearing `pending_quarantine` without crediting `landed_this_round` (causing `bytes_replayed` accounting drift); poisoned persistent `OptionGreeksWriter` failing subsequent minutes if not dropped & recreated on write error; MCX weekend `FullDay` staying open past `15:45 IST`; `evening.rs` const assertion pinned to stale `00:35 D+1` instead of `16:30 IST`; `note_held_cleared` leaking Depth200 or MCX held-register state; `chaos-nightly` building unstripped debuginfo `smoke_test > 256 MiB` (`COPY_MAX_BYTES`) and failing `deploy_restore::arm` with an opaque error; parallel `cargo test --lib` runs racing on process-global `MCX_FUTCOM_SPOT_IDS` / `FAR_EXPIRY_OPTION_KEYS` (observed in `full-test-nightly` run `52786455727`); operator hitting Traps A–D during 40 GB clean-recreate |
| 7 | Rollback | Single PR revert (`git revert`) restores `main @ a17465f` cleanly with zero database schema, S3, or Terraform state changes; for the out-of-band 40 GB clean-recreate runbook, Pre-Flight S3 backups + retained `<OLD_VOL_ID>` / rollback snapshot provide full rollback until operator explicitly executes Step 4 deletion |
| 8 | Verification | Targeted & crate tests across `tickvault-common`, `tickvault-core`, `tickvault-storage`, `tickvault-app` (including `smoke_test::deploy_restore`, `frame_walk_accounting_tests`, `topup_slots`, `wave53_quote73_hardening_tests`), `offload_flush_retry_guard`, `source_size_ratchet_guard`, `runbook_cross_link_guard`, `shell_budget_guard`, `github_workflow_guard`, `cargo clippy --workspace --all-targets -- -D warnings`, `.claude/hooks/{plan-gate,per-item-guarantee-check,plan-verify}.sh`, dual hostile red-team diff audit, and post-merge live `chaos-nightly` + `full-test-nightly` dispatch confirming GREEN |
| 9 | Status | `MERGED #2435 (d6ef761)` |

#### Granular Wave 56 Checklist

- [x] W56-1 `SCHED_FIFO` & Offload O(1) `metrics::Counter` Handle Cache (`crates/storage`): pre-resolve `TickSinkCounters::{flush_retries, flush_retries_skipped}` (`tv_tick_flush_retries_total`, `tv_tick_flush_retries_skipped_total`) in `crates/storage/src/tick_persistence.rs`, `DepthSinkCounters::{flush_retries, flush_retries_skipped}` (`tv_depth_flush_retries_total`, `tv_depth_flush_retries_skipped_total`) in `crates/storage/src/depth_persistence.rs`, `OnceLock<metrics::Counter>` under `#[cfg(not(test))]` (pre-warmed in `register_drop_baseline`) in `tick_persistence.rs::note_non_finite_optional_price`, and strip comments in `crates/storage/tests/offload_flush_retry_guard.rs` so the guard verifies real counter increments + constructor bindings
- [x] W56-2 Spill-Replay Byte Accounting Fix (`crates/storage`): carry `pending.landed_this_round` into `state.uncredited_landed_bytes` via `saturating_add` when `crates/storage/src/tick_spill_replay/refusal_streak.rs::reset()` clears a `pending_quarantine`, ensuring `SpillReplayOutcome.bytes_replayed` never drops already-landed bytes across quarantine resets
- [x] W56-3 Persistent `OptionGreeksWriter`, Weekend MCX Clamp, `evening.rs` `16:30` Pin, `pool_supervisor` Mutant Kill, `chaos-nightly` (`#2411`) & `full-test-nightly` (`52786455727`) Race Fixes (`crates/app`, `crates/core`, `.github/workflows/chaos-nightly.yml`): reuse a persistent `Option<OptionGreeksWriter>` across minutes in `crates/app/src/option_chain/save.rs` (peeking 0-row minutes before writer construction, dropping/recreating on error, chunk-boundary flush test), clamp weekend MCX `FullDay` sessions to `15:45 IST` in `save.rs::group_window_open`, tighten `crates/app/src/contract_quality/evening.rs` compile-time stop assertion to `SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST` (`16:30 IST`, with tests in `evening_tests.rs`), add `test_wave56_note_held_cleared_clears_registers_and_guards_depth200` in `crates/core/src/websocket/pool_supervisor/cov_part1_tests.rs`, set `CARGO_PROFILE_DEV_DEBUG: "0"` / `CARGO_PROFILE_TEST_DEBUG: "0"` in `.github/workflows/chaos-nightly.yml` (fixing `deploy_real_systemd` `#2411` where unstripped debuginfo `smoke_test` exceeded `COPY_MAX_BYTES = 256 MiB` in run `52786451536`) + preserve `{err}` in `crates/app/src/bin/smoke_test/deploy_restore.rs::arm()`, and isolate `MCX_FUTCOM_SPOT_IDS` (`dhan_feed_stack.rs`) & `FAR_EXPIRY_OPTION_KEYS` (`topup_slots.rs`) via `#[cfg(test)] thread_local!` (eliminating the parallel `cargo test --lib` race caught in `full-test-nightly` run `52786455727`)
- [x] W56-4 40 GB EBS Clean-Recreate Runbook & Wave 55/56 Plan Ledger (`docs/runbooks/ebs-clean-recreate-40gb.md`, `.claude/plans/active-plan-audit-2026-10-20.md`): publish concise operator runbook documenting all 4 Traps (A: `main.tf:484` `disable_api_termination = true`, B: `main.tf:499` `delete_on_termination = false` orphaned 150 GB volume + rollback snapshot cleanup, C: `user-data.sh.tftpl:245` deferred first-boot compose + immediate `deploy-aws.yml` dispatch & health proofs, D: Pre-flight S3 `DONE` / empty `spill`, `spill-hold`, `dlq` / `trading-safety.state.json` & SEBI audit backup), 14 live `aws_instance.tv_app` TF files, `EC2_INSTANCE_ID` rotation, and Jan 1, 2027 `budget.tf:279` `"80" -> "27"` reminder; record PR `#2433` merged status ledger and Wave 56 plan
  - Files: `docs/runbooks/ebs-clean-recreate-40gb.md`, `.claude/plans/active-plan-audit-2026-10-20.md`
- [x] W56-5 Dual Hostile Red-Team Audit & Full Verification (`crates/common`, `crates/core`, `crates/storage`, `crates/app`): complete dual hostile red-team diff audit fixes, pass local + PR CI gates, merge green (`#2435` `d6ef761`), and re-run live `chaos-nightly` + `full-test-nightly` (`52807020433` GREEN)

#### Honest Per-Item Guarantee Rows (per `.claude/rules/project/per-wave-guarantee-matrix.md`)

| Item | Verified inside tested envelope | Honest limit / non-claim |
|---|---|---|
| `W56-1` `SCHED_FIFO` & Offload O(1) Counter Cache | Pre-resolved `TickSinkCounters` & `DepthSinkCounters` fields, pre-warmed `#[cfg(not(test))]` `OnceLock<metrics::Counter>` in `note_non_finite_optional_price`, and comment-stripped `offload_flush_retry_guard.rs` eliminate per-event registry lookups while preserving exact names, labels, and unit-test scoped-recorder visibility | Real kernel `SCHED_FIFO` wakeup latency and lock contention under live Graviton2 `t4g.large` bursts are measured in production rather than synthetic unit tests |
| `W56-2` Spill-Replay Byte Accounting Fix | Unit test `test_reset_carries_pending_quarantine_landed_bytes_into_uncredited_landed_bytes` in `refusal_streak.rs` proves `pending.landed_this_round` is preserved in `uncredited_landed_bytes` (`saturating_add`) with cross-group isolation | Covers the `refusal_streak::reset` quarantine-clear accounting path; live QuestDB partial-ingest replay under real disk pressure remains governed by existing chaos/nightly tests |
| `W56-3` Persistent Writer, MCX Clamp, `evening.rs`, `pool_supervisor`, `chaos-nightly` & `full-test-nightly` Race Fixes | Writer-reuse, 0-row skip, chunk-flush (`OPTION_GREEKS_ROWS_PER_FLUSH`), and error-reset tests in `save.rs`; weekend MCX `15:45` clamp test; `evening.rs` `16:30` compile-time & boundary tests in `evening_tests.rs`; `test_wave56_note_held_cleared_clears_registers_and_guards_depth200` in `cov_part1_tests.rs`; `test_wave56_arm_reports_restore_tool_io_cause_on_oversized_or_missing_tool` in `deploy_restore.rs`; parallel-safe `#[cfg(test)] thread_local!` isolation of `MCX_FUTCOM_SPOT_IDS` & `FAR_EXPIRY_OPTION_KEYS`; `shell_budget_guard` + `github_workflow_guard` + `source_size_ratchet_guard` + `wave45_assurance_guard` pass | Writer/chain paths tested against local mock ILP endpoints; `deploy_real_systemd` against real Ubuntu systemd and full parallel `full-test-nightly` are proven on GitHub Actions post-merge |
| `W56-4` 40 GB EBS Clean-Recreate Runbook & Plan Ledger | Every line number (`main.tf:484`, `main.tf:499`, `main.tf:542-551`, `user-data.sh.tftpl:245`, `budget.tf:279`), all 14 live `aws_instance.tv_app` TF files, durable dirs (`spill`, `spill-hold`, `dlq`), S3 prefixes, and CLI commands are verified directly against the repo; `runbook_cross_link_guard`, `plan-gate.sh`, `per-item-guarantee-check.sh`, and `plan-verify.sh` pass | Live EC2 replace, `deploy-aws.yml` dispatch, and orphan/snapshot deletion are operator-executed out-of-band; USD/INR savings (`~$10/mo` / `~₹920/mo` incl. GST) are estimates, not a fixed AWS billing guarantee |
| `W56-5` Red-Team Audit & Full Verification | Dual hostile red-team diff audit + all fixes + local/CI clippy, tests, and governance/hook checks pass inside the tested envelope | Does not claim zero undiscovered bugs outside the tested envelope or replace post-merge live telemetry and `chaos-nightly`/`full-test-nightly` runner verification |

#### Design
Five file-disjoint lanes (`W56-1`..`W56-5`) tightening hot-path O(1) discipline, spill-replay accounting accuracy, Greeks writer lifecycle reuse, Quote 73 stop-window hygiene, `chaos-nightly` `#2411` & `full-test-nightly` `52786455727` root-cause resolution, and the final 40 GB EBS cost-reduction procedure:
1. **`W56-1` (O(1) counter handle cache & guard):** Pre-resolve `TickSinkCounters::{flush_retries, flush_retries_skipped}` in `crates/storage/src/tick_persistence.rs` and `DepthSinkCounters::{flush_retries, flush_retries_skipped}` in `crates/storage/src/depth_persistence.rs` at offload split; cache `tv_tick_optional_price_dropped_total` in `OnceLock<metrics::Counter>` under `#[cfg(not(test))]` (pre-warmed by `register_drop_baseline`) in `tick_persistence.rs::note_non_finite_optional_price`; harden `crates/storage/tests/offload_flush_retry_guard.rs` by stripping comments and asserting real `self.counters.flush_retries*.increment(1)` calls plus constructor metric names.
2. **`W56-2` (Spill-replay byte accounting):** In `crates/storage/src/tick_spill_replay/refusal_streak.rs::reset()`, before setting `state.pending_quarantine = None` when a matching refusal streak clears, carry `pending.landed_this_round` into `state.uncredited_landed_bytes` via `saturating_add` so bytes already accepted by QuestDB are credited on the next replay outcome instead of disappearing.
3. **`W56-3` (Persistent writer, weekend MCX clamp, `evening.rs` `16:30` pin, `pool_supervisor` mutant kill, `chaos-nightly` `#2411` & `full-test-nightly` race fixes):** Keep a persistent `Option<OptionGreeksWriter>` on the `tv-chain-save` thread in `crates/app/src/option_chain/save.rs` (peeking 0-row minutes before creating a writer, reusing the HTTP/ILP sender across healthy minutes, dropping/recreating on error) and clamp weekend MCX `FullDay` windows to `15:45 IST`; pin `crates/app/src/contract_quality/evening.rs`'s compile-time stop assertion to `SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST` (`16:30 IST`) with boundary tests in `evening_tests.rs`; place `test_wave56_note_held_cleared_clears_registers_and_guards_depth200` in `crates/core/src/websocket/pool_supervisor/cov_part1_tests.rs` (preserving full `source_size_ratchet_guard` headroom in `pool_supervisor.rs`); add `CARGO_PROFILE_DEV_DEBUG: "0"` & `CARGO_PROFILE_TEST_DEBUG: "0"` in `.github/workflows/chaos-nightly.yml` (matching `ci.yml`/`full-test-nightly.yml`/`mutation.yml` so `smoke_test` stays `~38 MiB << 256 MiB COPY_MAX_BYTES`) and preserve `{err}` in `crates/app/src/bin/smoke_test/deploy_restore.rs::arm()`; isolate `MCX_FUTCOM_SPOT_IDS` (`crates/app/src/dhan_feed_stack.rs`) and `FAR_EXPIRY_OPTION_KEYS` (`crates/app/src/dhan_feed_stack/topup_slots.rs`) per test thread via `#[cfg(test)] thread_local!` while leaving `#[cfg(not(test))]` lock-free `ArcSwap` production paths verbatim.
4. **`W56-4` (40 GB clean-recreate runbook & ledger):** Author `docs/runbooks/ebs-clean-recreate-40gb.md` capturing all four repo-verified traps (Trap D state preservation across `spill`, `spill-hold`, `dlq`, `trading-safety.state.json`, and SEBI audit tables; Trap A `disable_api_termination = true` at `main.tf:484`; Trap C `user-data.sh.tftpl:245` deferred first-boot compose + immediate `deploy-aws.yml` dispatch; Trap B `main.tf:499` `delete_on_termination = false` orphaned 150 GB volume + rollback snapshot cleanup), 14 live `aws_instance.tv_app` TF files, `EC2_INSTANCE_ID` secret rotation, and the `2027-01-01 00:00 UTC` `budget.tf:279` `"80" -> "27"` flip; update `.claude/plans/active-plan-audit-2026-10-20.md`.
5. **`W56-5` (Audit & verification):** Complete dual hostile red-team diff audit fixes, full local + CI test/clippy/hook verification, and post-merge `chaos-nightly` + `full-test-nightly` verification.

#### Edge Cases
Unit tests installing thread-local/scoped `metrics` recorders (bypass `OnceLock` via `#[cfg(test)]`); `u64` saturation on `uncredited_landed_bytes` (`saturating_add`); `refusal_streak::reset` invoked for a different file group or non-stopped status; 0-row minute skipping writer construction while preserving DDL ensure-before-write; `OptionGreeksWriter` chunk flush at `OPTION_GREEKS_ROWS_PER_FLUSH` (`8,192` rows) and transport error mid-minute dropping poisoned writer cleanly; weekend `FullDay` MCX session (Saturday/Sunday) closing at `15:45 IST` vs weekday summer/winter evenings; `evening.rs` `may_start_run` boundaries at `16:02..16:10..16:25..16:45 IST`; `pool_supervisor::note_held_cleared` on a `MainFeed` slot sharing `global_index` with a seeded Depth200 register; `deploy_restore::arm` failing on a missing tool path or an oversized (`COPY_MAX_BYTES + 1`) tool binary; parallel `cargo test --lib` threads running `reset_ranking_daily()`, `roll_trading_day()`, `dhan_contract_universe`, `topup_slots`, and `frame_walk_accounting_tests` simultaneously without cross-thread `MCX_FUTCOM_SPOT_IDS` / `FAR_EXPIRY_OPTION_KEYS` clobbering; fresh replacement EC2 instance where `user-data.sh.tftpl:245` defers compose until `deploy-aws.yml` installs `tickvault-host` and SSM PG creds; stale `EC2_INSTANCE_ID` secret and orphaned 150 GB volume after replace.

#### Failure Modes
- If `OnceLock<metrics::Counter>` were active in `#[cfg(test)]`, the first test's noop/scoped handle would be cached across tests — prevented by `#[cfg(not(test))]` and pre-warmed in `register_drop_baseline`.
- If `offload_flush_retry_guard.rs` matched metric strings inside comments, deleting counter increments could slip past CI — prevented by stripping Rust comments and pinning both `self.counters.flush_retries*.increment(1)` and `*SinkCounters::new`.
- If a persistent `OptionGreeksWriter` retains a broken HTTP/ILP buffer or closed connection across retries, subsequent minutes could stall — prevented by clearing the cached writer on error and falling back to existing `MINUTES_KEPT` retry semantics.
- If `refusal_streak::reset` dropped `pending.landed_this_round`, `bytes_replayed` accounting would silently drift below actual QuestDB-landed bytes — prevented by carrying `landed_this_round` into `uncredited_landed_bytes`.
- If `chaos-nightly.yml` compiles `smoke_test` with full DWARF debuginfo (`> 256 MiB`), `deploy_restore::arm` rejects it at `COPY_MAX_BYTES` (`256 MiB`) — prevented by matching `CARGO_PROFILE_{DEV,TEST}_DEBUG: "0"` in `chaos-nightly.yml` and surfacing the exact IO error in `deploy_restore::arm`.
- If parallel `cargo test --lib` threads share process-global `MCX_FUTCOM_SPOT_IDS` / `FAR_EXPIRY_OPTION_KEYS`, concurrent `reset_ranking_daily()` / `roll_trading_day()` / `dhan_contract_universe` tests clear another test's active set mid-assertion — prevented by `#[cfg(test)] thread_local!` isolation while keeping `#[cfg(not(test))]` production statics untouched.
- During live 40 GB clean-recreate, skipping Pre-Flight (Trap D) risks losing unarchived local files in `spill`, `spill-hold`, or `dlq`, skipping Step 1 (Trap A) fails `terraform apply` with `OperationNotPermitted`, skipping Step 3 (Trap C) leaves QuestDB down on the fresh box, and skipping Step 4 (Trap B) leaves `~$13.68/mo` + `~$7.50/mo` in orphaned EBS/snapshot billing — all explicitly gated in `docs/runbooks/ebs-clean-recreate-40gb.md`.

#### Test Plan
Targeted unit/regression tests across `tickvault-storage` (`tick_persistence::note_non_finite_optional_price`, `tick_spill_replay::refusal_streak`, `tests/offload_flush_retry_guard.rs`), `tickvault-app` (`option_chain::save` writer reuse / 0-row skip / chunk-flush / error-reset / MCX weekend clamp, `contract_quality::evening` `16:30` stop-window boundaries in `evening_tests.rs`, `smoke_test::deploy_restore::tests::test_wave56_arm_reports_restore_tool_io_cause_on_oversized_or_missing_tool`, `frame_walk_accounting_tests::test_set_mcx_futcom_spot_ids_records_futcom_and_excludes_optfut`, `topup_slots::tests::test_reset_ranking_daily_clears_mcx_futcom_spot_ids`, `topup_slots::tests::test_set_far_expiry_option_keys_and_is_far_expiry_option_key`, `wave53_quote73_hardening_tests`, `ensure_ddl_boot_wiring_guard`), `tickvault-core` (`pool_supervisor::tests::test_wave56_note_held_cleared_clears_registers_and_guards_depth200` in `cov_part1_tests.rs`), and `tickvault-common` (`source_size_ratchet_guard`, `runbook_cross_link_guard`, `shell_budget_guard`, `github_workflow_guard`, `wave45_assurance_guard`, Wave 46/47/52/53/54 guards), plus `cargo clippy --workspace --all-targets -- -D warnings`, `.claude/hooks/{plan-gate,per-item-guarantee-check,pub-fn-test-guard,test-count-guard}.sh`, dual hostile red-team diff audit, and post-merge live `chaos-nightly` + `full-test-nightly` verification.

#### Rollback
Single `git revert` restores `main @ a17465f` cleanly with zero QuestDB schema, S3, or Terraform state changes. For any future out-of-band execution of `docs/runbooks/ebs-clean-recreate-40gb.md`, retaining `<OLD_VOL_ID>` (`delete_on_termination = false`) and the pre-downsize rollback snapshot until Step 3 passes allows full disk rollback outside market hours.

#### Observability
Preserves all 10 free-tier CloudWatch alarms, all 3 EMF gauges, all 21 free sparse coded-error log filters, and `$0` Grafana Cloud PDC panels completely unchanged (`ZERO` new alarms, metric names, labels, filters, or Telegram pages). Existing counters (`tv_tick_flush_retries_total`, `tv_tick_flush_retries_skipped_total`, `tv_depth_flush_retries_total`, `tv_depth_flush_retries_skipped_total`, `tv_tick_optional_price_dropped_total`) keep identical names/labels while eliminating registry lookup overhead; `SpillReplayOutcome.bytes_replayed` becomes strictly accurate across `refusal_streak::reset`.

#### Wave 56 Merged Status Ledger (`2026-12-30`)
- **PR `#2435` (`d6ef761630d9f2337afa193812ca3dd170ebd54b`, MERGED `2026-12-30T17:52:46Z`):** 15 files (`+1,148 / -100`), `21/21` runnable CI green on first push, auto-closed Issue `#2434` (`nightly regression: full-workspace tests failing`).
- **Post-merge `main @ d6ef761` verified GREEN:**
  - `Mutation Testing` (`52806924389`): **`completed/success`** (`16/16` shards, `0` surviving mutants).
  - `full-test-nightly` (`52807020433`): **`completed/success`** (`test` + `Test (aarch64-musl)` both green across all `24,152` tests).
  - `Secret Scan` (`52806924326`) & `deploy-aws` (`52806924338`): **`completed/success`**.

---

### Wave 57 — `auto_restore` `.restore-lock` AB-BA Deadlock Fix (`#2411`) & `downsize-instance.yml` Rollback Snapshot Reuse (`2026-12-30`)

#### 9-Box Plan

| # | Box | Wave 57 Specification |
|---|---|---|
| 1 | Goal | Fix the real production 60-minute AB-BA `.restore-lock` deadlock between `tickvault-restore.service` (`--auto-restore`) and deploy rollback (`--restore-deploy`) caught live by `chaos-nightly` run `52807015486` (`#2411`), and harden `.github/workflows/downsize-instance.yml` Step 4 (snapshot step) to reuse recent (`<= 6h` and strictly after `LaunchTime`) `completed`/`pending` rollback snapshots on an already-stopped root volume with live `Progress %` logging and `~80 min` wait budget |
| 2 | Scope | `crates/app/src/bin/smoke_test/auto_restore.rs`, `crates/app/src/bin/smoke_test/deploy_restore.rs`, `.github/workflows/downsize-instance.yml`, `.claude/hooks/.test-count-baseline`, and `.claude/plans/active-plan-audit-2026-10-20.md` |
| 3 | Non-Goals | Zero changes to WebSocket subscription scope, Quote 73 pause flags, `deploy/aws/terraform/`, `budget.tf`, `Cargo.toml` / `Cargo.lock`, `brutex/`, frozen §28 `crates/trading/src/{indicator,strategy}/`, QuestDB schemas, or CloudWatch alarms/metric filters/EMF names |
| 4 | Dependencies / Sacred Locks | Builds cleanly on `main @ d6ef761` (Wave 56 PR `#2435`); preserves `[strategy] dry_run = true`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `shell_budget_guard` (`downsize-instance.yml <= 417` run lines, SSM payload `3,416` bytes untouched), `github_workflow_guard`, `wave54_quote73_infra_guard`, and all Wave 45–56 locks |
| 5 | Complexity / O(1) Budget | Strictly cold-path deploy/recovery tooling (zero hot-path impact); `wait_out_young_deploy` polls lock-free in O(1) per 5s tick and acquires `.restore-lock` only once `install_age_secs >= INSTALL_SECS`, with a post-lock TOCTOU re-check |
| 6 | Failure Modes | Holding `.restore-lock` across `INSTALL_SECS` (`3600s`) deadlocks `--restore-deploy` for a full hour on any crash-looping deploy (proven live in `chaos-nightly` `52807015486`); TOCTOU race if a brand-new deploy starts between `wait_out_young_deploy` and `try_one_at_a_time` (prevented by dropping `_held` and looping if `install_age_secs < INSTALL_SECS` under lock); reusing a stale snapshot from an earlier trading day or same-day reboot (prevented by requiring `initial_state == stopped`, exact `volume-id=$VOL`, tag `Name=tv-prod-pre-downsize-rollback`, and `StartTime >= max(6 hours ago, LaunchTime)`) |
| 7 | Rollback | Single PR revert (`git revert`) restores `main @ d6ef761` cleanly with zero database, Terraform, or S3 changes |
| 8 | Verification | `cargo test -p tickvault-app --bin smoke_test deploy_restore` (33/33 including `test_wave57_auto_restore_young_deploy_wait_does_not_block_deploy_restore`), `shell_budget_guard`, `github_workflow_guard`, `wave45_assurance_guard`, `wave54_quote73_infra_guard`, `cargo clippy --workspace --all-targets -- -D warnings`, `.claude/hooks/*.sh`, dual red-team audit, and post-merge live `chaos-nightly` (`#2411`) + `downsize-instance.yml` (`r8g.large -> t4g.large`) runs |
| 9 | Status | `IN_PROGRESS on branch fix/wave57-auto-restore-deadlock-and-snapshot-reuse` |

#### Granular Wave 57 Checklist

- [x] W57-1 `auto_restore` `.restore-lock` AB-BA Deadlock Fix (`crates/app/src/bin/smoke_test/{auto_restore,deploy_restore}.rs`): split lock-free `wait_out_young_deploy` + `acquire_lock_after_young_deploy` (with post-lock TOCTOU re-check) before `try_one_at_a_time`, eliminating the 60-minute deadlock between `tickvault-restore.service` (`--auto-restore`) and `--restore-deploy` caught live in `chaos-nightly` `52807015486`; add `test_wave57_auto_restore_young_deploy_wait_does_not_block_deploy_restore`
- [x] W57-2 `downsize-instance.yml` Rollback Snapshot Reuse & Live Progress (`.github/workflows/downsize-instance.yml`): reuse any recent (`<= 6h` and strictly after EC2 `LaunchTime`) `completed` or `pending` `tv-prod-pre-downsize-rollback` snapshot on the exact root volume when `initial_state == stopped`, log live `State Progress` on every poll round, and extend the snapshot wait loop to `8x` (`~80 min` within `timeout-minutes: 120`) while staying within the `417`-line `shell_budget_guard` ceiling
- [x] W57-3 Plan Ledger, Baseline Ratchet & Verification (`.claude/plans/active-plan-audit-2026-10-20.md`, `.claude/hooks/.test-count-baseline`): record Wave 56 PR `#2435` merged proof, add Wave 57 plan/guarantees, ratchet `.test-count-baseline` (`24152 -> 24153`), run full verification + dual red-team audit, merge green, and execute post-merge live `chaos-nightly` + `downsize-instance.yml`

#### Honest Per-Item Guarantee Rows (per `.claude/rules/project/per-wave-guarantee-matrix.md`)

| Item | Verified inside tested envelope | Honest limit / non-claim |
|---|---|---|
| `W57-1` `auto_restore` Deadlock Fix (`#2411`) | `smoke_test::deploy_restore` (`33/33` tests) proves (a) `.restore-lock` remains unlocked during the young-deploy wait loop so `--restore-deploy` succeeds immediately (`test_wave57_auto_restore_young_deploy_wait_does_not_block_deploy_restore`), and (b) concurrent restores after `INSTALL_SECS` still fail closed (`test_wave45_crossverify_coverage_lift_and_smoke_test_bounded_restore`) | End-to-end Ubuntu systemd `OnFailure=` + `--restore-deploy` verification is proven on the GitHub Actions `chaos-nightly` runner post-merge |
| `W57-2` `downsize-instance.yml` Snapshot Reuse & Live Progress | `shell_budget_guard`, `github_workflow_guard`, `wave54_quote73_infra_guard`, and `aws_infra_wiring` pass with zero shell-budget or SSM-payload growth; JMESPath `StartTime>='$SINCE'` + `initial_state == stopped` guard prevents reusing snapshots across trading sessions | Actual AWS EBS snapshot reuse and `r8g.large -> t4g.large` + `QDB_MEM_LIMIT=3g` execution are proven live via `workflow_dispatch` on `main` post-merge |
| `W57-3` Plan Ledger, Ratchet & Audit | `.claude/hooks/{plan-gate,per-item-guarantee-check,pub-fn-test-guard,test-count-guard,banned-pattern-scanner,dedup-latency-scanner}.sh` and workspace `clippy -D warnings` pass locally | Does not replace post-merge live AWS and `chaos-nightly` runner execution |

#### Design
1. **`W57-1` (`auto_restore.rs` + `deploy_restore.rs`):** Move the read-only `install_age_secs < INSTALL_SECS` polling loop into `wait_out_young_deploy` outside `.restore-lock`, wrap acquisition in `acquire_lock_after_young_deploy` (which drops `_held` and re-enters `wait_out_young_deploy` if a fresh deploy began right before `try_one_at_a_time`), and re-check `unit.gave_up()` / `unit_file != "disabled"` inside `auto_restore_locked` under the lock.
2. **`W57-2` (`downsize-instance.yml`):** When `initial_state == stopped`, probe `aws ec2 describe-snapshots` (`completed` first, then `pending`) matching `volume-id=$VOL`, `tag:Name=tv-prod-pre-downsize-rollback`, and `StartTime >= 6 hours ago`; reuse matching `SNAP_ID` instead of creating duplicate snapshots on retry, emit live `State Progress` on every 10-min poll round, and loop `1..8` (`~80 min`) inside `timeout-minutes: 120`, while folding multi-line continuations so total run lines stay `<= 417`.

#### Edge Cases
Crash loop immediately after deploy (`age = 0s`); deploy recovers app during `wait_out_young_deploy` (`auto_restore` exits `0` without touching `systemctl`); brand-new deploy begins between `wait_out_young_deploy` and `try_one_at_a_time` (TOCTOU loop drops lock and waits); concurrent `--auto-restore` after `INSTALL_SECS` (fails closed `"another restore is already running"`); `describe-snapshots` returns empty/`None` (falls through cleanly to `create-snapshot`); box was `running` at workflow start (never reuses an older snapshot, always snapshots freshly stopped volume).

#### Failure Modes
- Without `wait_out_young_deploy` outside `.restore-lock`, every crash-looping deploy deadlocks `--restore-deploy` for 60 minutes (live-proven in `chaos-nightly` `52807015486`).
- Without `initial_state == stopped` + `6 hours ago` cutoff, snapshot reuse could pick a pre-session snapshot; both checks gate reuse strictly.

#### Test Plan
`cargo test -p tickvault-app --bin smoke_test deploy_restore`, `cargo test -p tickvault-common --test shell_budget_guard --test github_workflow_guard --test wave45_assurance_guard --test wave54_quote73_infra_guard --test aws_infra_wiring --test rust_only_guard`, `cargo clippy --workspace --all-targets -- -D warnings`, all `.claude/hooks/*.sh`, and post-merge live `chaos-nightly` + `downsize-instance.yml`.

#### Rollback
Single `git revert` restores `main @ d6ef761` cleanly.

#### Observability
Zero new CloudWatch alarms, EMF metrics, or log filters; `downsize-instance.yml` adds live `State`/`Progress` stdout diagnostics on snapshot wait rounds.

---

### Wave 58 — O(1) Hot-Path, Quote 73 Readiness & Safety-Net Hardening (`2026-12-31`)

Status of this wave: `IN_PROGRESS` on branch `fix/wave58-o1-quote73-safety-hardening` branched from `main @ a60bb14` (Wave 57 PR `#2436`). Cross-references `.claude/rules/project/per-wave-guarantee-matrix.md` (all 15-row Guarantee Matrix and 7-row Resilience Demand Matrix invariants apply to every lane, verified inside the tested envelope with ratcheted regression coverage; honest non-claim: live AWS Lambda invocations, GitHub Actions ASan/TSan/nightly runs, and production runtime behavior remain verified post-merge).

Modified crates covered across Wave 58: `tickvault-core` (`crates/core/src/pipeline/tick_gap_detector.rs`), `tickvault-storage` (`crates/storage`), `tickvault-app` (`crates/app`), `tickvault-api` (`crates/api`, including `crates/api/src/api_metrics.rs`), `tickvault-aws-lambdas` (`crates/aws-lambdas`), and `tickvault-common` (`crates/common`).

#### 9-Box Plan

| # | Box | Wave 58 Specification |
|---|---|---|
| 1 | Goal | Eliminate the daily `08:45 IST` false-SOS page in `market_open_readiness` after Wave 54's Quote 73 3-gauge EMF cap while catching both unbooted apps and persistently disconnected QuestDB (`$0.00` extra AWS cost), harden `.github/workflows/safety.yml` against ASan 16 GiB runner OOM kills (`exit code 143`) and TSan timeouts, fix `.github/workflows/dep-freshness-nightly.yml` `#2404` stale-run re-flagging, `mutation` `schedule` vs `push` separation, and safe green auto-close within the 47-line shell budget, and deliver Wave 58 O(1) / Quote 73 / safety hardening across `tickvault-core`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, `tickvault-aws-lambdas`, and `tickvault-common` |
| 2 | Scope | `tickvault-core` (`crates/core/src/pipeline/tick_gap_detector.rs`), `tickvault-storage` (`crates/storage`), `tickvault-app` (`crates/app`), `tickvault-api` (`crates/api`, including `crates/api/src/api_metrics.rs`), `tickvault-aws-lambdas` (`crates/aws-lambdas/src/market_open_readiness.rs`), `tickvault-common` (`crates/common/tests/wave54_quote73_infra_guard.rs`), `deploy/aws/terraform/market-open-readiness-lambda.tf`, `.github/workflows/safety.yml`, `.github/workflows/dep-freshness-nightly.yml`, and `.claude/plans/active-plan-audit-2026-10-20.md` |
| 3 | Non-Goals | Zero changes to `deploy/aws/terraform/budget.tf` (stays `"80"` through Dec 31, 2026), `deploy/aws/cloudwatch-agent.json` (stays at exact 3 EMF gauges), `Cargo.toml` / `Cargo.lock`, `brutex/`, frozen §28 `crates/trading/src/{indicator,strategy}/`, WebSocket subscription scope, or Quote 73 trading/pause locks |
| 4 | Dependencies / Sacred Locks | Builds cleanly on `main @ a60bb14` (Wave 57 PR `#2436`); preserves `[strategy] dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, exact 10 Free-Tier CloudWatch alarms and 3 EMF gauges, `shell_budget_guard` (`safety.yml <= 410`, `dep-freshness-nightly.yml <= 47`), `wave42_ci_and_hooks_guard` (`.created_at` filter), `wave44_assurance_guard`, `github_workflow_guard`, `host_tuning_boot_wiring_guard` (`08:25 IST` floor), and `boot_completed_metric_guard` |
| 5 | Complexity / O(1) Budget | Strictly O(1) zero-allocation statistic dispatch and datapoint health check in `market_open_readiness::{boot_metric_stat, boot_metric_healthy}`; O(1) pre-resolved `OnceLock` metric handles in `crates/api/src/api_metrics.rs` and `crates/storage` / `crates/app`; O(1) `tick_gap_detector.rs` GIFTNIFTY exemption; zero `run:` shell line growth in `safety.yml` (env-only) and `dep-freshness-nightly.yml` (47/47 lines) |
| 6 | Failure Modes | `market_open_readiness` querying retired `tv_boot_completed` (0 datapoints -> daily `08:45 IST` false SOS), querying `tv_questdb_disconnected_seconds` with `Maximum` (`0.0` when healthy -> daily false SOS), or using `SampleCount` (would treat persistently disconnected `> 0.0` QuestDB as healthy); ASan 4-way `-Z build-std` parallel linking exhausting 16 GiB RAM (`exit 143`) or TSan proptests timing out at 260m; `dep-freshness-nightly.yml` letting a diff-only `mutation` `push` run mask a failed weekly `schedule` sweep or auto-closing `#2404` 24h after an unresolved weekly failure |
| 7 | Rollback | Single `git revert` cleanly restores `main @ a60bb14` with zero QuestDB schema, S3, or AWS billing-ceiling changes |
| 8 | Verification | `cargo test -p tickvault-aws-lambdas`, `cargo test -p tickvault-common --test wave54_quote73_infra_guard --test shell_budget_guard --test wave42_ci_and_hooks_guard --test wave44_assurance_guard --test cloudwatch_app_alarms_wiring --test github_workflow_guard --test aws_alarm_semantics_guard`, `cargo clippy -p tickvault-aws-lambdas --all-targets -- -D warnings`, workspace crate tests/clippy across `tickvault-core`, `tickvault-storage`, `tickvault-app`, `tickvault-api`, and `.claude/hooks/{plan-gate,per-item-guarantee-check,plan-verify,pub-fn-test-guard}.sh` |
| 9 | Status | `IN_PROGRESS on branch fix/wave58-o1-quote73-safety-hardening` |

#### Granular Wave 58 Checklist

- [x] W58-1 O(1) Hot-Path & Resilience Hardening (`tickvault-storage`, `crates/storage`): pre-resolve `metrics::Counter` / `metrics::Gauge` handles across `copy_decisions.rs`, `seal_writer_loop.rs`, `seal_writer_task.rs`, and `wal_worker_watch.rs`, skip `block_in_place` when seal replay cycles are idle/paced (`seal_absorption.rs`, `seal_writer_loop.rs`, `seal_writer_runner.rs`, `seal_writer_task.rs`), tighten `opt_price` boundary validation and auxiliary-row `TICK-CONSERVE-01` accounting (`tick_conservation_ledger.rs`, `tick_persistence.rs`, `tick_stage.rs`, `tick_stage_raw.rs`), and narrow `order_records_drill.rs` last-drill read to `DESC LIMIT 1`
  - Files: `crates/storage/src/copy_decisions.rs`, `crates/storage/src/copy_decisions_tests.rs`, `crates/storage/src/partition_archive/order_records_drill.rs`, `crates/storage/src/partition_archive/stub_integration_tests/order_records_stub_tests.rs`, `crates/storage/src/seal_absorption.rs`, `crates/storage/src/seal_dlq.rs`, `crates/storage/src/seal_spill.rs`, `crates/storage/src/seal_writer_loop.rs`, `crates/storage/src/seal_writer_runner.rs`, `crates/storage/src/seal_writer_task.rs`, `crates/storage/src/tick_conservation_ledger.rs`, `crates/storage/src/tick_persistence.rs`, `crates/storage/src/tick_row_identity_tests.rs`, `crates/storage/src/tick_stage.rs`, `crates/storage/src/tick_stage_raw.rs`, `crates/storage/src/tick_stage_raw_tests.rs`, `crates/storage/src/tick_stage_tests.rs`, `crates/storage/src/wal_worker_watch.rs`, `crates/storage/tests/pf4_drain_never_encodes_guard.rs`, `crates/storage/tests/fixtures/pf4_golden/heavy_publishes.golden`, `crates/storage/tests/fixtures/pf4_golden/light_seed_1.golden`, `crates/storage/tests/fixtures/pf4_golden/light_seed_2.golden`, `crates/storage/tests/fixtures/pf4_golden/light_seed_3.golden`
  - Tests: `test_decision_files_pre_resolves_counters_and_records_verdicts_and_holes`, `test_last_drill_pass_parses_single_row_desc_limit_1_timestamp`, `test_has_pending_sync_tracks_spill_and_dlq`, `test_seal_loop_counters_pre_resolves_once_and_emits_all_cycle_and_replay_series`, `test_run_cycle_with_replay_skips_block_in_place_when_idle_or_paced`, `test_replay_catch_up_budget_zero_caps_catch_up_to_one_step`, `test_try_run_non_blocking_cycle_with_replay_handles_idle_paced_and_blocking`, `test_drain_cap_saturated_caches_counter_handle_per_pipeline`, `test_step_may_block_is_conservative_for_all_blocking_conditions`, `test_with_thread_not_landed_count_isolates_current_thread`, `test_opt_price_rejects_negative_and_non_finite_boundaries`, `test_tick_conserve_01_aux_rows_never_inflate_not_landed_rows`, `test_raw_tick_opt_price_rejects_negative_and_non_finite_boundaries`, `test_aux_total_tracks_refused_and_cleared_aux_rows`, `test_encode_counted_by_class_isolates_aux_from_not_landed_rows`, `test_publish_caches_queue_bytes_gauge_handle_across_calls`
- [x] W58-2 App & Core Quote 73, O(1) Metrics & Runtime Hardening (`tickvault-core`, `crates/core/src/pipeline/tick_gap_detector.rs`, `tickvault-app`, `crates/app`): exempt `GIFTNIFTY` (`IDX_I`) from never-ticked silence alarms and premarket bar checks (`crates/core/src/pipeline/tick_gap_detector.rs`, `silence_sweep.rs`, `premarket/last_prices.rs`), align `disk_pressure_boot.rs`, `feed_scoreboard_boot.rs`, `tick_conservation.rs`, and `ws_connection_rollup.rs` stop deadlines with Quote 73 MCX pause flags, release `.restore-lock` during `auto_restore` wait before re-acquiring for start (`auto_restore.rs`, `deploy_restore.rs`), share/cap spot-price and order-audit HTTP clients with `ts` partition pruning (`dhan_contract_universe.rs`, `order_observability.rs`, `tick_conservation/restart_rows.rs`), skip paused `NSE_EQ` overnight price lookups (`overnight_changes/job.rs`), and pre-resolve order hot-path metrics (`dhan_order_push_observability.rs`, `order_runtime.rs`)
  - Files: `crates/core/src/pipeline/tick_gap_detector.rs`, `crates/app/src/bin/smoke_test/auto_restore.rs`, `crates/app/src/bin/smoke_test/deploy_restore.rs`, `crates/app/src/dhan_contract_universe.rs`, `crates/app/src/dhan_feed_stack/silence_sweep.rs`, `crates/app/src/dhan_order_push_observability.rs`, `crates/app/src/disk_pressure_boot.rs`, `crates/app/src/feed_scoreboard_boot.rs`, `crates/app/src/order_observability.rs`, `crates/app/src/order_runtime.rs`, `crates/app/src/overnight_changes/job.rs`, `crates/app/src/overnight_changes/job_tests.rs`, `crates/app/src/premarket/last_prices.rs`, `crates/app/src/premarket/last_prices_tests.rs`, `crates/app/src/tick_conservation.rs`, `crates/app/src/tick_conservation/restart_rows.rs`, `crates/app/src/ws_connection_rollup.rs`
  - Tests: `test_wave58_giftnifty_idx_i_exempt_from_never_ticked_alarm`, `test_wave58_start_again_releases_lock_during_wait_and_reacquires_for_start`, `test_wave58_start_again_self_recovery_and_new_deploy_during_wait_return_ok`, `test_wave58_spot_price_client_shared_and_response_capped`, `test_wave58_giftnifty_and_far_expiry_leaps_excluded_from_alarm_and_reconcile_missing`, `test_wave58_dhan_order_push_status_counters_emit_under_local_recorder`, `test_wave58_projection_daily_stop_scales_with_mcx_flag`, `test_wave58_scoreboard_trigger_auto_stop_threshold_scales_with_mcx_flag`, `test_wave58_order_audit_db_count_sql_prunes_ts_partition_and_reuses_client`, `test_wave58_book_state_pre_resolved_metrics_emit_under_local_recorder`, `test_wave58_try_prices_skips_cleanly_when_nse_equities_paused`, `test_wave58_giftnifty_idx_i_exempt_from_last_prices_bar_check_but_same_id_on_nse_eq_is_not`, `test_wave58_recheck_cutoff_and_window_scale_with_mcx_flag`, `test_wave58_day_row_missing_sql_prunes_ts_partitions`, `test_wave58_rollup_retry_deadline_scales_with_mcx_flag`
- [x] W58-3 API Safety, O(1) Metrics & Single-Flight Hardening (`tickvault-api`, `crates/api`, including `crates/api/src/api_metrics.rs`): add pre-resolved `OnceLock` API metrics in `crates/api/src/api_metrics.rs` (wired through `lib.rs`, `middleware.rs`, `public_guard.rs`, and cached handlers), enforce bounded single-flight lock timeouts with cached fallback / `503` busy responses (`response_cache.rs`, `board.rs`, `fno_stocks.rs`, `speed_health.rs`, `stats.rs`), skip QuestDB queries cleanly when `NSE_EQ` is Quote 73 paused (`fno_stocks.rs`), and pre-resolve `speed_health` superseded columns and `fno_stocks` sorted IDs CSV
  - Files: `crates/api/src/api_metrics.rs`, `crates/api/src/lib.rs`, `crates/api/src/middleware.rs`, `crates/api/src/public_guard.rs`, `crates/api/src/response_cache.rs`, `crates/api/src/handlers/board.rs`, `crates/api/src/handlers/fno_stocks.rs`, `crates/api/src/handlers/official_close.rs`, `crates/api/src/handlers/overnight_view.rs`, `crates/api/src/handlers/quote.rs`, `crates/api/src/handlers/speed_health.rs`, `crates/api/src/handlers/stats.rs`, `crates/api/src/handlers/stock_movers.rs`
  - Tests: `test_method_index_status_index_record_request_duration_ms`, `test_auth_failed_counter_and_inc_cache_hit`, `test_wave58_board_data_lock_timeout_returns_503_and_cached_fallback`, `test_wave58_sorted_ids_csv_precomputed_and_decimal_edges`, `test_wave58_quote73_nse_equities_paused_skips_questdb_and_caches_empty`, `test_wave58_fno_stocks_lock_timeout_returns_503_and_cached_fallback`, `test_wave58_speed_health_lock_timeout_returns_503_and_cached_fallback`, `test_wave58_superseded_pre_resolved_columns_zero_alloc`, `test_wave58_get_stats_lock_timeout_returns_503_and_cached_fallback`, `test_wave58_rate_limit_counters_match_local_recorder`, `test_single_flight_busy_response`
- [x] W58-4 `08:45 IST` Readiness False-SOS Fix, Safety ASan/TSan & `#2404` Auto-Close Hardening (`tickvault-aws-lambdas`, `tickvault-common`, Terraform & workflows): repoint `BOOT_METRIC_NAME` to Quote 73 EMF-shipped `tv_questdb_disconnected_seconds` (`$0.00` extra cost), select `Minimum` in `boot_metric_stat()` (`Maximum` for `tv_boot_completed`) and verify datapoint health in `boot_metric_healthy()` (finite `== 0.0` for health gauges, `>= 1.0` for `tv_boot_completed`) so both unbooted apps and persistently disconnected QuestDB page, pin Terraform-to-EMF and `boot_metric_stat`/`boot_metric_healthy` lockstep in `wave54_quote73_infra_guard.rs`, add `CARGO_BUILD_JOBS="2"` & `PROPTEST_CASES="32"` (`tsan` `330m`) to `safety.yml` with zero `run:` line growth, and harden `dep-freshness-nightly.yml` `report_red_lanes` to track `mutation` `schedule` and `push` separately (`per_page=1`), keep issues open while any track's latest run is red (`/tmp/any-red.md`), and auto-close only when every track is green within 47 `run:` lines
  - Files: `deploy/aws/terraform/market-open-readiness-lambda.tf`, `crates/aws-lambdas/src/market_open_readiness.rs`, `.github/workflows/safety.yml`, `.github/workflows/dep-freshness-nightly.yml`, `crates/common/tests/wave54_quote73_infra_guard.rs`, `.claude/plans/active-plan-audit-2026-10-20.md`
  - Tests: `test_boot_metric_stat_uses_minimum_for_health_gauge_and_maximum_for_boot_completed`, `test_boot_metric_healthy_handles_boot_completed_and_disconnected_seconds`, `test_wave58_market_open_readiness_boot_metric_is_shipped_by_emf`

#### Honest Per-Item Guarantee Rows (per `.claude/rules/project/per-wave-guarantee-matrix.md`)

| Item | Verified inside tested envelope | Honest limit / non-claim |
|---|---|---|
| `W58-1` (`tickvault-storage`) | Unit, golden, and guard tests verify pre-resolved counter/gauge handles, non-blocking idle/paced replay cycles, `opt_price` boundary checks, aux-row `TICK-CONSERVE-01` isolation, and `DESC LIMIT 1` drill queries | Does not claim zero undiscovered storage bugs outside the tested envelope or substitute for live QuestDB production telemetry |
| `W58-2` (`tickvault-core`, `tickvault-app`) | Unit tests across `tick_gap_detector.rs`, `silence_sweep.rs`, `last_prices.rs`, `auto_restore.rs`/`deploy_restore.rs`, Quote 73 MCX-flag stop-deadline modules, and pre-resolved order metrics pass inside the tested envelope | Does not replace live NSE/MCX session telemetry or Ubuntu systemd chaos runs executed post-merge |
| `W58-3` (`tickvault-api`, `api_metrics.rs`) | Unit tests prove O(1) `api_metrics.rs` handles under local recorders, single-flight timeout `503` / cached fallback across `board`/`fno_stocks`/`speed_health`/`stats`, and Quote 73 `NSE_EQ`-paused short-circuit | Live request tail latency under real portal traffic is measured in production rather than synthetic unit tests |
| `W58-4` Readiness Lambda, `safety.yml`, `dep-freshness-nightly.yml` & EMF Lockstep Guard | `tickvault-aws-lambdas` unit tests prove `boot_metric_stat` selects `Minimum` for health gauges (`Maximum` for `tv_boot_completed`) and `boot_metric_healthy` rejects empty, `NaN`, negative, and persistently disconnected (`> 0.0`) datapoints; `wave54_quote73_infra_guard` proves `BOOT_METRIC_NAME` is in `cloudwatch-agent.json` EMF `metric_selectors` and pinned to `boot_metric_stat` + `boot_metric_healthy`; `shell_budget_guard`, `wave42_ci_and_hooks_guard`, `wave44_assurance_guard`, `github_workflow_guard`, `cloudwatch_app_alarms_wiring`, and `aws_alarm_semantics_guard` pass | Live `08:45 IST` Lambda `GetMetricData` execution against AWS CloudWatch, live weekly `safety.yml` ASan/TSan runner memory/duration, and live nightly `#2404` auto-close are observed post-merge/deploy |

#### Design
1. **Daily `08:45 IST` readiness fix (`tickvault-aws-lambdas`, `tickvault-common`, Terraform):** Point `deploy/aws/terraform/market-open-readiness-lambda.tf` `BOOT_METRIC_NAME` and `crates/aws-lambdas/src/market_open_readiness.rs` `DEFAULT_BOOT_METRIC_NAME` to `tv_questdb_disconnected_seconds` (already shipped every 60s under `Tickvault/Prod`, `host=tickvault-prod` by Quote 73's 3-gauge `deploy/aws/cloudwatch-agent.json` at `$0.00` extra cost). Introduce pure `pub fn boot_metric_stat(metric_name: &str) -> &'static str` returning `"Maximum"` for `"tv_boot_completed"` and `"Minimum"` otherwise, plus `pub fn boot_metric_healthy(metric_name: &str, values: &[f64]) -> bool` requiring a finite `>= 1.0` for `"tv_boot_completed"` and a finite `== 0.0` for health gauges, wired into `boot_metric_seen`. Lock Terraform `BOOT_METRIC_NAME` against `cloudwatch-agent.json` `metric_selectors` and Rust fallback/stat/health wiring in `crates/common/tests/wave54_quote73_infra_guard.rs`.
2. **`safety.yml` ASan OOM & TSan timeout hardening:** Add `CARGO_BUILD_JOBS: "2"` and `PROPTEST_CASES: "32"` to both `sanitizer-asan` and `sanitizer-tsan` job `env:` blocks (preserving full 256 proptest cases on PR CI and `full-test-nightly`) and raise `sanitizer-tsan` `timeout-minutes` from `260` to `330` (below GitHub's 360m hard limit), adding zero lines inside any `run:` block.
3. **`dep-freshness-nightly.yml` `#2404` latest-run, event-separation & safe auto-close fix:** Track `mutation` `schedule` and `push` separately alongside the 7 other `:schedule` lanes at `per_page=1` while preserving `.created_at` filtering, record any red latest run (including `> 25h` stale weekly failures) in `/tmp/any-red.md`, look up the open `scheduled-lane-red` issue once, and close it only when BOTH `/tmp/red.md` and `/tmp/any-red.md` are empty within the 47-line `run:` budget.
4. **Core, Storage, App & API lanes (`tickvault-core`, `tickvault-storage`, `tickvault-app`, `tickvault-api`):** Apply scoped Wave 58 O(1) metric handle caching (`crates/api/src/api_metrics.rs`, storage/app counters), `crates/core/src/pipeline/tick_gap_detector.rs` GIFTNIFTY exemption, Quote 73 pause/deadline alignment, bounded API single-flight timeouts, and `.restore-lock` safety hardening under existing sacred locks and guard suites.

#### Edge Cases
- Healthy morning where `tv_questdb_disconnected_seconds == 0.0`: `Minimum` returns `0.0` -> `boot_metric_healthy` returns `true` (`READY_SILENT`), whereas `Maximum` with `>= 1.0` would false-page.
- Persistently disconnected QuestDB (`tv_questdb_disconnected_seconds` `Minimum` `15.0` across the entire 10-minute lookback): `boot_metric_healthy` returns `false` -> `NOT_BOOTED_PAGE` (whereas `SampleCount` would falsely stay silent).
- Brief startup reconnect (`&[15.0, 0.0]`): at least one finite `0.0` datapoint exists -> `boot_metric_healthy` returns `true` (`READY_SILENT`).
- Dead or unbooted app (`&[]`), `NaN`, `±inf`, or negative values (`&[-1.0]`): `boot_metric_healthy` returns `false` -> `NOT_BOOTED_PAGE`.
- Legacy/explicit override `BOOT_METRIC_NAME=tv_boot_completed`: `boot_metric_stat` returns `"Maximum"` and `boot_metric_healthy` requires finite `>= 1.0` so `0.0` is never misread as booted.
- `dep-freshness-nightly.yml` when a weekly lane (`mutation` `schedule`) failed `> 25h` ago and a fast `mutation` `push` succeeded within 25h: `mutation` `schedule` records `OLD:...` in `/tmp/any-red.md`, keeping `#2404` open without spamming duplicate comments or letting `push` mask `schedule`.
- `dep-freshness-nightly.yml` when every `(lane, event)` track's latest run on `main` is `"success"` and zero open `scheduled-lane-red` issues exist: `if [ ! -s /tmp/any-red.md ] && [ -n "$num" ]` skips `gh issue close` cleanly under `set -euo pipefail` and exits `0`.

#### Failure Modes
- Drift between `market-open-readiness-lambda.tf` `BOOT_METRIC_NAME` and `deploy/aws/cloudwatch-agent.json` `metric_selectors`: blocked at CI time by `test_wave58_market_open_readiness_boot_metric_is_shipped_by_emf`.
- Regressing `boot_metric_seen` to hardcoded `.stat("Maximum")` or bypassing `boot_metric_healthy`: blocked by `test_wave58_market_open_readiness_boot_metric_is_shipped_by_emf`, `test_boot_metric_stat_uses_minimum_for_health_gauge_and_maximum_for_boot_completed`, and `test_boot_metric_healthy_handles_boot_completed_and_disconnected_seconds`.
- Exceeding workflow shell line budgets (`safety.yml <= 410`, `dep-freshness-nightly.yml <= 47`) or regressing `.created_at` / `security-audit secret-scan` invariants: blocked by `shell_budget_guard`, `wave42_ci_and_hooks_guard`, `wave44_assurance_guard`, and `github_workflow_guard`.
- CloudWatch API probe error during `08:45 IST` check: still fails closed toward paging (`VERIFY_FAILED_PAGE`).

#### Test Plan
- `cargo test -p tickvault-aws-lambdas`
- `cargo test -p tickvault-common --test wave54_quote73_infra_guard --test shell_budget_guard --test wave42_ci_and_hooks_guard --test wave44_assurance_guard --test cloudwatch_app_alarms_wiring --test github_workflow_guard --test aws_alarm_semantics_guard`
- `cargo test -p tickvault-app --test boot_completed_metric_guard --test host_tuning_boot_wiring_guard`
- `cargo clippy -p tickvault-aws-lambdas --all-targets -- -D warnings`
- Lane test & clippy suites for `tickvault-core`, `tickvault-storage`, `tickvault-app`, and `tickvault-api` (including `crates/api/src/api_metrics.rs`), plus `.claude/hooks/{plan-gate,per-item-guarantee-check,plan-verify,pub-fn-test-guard}.sh`.

#### Rollback
Single `git revert` restores `main @ a60bb14` cleanly with zero database schema, S3, or AWS Free-Tier alarm/EMF budget changes; re-applying Terraform reverts `BOOT_METRIC_NAME` and the Lambda zip if ever required.

#### Observability
Zero new CloudWatch alarms, EMF metric names, log metric filters, or extra AWS spend (`$0.00`). Reuses the existing Quote 73 `tv_questdb_disconnected_seconds` EMF gauge (`Tickvault/Prod`, `host=tickvault-prod`) with `Minimum` + `boot_metric_healthy` for `08:45 IST` readiness verification and preserves all 10 Free-Tier alarms, 3 EMF gauges, and 21 free sparse coded-error log filters intact.
