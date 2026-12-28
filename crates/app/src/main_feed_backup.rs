//! Backup copies of the top contracts on a second main-feed socket.
//!
//! Operator, 2026-10-02 (`websocket-connection-scope-lock.md`, "2026-10-02 — A
//! BACKUP COPY OF THE TOP CONTRACTS ON A SECOND MAIN-FEED SOCKET"): when one
//! main-feed socket drops, the most important contracts must keep arriving on
//! another one, so no tick is missed for them.
//!
//! # Two halves
//!
//! **Subscribe (cold, once a day).** The contract attach dials the contracts
//! onto the four packed contract sockets; every free main-feed slot is left on
//! the SPOT socket. After the attach and its late top-up window finish, the
//! head of [`crate::dhan_contract_universe::ContractSelection::backup_rank`]
//! (option legs nearest the money) is subscribed a second time on the spot
//! socket — [`plan_backup_set`] keeps only contracts whose first copy is on a
//! contract socket, so the two copies are never on one socket, and never takes
//! more than the room that socket has left.
//!
//! **Dedup (hot, per packet).** Both copies of a packet reach the drain. The
//! WAL keeps both (capture happens at receipt, before this code). The fold and
//! the rows must see ONE: `ticks` keys on `capture_seq`, so two copies would be
//! two rows, and a stale copy arriving late would feed the fold a cumulative
//! volume that went backwards. [`BackupDedup`] keeps, per backup contract, a
//! ring of recent packet fingerprints (each with the socket it came on) and
//! the newest accepted `(cumulative volume, trade time)`. A packet
//! byte-identical to an unpaired ring entry from the OTHER socket is dropped
//! and counted; a same-socket identical repeat is a real repeat and is kept.
//! A packet older than the newest accepted that matches no such entry is KEPT
//! and counted as late when the ring still holds an older packet from the
//! other socket (audit M2, 2026-10-04): each socket is in order, so that
//! socket's copy would be in the ring, and the vendor skipped it there. When
//! the ring cannot show that (a lag past the ring, equal keys, a replayed
//! frame) the packet is dropped and counted as `older`, as before, so one
//! packet is never written twice. The fold refuses a stale cumulative for
//! volume either way. A LOWER cumulative with a trade second later than every
//! accepted one is no old copy (the counter fell, or an earlier reading was too
//! high): it is accepted and becomes the newest, so one wrong reading never
//! hides the packets after it (2026-12-24). Anything else is accepted,
//! whichever socket it came from — so when one socket is down the other's copies are
//! simply accepted.
//!
//! **A new publication.** The drain adopts it on its next frame. Contracts in
//! both the old and the new set keep their dedup state (ring and newest
//! accepted), so a truncated subscribe answer republishing the held subset
//! while both sockets already deliver does not re-accept the in-flight second
//! copies; contracts new to the set start fresh. State is carried only
//! between publications of the same IST day, because the vendor's cumulative
//! restarts each day.
//!
//! **Replay.** Each publication is also persisted ([`record_backup_set`]) into
//! a bounded HISTORY of publications (the [`BACKUP_HISTORY_DAYS`] most recent
//! IST days that have one, at most [`BACKUP_HISTORY_MAX`] entries; two days
//! until B1, 2026-11-13), so a later publication never erases the set an
//! earlier, still-unreplayed frame was deduplicated with. A frame from a day
//! the history trimmed is folded whole (both socket copies may land) and
//! counted on [`BACKUP_REPLAY_UNJUDGED_COUNTER`], never silently.
//! The WAL replay ([`ReplayBackup`]) applies to each frame the publication
//! with the greatest instant at or before the frame's receipt on the same IST
//! day, switching state exactly as the live drain does. A replayed frame
//! carries no socket, so there an identical unpaired entry from any socket
//! matches.
//!
//! # Cost
//!
//! Disabled or not yet published: one `bool` test per packet and one relaxed
//! atomic load per frame. Published: one bit test in an 8 KiB filter per tick;
//! only a filter hit (the backup set, plus ~1.5% false positives at 1,000
//! entries) pays one hash probe, and a backup contract's packet pays a
//! fingerprint over its bytes (~20 word mixes for a 162-byte Full packet) and a
//! 16-entry compare. O(1), zero allocation per packet. A new set is built by
//! the publisher, off the drain; the drain adopts it with a pointer swap,
//! copies the state of the contracts the two sets share — O(new set) hash
//! probes and slot copies, ONCE per publication (a few a day, set ≤
//! [`BACKUP_RANK_MAX`], 1,000 by default), zero allocation — and hands its
//! previous state back for the publisher to free.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};

use arc_swap::ArcSwapOption;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::tick_types::ParsedTick;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_storage::ltt_correction::{RECEIPT_FUTURE_CAP_SECS, receipt_ist_secs};

/// Longest backup ranking kept on a selection: one main-feed socket's cap. The
/// backup set itself is further bounded by config and by the room left.
pub const BACKUP_RANK_MAX: usize = 5_000;

/// Recent packet fingerprints remembered per backup contract.
pub const FINGERPRINT_RING: usize = 16;

/// Recent previous-close / open-interest fingerprints per backup contract.
pub const AUX_FINGERPRINT_RING: usize = 4;

/// Recent LATE packet fingerprints per backup contract (audit M2): kept apart
/// from the main ring so a late packet never evicts a recent entry, and so a
/// late packet both sockets deliver is still folded once.
pub const LATE_FINGERPRINT_RING: usize = 4;

/// A copy accepted from one socket counts as a backup-only arrival when the
/// other socket of the pair has delivered no frame for this long.
pub const PEER_SILENT_MILLIS: u64 = 2_000;

/// Connection indices tracked for the silence test. The global index space is
/// `MAX_TOTAL_DHAN_CONNECTIONS` (26); larger indices (and the replay marker
/// `u8::MAX`) are not tracked.
const TRACKED_CONNECTIONS: usize = 32;

/// 65,536-bit membership pre-filter (8 KiB).
const FILTER_WORDS: usize = 1_024;

/// Counter: backup-set packets dropped as a second copy (`reason` =
/// `identical`: byte-identical to a packet the other socket delivered;
/// `older`: older than the newest accepted, and the ring no longer reaches
/// back far enough to show it is not a copy).
pub const BACKUP_DUPLICATES_DROPPED_COUNTER: &str = "tv_dhan_feed_backup_duplicates_dropped_total";

/// Counter: backup-set packets older than the newest accepted (lower
/// cumulative volume, or the same volume and an earlier trade time) that match
/// no packet from the other socket while the ring still covers its place in
/// that socket's stream, so it cannot be a copy. Kept, not dropped (audit M2,
/// 2026-10-04).
pub const BACKUP_LATE_ACCEPTED_COUNTER: &str = "tv_dhan_feed_backup_late_accepted_total";

/// Counter: backup-set packets accepted from one socket while the other socket
/// of the pair had been silent for [`PEER_SILENT_MILLIS`] — ticks that arrived
/// only because the backup copy existed.
pub const BACKUP_ONLY_ARRIVALS_COUNTER: &str = "tv_dhan_feed_backup_only_arrivals_total";

/// Gauge: contracts in the backup set the drain is deduplicating.
pub const BACKUP_INSTRUMENTS_GAUGE: &str = "tv_dhan_feed_backup_instruments";

/// Counter: the once-a-day backup subscribe, by `outcome`.
pub const BACKUP_SUBSCRIBE_COUNTER: &str = "tv_dhan_feed_backup_subscribe_total";

/// What the drain does with one packet of a possibly-backed-up contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupVerdict {
    /// Not in the backup set (or the set is empty): the normal path.
    NotBackup,
    /// A backup contract's packet seen for the first time: fold and write it.
    Accept,
    /// A byte-identical copy of a packet already accepted.
    DropIdentical,
    /// Older than the newest accepted, and provably not a copy: the ring
    /// still holds the other socket's stream from before this packet, and no
    /// entry matches. Kept and folded, counted as late (audit M2). Before
    /// 2026-10-04 this was dropped, which could drop a real price the other
    /// socket never sent.
    AcceptLate,
    /// Older than the newest accepted, matching nothing, but the ring no
    /// longer reaches back to its place in the other socket's stream (a lag
    /// beyond the ring, or a replayed frame with no socket id): it may be a
    /// copy whose twin was evicted, so it is dropped and counted, as before
    /// 2026-10-04, rather than written twice.
    DropOlder,
}

impl BackupVerdict {
    /// Whether the packet must be skipped by the fold and the writers.
    #[must_use]
    pub const fn is_drop(self) -> bool {
        matches!(self, Self::DropIdentical | Self::DropOlder)
    }
}

/// Picks the backup set: the head of `ranked` whose first copy is on a
/// contract socket (`primary_elsewhere`), at most `min(top_n, room)` long.
///
/// `room` is the free room on the socket the copies go to; nothing beyond it
/// is returned, so the per-connection cap is never asked to stretch. A
/// contract not in `primary_elsewhere` is skipped rather than counted: its
/// only copy may already be on the target socket, and a second copy there
/// would be no backup. Order is preserved, so the most important come first.
/// O(ranked).
#[must_use]
pub fn plan_backup_set(
    ranked: &[SubscribeInstrument],
    primary_elsewhere: &HashSet<(u64, u8)>,
    room: usize,
    top_n: usize,
) -> Vec<SubscribeInstrument> {
    let want = top_n.min(room).min(BACKUP_RANK_MAX);
    let mut seen: HashSet<(u64, u8)> = HashSet::with_capacity(want);
    let mut out = Vec::with_capacity(want);
    for inst in ranked {
        if out.len() >= want {
            break;
        }
        // Wave 47 RT2-F3: MCX contracts must never receive backup copies on
        // NSE CAS Socket 0 or displace NSE NIFTY/BANKNIFTY backup slots.
        if inst.segment == tickvault_common::types::ExchangeSegment::McxComm {
            continue;
        }
        let key = (inst.security_id, inst.segment.binary_code());
        if primary_elsewhere.contains(&key) && seen.insert(key) {
            out.push(*inst);
        }
    }
    out
}
/// The membership half of a backup set: the pre-filter and the index. Built
/// off the drain (by the publisher) and shared read-only.
struct BackupTable {
    filter: Box<[u64; FILTER_WORDS]>,
    /// Keyed with `ahash` (as `PrevCloseStore` and the detector are): the
    /// drain probes it for every pre-filter hit. Iteration order is never
    /// relied on (plan ITEM DT, 2026-10-30).
    index: HashMap<(u64, u8), u32, ahash::RandomState>,
    len: usize,
}

impl BackupTable {
    /// Cold: allocates for the set. A repeated key is held once.
    fn build(set: &[(u64, u8)]) -> Self {
        let mut filter = Box::new([0u64; FILTER_WORDS]);
        let mut index = HashMap::with_capacity_and_hasher(set.len(), ahash::RandomState::new());
        for &(security_id, segment) in set {
            if index.contains_key(&(security_id, segment)) {
                continue;
            }
            let Ok(at) = u32::try_from(index.len()) else {
                break;
            };
            index.insert((security_id, segment), at);
            let bit = filter_bit(security_id, segment);
            if let Some(word) = filter.get_mut(bit / 64) {
                *word |= 1u64 << (bit % 64);
            }
        }
        let len = index.len();
        Self { filter, index, len }
    }
}

/// What the publisher hands the drain alongside the shared table: the
/// drain's fresh per-contract state, pre-built, and a slot the drain moves
/// its previous state into so the publisher's thread frees it, never the
/// drain.
#[derive(Default)]
struct Handoff {
    fresh_slots: Option<Vec<Slot>>,
    retired: Option<(Arc<BackupTable>, Vec<Slot>)>,
}

/// One publication.
struct Prepared {
    generation: u64,
    /// IST day of the publication instant: state carries over only between
    /// publications of one day.
    day: i64,
    table: Arc<BackupTable>,
    handoff: Mutex<Handoff>,
}

fn published() -> &'static ArcSwapOption<Prepared> {
    static SET: OnceLock<ArcSwapOption<Prepared>> = OnceLock::new();
    SET.get_or_init(ArcSwapOption::empty)
}

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Serialises the tests that publish the process-global set, so one test's
/// `on_frame` never installs another test's set mid-assertion.
#[cfg(test)]
pub(crate) static TEST_PUBLISH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Persists `set` for the WAL replay (added to the bounded publication
/// history, never overwriting an earlier publication), then publishes it to
/// the drain's dedup. Persisted FIRST: a crash between the two leaves the
/// replay a set it may not have needed (harmless), never copies it cannot
/// recognise. A failed save is counted (`outcome="persist_failed"`) and the
/// set is still published. Cold: one small file read and write off the worker.
pub async fn persist_and_publish_backup_set(
    set: &[SubscribeInstrument],
    published_at_nanos: i64,
    persist_path: &std::path::Path,
) {
    let persisted = PersistedBackupSet::from_set(set, published_at_nanos);
    let path = persist_path.to_path_buf();
    let written = tokio::task::spawn_blocking(move || record_backup_set(&path, &persisted)).await;
    let failure = match written {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(err.to_string()),
        Err(err) => Some(err.to_string()),
    };
    let failed = metrics::counter!(BACKUP_SUBSCRIBE_COUNTER, "outcome" => "persist_failed");
    failed.increment(u64::from(failure.is_some()));
    if let Some(err) = failure {
        tracing::error!(
            code = ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "backup_set_persist",
            path = %persist_path.display(),
            %err,
            "main-feed backup: the set could not be saved for the crash replay — a replay of \
             today's write-ahead log will write both copies of each backed-up packet"
        );
    }
    publish_backup_set(set, published_at_nanos);
}

/// Publishes the backup set to the drain, which adopts it on its next frame.
/// Cold: the table and the drain's fresh state are built HERE, on the
/// publisher's task, so the drain pays a pointer swap plus the carry-over of
/// the shared contracts' state. Called BEFORE the subscribe goes out (a copy
/// can then never arrive undeduplicated), and again with the held subset or
/// an empty set when the socket answers. `published_at_nanos` is the instant
/// persisted with it ([`PersistedBackupSet::published_at_nanos`]).
pub fn publish_backup_set(set: &[SubscribeInstrument], published_at_nanos: i64) {
    let keys: Vec<(u64, u8)> = set
        .iter()
        .map(|i| (i.security_id, i.segment.binary_code()))
        .collect();
    let table = Arc::new(BackupTable::build(&keys));
    let fresh_slots = if table.len == 0 {
        Vec::new()
    } else {
        vec![Slot::fresh(); table.len]
    };
    let generation = GENERATION.load(Ordering::Acquire).saturating_add(1);
    // Replacing the previous publication drops it here, on the publisher,
    // with whatever state the drain retired into it.
    published().store(Some(Arc::new(Prepared {
        generation,
        day: ist_day_of_nanos(published_at_nanos),
        table,
        handoff: Mutex::new(Handoff {
            fresh_slots: Some(fresh_slots),
            retired: None,
        }),
    })));
    GENERATION.fetch_max(generation, Ordering::Release);
}

/// The contracts of the current publication, sorted. Cold: O(set log set).
pub(crate) fn published_keys() -> Vec<(u64, u8)> {
    let mut keys: Vec<(u64, u8)> = published()
        .load_full()
        .map(|p| p.table.index.keys().copied().collect())
        .unwrap_or_default();
    keys.sort_unstable();
    keys
}

/// Per-contract dedup state, `Copy`.
#[derive(Debug, Clone, Copy, Default)]
struct Slot {
    fps: [u64; FINGERPRINT_RING],
    /// The connection each fingerprint arrived on.
    fp_conn: [u8; FINGERPRINT_RING],
    /// Bit `i`: entry `i` already had its second copy dropped.
    fp_paired: u32,
    /// Bit `i`: entry `i` holds a packet (an unwritten entry reads 0 / conn 0).
    fp_filled: u32,
    /// Cumulative volume and trade time of each entry, so a late packet can
    /// be placed against the other socket's stream (audit M2).
    fp_cum: [u32; FINGERPRINT_RING],
    fp_ltt: [u32; FINGERPRINT_RING],
    aux: [u64; AUX_FINGERPRINT_RING],
    aux_conn: [u8; AUX_FINGERPRINT_RING],
    aux_paired: u32,
    late: [u64; LATE_FINGERPRINT_RING],
    late_conn: [u8; LATE_FINGERPRINT_RING],
    late_paired: u32,
    next: u8,
    aux_next: u8,
    late_next: u8,
    has_newest: bool,
    newest_cum: u32,
    newest_ltt: u32,
    /// First trade second after today's last volume fall, and the highest
    /// cumulative before any of today's falls; `run_ltt == 0`: none today.
    run_ltt: u32,
    run_cum: u32,
    /// The first two live connections this contract arrived on; `u8::MAX`
    /// until learned.
    conn_a: u8,
    conn_b: u8,
}

impl Slot {
    fn fresh() -> Self {
        Self {
            conn_a: u8::MAX,
            conn_b: u8::MAX,
            ..Self::default()
        }
    }

    /// The other socket of this contract's pair, once both are known.
    fn peer_of(&self, conn: u8) -> Option<u8> {
        if self.conn_b == u8::MAX {
            None
        } else if conn == self.conn_a {
            Some(self.conn_b)
        } else if conn == self.conn_b {
            Some(self.conn_a)
        } else {
            None
        }
    }

    /// Whether the packet belongs before today's last volume fall: its trade
    /// second is earlier and its cumulative no higher than what was reached
    /// before the fall. Without this, a copy of such a packet lagging past the
    /// ring would read as newer than the low counter and be written twice.
    /// O(1).
    fn is_before_fall(&self, cum: u32, ltt: u32) -> bool {
        ltt < self.run_ltt && cum.wrapping_sub(self.run_cum) as i32 <= 0
    }

    /// Records that the volume fell to a packet traded at `ltt`. O(1).
    fn note_fall(&mut self, ltt: u32) {
        if self.run_ltt == 0 || self.newest_cum.wrapping_sub(self.run_cum) as i32 > 0 {
            self.run_cum = self.newest_cum;
        }
        self.run_ltt = ltt;
    }

    fn learn(&mut self, conn: u8) {
        if conn == u8::MAX {
            return;
        }
        if self.conn_a == u8::MAX {
            self.conn_a = conn;
        } else if self.conn_b == u8::MAX && conn != self.conn_a {
            self.conn_b = conn;
        }
    }
}

/// The ring entry this packet is the SECOND copy of: the same fingerprint,
/// not yet paired, from the OTHER socket. A same-socket identical repeat is a
/// real repeat and matches nothing. A replayed frame carries no connection
/// (`u8::MAX`), so on either side an unknown socket matches any socket.
/// O(ring), a constant.
#[inline]
fn second_copy_of(fps: &[u64], conns: &[u8], paired: u32, fp: u64, conn: u8) -> Option<usize> {
    fps.iter().zip(conns).enumerate().find_map(|(i, (&f, &c))| {
        let other_socket = conn == u8::MAX || c == u8::MAX || c != conn;
        (f == fp && paired & (1u32 << i) == 0 && other_socket).then_some(i)
    })
}

/// Whether a trade time is later than its own receipt allows (2026-12-24
/// audit). Such a stamp is a vendor fault or a corrupt field: the fold refuses
/// another day's, and it must not become the newest time a contract is judged
/// by, because every honest packet from both sockets then read as older and was
/// dropped until midnight, in the replay too. No receipt stamp: not judged.
/// O(1); the same answer live and in replay.
fn is_ahead_of_receipt(ltt: u32, received_at_nanos: i64) -> bool {
    received_at_nanos > 0
        && i64::from(ltt)
            > receipt_ist_secs(received_at_nanos).saturating_add(RECEIPT_FUTURE_CAP_SECS)
}

/// Whether the main ring still reaches back to `(cum, ltt)`'s place in the
/// OTHER socket's stream (audit M2, 2026-10-04).
///
/// Each socket delivers a contract's packets in order, and the ring evicts
/// oldest-arrived first. So if the ring holds an other-socket entry strictly
/// older than this packet, every packet that socket sent after that entry,
/// this packet's copy included, is still in the ring: a late packet matching
/// none of them is not a copy. Equal keys, a replayed frame (no socket id) or
/// no other-socket entry cannot be decided and return `false`. Serial-number
/// compare on the cumulative, as in `admit_tick`. After a volume fall a lower
/// cumulative alone no longer means older, so the entry must not have traded
/// later either. O(`FINGERPRINT_RING`), zero allocation.
fn ring_covers(slot: &Slot, cum: u32, ltt: u32, conn: u8) -> bool {
    if conn == u8::MAX {
        return false;
    }
    let ltt_day = (ltt > 0).then(|| crate::spot_price_store::ist_day_of(ltt));
    (0..FINGERPRINT_RING).any(|i| {
        if slot.fp_filled & (1u32 << i) == 0 {
            return false;
        }
        let other = slot.fp_conn[i] != conn && slot.fp_conn[i] != u8::MAX;
        if !other {
            return false;
        }
        let fp_ltt = slot.fp_ltt[i];
        match (
            ltt_day,
            (fp_ltt > 0).then(|| crate::spot_price_store::ist_day_of(fp_ltt)),
        ) {
            (Some(d_pkt), Some(d_fp)) if d_pkt != d_fp => d_pkt > d_fp,
            _ => {
                let step = cum.wrapping_sub(slot.fp_cum[i]) as i32;
                (step > 0 && (slot.run_ltt == 0 || fp_ltt <= ltt)) || (step == 0 && ltt > fp_ltt)
            }
        }
    })
}

/// No publication adopted yet: a day no publication instant maps to.
const NO_DAY: i64 = i64::MIN;

/// Copies the dedup state of every contract present in both tables from the
/// old slots into the new ones (review 2026-10-02, F2: a wholesale swap
/// re-accepted the in-flight second copies of contracts that stayed in the
/// set). O(new set) probes, zero allocation.
fn carry_over(
    new_slots: &mut [Slot],
    new_table: &BackupTable,
    old_slots: &[Slot],
    old_table: &BackupTable,
) {
    if old_table.len == 0 || new_table.len == 0 {
        return;
    }
    for (key, &at) in &new_table.index {
        if let Some(&was) = old_table.index.get(key)
            && let (Some(dst), Some(src)) =
                (new_slots.get_mut(at as usize), old_slots.get(was as usize))
        {
            *dst = *src;
        }
    }
}

/// The drain's backup dedup table. Owned by `LiveIngest`, single-threaded.
pub struct BackupDedup {
    active: bool,
    generation_seen: u64,
    /// IST day of the adopted publication; [`NO_DAY`] when none.
    pub_day: i64,
    table: Arc<BackupTable>,
    slots: Vec<Slot>,
    last_frame_millis: [u64; TRACKED_CONNECTIONS],
    dropped_identical: metrics::Counter,
    dropped_older: metrics::Counter,
    late_accepted: metrics::Counter,
    backup_only: metrics::Counter,
    instruments: metrics::Gauge,
}

impl Default for BackupDedup {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for BackupDedup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupDedup")
            .field("active", &self.active)
            .field("instruments", &self.slots.len())
            .finish_non_exhaustive()
    }
}

/// Bit position in the pre-filter for one composite key.
#[inline]
fn filter_bit(security_id: u64, segment: u8) -> usize {
    let mixed = (security_id ^ (u64::from(segment) << 56)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // Top 16 bits: 0..65_536.
    (mixed >> 48) as usize
}

/// 64-bit fingerprint of a packet's bytes. Never 0 (0 marks an empty ring
/// entry). Not cryptographic: two different packets of one contract collide
/// with probability ~2^-64.
#[must_use]
pub fn packet_fingerprint(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325 ^ (bytes.len() as u64);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let mut w = [0u8; 8];
        w.copy_from_slice(chunk);
        h = (h ^ u64::from_le_bytes(w))
            .wrapping_mul(0x0000_0100_0000_01B3)
            .rotate_left(29);
    }
    let mut tail = [0u8; 8];
    let rest = chunks.remainder();
    tail[..rest.len()].copy_from_slice(rest);
    h = (h ^ u64::from_le_bytes(tail)).wrapping_mul(0x0000_0100_0000_01B3);
    // splitmix64 finaliser.
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    h | 1
}

impl BackupDedup {
    /// An empty, inactive table. Allocates the 8 KiB filter only. Pins this
    /// process's epoch ([`process_epoch_nanos`]) before any frame is drained
    /// or replayed.
    #[must_use]
    pub fn new() -> Self {
        let _pinned = process_epoch_nanos();
        Self {
            active: false,
            generation_seen: 0,
            pub_day: NO_DAY,
            table: Arc::new(BackupTable::build(&[])),
            slots: Vec::new(),
            last_frame_millis: [0; TRACKED_CONNECTIONS],
            dropped_identical: metrics::counter!(
                BACKUP_DUPLICATES_DROPPED_COUNTER,
                "reason" => "identical"
            ),
            dropped_older: metrics::counter!(
                BACKUP_DUPLICATES_DROPPED_COUNTER,
                "reason" => "older"
            ),
            late_accepted: metrics::counter!(BACKUP_LATE_ACCEPTED_COUNTER),
            backup_only: metrics::counter!(BACKUP_ONLY_ARRIVALS_COUNTER),
            instruments: metrics::gauge!(BACKUP_INSTRUMENTS_GAUGE),
        }
    }

    /// A table for the WAL replay: its drops are reported by the replay's
    /// own outcome, so it does not touch the live series.
    #[must_use]
    fn for_replay(set: &[(u64, u8)]) -> Self {
        let mut d = Self {
            dropped_identical: metrics::Counter::noop(),
            dropped_older: metrics::Counter::noop(),
            late_accepted: metrics::Counter::noop(),
            backup_only: metrics::Counter::noop(),
            instruments: metrics::Gauge::noop(),
            ..Self::new()
        };
        d.install(set);
        d
    }

    /// Contracts currently deduplicated.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether no contract is deduplicated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Whether the contract `(security_id, segment)` is in the set in force
    /// (carried on two main-feed sockets). One bool, one filter bit and at
    /// most one hash probe: O(1), zero allocation.
    #[inline]
    #[must_use]
    pub fn holds(&self, security_id: u64, segment: u8) -> bool {
        self.slot_of(security_id, segment).is_some()
    }

    /// Replaces the set in place. Cold: allocates for the new set. The drain
    /// never calls this; it adopts a publication in [`Self::on_frame`].
    pub fn install(&mut self, set: &[(u64, u8)]) {
        self.table = Arc::new(BackupTable::build(set));
        self.slots = vec![Slot::fresh(); self.table.len];
        self.pub_day = NO_DAY;
        self.active = !self.slots.is_empty();
        self.instruments.set(self.slots.len() as f64);
    }

    /// Clears per-contract dedup state back to `Slot::fresh()` at an IST
    /// midnight rollover while retaining the active backup table and slot
    /// allocation (Wave-32 F-1).
    ///
    /// # Complexity
    /// O(backup set), once per midnight rollover, zero allocation.
    pub fn reset_daily(&mut self) {
        self.slots.fill(Slot::fresh());
        self.last_frame_millis = [0; TRACKED_CONNECTIONS];
    }

    /// Switches to a new publication's table and state; with `carry`, the
    /// state of every contract in both sets is carried over (callers pass it
    /// only between publications of one IST day, and the replay only within
    /// one process, as the live drain does). Returns the previous pair. The
    /// live adopt and the replay both switch through here, so the two cannot
    /// differ.
    ///
    /// # Complexity
    /// O(new set) hash probes and `Copy` slot copies when carrying from a
    /// non-empty set, else O(1). Once per publication, zero allocation
    /// (`slots` is pre-built by the caller).
    fn swap_in(
        &mut self,
        table: Arc<BackupTable>,
        mut slots: Vec<Slot>,
        day: i64,
        carry: bool,
    ) -> (Arc<BackupTable>, Vec<Slot>) {
        if carry {
            carry_over(&mut slots, &table, &self.slots, &self.table);
        }
        let old_slots = std::mem::replace(&mut self.slots, slots);
        let old_table = std::mem::replace(&mut self.table, table);
        self.pub_day = day;
        self.active = !self.slots.is_empty();
        self.instruments.set(self.slots.len() as f64);
        (old_table, old_slots)
    }

    /// Adopts one publication: a pointer swap for the table and the drain's
    /// state (plus the carry-over of [`Self::swap_in`]), the previous pair
    /// moved into the publication for the publisher to free. No allocation
    /// and no free in the normal case. `false` when the hand-off is busy this
    /// instant (retried on the next frame).
    fn adopt(&mut self, p: &Prepared) -> bool {
        let mut handoff = match p.handoff.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        // A second reader of one publication (tests run several ingests)
        // builds its own state; the one production drain always finds it.
        let slots = handoff
            .fresh_slots
            .take()
            .unwrap_or_else(|| vec![Slot::fresh(); p.table.len]);
        let carry = self.pub_day == p.day && p.day != NO_DAY;
        let retired = self.swap_in(Arc::clone(&p.table), slots, p.day, carry);
        if handoff.retired.is_none() {
            handoff.retired = Some(retired);
        }
        true
    }

    /// Per frame: picks up a newly published set (one relaxed load when there
    /// is none) and stamps the frame's connection as alive.
    #[inline]
    pub fn on_frame(&mut self, connection_index: u8, recv_millis: u64) {
        if GENERATION.load(Ordering::Acquire) != self.generation_seen
            && let Some(p) = published().load_full()
            && p.generation != self.generation_seen
            && self.adopt(&p)
        {
            self.generation_seen = p.generation;
        }
        if self.active
            && let Some(at) = self
                .last_frame_millis
                .get_mut(usize::from(connection_index))
        {
            *at = recv_millis;
        }
    }

    #[inline]
    fn slot_of(&self, security_id: u64, segment: u8) -> Option<usize> {
        if !self.active {
            return None;
        }
        let bit = filter_bit(security_id, segment);
        let word = self.table.filter.get(bit / 64).copied().unwrap_or(0);
        if word & (1u64 << (bit % 64)) == 0 {
            return None;
        }
        self.table
            .index
            .get(&(security_id, segment))
            .map(|&i| i as usize)
    }

    /// Verdict for one tick packet (`packet` = that packet's bytes).
    /// O(1), zero allocation.
    #[inline]
    pub fn admit_tick(
        &mut self,
        tick: &ParsedTick,
        packet: &[u8],
        connection_index: u8,
        recv_millis: u64,
    ) -> BackupVerdict {
        let Some(at) = self.slot_of(tick.security_id, tick.exchange_segment_code) else {
            return BackupVerdict::NotBackup;
        };
        let fp = packet_fingerprint(packet);
        let peer_millis = {
            let Some(slot) = self.slots.get_mut(at) else {
                return BackupVerdict::NotBackup;
            };
            if let Some(i) = second_copy_of(
                &slot.fps,
                &slot.fp_conn,
                slot.fp_paired,
                fp,
                connection_index,
            ) {
                slot.fp_paired |= 1u32 << i;
                self.dropped_identical.increment(1);
                return BackupVerdict::DropIdentical;
            }
            let cum = tick.volume;
            let ltt = tick.exchange_timestamp;
            // Asked only for a packet that would move the newest time forward.
            let ahead = (!slot.has_newest || ltt > slot.newest_ltt)
                && is_ahead_of_receipt(ltt, tick.received_at_nanos);
            if ahead {
                // Neither judged by the newest time nor allowed to set it. Its
                // fingerprint still goes in the ring below, so its second copy
                // is dropped.
            } else if slot.has_newest {
                // `ParsedTick::exchange_timestamp` is IST epoch seconds (same
                // domain as `spot_price_store::ist_day_of`). Compare IST days
                // before cumulative volume so a new trading day resets high-
                // water instead of dropping as `DropOlder`, and a prior-day
                // connect snapshot never poisons today's high-water (Wave-32 F-1).
                let day_cmp = if ltt > 0 && slot.newest_ltt > 0 {
                    crate::spot_price_store::ist_day_of(ltt)
                        .cmp(&crate::spot_price_store::ist_day_of(slot.newest_ltt))
                } else {
                    std::cmp::Ordering::Equal
                };
                match day_cmp {
                    std::cmp::Ordering::Greater => {
                        // Newer IST trading day: reset per-day high-water and
                        // advance without dropping as DropOlder; retain `fps`
                        // so a peer's in-flight identical twin of the prior
                        // packet still counts as DropIdentical.
                        slot.newest_cum = cum;
                        slot.newest_ltt = ltt;
                        slot.run_ltt = 0;
                    }
                    std::cmp::Ordering::Less => {
                        // Prior-day connect snapshot on a contract that already
                        // saw today's ticks: never overwrite today's high-water
                        // or pollute today's rings.
                        self.dropped_older.increment(1);
                        return BackupVerdict::DropOlder;
                    }
                    std::cmp::Ordering::Equal => {
                        // Serial-number compare, so a u32 wrap of the vendor's
                        // cumulative reads as newer, not as a huge step back.
                        let step = cum.wrapping_sub(slot.newest_cum) as i32;
                        // Audit M2 (2026-10-04): older than the newest accepted,
                        // and not a copy of anything in the ring from the other
                        // socket. It is kept when `ring_covers` shows that
                        // socket never sent it (the fold refuses its stale
                        // cumulative for volume and keeps its price), else
                        // dropped as older.
                        // A copy of an accepted packet never traded later than
                        // the newest accepted, so a lower volume with a later
                        // trade second is a counter that fell, not a late
                        // packet. Decided from the packet alone: live and
                        // replay agree.
                        let fell = step < 0 && ltt > slot.newest_ltt;
                        let late = !fell
                            && (step < 0
                                || (step == 0 && ltt < slot.newest_ltt)
                                || slot.is_before_fall(cum, ltt));
                        if late {
                            // Its own ring, never the main one: a late packet
                            // evicting a recent entry would let that entry's
                            // second copy through as a duplicate (found by
                            // `proptest_two_socket_interleave_never_double_counts`).
                            if let Some(i) = second_copy_of(
                                &slot.late,
                                &slot.late_conn,
                                slot.late_paired,
                                fp,
                                connection_index,
                            ) {
                                slot.late_paired |= 1u32 << i;
                                self.dropped_identical.increment(1);
                                return BackupVerdict::DropIdentical;
                            }
                            if !ring_covers(slot, cum, ltt, connection_index) {
                                self.dropped_older.increment(1);
                                return BackupVerdict::DropOlder;
                            }
                            let i = usize::from(slot.late_next) % LATE_FINGERPRINT_RING;
                            slot.late[i] = fp;
                            slot.late_conn[i] = connection_index;
                            slot.late_paired &= !(1u32 << i);
                            slot.late_next = ((i + 1) % LATE_FINGERPRINT_RING) as u8;
                            slot.learn(connection_index);
                            self.late_accepted.increment(1);
                            return BackupVerdict::AcceptLate;
                        }
                        if fell {
                            slot.note_fall(ltt);
                        }
                        slot.newest_cum = cum;
                        // The newest trade time never goes backwards.
                        slot.newest_ltt = slot.newest_ltt.max(ltt);
                    }
                }
            } else {
                slot.has_newest = true;
                slot.newest_cum = cum;
                slot.newest_ltt = ltt;
            }
            let i = usize::from(slot.next) % FINGERPRINT_RING;
            slot.fps[i] = fp;
            slot.fp_conn[i] = connection_index;
            slot.fp_paired &= !(1u32 << i);
            // `ring_covers` must not place another packet against its stamp.
            slot.fp_filled = (slot.fp_filled & !(1u32 << i)) | (u32::from(!ahead) << i);
            slot.fp_cum[i] = cum;
            slot.fp_ltt[i] = ltt;
            slot.next = ((i + 1) % FINGERPRINT_RING) as u8;
            slot.learn(connection_index);
            slot.peer_of(connection_index)
                .and_then(|peer| self.last_frame_millis.get(usize::from(peer)).copied())
        };
        if let Some(peer_last) = peer_millis
            && recv_millis.saturating_sub(peer_last) > PEER_SILENT_MILLIS
        {
            self.backup_only.increment(1);
        }
        BackupVerdict::Accept
    }

    /// Verdict for a previous-close or open-interest packet: the other
    /// socket's byte-identical copy is dropped, anything else accepted.
    /// O(1), zero allocation.
    #[inline]
    pub fn admit_aux(
        &mut self,
        security_id: u64,
        segment: u8,
        packet: &[u8],
        connection_index: u8,
    ) -> BackupVerdict {
        let Some(at) = self.slot_of(security_id, segment) else {
            return BackupVerdict::NotBackup;
        };
        let fp = packet_fingerprint(packet);
        let Some(slot) = self.slots.get_mut(at) else {
            return BackupVerdict::NotBackup;
        };
        if let Some(i) = second_copy_of(
            &slot.aux,
            &slot.aux_conn,
            slot.aux_paired,
            fp,
            connection_index,
        ) {
            slot.aux_paired |= 1u32 << i;
            self.dropped_identical.increment(1);
            return BackupVerdict::DropIdentical;
        }
        let i = usize::from(slot.aux_next) % AUX_FINGERPRINT_RING;
        slot.aux[i] = fp;
        slot.aux_conn[i] = connection_index;
        slot.aux_paired &= !(1u32 << i);
        slot.aux_next = ((i + 1) % AUX_FINGERPRINT_RING) as u8;
        BackupVerdict::Accept
    }
}

// ---------------------------------------------------------------------------
// The persisted set, for the WAL replay
// ---------------------------------------------------------------------------

/// Directory of the persisted set: the one every other daily artifact uses.
pub(crate) const BACKUP_SET_DIR: &str = "data/instrument-cache";

/// Start of the dated copy's name; the date and `.json` follow. One of the
/// names `dhan_universe` keeps until its cold copy is verified.
pub(crate) const BACKUP_SET_DATED_PREFIX: &str = "main-feed-backup-set-";

/// The persisted history of publications. One file, rewritten atomically by
/// each publication; the instant inside each entry says which frames it
/// covers.
const BACKUP_SET_FILE: &str = "main-feed-backup-set.json";

/// Most publications kept in the persisted history. A day normally has one
/// or two (the publication and its narrowing share an instant, so they are
/// one entry); a restart adds one. Bounds the file and the replay's table.
/// B1 (2026-11-13): 16 → 64, with [`BACKUP_HISTORY_DAYS`] 2 → 15, because
/// the pinned WAL backlog replays frames older than two days as the normal
/// case. File size at the default 1,000 contracts: about 20 bytes a contract,
/// so about 1.3 MB at 64 entries (6.4 MB at the 5,000 ceiling), rewritten a
/// few times a day and read once per lane start. Cold.
pub const BACKUP_HISTORY_MAX: usize = 64;

/// IST days with a publication the persisted history keeps (B1, 2026-11-13;
/// was 2). A frame from an older day replays with no publication to judge it,
/// and is counted on [`BACKUP_REPLAY_UNJUDGED_COUNTER`].
pub const BACKUP_HISTORY_DAYS: usize = 15;

/// Counter: replayed main-feed frames from a day whose backup publication
/// the history no longer holds (B1, 2026-11-13). Such a frame is folded
/// whole: both socket copies of a backed-up packet can land, where the live
/// drain wrote one. Counted, never dropped (dropping could lose the only
/// copy). Local `/metrics` only (no alarm, no filter, no EMF name),
/// registered at 0 at lane start.
pub const BACKUP_REPLAY_UNJUDGED_COUNTER: &str = "tv_dhan_feed_backup_replay_unjudged_frames_total";

/// Counter: the WAL replay's backup set, by `outcome` (`loaded`, `missing`,
/// `unreadable`). Once per lane start.
pub const BACKUP_REPLAY_SET_COUNTER: &str = "tv_dhan_feed_backup_replay_set_total";

/// One publication: the set and the instant the drain started deduplicating
/// it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedBackupSet {
    /// UTC epoch nanos of the publication.
    pub published_at_nanos: i64,
    /// `(security_id, exchange_segment wire byte)`, rank order.
    pub contracts: Vec<(u64, u8)>,
    /// [`process_epoch_nanos`] of the process that published it; `0` in a
    /// file an earlier build wrote (unknown). A publication covers no frame
    /// received after a LATER process started: that process's drain did not
    /// hold it.
    #[serde(default)]
    pub process_started_at_nanos: i64,
}

impl PersistedBackupSet {
    /// The set as it is published now, by this process.
    #[must_use]
    pub fn from_set(set: &[SubscribeInstrument], published_at_nanos: i64) -> Self {
        Self {
            published_at_nanos,
            process_started_at_nanos: process_epoch_nanos(),
            contracts: set
                .iter()
                .map(|i| (i.security_id, i.segment.binary_code()))
                .collect(),
        }
    }
}

/// What the replay needs to fold one copy of each packet exactly as the live
/// drain did: every recent publication, oldest first (review 2026-10-02, F1:
/// one overwritten set let a later publication erase the set an
/// unreplayed earlier frame was deduplicated with).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedBackupHistory {
    /// Ascending by instant, one entry per instant, only the
    /// [`BACKUP_HISTORY_DAYS`] most recent IST days that have one, at most
    /// [`BACKUP_HISTORY_MAX`].
    pub publications: Vec<PersistedBackupSet>,
    /// The newest IST day number whose publication was trimmed away (B1,
    /// 2026-11-13). A replayed frame from that day or earlier cannot be
    /// judged, and is counted. `None` when nothing was ever trimmed (a file an
    /// earlier build wrote reads as `None`: what it trimmed is unknown).
    #[serde(default)]
    pub trimmed_through_day: Option<i64>,
}

impl PersistedBackupHistory {
    /// The newest publication.
    #[must_use]
    pub fn latest(&self) -> Option<&PersistedBackupSet> {
        self.publications.last()
    }

    /// Adds one publication. A publication with the same instant as one held
    /// replaces it (the narrowing of an attach shares the attach's instant).
    /// Cold: O(history), a constant.
    pub fn record(&mut self, set: PersistedBackupSet) {
        self.publications.push(set);
        self.normalise();
    }

    /// Restores the invariants: drops instant-less entries, orders by
    /// instant (stable, so of two entries with one instant the later
    /// recorded wins), keeps the [`BACKUP_HISTORY_DAYS`] most recent IST days
    /// that have a publication (days with one, not calendar days, so
    /// Friday's set still covers Friday's frames replayed on Monday), and at
    /// most [`BACKUP_HISTORY_MAX`], the newest. Every trimmed entry raises
    /// [`Self::trimmed_through_day`] to its day. Cold: O(history).
    fn normalise(&mut self) {
        self.publications.retain(|p| p.published_at_nanos > 0);
        self.publications.sort_by_key(|p| p.published_at_nanos);
        self.publications.reverse();
        self.publications.dedup_by_key(|p| p.published_at_nanos);
        self.publications.reverse();
        let mut days_seen = 0_usize;
        let mut last_day = None;
        // Newest first: the day at which the BACKUP_HISTORY_DAYS-th distinct
        // day ends is the oldest kept.
        let mut oldest_kept_day = None;
        for day in self
            .publications
            .iter()
            .rev()
            .map(|p| ist_day_of_nanos(p.published_at_nanos))
        {
            if last_day != Some(day) {
                days_seen += 1;
                last_day = Some(day);
                if days_seen > BACKUP_HISTORY_DAYS {
                    break;
                }
                oldest_kept_day = Some(day);
            }
        }
        if let Some(oldest) = oldest_kept_day {
            self.trim_while(|p| ist_day_of_nanos(p.published_at_nanos) < oldest);
        }
        // B1 review 4: the entry cap drops WHOLE oldest days. Trimming single
        // entries could cut a day in two, and the replay then started that
        // day's first surviving publication with an empty dedup ring where
        // the live drain had carried the earlier publication's state over
        // (same process and day), so the lagging second copies the live
        // drain dropped were folded again, judged and uncounted. A day is
        // now either kept whole or trimmed whole (and its frames counted).
        // Honest limit: one day alone above the cap still trims its own
        // oldest entries (about 64 publications in a day, never measured).
        // Cold: O(days x history).
        while self.publications.len() > BACKUP_HISTORY_MAX {
            let day_of =
                |p: Option<&PersistedBackupSet>| p.map(|p| ist_day_of_nanos(p.published_at_nanos));
            let oldest = day_of(self.publications.first());
            if oldest.is_none() || oldest == day_of(self.publications.last()) {
                let excess = self.publications.len().saturating_sub(BACKUP_HISTORY_MAX);
                let mut index = 0_usize;
                self.trim_while(|_| {
                    index += 1;
                    index <= excess
                });
                break;
            }
            self.trim_while(|p| Some(ist_day_of_nanos(p.published_at_nanos)) == oldest);
        }
    }

    /// Drops the OLDEST entries while `drop_it` holds, raising
    /// [`Self::trimmed_through_day`] to each dropped entry's day. The list is
    /// ascending, so the dropped entries are a prefix. Cold.
    fn trim_while(&mut self, mut drop_it: impl FnMut(&PersistedBackupSet) -> bool) {
        let cut = self.publications.iter().take_while(|p| drop_it(p)).count();
        for gone in self.publications.drain(..cut) {
            let day = ist_day_of_nanos(gone.published_at_nanos);
            self.trimmed_through_day = Some(self.trimmed_through_day.map_or(day, |d| d.max(day)));
        }
    }
}

/// The file as it may be on disk: the history, or the single set an earlier
/// build wrote.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OnDisk {
    History(PersistedBackupHistory),
    Single(PersistedBackupSet),
}

/// Where the set is persisted.
#[must_use]
pub fn backup_set_path() -> std::path::PathBuf {
    std::path::Path::new(BACKUP_SET_DIR).join(BACKUP_SET_FILE)
}

/// Writes the history atomically (temp file, synced, then rename), creating
/// the directory if needed. Cold.
pub fn write_backup_history(
    path: &std::path::Path,
    history: &PersistedBackupHistory,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec(history).map_err(std::io::Error::other)?;
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent()
        && let Err(err) = std::fs::File::open(dir).and_then(|d| d.sync_all())
    {
        tracing::debug!(path = %path.display(), %err, "backup set directory sync failed");
    }
    Ok(())
}

/// Adds one publication to the persisted history: read, record, write
/// atomically. An unreadable file is replaced by a history holding this
/// publication alone (logged): the replay then loses the older entries,
/// never the new one. Serialised in-process, so two publications cannot
/// lose each other's entry. Cold.
pub fn record_backup_set(path: &std::path::Path, set: &PersistedBackupSet) -> std::io::Result<()> {
    static RECORD_LOCK: Mutex<()> = Mutex::new(());
    let _guard = RECORD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut history = match read_backup_history(path) {
        Ok(Some(history)) => history,
        Ok(None) => PersistedBackupHistory::default(),
        Err(err) => {
            tracing::warn!(
                code = tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching
                    .code_str(),
                source = "backup_set_history_unreadable",
                path = %path.display(),
                %err,
                "main-feed backup: the saved publication history could not be read and is \
                 replaced by this publication alone — a crash replay of frames from before it \
                 may write both copies of a backed-up packet"
            );
            PersistedBackupHistory::default()
        }
    };
    history.record(set.clone());
    write_backup_history(path, &history)?;
    write_dated_publications(path, &history, set.published_at_nanos);
    Ok(())
}

/// The dated copy of one day's publications, beside the live file: kept in the
/// cold bucket for good by the instrument snapshot pass (Quote 44), so a later
/// rebuild of the day knows which contracts were carried twice after the live
/// file has trimmed it (Quote 68 step 5). The next morning's pass copies it,
/// once and whole, since a day publishes a few times. A failure is logged and
/// never fails the publication: the replay reads the live file only. Cold.
fn write_dated_publications(
    path: &std::path::Path,
    history: &PersistedBackupHistory,
    published_at_nanos: i64,
) {
    let day = ist_day_of_nanos(published_at_nanos);
    let Some(date) = u64::try_from(day)
        .ok()
        .and_then(|d| chrono::NaiveDate::default().checked_add_days(chrono::Days::new(d)))
    else {
        return;
    };
    let dated = PersistedBackupHistory {
        publications: history
            .publications
            .iter()
            .filter(|p| ist_day_of_nanos(p.published_at_nanos) == day)
            .cloned()
            .collect(),
        trimmed_through_day: None,
    };
    let to = path.with_file_name(format!(
        "{BACKUP_SET_DATED_PREFIX}{}.json",
        date.format("%Y-%m-%d")
    ));
    if let Err(err) = write_backup_history(&to, &dated) {
        tracing::warn!(
            code = tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
            source = "backup_set_dated_copy",
            path = %to.display(),
            %err,
            "main-feed backup: the dated copy of today's twice-subscribed contracts was not \
             written; the live set and the crash replay are not affected"
        );
    }
}

/// Reads the persisted history (or an earlier build's single set, as a
/// history of one): `Ok(None)` when there is none, `Err` when a file exists
/// and cannot be read or parsed. Normalised, so a hand-edited or oversized
/// file is bounded. Cold.
pub fn read_backup_history(
    path: &std::path::Path,
) -> Result<Option<PersistedBackupHistory>, String> {
    match std::fs::read(path) {
        Ok(body) => {
            let mut history = match serde_json::from_slice::<OnDisk>(&body) {
                Ok(OnDisk::History(history)) => history,
                Ok(OnDisk::Single(set)) => PersistedBackupHistory {
                    publications: vec![set],
                    trimmed_through_day: None,
                },
                Err(err) => return Err(err.to_string()),
            };
            history.normalise();
            Ok(Some(history))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// This process's epoch: UTC epoch nanos read once, the first time any
/// dedup table is built (before the drain or the replay sees a frame). Every
/// frame this process receives is stamped at or after it, and every frame an
/// earlier process received before it, so it bounds the earlier process's
/// publications in the replay. Set late, it only leaves a few of this
/// process's first frames judged by the earlier set, as before. Cold.
#[must_use]
pub fn process_epoch_nanos() -> i64 {
    static EPOCH: OnceLock<i64> = OnceLock::new();
    *EPOCH.get_or_init(|| chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0))
}

/// IST day number of a UTC epoch-nanos instant.
#[inline]
fn ist_day_of_nanos(nanos: i64) -> i64 {
    let secs = nanos.div_euclid(1_000_000_000).saturating_add(i64::from(
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
    ));
    secs.div_euclid(86_400)
}

/// The past-day repair's backup contracts: the union of every publication
/// in `history` made on the IST day `ist_day` (days since 1970-01-01 IST).
/// Sorted, deduped. Cold, O(publications x contracts).
#[must_use]
pub fn contracts_published_on(history: &PersistedBackupHistory, ist_day: i64) -> Vec<(u64, u8)> {
    let mut out: Vec<(u64, u8)> = history
        .publications
        .iter()
        .filter(|p| ist_day_of_nanos(p.published_at_nanos) == ist_day)
        .flat_map(|p| p.contracts.iter().copied())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The WAL replay's dedup: each frame is judged with the publication the
/// live drain was using when it received it — the one with the greatest
/// instant at or before the frame's receipt, on the same IST day (the
/// vendor's cumulative restarts each day, so yesterday's newest volume must
/// never judge today's), and not after a later process started (a restarted
/// process's drain held nothing until its own publication). Switching
/// publications goes through the same [`BackupDedup::swap_in`] as the live
/// adopt, carry-over included, and carries only within one process.
///
/// Frames replay in receipt order, so a forward cursor finds the publication
/// in O(1) amortized. A frame received BEFORE the publication the cursor has
/// already reached (out of order) is not judged at all — accepted, state
/// untouched: the live drain judged it with an earlier set this table no
/// longer holds, and accepting can only keep a second copy, never drop one
/// live kept.
#[derive(Debug)]
pub struct ReplayBackup {
    publications: Vec<PersistedBackupSet>,
    /// The first publication not yet switched to.
    next: usize,
    dedup: BackupDedup,
    /// Instant, IST day and process of the publication switched to last.
    from_nanos: i64,
    day: i64,
    process: i64,
    /// When a later process started: frames from then on are not this
    /// publication's (`i64::MAX` when none, or unknown).
    until_nanos: i64,
    /// The history's [`PersistedBackupHistory::trimmed_through_day`] (B1).
    trimmed_through_day: Option<i64>,
    /// [`BACKUP_REPLAY_UNJUDGED_COUNTER`], resolved once (no per-frame label).
    unjudged: metrics::Counter,
    /// The one-off past-day repair only: which copies the live run WROTE
    /// ([`LiveKept`]); `None` in every live replay.
    live_kept: Option<LiveKept>,
}

/// The past-day repair's record of which backup-socket copies the LIVE run
/// wrote (2026-11-22, the 2026-11-20 repair's second verify).
///
/// The replay's dedup cannot reproduce the live drain's choice: the WAL
/// holds the two sockets' copies in write order, not drain order, so the
/// first-arrival winner can differ, and a replayed frame has no socket, so a
/// late packet the live drain accepted from the other socket
/// (`AcceptLate`) and a same-socket identical repeat it kept are both
/// dropped. The quarantine copies of the dropped day hold the numbers live
/// wrote, so for a contract in the day's backup publications:
///
/// - a packet whose `capture_seq` live wrote is kept;
/// - a packet live did NOT write is dropped only when a byte-identical twin
///   of it IS one live wrote (live kept the other copy); the twins are the
///   fingerprints [`Self::note_packet`] recorded for this segment and the
///   one before (the two copies are milliseconds apart in the WAL);
/// - otherwise the replay dedup decides, as before (a packet live captured
///   but never landed, e.g. a row still in a spill file, is not lost).
///
/// Honest limits: a twin in a segment beyond the one before is not seen, so
/// both copies can be written; each such duplicate is counted
/// (`duplicates_written`). O(1) average per judged packet (`ahash` probes),
/// fingerprint sets sized by the segment's backup packets.
#[derive(Debug, Default)]
pub struct LiveKept {
    contracts: std::collections::HashSet<(u64, u8), ahash::RandomState>,
    seqs: std::collections::HashSet<u64, ahash::RandomState>,
    /// The numbers of every Quote 61 repeat-kind row live wrote (any
    /// contract): the rebuild writes exactly those (2026-11-22 review).
    repeat_seqs: std::collections::HashSet<u64, ahash::RandomState>,
    /// Fingerprints of packets live wrote: this segment and the one before.
    twins: [std::collections::HashSet<u64, ahash::RandomState>; 2],
    /// Fingerprints of packets written by the dedup fallback, same two
    /// generations (to count a duplicate when the live copy follows).
    fallback_kept: [std::collections::HashSet<u64, ahash::RandomState>; 2],
    counts: LiveKeptCounts,
}

/// What [`LiveKept::judge`] decided, by packet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LiveKeptCounts {
    /// Packets of a backup contract judged.
    pub judged: u64,
    /// Kept: live wrote the number.
    pub kept: u64,
    /// Kept although the replay's dedup would have dropped it.
    pub kept_against_dedup: u64,
    /// Dropped: live wrote a byte-identical twin instead.
    pub dropped_for_twin: u64,
    /// Of those, ones the replay's dedup would have kept.
    pub dropped_against_dedup: u64,
    /// Neither the number nor a twin was written by live: the replay's dedup
    /// decided (`fallback_kept` of them kept).
    pub fallback: u64,
    pub fallback_kept: u64,
    /// A live-written packet kept after the fallback had already kept its
    /// twin: both copies are written (a twin across a segment boundary).
    pub duplicates_written: u64,
}

impl LiveKept {
    /// Builds the record. `contracts` are the day's backup contracts,
    /// `seqs` the numbers live wrote for them. Cold, once.
    #[must_use]
    pub fn new(contracts: &[(u64, u8)], seqs: &[u64]) -> Self {
        let mut c = std::collections::HashSet::with_capacity_and_hasher(
            contracts.len(),
            ahash::RandomState::new(),
        );
        c.extend(contracts.iter().copied());
        let mut s = std::collections::HashSet::with_capacity_and_hasher(
            seqs.len(),
            ahash::RandomState::new(),
        );
        s.extend(seqs.iter().copied());
        Self {
            contracts: c,
            seqs: s,
            repeat_seqs: std::collections::HashSet::with_hasher(ahash::RandomState::new()),
            twins: Default::default(),
            fallback_kept: Default::default(),
            counts: LiveKeptCounts::default(),
        }
    }

    /// `(contracts, numbers)` held. O(1).
    #[must_use]
    pub fn sizes(&self) -> (usize, usize) {
        (self.contracts.len(), self.seqs.len())
    }

    /// Records one row the live run wrote, read from an original copy:
    /// its number joins the backup numbers and/or the repeat numbers.
    /// Inserted straight into the sets while reading (no intermediate list).
    /// O(1) average.
    pub fn note_live_row(&mut self, row: tickvault_storage::day_repair_coverage::LiveRow) {
        if row.backup {
            self.seqs.insert(row.seq);
        }
        if row.repeat {
            self.repeat_seqs.insert(row.seq);
        }
    }

    /// Repeat-kind numbers held. O(1).
    #[must_use]
    pub fn repeat_numbers(&self) -> usize {
        self.repeat_seqs.len()
    }

    /// Whether live wrote a repeat-kind row with number `seq`. O(1).
    #[must_use]
    pub fn wrote_repeat(&self, seq: u64) -> bool {
        self.repeat_seqs.contains(&seq)
    }

    /// Whether `(security_id, segment)` is a backup contract of the day.
    #[must_use]
    pub fn covers(&self, security_id: u64, segment: u8) -> bool {
        self.contracts.contains(&(security_id, segment))
    }

    /// The fingerprint of one packet's bytes. Deterministic (fixed keys),
    /// O(packet bytes), a fixed 162 at most.
    #[must_use]
    pub fn fingerprint(packet: &[u8]) -> u64 {
        ahash::RandomState::with_seeds(0x5452_4155, 0x4e44_4159, 0x2026_1120, 0x0000_0d17)
            .hash_one(packet)
    }

    /// Starts a new segment: the fingerprints two segments old are dropped.
    /// O(1) apart from freeing that generation.
    pub fn begin_segment(&mut self) {
        self.twins.swap(0, 1);
        self.twins[0].clear();
        self.fallback_kept.swap(0, 1);
        self.fallback_kept[0].clear();
    }

    /// Records, ahead of the fold, one packet of the segment: its fingerprint
    /// is a live-written twin when it is a backup contract's packet whose
    /// number live wrote. O(1) average.
    pub fn note_packet(&mut self, security_id: u64, segment: u8, seq: Option<u64>, packet: &[u8]) {
        if self.covers(security_id, segment) && seq.is_some_and(|s| self.seqs.contains(&s)) {
            self.twins[0].insert(Self::fingerprint(packet));
        }
    }

    /// Whether the packet of `(security_id, segment)` with number `seq` and
    /// bytes `packet` is dropped. A contract outside the day's backup set
    /// keeps the replay dedup's verdict `dedup_drops`. O(1) average.
    pub fn judge(
        &mut self,
        security_id: u64,
        segment: u8,
        seq: Option<u64>,
        packet: &[u8],
        dedup_drops: bool,
    ) -> bool {
        if !self.covers(security_id, segment) {
            return dedup_drops;
        }
        self.counts.judged = self.counts.judged.saturating_add(1);
        let print = Self::fingerprint(packet);
        if seq.is_some_and(|s| self.seqs.contains(&s)) {
            self.counts.kept = self.counts.kept.saturating_add(1);
            if dedup_drops {
                self.counts.kept_against_dedup = self.counts.kept_against_dedup.saturating_add(1);
            }
            if self.fallback_kept.iter().any(|g| g.contains(&print)) {
                self.counts.duplicates_written = self.counts.duplicates_written.saturating_add(1);
            }
            return false;
        }
        if self.twins.iter().any(|g| g.contains(&print)) {
            self.counts.dropped_for_twin = self.counts.dropped_for_twin.saturating_add(1);
            if !dedup_drops {
                self.counts.dropped_against_dedup =
                    self.counts.dropped_against_dedup.saturating_add(1);
            }
            return true;
        }
        self.counts.fallback = self.counts.fallback.saturating_add(1);
        if !dedup_drops {
            self.counts.fallback_kept = self.counts.fallback_kept.saturating_add(1);
            self.fallback_kept[0].insert(print);
        }
        dedup_drops
    }

    /// The counts so far. O(1).
    #[must_use]
    pub const fn counts(&self) -> LiveKeptCounts {
        self.counts
    }
}

impl ReplayBackup {
    /// Builds the replay's dedup, or `None` when no publication holds a
    /// contract (nothing to deduplicate). Cold, once per lane start.
    #[must_use]
    pub fn new(history: &PersistedBackupHistory) -> Option<Self> {
        let mut history = history.clone();
        history.normalise();
        // B1 review (2026-11-13): a history with no trim record (every file
        // an earlier build wrote, which kept only two days) treats every day
        // before its oldest kept publication as trimmed. Conservative: no
        // publication is left to judge such a frame either way, so it is
        // counted rather than folded whole in silence.
        let trimmed_through_day = history.trimmed_through_day.or_else(|| {
            history
                .publications
                .first()
                .map(|p| ist_day_of_nanos(p.published_at_nanos).saturating_sub(1))
        });
        // B1: a history that RECORDED a trim is kept even with no contract, so
        // frames from those days are still counted as unjudged. (The
        // conservative reading above does not keep an all-empty history: it
        // deduplicates nothing, as before.)
        if history.publications.iter().all(|p| p.contracts.is_empty())
            && history.trimmed_through_day.is_none()
        {
            return None;
        }
        Some(Self {
            publications: history.publications,
            next: 0,
            dedup: BackupDedup::for_replay(&[]),
            from_nanos: i64::MAX,
            day: NO_DAY,
            process: 0,
            until_nanos: i64::MAX,
            trimmed_through_day,
            unjudged: metrics::counter!(BACKUP_REPLAY_UNJUDGED_COUNTER),
            live_kept: None,
        })
    }

    /// Installs the past-day repair's [`LiveKept`] record. Cold, once.
    pub fn set_live_kept(&mut self, kept: LiveKept) {
        self.live_kept = Some(kept);
    }

    /// The past-day repair's record, when installed.
    #[inline]
    pub fn live_kept_mut(&mut self) -> Option<&mut LiveKept> {
        self.live_kept.as_mut()
    }

    /// Selects the publication for a frame received at `received_at_nanos`
    /// and says whether the live drain deduplicated the frame with it. O(1)
    /// amortized per frame (one compare and one division); a switch builds
    /// the next publication's table, cold, once per publication.
    #[inline]
    pub fn select(&mut self, received_at_nanos: i64) -> bool {
        if received_at_nanos <= 0 {
            return false;
        }
        while let Some(p) = self.publications.get(self.next)
            && p.published_at_nanos <= received_at_nanos
        {
            let day = ist_day_of_nanos(p.published_at_nanos);
            let process = p.process_started_at_nanos;
            // The live drain carries state only within one process (a new
            // process starts empty) and one IST day.
            let carry = self.next > 0 && day == self.day && process == self.process;
            // A later process's start ends this publication's frames. O(16).
            self.until_nanos = self
                .publications
                .iter()
                .skip(self.next + 1)
                .map(|later| later.process_started_at_nanos)
                .find(|&started| process > 0 && started > process)
                .unwrap_or(i64::MAX);
            let table = Arc::new(BackupTable::build(&p.contracts));
            // APPROVED: cold — one fresh state per publication switch (a few a day), never per frame.
            let slots = vec![Slot::fresh(); table.len];
            self.from_nanos = p.published_at_nanos;
            self.day = day;
            self.process = process;
            self.next += 1;
            let _retired = self.dedup.swap_in(table, slots, day, carry);
        }
        let frame_day = ist_day_of_nanos(received_at_nanos);
        let judged = self.next > 0
            && !self.dedup.is_empty()
            && received_at_nanos >= self.from_nanos
            && received_at_nanos < self.until_nanos
            && frame_day == self.day;
        // B1 (2026-11-13): a frame from a day whose publication the history
        // trimmed away is folded whole (both socket copies may land): counted,
        // never silent. One compare per frame.
        if !judged && self.trimmed_through_day.is_some_and(|d| frame_day <= d) {
            self.unjudged.increment(1);
        }
        judged
    }

    /// Test-only: whether a frame received at `received_at_nanos` falls on a
    /// day the history trimmed (B1).
    #[cfg(test)]
    fn day_was_trimmed(&self, received_at_nanos: i64) -> bool {
        self.trimmed_through_day
            .is_some_and(|d| ist_day_of_nanos(received_at_nanos) <= d)
    }

    /// The table, for the replayed packets [`Self::select`] said it covers.
    #[inline]
    pub fn dedup_mut(&mut self) -> &mut BackupDedup {
        &mut self.dedup
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tickvault_common::types::ExchangeSegment;

    const SEG: u8 = 2; // NSE_FNO

    fn tick(sid: u64, cum: u32, ltt: u32, ltp: f32) -> ParsedTick {
        ParsedTick {
            security_id: sid,
            exchange_segment_code: SEG,
            last_traded_price: ltp,
            exchange_timestamp: ltt,
            volume: cum,
            ..ParsedTick::default()
        }
    }

    /// The packet bytes a socket would carry for `t` (stand-in: the fields
    /// that differ between states, laid out as bytes).
    fn bytes(t: &ParsedTick, book: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&t.security_id.to_le_bytes());
        b.extend_from_slice(&t.volume.to_le_bytes());
        b.extend_from_slice(&t.exchange_timestamp.to_le_bytes());
        b.extend_from_slice(&t.last_traded_price.to_le_bytes());
        b.extend_from_slice(&book.to_le_bytes());
        b
    }

    fn dedup_with(sids: &[u64]) -> BackupDedup {
        let mut d = BackupDedup::new();
        let set: Vec<(u64, u8)> = sids.iter().map(|&s| (s, SEG)).collect();
        d.install(&set);
        d
    }

    /// Regression, 2026-12-24 audit: one packet stamped tomorrow became the
    /// newest time its contract was judged by, so every honest packet from both
    /// sockets read as older and was dropped until midnight. It must not be,
    /// whether it is the contract's first packet or a later one, and its second
    /// copy is still dropped.
    #[test]
    fn test_regression_is_ahead_of_receipt_packet_never_blocks_the_honest_ones() {
        const DAY_SECS: u32 = 86_400;
        // 10:00 IST on some day, as the receipt and as the trade time.
        let open: u32 = 20_000 * DAY_SECS + 36_000;
        let received = |ist: u32| (i64::from(ist) - 19_800) * 1_000_000_000;
        let at = |cum: u32, ltt: u32, seen: u32| ParsedTick {
            received_at_nanos: received(seen),
            ..tick(7, cum, ltt, 100.0)
        };
        for honest_first in [true, false] {
            for stamp in [open + DAY_SECS, u32::MAX, open + 1_000] {
                let mut d = dedup_with(&[7]);
                let mut admit = |t: &ParsedTick, conn: u8| d.admit_tick(t, &bytes(t, 0), conn, 0);
                if honest_first {
                    let t = at(10, open - 1, open);
                    assert_eq!(admit(&t, 0), BackupVerdict::Accept);
                    assert_eq!(admit(&t, 1), BackupVerdict::DropIdentical);
                }
                let bad = at(900, stamp, open);
                assert_eq!(admit(&bad, 0), BackupVerdict::Accept, "the fold judges it");
                assert_eq!(admit(&bad, 1), BackupVerdict::DropIdentical);
                for n in 0..40_u32 {
                    let t = at(11 + n, open + n, open + n);
                    assert_eq!(admit(&t, 0), BackupVerdict::Accept, "packet {n}");
                    assert_eq!(admit(&t, 1), BackupVerdict::DropIdentical, "copy {n}");
                }
            }
        }
        // The bound itself, and a frame with no receipt stamp.
        let cap = u32::try_from(RECEIPT_FUTURE_CAP_SECS).expect("cap");
        assert!(!is_ahead_of_receipt(open + cap, received(open)));
        assert!(is_ahead_of_receipt(open + cap + 1, received(open)));
        assert!(!is_ahead_of_receipt(u32::MAX, 0));
    }

    /// Drives `stream` from two sockets, `behind` packets apart, live or as a
    /// replay (no socket id), and returns how often each packet was folded.
    fn folds_with_lag(stream: &[ParsedTick], behind: usize, replay: bool) -> Vec<u32> {
        let mut d = dedup_with(&[42]);
        let mut folds = vec![0u32; stream.len()];
        for step in 0..stream.len() + behind {
            for (conn, at) in [(0u8, Some(step)), (4u8, step.checked_sub(behind))] {
                let Some((i, t)) = at.and_then(|i| stream.get(i).map(|t| (i, t))) else {
                    continue;
                };
                let conn = if replay { u8::MAX } else { conn };
                if !d.admit_tick(t, &bytes(t, 0), conn, 0).is_drop() {
                    folds[i] += 1;
                }
            }
        }
        folds
    }

    /// Regression, 2026-12-24 audit: once a contract's day volume fell, or its
    /// first reading was far too high, every later honest packet read as older
    /// than the newest accepted and was dropped from both sockets until
    /// midnight, in the replay too. Each is folded exactly once, also when the
    /// second copies lag past the ring.
    #[test]
    fn test_regression_a_volume_fall_never_hides_the_later_packets() {
        let honest = |from: u32, n: u32, ltt: u32| {
            (0..n).map(move |i| tick(42, from + 10 * i, ltt + i, 10.0))
        };
        // The counter restarts lower and stays low.
        let reset: Vec<ParsedTick> = honest(500_000, 20, 1_000)
            .chain(honest(200, 60, 1_020))
            .collect();
        // One corrupt high reading, as the first packet and in the middle.
        let first_high: Vec<ParsedTick> = std::iter::once(tick(42, 5_000_000, 999, 10.0))
            .chain(honest(1_000, 60, 1_000))
            .collect();
        let mid_high: Vec<ParsedTick> = honest(1_000, 20, 1_000)
            .chain(std::iter::once(tick(42, 5_000_000, 1_020, 10.0)))
            .chain(honest(1_300, 60, 1_021))
            .collect();
        // One corrupt low reading: the honest counter goes on from where it was.
        let mid_low: Vec<ParsedTick> = honest(1_000, 20, 1_000)
            .chain(std::iter::once(tick(42, 5, 1_020, 10.0)))
            .chain(honest(1_300, 60, 1_021))
            .collect();
        for (name, stream) in [
            ("reset", &reset),
            ("first_high", &first_high),
            ("mid_high", &mid_high),
            ("mid_low", &mid_low),
        ] {
            for behind in [0, 1, 5, FINGERPRINT_RING + 4] {
                for replay in [false, true] {
                    let folds = folds_with_lag(stream, behind, replay);
                    assert!(
                        folds.iter().all(|n| *n == 1),
                        "{name}, {behind} behind, replay {replay}: {folds:?}"
                    );
                }
            }
            // One socket left: nothing is a copy, everything is folded.
            let mut d = dedup_with(&[42]);
            for t in stream {
                assert_eq!(
                    d.admit_tick(t, &bytes(t, 0), 0, 0),
                    BackupVerdict::Accept,
                    "{name}, one socket"
                );
            }
        }
    }

    /// Regression, 2026-12-24 audit: a set that could not be saved left one
    /// `warn!` and no count. It is counted, and still published to the drain.
    #[test]
    fn test_regression_persist_and_publish_backup_set_counts_a_failed_save() {
        let _guard = TEST_PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tv-backup-persist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let blocked = dir.join("a-file");
        std::fs::write(&blocked, b"x").expect("file");
        let set = [SubscribeInstrument {
            security_id: 7,
            segment: ExchangeSegment::NseFno,
        }];
        let count_after = |path: &std::path::Path| {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            metrics::with_local_recorder(&recorder, || {
                runtime.block_on(persist_and_publish_backup_set(&set, 1, path));
            });
            let series = format!("{BACKUP_SUBSCRIBE_COUNTER}{{outcome=\"persist_failed\"}} ");
            let out = handle.render();
            out.lines()
                .find_map(|l| l.strip_prefix(series.as_str()))
                .map(str::to_string)
        };
        assert_eq!(count_after(&dir.join("set.json")).as_deref(), Some("0"));
        // A file where the folder should be: the save must fail.
        assert_eq!(count_after(&blocked.join("set.json")).as_deref(), Some("1"));
        assert_eq!(published_keys(), vec![(7, SEG)], "published either way");
        publish_backup_set(&[], 2);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn test_plan_backup_set_keeps_rank_order_room_and_never_the_same_socket() {
        let inst = |s: u64| SubscribeInstrument {
            security_id: s,
            segment: ExchangeSegment::NseFno,
        };
        let ranked: Vec<_> = (1..=10).map(inst).collect();
        // 3 and 7 have their first copy on the backup socket itself.
        let elsewhere: HashSet<(u64, u8)> = (1..=10)
            .filter(|s| *s != 3 && *s != 7)
            .map(|s| (s, ExchangeSegment::NseFno.binary_code()))
            .collect();
        let set = plan_backup_set(&ranked, &elsewhere, 100, 5);
        let ids: Vec<u64> = set.iter().map(|i| i.security_id).collect();
        assert_eq!(ids, vec![1, 2, 4, 5, 6], "rank order, same-socket skipped");
        // Room binds before top_n: the per-connection cap is never stretched.
        assert_eq!(plan_backup_set(&ranked, &elsewhere, 2, 5).len(), 2);
        assert!(plan_backup_set(&ranked, &elsewhere, 0, 5).is_empty());
        assert!(plan_backup_set(&ranked, &elsewhere, 100, 0).is_empty());
        // A duplicate in the ranking is taken once.
        let doubled = [inst(1), inst(1), inst(2)];
        assert_eq!(plan_backup_set(&doubled, &elsewhere, 10, 10).len(), 2);
    }

    #[test]
    fn test_plan_backup_set_excludes_mcx_comm() {
        let mcx = |s: u64| SubscribeInstrument {
            security_id: s,
            segment: ExchangeSegment::McxComm,
        };
        let nse = |s: u64| SubscribeInstrument {
            security_id: s,
            segment: ExchangeSegment::NseFno,
        };
        let ranked = [mcx(10), nse(1), mcx(20), nse(2), nse(3)];
        let elsewhere: HashSet<(u64, u8)> = ranked
            .iter()
            .map(|i| (i.security_id, i.segment.binary_code()))
            .collect();
        let set = plan_backup_set(&ranked, &elsewhere, 100, 3);
        assert_eq!(
            set,
            vec![nse(1), nse(2), nse(3)],
            "MCX contracts must never land in Socket-0 backup set or displace NSE contracts"
        );
    }

    #[test]
    fn test_admit_tick_first_copy_wins_and_the_second_is_dropped() {
        let mut d = dedup_with(&[42]);
        let t = tick(42, 100, 1_000, 10.0);
        let b = bytes(&t, 7);
        assert_eq!(d.admit_tick(&t, &b, 0, 10), BackupVerdict::Accept);
        assert_eq!(d.admit_tick(&t, &b, 4, 12), BackupVerdict::DropIdentical);
        // A contract outside the set is never touched.
        let other = tick(43, 100, 1_000, 10.0);
        assert_eq!(
            d.admit_tick(&other, &bytes(&other, 7), 0, 10),
            BackupVerdict::NotBackup
        );
    }

    #[test]
    fn test_admit_tick_older_copy_is_kept_as_late_newer_from_backup_accepted() {
        let mut d = dedup_with(&[42]);
        let (a, b2, c, d2) = (
            tick(42, 100, 1_000, 10.0),
            tick(42, 110, 1_001, 10.5),
            tick(42, 120, 1_002, 10.4),
            tick(42, 130, 1_003, 10.6),
        );
        // Primary (conn 0) delivers a and c, skipping b2; the backup (conn 4)
        // lags.
        assert_eq!(
            d.admit_tick(&a, &bytes(&a, 1), 0, 10),
            BackupVerdict::Accept
        );
        assert_eq!(
            d.admit_tick(&c, &bytes(&c, 1), 0, 11),
            BackupVerdict::Accept
        );
        // The backup's `a` with a different book has the same key as the
        // primary's `a`: which came first cannot be told, so it is dropped as
        // older, never written twice.
        assert_eq!(
            d.admit_tick(&a, &bytes(&a, 9), 4, 12),
            BackupVerdict::DropOlder
        );
        // The backup's `b2` is older than the newest, but the ring holds the
        // primary's `a`, older still, and nothing after it matches: the
        // primary never sent `b2`, so it is kept as late (audit M2).
        assert_eq!(
            d.admit_tick(&b2, &bytes(&b2, 1), 4, 13),
            BackupVerdict::AcceptLate
        );
        // A byte-identical copy of that late packet from the other socket is
        // a second copy and is dropped (the late ring pairs it).
        assert_eq!(
            d.admit_tick(&b2, &bytes(&b2, 1), 0, 14),
            BackupVerdict::DropIdentical
        );
        // The late packet did not enter the main ring: the backup's copy of
        // `c` still pairs with the primary's.
        assert_eq!(
            d.admit_tick(&c, &bytes(&c, 1), 4, 15),
            BackupVerdict::DropIdentical
        );
        // The primary goes silent; the backup's newer packet is accepted.
        assert_eq!(
            d.admit_tick(&d2, &bytes(&d2, 1), 4, 5_000),
            BackupVerdict::Accept
        );
        // A same-trade, new-book update is a real repeat quote: accepted.
        assert_eq!(
            d.admit_tick(&d2, &bytes(&d2, 2), 4, 5_001),
            BackupVerdict::Accept
        );
    }

    #[test]
    fn test_admit_tick_wrapped_cumulative_reads_as_newer() {
        let mut d = dedup_with(&[42]);
        let before = tick(42, u32::MAX - 5, 1_000, 10.0);
        let after = tick(42, 4, 1_001, 10.0);
        assert_eq!(
            d.admit_tick(&before, &bytes(&before, 0), 0, 1),
            BackupVerdict::Accept
        );
        assert_eq!(
            d.admit_tick(&after, &bytes(&after, 0), 0, 2),
            BackupVerdict::Accept
        );
        // Same key as the primary's `before`: undecidable, dropped as older.
        assert_eq!(
            d.admit_tick(&before, &bytes(&before, 3), 4, 3),
            BackupVerdict::DropOlder
        );
        // Between the two across the wrap: older than the newest, newer than
        // the primary's `before`, so provably not a copy and kept.
        let mid = tick(42, u32::MAX - 1, 1_000, 10.0);
        assert_eq!(
            d.admit_tick(&mid, &bytes(&mid, 3), 4, 4),
            BackupVerdict::AcceptLate
        );
    }

    #[test]
    fn test_on_frame_installs_a_published_set_and_backup_only_is_counted() {
        // The published set is process-global: hold the lock, publish, and
        // put back an empty set so no other ingest keeps this one.
        let _guard = TEST_PUBLISH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        publish_backup_set(
            &[SubscribeInstrument {
                security_id: 42,
                segment: ExchangeSegment::NseFno,
            }],
            1,
        );
        let mut d = BackupDedup::new();
        assert!(d.is_empty());
        d.on_frame(0, 100);
        d.on_frame(4, 100);
        // `d` calls no further `on_frame`, so the reset cannot reach it.
        publish_backup_set(&[], 1);
        assert_eq!(d.len(), 1, "the published set is installed on the frame");
        let a = tick(42, 100, 1_000, 10.0);
        assert_eq!(
            d.admit_tick(&a, &bytes(&a, 0), 0, 100),
            BackupVerdict::Accept
        );
        let a2 = tick(42, 100, 1_000, 10.0);
        assert_eq!(
            d.admit_tick(&a2, &bytes(&a2, 0), 4, 101),
            BackupVerdict::DropIdentical
        );
        let b = tick(42, 110, 1_001, 10.0);
        assert_eq!(
            d.admit_tick(&b, &bytes(&b, 0), 4, 102),
            BackupVerdict::Accept
        );
        let slot = d.slots[0];
        assert_eq!((slot.conn_a, slot.conn_b), (0, 4), "the pair is learned");
        assert_eq!(slot.peer_of(4), Some(0));
        // Replay frames (u8::MAX) never learn a pair.
        let mut r = dedup_with(&[42]);
        assert_eq!(
            r.admit_tick(&a, &bytes(&a, 0), u8::MAX, 1),
            BackupVerdict::Accept
        );
        assert_eq!(r.slots[0].conn_a, u8::MAX);
    }

    #[test]
    fn test_admit_aux_drops_the_identical_previous_close_copy() {
        let mut d = dedup_with(&[42]);
        let pkt = [6u8, 16, 0, 2, 42, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(d.admit_aux(42, SEG, &pkt, 0), BackupVerdict::Accept);
        assert_eq!(d.admit_aux(42, SEG, &pkt, 4), BackupVerdict::DropIdentical);
        assert_eq!(d.admit_aux(43, SEG, &pkt, 0), BackupVerdict::NotBackup);
    }

    #[test]
    fn test_install_empty_set_deactivates() {
        let mut d = dedup_with(&[42]);
        assert_eq!(d.len(), 1);
        d.install(&[]);
        assert!(d.is_empty());
        let t = tick(42, 1, 1, 1.0);
        assert_eq!(
            d.admit_tick(&t, &bytes(&t, 0), 0, 1),
            BackupVerdict::NotBackup
        );
    }

    #[test]
    fn test_new_len_is_empty_start_empty_and_count_distinct_keys() {
        let mut d = BackupDedup::new();
        assert!(d.is_empty());
        assert_eq!(d.len(), 0);
        // A repeated key is held once; the same id on another segment is a
        // different contract (I-P1-11).
        d.install(&[(42, SEG), (42, SEG), (42, 1)]);
        assert_eq!(d.len(), 2);
        assert!(!d.is_empty());
    }

    #[test]
    fn test_holds_answers_on_the_composite_key_of_the_set_in_force() {
        let mut d = BackupDedup::new();
        assert!(!d.holds(42, SEG), "an inactive table holds nothing");
        d.install(&[(42, SEG)]);
        assert!(d.holds(42, SEG));
        assert!(!d.holds(42, SEG + 1), "same id, other segment (I-P1-11)");
        assert!(!d.holds(43, SEG));
        d.install(&[]);
        assert!(!d.holds(42, SEG), "an emptied set holds nothing");
    }

    #[test]
    fn test_packet_fingerprint_is_never_zero_and_separates_bytes() {
        assert_ne!(packet_fingerprint(&[]), 0);
        assert_ne!(
            packet_fingerprint(&[1, 2, 3]),
            packet_fingerprint(&[1, 2, 4])
        );
        let long: Vec<u8> = (0..162u8).collect();
        let mut other = long.clone();
        other[161] ^= 1;
        assert_ne!(packet_fingerprint(&long), packet_fingerprint(&other));
        assert_eq!(packet_fingerprint(&long), packet_fingerprint(&long));
    }

    #[test]
    fn test_publish_backup_set_bumps_the_generation() {
        // Publishes an EMPTY set, so any other test's ingest that installs it
        // stays inactive.
        let _guard = TEST_PUBLISH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = GENERATION.load(Ordering::Acquire);
        publish_backup_set(&[], 1);
        assert!(GENERATION.load(Ordering::Acquire) > before);
    }

    /// Attack-pass finding 4: a true same-socket identical repeat is a real
    /// repeat and is kept; only the OTHER socket's copy is dropped, once per
    /// accepted packet.
    #[test]
    fn test_regression_same_socket_identical_repeat_is_kept() {
        let mut d = dedup_with(&[42]);
        let t = tick(42, 100, 1_000, 10.0);
        let b = bytes(&t, 7);
        assert_eq!(d.admit_tick(&t, &b, 0, 10), BackupVerdict::Accept);
        assert_eq!(
            d.admit_tick(&t, &b, 0, 11),
            BackupVerdict::Accept,
            "the same socket repeating a packet is a real repeat"
        );
        // The other socket's two copies pair with the two accepted ones.
        assert_eq!(d.admit_tick(&t, &b, 4, 12), BackupVerdict::DropIdentical);
        assert_eq!(d.admit_tick(&t, &b, 4, 13), BackupVerdict::DropIdentical);
        // A third copy from the other socket has nothing left to pair with.
        assert_eq!(d.admit_tick(&t, &b, 4, 14), BackupVerdict::Accept);
        // The same for previous-close / open-interest packets.
        let pkt = [6u8, 16, 0, 2, 42, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(d.admit_aux(42, SEG, &pkt, 0), BackupVerdict::Accept);
        assert_eq!(d.admit_aux(42, SEG, &pkt, 0), BackupVerdict::Accept);
        assert_eq!(d.admit_aux(42, SEG, &pkt, 4), BackupVerdict::DropIdentical);
    }

    /// Attack-pass finding 5a: a newer cumulative with an earlier trade time
    /// no longer moves the newest trade time backwards, so a later packet at
    /// that earlier time reads as late (kept and counted since audit M2).
    #[test]
    fn test_regression_newest_ltt_never_goes_backwards() {
        let mut d = dedup_with(&[42]);
        let a = tick(42, 100, 1_005, 10.0);
        let b = tick(42, 110, 1_003, 10.0);
        assert_eq!(d.admit_tick(&a, &bytes(&a, 0), 0, 1), BackupVerdict::Accept);
        assert_eq!(d.admit_tick(&b, &bytes(&b, 0), 0, 2), BackupVerdict::Accept);
        assert_eq!(
            d.slots[0].newest_ltt, 1_005,
            "max, never the later packet's"
        );
        assert_eq!(d.slots[0].newest_cum, 110);
        let lag = tick(42, 110, 1_004, 10.0);
        assert_eq!(
            d.admit_tick(&lag, &bytes(&lag, 3), 4, 3),
            BackupVerdict::AcceptLate
        );
    }

    /// Attack-pass finding 5b, kept by audit M2 (2026-10-04): a copy lagging
    /// more than the ring behind has lost its fingerprint, and the ring no
    /// longer holds the other socket's stream from before it, so whether it
    /// is a copy cannot be told. It is dropped as older and counted, never
    /// written twice (scope lock 2026-10-02: one copy of a packet).
    #[test]
    fn test_regression_lagging_copy_beyond_the_ring_is_dropped_as_older() {
        let mut d = dedup_with(&[42]);
        let stream: Vec<ParsedTick> = (0..(FINGERPRINT_RING as u32 + 8))
            .map(|i| tick(42, 100 + i, 1_000 + i, 10.0))
            .collect();
        for t in &stream {
            assert_eq!(d.admit_tick(t, &bytes(t, 0), 0, 1), BackupVerdict::Accept);
        }
        // The backup socket delivers its copy of the very first packet now.
        let first = &stream[0];
        assert_eq!(
            d.admit_tick(first, &bytes(first, 0), 4, 2),
            BackupVerdict::DropOlder
        );
        // And a copy of the newest is still recognised as identical.
        let last = &stream[stream.len() - 1];
        assert_eq!(
            d.admit_tick(last, &bytes(last, 0), 4, 3),
            BackupVerdict::DropIdentical
        );
    }

    /// Attack-pass finding 3: the publisher builds the table AND the drain's
    /// fresh state; the drain adopts them with a swap and hands its previous
    /// state back for the publisher to free.
    #[test]
    fn test_regression_publish_backup_set_builds_off_the_drain_and_adopt_swaps() {
        let _guard = TEST_PUBLISH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        publish_backup_set(
            &[
                SubscribeInstrument {
                    security_id: 42,
                    segment: ExchangeSegment::NseFno,
                },
                SubscribeInstrument {
                    security_id: 43,
                    segment: ExchangeSegment::NseFno,
                },
            ],
            1,
        );
        assert_eq!(published_keys(), vec![(42, SEG), (43, SEG)]);
        let p = published().load_full().expect("published");
        {
            let h = p.handoff.lock().expect("handoff");
            assert_eq!(
                h.fresh_slots.as_ref().map(Vec::len),
                Some(2),
                "the drain's state is pre-built by the publisher"
            );
            assert!(h.retired.is_none());
        }
        let mut d = BackupDedup::new();
        d.on_frame(0, 1);
        assert_eq!(d.len(), 2);
        assert!(
            Arc::ptr_eq(&d.table, &p.table),
            "the table is shared, not rebuilt"
        );
        {
            let h = p.handoff.lock().expect("handoff");
            assert!(
                h.fresh_slots.is_none(),
                "the drain took the pre-built state"
            );
            assert!(h.retired.is_some(), "and handed its old state back");
        }
        // The next frame adopts nothing new.
        d.on_frame(0, 2);
        assert_eq!(d.generation_seen, p.generation);
        publish_backup_set(&[], 1);
        d.on_frame(0, 3);
        assert!(
            d.is_empty(),
            "an empty publication deactivates the drain's table"
        );
    }

    /// 2026-10-02 10:00 IST = 04:30 UTC, in epoch nanos.
    const TEN_AM: i64 = 1_790_915_400 * 1_000_000_000;
    const MIN: i64 = 60 * 1_000_000_000;
    const DAY: i64 = 86_400 * 1_000_000_000;

    fn history_of(pubs: &[(i64, &[u64])]) -> PersistedBackupHistory {
        PersistedBackupHistory {
            trimmed_through_day: None,
            publications: pubs
                .iter()
                .map(|(at, sids)| PersistedBackupSet {
                    published_at_nanos: *at,
                    process_started_at_nanos: 0,
                    contracts: sids.iter().map(|&s| (s, SEG)).collect(),
                })
                .collect(),
        }
    }

    fn temp_path(tag: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "tv-backup-set-{}-{}",
            std::process::id(),
            packet_fingerprint(tag)
        ));
        let path = dir.join("set.json");
        (dir, path)
    }

    /// Quote 68 step 5: the day's publications also go to a dated file the
    /// instrument snapshot pass keeps, holding that day only.
    #[test]
    fn test_dated_copy_equals_the_live_history() {
        let dir = std::env::temp_dir().join(format!(
            "tv-backup-dated-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let path = dir.join(BACKUP_SET_FILE);
        // 2026-12-28 09:20 IST and the day before.
        let day = 1_798_429_800_000_000_000_i64;
        let publication = |at: i64, id: u64| PersistedBackupSet {
            published_at_nanos: at,
            process_started_at_nanos: at - 1,
            contracts: vec![(id, 2)],
        };
        let yesterday = publication(day - 86_400_000_000_000, 1);
        let (first, second) = (publication(day, 2), publication(day + 1, 3));
        for p in [&yesterday, &first, &second] {
            record_backup_set(&path, p).expect("recorded");
        }
        let read = |name: &str| {
            read_backup_history(&dir.join(name))
                .expect("reads")
                .expect("exists")
                .publications
        };
        assert_eq!(read(BACKUP_SET_FILE).len(), 3);
        assert_eq!(
            read("main-feed-backup-set-2026-12-28.json"),
            vec![first, second]
        );
        assert_eq!(
            read("main-feed-backup-set-2026-12-27.json"),
            vec![yesterday]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_failed_dated_copy_never_blocks_the_publish() {
        let dir = std::env::temp_dir().join(format!(
            "tv-backup-dated-fail-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        // A folder where the dated file goes: the write must fail.
        std::fs::create_dir_all(dir.join("main-feed-backup-set-2026-12-28.json")).expect("block");
        let set = PersistedBackupSet {
            published_at_nanos: 1_798_429_800_000_000_000,
            process_started_at_nanos: 1,
            contracts: vec![(7, 2)],
        };
        let path = dir.join(BACKUP_SET_FILE);
        record_backup_set(&path, &set).expect("the live file is what matters");
        assert_eq!(
            read_backup_history(&path)
                .expect("reads")
                .expect("exists")
                .publications,
            vec![set]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_record_backup_set_then_read_backup_history_roundtrips_and_missing_or_corrupt_reads_honestly()
     {
        let (dir, path) = temp_path(b"roundtrip");
        let _ = std::fs::remove_file(&path);
        assert_eq!(read_backup_history(&path), Ok(None), "absent reads as none");
        let set = PersistedBackupSet::from_set(
            &[SubscribeInstrument {
                security_id: 42,
                segment: ExchangeSegment::NseFno,
            }],
            TEN_AM,
        );
        assert_eq!(
            set.contracts,
            vec![(42, SEG)],
            "from_set keeps the composite key"
        );
        record_backup_set(&path, &set).expect("write");
        let read = read_backup_history(&path)
            .expect("readable")
            .expect("saved");
        assert_eq!(read.latest(), Some(&set));
        std::fs::write(&path, b"{not json").expect("corrupt");
        assert!(
            read_backup_history(&path).is_err(),
            "a corrupt file is an error"
        );
        // Recording over a corrupt file keeps the new publication.
        record_backup_set(&path, &set).expect("write over corrupt");
        let read = read_backup_history(&path)
            .expect("readable")
            .expect("saved");
        assert_eq!(read.publications, vec![set]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Review 2026-10-02, F1: each publication is ADDED to a bounded history
    /// instead of overwriting the one set, so a later publication cannot
    /// erase the set an earlier, unreplayed frame was deduplicated with.
    #[test]
    fn test_regression_persisted_history_keeps_earlier_publications_bounded() {
        let (dir, path) = temp_path(b"history");
        let _ = std::fs::remove_file(&path);
        let at_0920 = TEN_AM - 40 * MIN;
        let at_1105 = TEN_AM + 65 * MIN;
        let first = PersistedBackupSet {
            published_at_nanos: at_0920,
            process_started_at_nanos: 0,
            contracts: vec![(42, SEG)],
        };
        let second = PersistedBackupSet {
            published_at_nanos: at_1105,
            process_started_at_nanos: 0,
            contracts: vec![(43, SEG)],
        };
        record_backup_set(&path, &first).expect("first");
        record_backup_set(&path, &second).expect("second");
        let read = read_backup_history(&path)
            .expect("readable")
            .expect("saved");
        assert_eq!(
            read.publications,
            vec![first.clone(), second.clone()],
            "09:20 survives the 11:05 publication, oldest first"
        );
        // The narrowing of an attach shares its instant: it replaces.
        let narrowed = PersistedBackupSet {
            published_at_nanos: at_1105,
            process_started_at_nanos: 0,
            contracts: Vec::new(),
        };
        record_backup_set(&path, &narrowed).expect("narrowed");
        let read = read_backup_history(&path)
            .expect("readable")
            .expect("saved");
        assert_eq!(read.publications, vec![first.clone(), narrowed]);

        // An earlier build's single-object file reads as a history of one.
        std::fs::write(&path, serde_json::to_vec(&first).expect("json")).expect("old format");
        let read = read_backup_history(&path)
            .expect("readable")
            .expect("saved");
        assert_eq!(read.publications, vec![first]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);

        // Only the BACKUP_HISTORY_DAYS most recent IST days that have a
        // publication (days with one, so a Friday set still covers Friday's
        // frames replayed on Monday). B1 (2026-11-13): was two days.
        let mut h = PersistedBackupHistory::default();
        let days = BACKUP_HISTORY_DAYS as i64;
        for back in (0..=days).rev() {
            h.record(PersistedBackupSet {
                published_at_nanos: TEN_AM - back * DAY,
                process_started_at_nanos: 0,
                contracts: vec![(1, SEG)],
            });
        }
        let kept: Vec<i64> = h
            .publications
            .iter()
            .map(|p| p.published_at_nanos)
            .collect();
        let expect: Vec<i64> = (0..days).rev().map(|back| TEN_AM - back * DAY).collect();
        assert_eq!(kept, expect, "the oldest of the 16 days is dropped");
        assert_eq!(
            h.trimmed_through_day,
            Some(ist_day_of_nanos(TEN_AM - days * DAY)),
            "the trim is recorded"
        );
        // At most BACKUP_HISTORY_MAX, the newest; instant-less entries never.
        for i in 0..(BACKUP_HISTORY_MAX as i64 + 5) {
            h.record(PersistedBackupSet {
                published_at_nanos: TEN_AM + (i + 1) * MIN,
                process_started_at_nanos: 0,
                contracts: vec![(4, SEG)],
            });
        }
        h.record(PersistedBackupSet {
            published_at_nanos: 0,
            process_started_at_nanos: 0,
            contracts: vec![(5, SEG)],
        });
        assert_eq!(h.publications.len(), BACKUP_HISTORY_MAX);
        assert_eq!(
            h.latest().map(|p| p.published_at_nanos),
            Some(TEN_AM + (BACKUP_HISTORY_MAX as i64 + 5) * MIN)
        );
        assert!(h.publications.iter().all(|p| p.published_at_nanos > 0));
    }

    #[test]
    fn test_write_backup_history_round_trips_through_read_backup_history() {
        let (dir, _) = temp_path(b"write-history");
        // A directory that does not exist yet, two levels deep: the write
        // must create it.
        let nested = dir.join("a").join("b");
        let path = nested.join("set.json");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!nested.exists());

        let history = history_of(&[(TEN_AM - 30 * MIN, &[42, 43]), (TEN_AM, &[44])]);
        write_backup_history(&path, &history).expect("write");
        assert!(path.is_file(), "the history lands at the path");
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the temp file is renamed away, never left behind"
        );
        assert_eq!(
            read_backup_history(&path).expect("readable"),
            Some(history.clone()),
            "what is written is what is read"
        );

        // A second write replaces the whole file, never appends to it.
        let replacement = history_of(&[(TEN_AM + MIN, &[45])]);
        write_backup_history(&path, &replacement).expect("rewrite");
        assert_eq!(
            read_backup_history(&path).expect("readable"),
            Some(replacement)
        );

        // An empty history round-trips as empty, not as absent.
        write_backup_history(&path, &PersistedBackupHistory::default()).expect("empty");
        assert_eq!(
            read_backup_history(&path).expect("readable"),
            Some(PersistedBackupHistory::default())
        );

        // The writer stores what it is given; the reader bounds it. An
        // oversized, unordered history with an instant-less entry reads back
        // ascending, at most BACKUP_HISTORY_MAX, newest kept, none instant-less.
        let seven: &[u64] = &[7];
        let eight: &[u64] = &[8];
        let mut oversized: Vec<(i64, &[u64])> = (0..(BACKUP_HISTORY_MAX as i64 + 4))
            .rev()
            .map(|i| (TEN_AM + i * MIN, seven))
            .collect();
        oversized.push((0, eight));
        write_backup_history(&path, &history_of(&oversized)).expect("oversized");
        let read = read_backup_history(&path)
            .expect("readable")
            .expect("saved");
        assert_eq!(read.publications.len(), BACKUP_HISTORY_MAX);
        assert!(read.publications.iter().all(|p| p.published_at_nanos > 0));
        assert!(
            read.publications
                .windows(2)
                .all(|w| w[0].published_at_nanos < w[1].published_at_nanos),
            "ascending by instant"
        );
        assert_eq!(
            read.latest().map(|p| p.published_at_nanos),
            Some(TEN_AM + (BACKUP_HISTORY_MAX as i64 + 3) * MIN)
        );

        // A path whose parent is a FILE cannot be written: an error, never a
        // silent success.
        let blocked = path.join("under-a-file.json");
        assert!(write_backup_history(&blocked, &history).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_process_epoch_nanos_is_stable_within_a_process() {
        let first = process_epoch_nanos();
        assert!(first > 0, "a real UTC instant, not the unset 0");
        let now = chrono::Utc::now()
            .timestamp_nanos_opt()
            .expect("now fits i64 nanos");
        assert!(first <= now, "read once, never in the future");
        // Every later read, from any thread, is the same instant.
        assert_eq!(process_epoch_nanos(), first);
        let from_threads: Vec<i64> = (0..4)
            .map(|_| std::thread::spawn(process_epoch_nanos))
            .map(|h| h.join().expect("thread"))
            .collect();
        assert!(from_threads.iter().all(|&e| e == first));
        // And it is what a publication from this process carries.
        let set = PersistedBackupSet::from_set(&[], TEN_AM);
        assert_eq!(set.process_started_at_nanos, first);
    }

    #[test]
    fn test_backup_set_path_sits_beside_the_other_daily_artifacts() {
        let path = backup_set_path();
        assert!(path.starts_with("data/instrument-cache"));
        assert!(path.ends_with(BACKUP_SET_FILE));
    }

    /// Attack-pass finding 1: the replay applies a set only to frames the
    /// live drain deduplicated with it.
    #[test]
    fn test_regression_replay_backup_covers_only_frames_after_publication_on_the_same_day() {
        let mut r = ReplayBackup::new(&history_of(&[(TEN_AM, &[42])])).expect("a set");
        assert!(
            !r.select(0),
            "a frame with no receipt clock is never judged"
        );
        assert!(
            !r.select(TEN_AM - 1),
            "before the publication: one copy only"
        );
        assert!(r.select(TEN_AM));
        assert!(r.select(TEN_AM + 60 * MIN));
        assert!(
            !r.select(TEN_AM + DAY),
            "the next day's cumulative restarts; yesterday's set never judges it"
        );
        assert!(
            ReplayBackup::new(&history_of(&[(0, &[42])])).is_none(),
            "a set with no instant covers nothing"
        );
        assert!(
            ReplayBackup::new(&history_of(&[(TEN_AM, &[])])).is_none(),
            "an empty history deduplicates nothing"
        );
    }

    /// Review 2026-10-02, F1: process 1 published at 09:20 and crashed at
    /// 11:00; process 2 published at 11:05. The replay judges each frame with
    /// the publication in force when it was received — 09:20 frames with the
    /// 09:20 set, 11:05 frames with the 11:05 set, yesterday's frames with
    /// yesterday's — and leaves an out-of-order frame unjudged (accepted).
    #[test]
    fn test_regression_replay_uses_the_publication_in_force_at_each_frame() {
        let at_0920 = TEN_AM - 40 * MIN;
        let at_1105 = TEN_AM + 65 * MIN;
        let yesterday = TEN_AM - DAY + 4 * 60 * MIN;
        let mut r = ReplayBackup::new(&history_of(&[
            (yesterday, &[44]),
            (at_0920, &[42]),
            (at_1105, &[43]),
        ]))
        .expect("a set");
        let both_copies = |r: &mut ReplayBackup, at: i64, sid: u64, cum: u32| {
            let t = tick(sid, cum, 1_000 + cum, 10.0);
            let b = bytes(&t, 0);
            if !r.select(at) {
                return (BackupVerdict::NotBackup, BackupVerdict::NotBackup);
            }
            let d = r.dedup_mut();
            (
                d.admit_tick(&t, &b, u8::MAX, 0),
                d.admit_tick(&t, &b, u8::MAX, 0),
            )
        };
        let pair = (BackupVerdict::Accept, BackupVerdict::DropIdentical);
        let unjudged = (BackupVerdict::NotBackup, BackupVerdict::NotBackup);
        // Yesterday's segment, replayed after today's publications.
        assert_eq!(both_copies(&mut r, yesterday + MIN, 44, 10), pair);
        // Today before the first publication: not judged.
        assert_eq!(both_copies(&mut r, at_0920 - MIN, 42, 20), unjudged);
        // 09:20–11:00 with the 09:20 set: the copy is dropped.
        assert_eq!(both_copies(&mut r, TEN_AM, 42, 30), pair);
        assert_eq!(both_copies(&mut r, TEN_AM, 43, 30), unjudged);
        // From 11:05 with the 11:05 set.
        assert_eq!(both_copies(&mut r, at_1105 + MIN, 43, 40), pair);
        assert_eq!(both_copies(&mut r, at_1105 + MIN, 42, 40), unjudged);
        // A 10:30 frame arriving after an 11:06 one: accepted, never judged
        // by the wrong set.
        assert!(!r.select(TEN_AM + 30 * MIN));
    }

    /// Regression, B1 review 4: when the entry cap binds it drops the oldest
    /// day WHOLE, never part of it. Before, it dropped the single oldest
    /// entry, so a day with two publications of one process (09:20, then a
    /// widen at 11:05) kept only the 11:05 one; the replay then started it
    /// with an empty ring (no carry-over), folded the lagging second copies
    /// the live drain had dropped, and counted nothing.
    #[test]
    fn test_regression_entry_cap_trims_whole_days_never_part_of_one() {
        let mut h = PersistedBackupHistory::default();
        let process = TEN_AM - 14 * DAY - 60 * MIN;
        let oldest_day = TEN_AM - 14 * DAY;
        for at in [oldest_day - 40 * MIN, oldest_day + 65 * MIN] {
            h.record(PersistedBackupSet {
                published_at_nanos: at,
                process_started_at_nanos: process,
                contracts: vec![(42, SEG)],
            });
        }
        // Fill the 14 later days so the history is one entry over the cap.
        let mut n = 2_usize;
        let mut back = 13_i64;
        while n <= BACKUP_HISTORY_MAX {
            let per_day = 5_i64;
            for k in 0..per_day {
                if n > BACKUP_HISTORY_MAX {
                    break;
                }
                h.record(PersistedBackupSet {
                    published_at_nanos: TEN_AM - back * DAY + k * MIN,
                    process_started_at_nanos: 0,
                    contracts: vec![(42, SEG)],
                });
                n += 1;
            }
            back = (back - 1).max(0);
        }
        assert!(h.publications.len() <= BACKUP_HISTORY_MAX);
        let oldest = ist_day_of_nanos(oldest_day);
        assert!(
            h.publications
                .iter()
                .all(|p| ist_day_of_nanos(p.published_at_nanos) != oldest),
            "the cut day is gone whole, not split"
        );
        assert_eq!(h.trimmed_through_day, Some(oldest));
        // So a frame after that day's surviving widen is counted, not judged
        // by a fresh ring.
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let mut replay =
            metrics::with_local_recorder(&recorder, || ReplayBackup::new(&h).expect("contracts"));
        assert!(
            !replay.select(oldest_day + 66 * MIN),
            "not judged by a fresh ring"
        );
        assert!(
            handle
                .render()
                .lines()
                .any(|l| l == format!("{BACKUP_REPLAY_UNJUDGED_COUNTER} 1")),
            "counted"
        );
    }

    /// Regression, B1 (2026-11-13): the history kept only two publication
    /// days, so a frame from three days back (the pinned WAL backlog replays
    /// such frames as the normal case) had no publication: both socket copies
    /// were folded with nothing counted. The history now keeps 15 days, and a
    /// frame from a day the history trimmed is counted as unjudged.
    #[test]
    fn test_regression_old_frames_are_judged_or_counted_never_silent() {
        let mut h = PersistedBackupHistory::default();
        for back in (0..=3_i64).rev() {
            h.record(PersistedBackupSet {
                published_at_nanos: TEN_AM - back * DAY,
                process_started_at_nanos: 0,
                contracts: vec![(42, SEG)],
            });
        }
        assert_eq!(h.publications.len(), 4, "three days back is still held");
        let mut replay = ReplayBackup::new(&h).expect("contracts");
        assert!(
            replay.select(TEN_AM - 3 * DAY + MIN),
            "a frame from three days back is judged by its own day's set"
        );
        // A history that has trimmed a day counts that day's frames.
        let mut trimmed = PersistedBackupHistory::default();
        for back in (0..=(BACKUP_HISTORY_DAYS as i64)).rev() {
            trimmed.record(PersistedBackupSet {
                published_at_nanos: TEN_AM - back * DAY,
                process_started_at_nanos: 0,
                contracts: vec![(42, SEG)],
            });
        }
        let old = TEN_AM - (BACKUP_HISTORY_DAYS as i64) * DAY + MIN;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let mut replay = metrics::with_local_recorder(&recorder, || {
            ReplayBackup::new(&trimmed).expect("contracts")
        });
        assert!(replay.day_was_trimmed(old));
        assert!(!replay.select(old), "no publication left to judge it");
        assert!(!replay.day_was_trimmed(TEN_AM + MIN));
        assert!(replay.select(TEN_AM + MIN), "today's frame is judged");
        assert!(
            handle
                .render()
                .lines()
                .any(|l| l == format!("{BACKUP_REPLAY_UNJUDGED_COUNTER} 1")),
            "the unjudged frame is counted once, the judged one not at all"
        );
    }

    /// Regression, B1 review (2026-11-13): a history file an earlier build
    /// wrote has no `trimmed_through_day` (it reads `None`), although that
    /// build kept only two days. A frame from before its oldest publication
    /// is counted as unjudged; before, the counter stayed at 0 for exactly
    /// the backlog the counter was added for.
    #[test]
    fn test_regression_legacy_history_counts_frames_older_than_its_oldest_day() {
        let legacy = history_of(&[(TEN_AM - DAY, &[42]), (TEN_AM, &[42])]);
        let mut json = serde_json::to_value(&legacy).expect("to json");
        let removed = json
            .as_object_mut()
            .and_then(|o| o.remove("trimmed_through_day"));
        assert!(removed.is_some(), "the field existed and is now gone");
        let read: PersistedBackupHistory = serde_json::from_value(json).expect("from json");
        assert_eq!(read.trimmed_through_day, None, "a pre-B1 file reads None");
        let old = TEN_AM - 5 * DAY + MIN;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let mut replay = metrics::with_local_recorder(&recorder, || {
            ReplayBackup::new(&read).expect("contracts")
        });
        assert!(replay.day_was_trimmed(old));
        assert!(!replay.select(old));
        assert!(!replay.day_was_trimmed(TEN_AM - DAY + MIN), "a kept day");
        assert!(
            handle
                .render()
                .lines()
                .any(|l| l == format!("{BACKUP_REPLAY_UNJUDGED_COUNTER} 1")),
            "the frame five days back is counted"
        );
    }

    /// Review 2026-10-02, F1: process 2 started at 11:00 and published at
    /// 11:05. Its frames from 11:00 to 11:05 were folded live with NO set (a
    /// fresh drain), so the replay must not judge them with process 1's 09:20
    /// set — a reconnect snapshot identical to process 1's last packet would
    /// otherwise be dropped. And the 11:05 switch starts fresh, as process
    /// 2's drain did.
    #[test]
    fn test_regression_replay_stops_a_publication_at_a_later_process_start() {
        let at_0920 = TEN_AM - 40 * MIN;
        let p2_start = TEN_AM + 60 * MIN;
        let at_1105 = TEN_AM + 65 * MIN;
        let history = PersistedBackupHistory {
            trimmed_through_day: None,
            publications: vec![
                PersistedBackupSet {
                    published_at_nanos: at_0920,
                    process_started_at_nanos: at_0920 - MIN,
                    contracts: vec![(42, SEG)],
                },
                PersistedBackupSet {
                    published_at_nanos: at_1105,
                    process_started_at_nanos: p2_start,
                    contracts: vec![(42, SEG)],
                },
            ],
        };
        let mut r = ReplayBackup::new(&history).expect("a set");
        let t = tick(42, 100, 1_000, 10.0);
        let b = bytes(&t, 0);
        assert!(r.select(p2_start - MIN), "process 1's frame: judged");
        assert_eq!(
            r.dedup_mut().admit_tick(&t, &b, u8::MAX, 0),
            BackupVerdict::Accept
        );
        assert!(
            !r.select(p2_start + MIN),
            "process 2 before its own publication: not judged (its snapshot is kept)"
        );
        assert!(r.select(at_1105 + MIN));
        assert_eq!(
            r.dedup_mut().admit_tick(&t, &b, u8::MAX, 0),
            BackupVerdict::Accept,
            "process 2's drain started empty; nothing carries across processes"
        );
    }

    /// Review 2026-10-02, F2, replay half: switching publications in the
    /// replay carries a staying contract's state exactly as the live adopt
    /// does — and only within one IST day.
    #[test]
    fn test_regression_replay_switch_carries_state_like_the_live_adopt() {
        let t = tick(42, 100, 1_000, 10.0);
        let b = bytes(&t, 0);
        let narrowed = TEN_AM + 1_250_000_000;
        let mut r =
            ReplayBackup::new(&history_of(&[(TEN_AM, &[42, 43]), (narrowed, &[42])])).expect("set");
        assert!(r.select(TEN_AM + 1));
        assert_eq!(
            r.dedup_mut().admit_tick(&t, &b, u8::MAX, 0),
            BackupVerdict::Accept
        );
        assert!(r.select(narrowed + 1));
        assert_eq!(
            r.dedup_mut().admit_tick(&t, &b, u8::MAX, 0),
            BackupVerdict::DropIdentical,
            "the in-flight second copy is still recognised after the switch"
        );
        // A publication on another day starts fresh: yesterday's newest
        // volume never judges today's restarted cumulative.
        let mut r =
            ReplayBackup::new(&history_of(&[(TEN_AM - DAY, &[42]), (TEN_AM, &[42])])).expect("set");
        assert!(r.select(TEN_AM - DAY + 1));
        assert_eq!(
            r.dedup_mut().admit_tick(&t, &b, u8::MAX, 0),
            BackupVerdict::Accept
        );
        assert!(r.select(TEN_AM + 1));
        let low = tick(42, 5, 900, 10.0);
        assert_eq!(
            r.dedup_mut().admit_tick(&low, &bytes(&low, 0), u8::MAX, 0),
            BackupVerdict::Accept,
            "today's lower cumulative is not judged older than yesterday's"
        );
    }

    /// Review 2026-10-02, F2: a republication (here the held subset after a
    /// truncated subscribe, 1.25 s later) keeps the dedup state of the
    /// contracts that stay, so the second copy already in flight is still
    /// dropped; a contract new to the set starts fresh; a publication of
    /// another IST day carries nothing.
    #[test]
    fn test_regression_adopt_carries_state_for_contracts_that_stay_in_the_set() {
        let inst = |s: u64| SubscribeInstrument {
            security_id: s,
            segment: ExchangeSegment::NseFno,
        };
        let _guard = TEST_PUBLISH_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut d = BackupDedup::new();
        publish_backup_set(&[inst(42), inst(43), inst(44)], TEN_AM);
        d.on_frame(0, 1);
        let t = tick(42, 100, 1_000, 10.0);
        let b = bytes(&t, 0);
        assert_eq!(d.admit_tick(&t, &b, 0, 1), BackupVerdict::Accept);
        // The held subset is republished; the drain adopts it.
        publish_backup_set(&[inst(42), inst(45)], TEN_AM + 1_250_000_000);
        d.on_frame(0, 2);
        assert_eq!(d.len(), 2);
        assert_eq!(
            d.admit_tick(&t, &b, 4, 3),
            BackupVerdict::DropIdentical,
            "the other socket's in-flight copy is still a second copy"
        );
        let fresh = tick(45, 7, 1_000, 10.0);
        assert_eq!(
            d.admit_tick(&fresh, &bytes(&fresh, 0), 4, 4),
            BackupVerdict::Accept
        );
        // The next day's publication carries nothing.
        publish_backup_set(&[inst(42)], TEN_AM + DAY);
        d.on_frame(0, 5);
        let low = tick(42, 5, 900, 10.0);
        assert_eq!(
            d.admit_tick(&low, &bytes(&low, 0), 0, 6),
            BackupVerdict::Accept,
            "a new day's restarted cumulative is not judged by yesterday's"
        );
        publish_backup_set(&[], TEN_AM + DAY);
        d.on_frame(0, 7);
        assert!(d.is_empty());
    }

    /// A replayed frame carries no socket: the second identical copy is still
    /// dropped, and a third (the other socket's repeat) pairs with the next.
    #[test]
    fn test_regression_replay_unknown_socket_drops_the_second_copy() {
        let mut r = ReplayBackup::new(&history_of(&[(1, &[42])])).expect("a set");
        assert!(r.select(1));
        let t = tick(42, 100, 1_000, 10.0);
        let b = bytes(&t, 0);
        let d = r.dedup_mut();
        assert_eq!(d.admit_tick(&t, &b, u8::MAX, 0), BackupVerdict::Accept);
        assert_eq!(
            d.admit_tick(&t, &b, u8::MAX, 0),
            BackupVerdict::DropIdentical
        );
        let pkt = [6u8, 16, 0, 2, 42, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(d.admit_aux(42, SEG, &pkt, u8::MAX), BackupVerdict::Accept);
        assert_eq!(
            d.admit_aux(42, SEG, &pkt, u8::MAX),
            BackupVerdict::DropIdentical
        );
    }
    proptest! {
        /// 2026-12-24: the counter may fall at any packet, and any reading may
        /// be too high or too low. With one packet a second, no packet is
        /// folded twice at any lag; within four packets of lag every packet
        /// both sockets deliver is folded exactly once, live and in replay.
        #[test]
        fn proptest_volume_falls_never_hide_or_double_a_packet(
            steps in proptest::collection::vec((1u32..50, 0u8..20, 0u32..1_000_000), 1..60),
            order in proptest::collection::vec(any::<bool>(), 0..160),
            lag in 1usize..30,
            replay in any::<bool>(),
        ) {
            let mut cum = 5_000u32;
            let stream: Vec<ParsedTick> = steps
                .iter()
                .enumerate()
                .map(|(i, (step, kind, by))| {
                    cum = if *kind == 0 { by % (cum + 1) } else { cum + step };
                    let read = match kind {
                        1 => cum + by + 1,
                        2 => by % (cum + 1),
                        _ => cum,
                    };
                    tick(42, read, 1_000 + i as u32, 10.0)
                })
                .collect();
            let mut d = dedup_with(&[42]);
            let mut folds = vec![0u32; stream.len()];
            let (mut ia, mut ib, mut k) = (0usize, 0usize, 0usize);
            while ia < stream.len() || ib < stream.len() {
                let take_a = if ia >= stream.len() {
                    false
                } else if ib >= stream.len() || ia + lag <= ib {
                    true
                } else if ib + lag <= ia {
                    false
                } else {
                    order.get(k).copied().unwrap_or(true)
                };
                k += 1;
                let (conn, idx) = if take_a { (0u8, &mut ia) } else { (4u8, &mut ib) };
                let at = *idx;
                *idx += 1;
                let t = &stream[at];
                let conn = if replay { u8::MAX } else { conn };
                if !d.admit_tick(t, &bytes(t, 0), conn, k as u64).is_drop() {
                    folds[at] += 1;
                }
            }
            for (i, n) in folds.iter().enumerate() {
                prop_assert!(*n <= 1, "packet {} folded {} times", i, n);
                if lag <= 4 {
                    prop_assert_eq!(*n, 1, "packet {} was not folded", i);
                }
            }
        }

        /// Two sockets carry the same stream of trades, each possibly
        /// delayed against the other, interleaved in any order. Whatever the
        /// order, the accepted stream's cumulative volume never goes
        /// backwards and sums to exactly the true total — volume is never
        /// double counted and never lost while either socket delivers. Audit
        /// M2: every packet reaches the fold (Accept or AcceptLate).
        #[test]
        fn proptest_two_socket_interleave_never_double_counts(
            steps in proptest::collection::vec(1u32..50, 1..40),
            order in proptest::collection::vec(any::<bool>(), 0..120),
        ) {
            let mut cum = 0u32;
            let stream: Vec<(ParsedTick, Vec<u8>)> = steps
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    cum += *s;
                    let t = tick(42, cum, 1_000 + i as u32, 10.0);
                    let b = bytes(&t, 0);
                    (t, b)
                })
                .collect();
            let total = cum;
            let mut d = dedup_with(&[42]);
            let (mut ia, mut ib) = (0usize, 0usize);
            let mut accepted: Vec<u32> = Vec::new();
            let mut folded = vec![false; stream.len()];
            let mut k = 0usize;
            while ia < stream.len() || ib < stream.len() {
                let take_a = if ia >= stream.len() {
                    false
                } else if ib >= stream.len() {
                    true
                } else {
                    order.get(k).copied().unwrap_or(true)
                };
                k += 1;
                let (conn, idx) = if take_a { (0u8, &mut ia) } else { (4u8, &mut ib) };
                let at = *idx;
                let (t, b) = &stream[at];
                *idx += 1;
                let verdict = d.admit_tick(t, b, conn, k as u64);
                if verdict == BackupVerdict::Accept {
                    accepted.push(t.volume);
                }
                if !verdict.is_drop() {
                    folded[at] = true;
                }
            }
            prop_assert!(accepted.windows(2).all(|w| w[0] < w[1]), "cumulative went backwards");
            let mut prev = 0u32;
            let summed: u64 = accepted.iter().map(|c| { let d = c - prev; prev = *c; u64::from(d) }).sum();
            prop_assert_eq!(summed, u64::from(total));
            prop_assert_eq!(accepted.last().copied(), Some(total));
            prop_assert!(folded.iter().all(|f| *f), "a packet was dropped without being folded");
        }

        /// Review of audit M2 (2026-10-04): each socket may skip packets the
        /// other delivers (the vendor conflates a slow consumer), and the two
        /// stay within `lag` packets of each other, up to well past the ring.
        /// Whatever the order, no packet is ever folded twice; within four
        /// packets, every packet BOTH sockets delivered is folded exactly once.
        #[test]
        fn proptest_conflating_sockets_never_fold_a_packet_twice(
            steps in proptest::collection::vec(1u32..50, 1..40),
            carried_by in proptest::collection::vec(0u8..3, 40),
            order in proptest::collection::vec(any::<bool>(), 0..120),
            lag in 1usize..30,
        ) {
            let mut cum = 0u32;
            let stream: Vec<(ParsedTick, Vec<u8>)> = steps
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    cum += *s;
                    let t = tick(42, cum, 1_000 + i as u32, 10.0);
                    let b = bytes(&t, 0);
                    (t, b)
                })
                .collect();
            // 0: both sockets carry the packet; 1: only socket 0; 2: only 4.
            let on = |conn: u8, i: usize| match carried_by[i] {
                0 => true,
                1 => conn == 0,
                _ => conn == 4,
            };
            let mut d = dedup_with(&[42]);
            let mut folds = vec![0u32; stream.len()];
            let (mut ia, mut ib) = (0usize, 0usize);
            let mut k = 0usize;
            while ia < stream.len() || ib < stream.len() {
                let take_a = if ia >= stream.len() {
                    false
                } else if ib >= stream.len() || ia + lag <= ib {
                    true
                } else if ib + lag <= ia {
                    false
                } else {
                    order.get(k).copied().unwrap_or(true)
                };
                k += 1;
                let (conn, idx) = if take_a { (0u8, &mut ia) } else { (4u8, &mut ib) };
                let at = *idx;
                *idx += 1;
                if !on(conn, at) {
                    continue;
                }
                let (t, b) = &stream[at];
                if !d.admit_tick(t, b, conn, k as u64).is_drop() {
                    folds[at] += 1;
                }
            }
            for (i, n) in folds.iter().enumerate() {
                prop_assert!(*n <= 1, "packet {} folded {} times", i, n);
                if carried_by[i] == 0 && lag <= 4 {
                    prop_assert_eq!(*n, 1, "packet {} on both sockets was not folded", i);
                }
            }
        }
    }

    #[test]
    fn test_live_kept_keeps_live_numbers_drops_only_twins_and_falls_back_otherwise() {
        let mut k = LiveKept::new(&[(42, SEG)], &[100, 102]);
        assert_eq!(k.sizes(), (1, 2));
        k.begin_segment();
        k.note_packet(42, SEG, Some(100), b"copy-a");
        k.note_packet(42, SEG, Some(999), b"never-written");
        k.note_packet(7, SEG, Some(100), b"not-a-backup-contract");
        // Live's number is kept even when the dedup drops it.
        assert!(!k.judge(42, SEG, Some(100), b"copy-a", true));
        // Not live's number, but its twin is: dropped, even if the dedup keeps it.
        assert!(k.judge(42, SEG, Some(101), b"copy-a", false));
        // Neither the number nor a twin: the dedup decides.
        assert!(!k.judge(42, SEG, Some(103), b"lost-by-live", false));
        assert!(k.judge(42, SEG, Some(104), b"never-written", true));
        assert!(!k.judge(42, SEG, None, b"x", false));
        // Outside the set (another segment of the same id too): the dedup.
        assert!(!k.judge(42, 1, Some(999), b"copy-a", false));
        assert!(k.judge(7, SEG, Some(100), b"copy-a", true));
        assert_eq!(
            k.counts(),
            LiveKeptCounts {
                judged: 5,
                kept: 1,
                kept_against_dedup: 1,
                dropped_for_twin: 1,
                dropped_against_dedup: 1,
                fallback: 3,
                fallback_kept: 2,
                duplicates_written: 0,
            }
        );
    }

    #[test]
    fn test_live_kept_twins_last_two_segments_and_counts_a_duplicate() {
        let mut k = LiveKept::new(&[(42, SEG)], &[200]);
        k.begin_segment();
        k.note_packet(42, SEG, Some(200), b"twin");
        k.begin_segment();
        // The twin noted one segment earlier still counts...
        assert!(k.judge(42, SEG, Some(201), b"twin", false));
        k.begin_segment();
        // ...two segments earlier it no longer does: the dedup decides.
        assert!(!k.judge(42, SEG, Some(202), b"twin", false));
        // The live copy arriving after the fallback kept its twin: counted.
        assert!(!k.judge(42, SEG, Some(200), b"twin", true));
        assert_eq!(k.counts().duplicates_written, 1);
        assert_eq!(
            LiveKept::fingerprint(b"twin"),
            LiveKept::fingerprint(b"twin")
        );
        assert_ne!(
            LiveKept::fingerprint(b"twin"),
            LiveKept::fingerprint(b"twim")
        );
    }

    #[test]
    fn test_begin_segment_retires_the_fingerprints_two_segments_old() {
        let mut k = LiveKept::new(&[(1, SEG)], &[10]);
        k.begin_segment();
        k.note_packet(1, SEG, Some(10), b"p");
        k.begin_segment();
        assert!(
            k.judge(1, SEG, Some(11), b"p", false),
            "one segment old: a twin"
        );
        k.begin_segment();
        assert!(
            !k.judge(1, SEG, Some(12), b"p", false),
            "two segments old: forgotten"
        );
    }

    #[test]
    fn test_note_packet_records_only_live_numbers_of_backup_contracts() {
        let mut k = LiveKept::new(&[(1, SEG)], &[10]);
        k.begin_segment();
        k.note_packet(1, SEG, Some(11), b"not-live");
        k.note_packet(2, SEG, Some(10), b"not-backup");
        k.note_packet(1, SEG, None, b"no-number");
        for p in [&b"not-live"[..], b"not-backup", b"no-number"] {
            assert!(!k.judge(1, SEG, Some(99), p, false), "{p:?} is no twin");
        }
        assert!(k.covers(1, SEG) && !k.covers(2, SEG) && !k.covers(1, 1));
    }

    #[test]
    fn test_set_live_kept_and_live_kept_mut_install_the_record() {
        let mut r = ReplayBackup::new(&PersistedBackupHistory {
            publications: vec![PersistedBackupSet {
                published_at_nanos: 1,
                contracts: vec![(1, SEG)],
                process_started_at_nanos: 0,
            }],
            ..PersistedBackupHistory::default()
        })
        .expect("a history with a contract");
        assert!(r.live_kept_mut().is_none());
        r.set_live_kept(LiveKept::new(&[(1, SEG)], &[5]));
        assert_eq!(r.live_kept_mut().map(|k| k.sizes()), Some((1, 1)));
    }

    #[test]
    fn test_note_live_row_fills_backup_and_repeat_numbers_wrote_repeat_and_repeat_numbers() {
        use tickvault_storage::day_repair_coverage::LiveRow;
        let mut k = LiveKept::new(&[(1, SEG)], &[]);
        k.note_live_row(LiveRow {
            seq: 10,
            backup: true,
            repeat: false,
        });
        k.note_live_row(LiveRow {
            seq: 11,
            backup: false,
            repeat: true,
        });
        k.note_live_row(LiveRow {
            seq: 12,
            backup: true,
            repeat: true,
        });
        k.note_live_row(LiveRow {
            seq: 12,
            backup: true,
            repeat: true,
        });
        assert_eq!(k.sizes(), (1, 2));
        assert_eq!(k.repeat_numbers(), 2);
        assert!(k.wrote_repeat(11) && k.wrote_repeat(12) && !k.wrote_repeat(10));
        k.begin_segment();
        k.note_packet(1, SEG, Some(10), b"x");
        assert!(!k.judge(1, SEG, Some(10), b"x", true));
        assert!(
            !k.judge(1, SEG, Some(11), b"y", false),
            "a repeat number alone is not a backup number"
        );
    }

    #[test]
    fn test_contracts_published_on_unions_only_that_ist_day() {
        // 2026-11-20 00:00 IST = 2026-11-19T18:30Z.
        let day_start_utc_nanos = 1_795_113_000_i64 * 1_000_000_000;
        let ist_day = ist_day_of_nanos(day_start_utc_nanos);
        let hist = PersistedBackupHistory {
            publications: vec![
                PersistedBackupSet {
                    published_at_nanos: day_start_utc_nanos - 1,
                    contracts: vec![(1, SEG)],
                    process_started_at_nanos: 0,
                },
                PersistedBackupSet {
                    published_at_nanos: day_start_utc_nanos,
                    contracts: vec![(5, SEG), (4, SEG)],
                    process_started_at_nanos: 0,
                },
                PersistedBackupSet {
                    published_at_nanos: day_start_utc_nanos + 3_600 * 1_000_000_000,
                    contracts: vec![(4, SEG), (6, 1)],
                    process_started_at_nanos: 0,
                },
                PersistedBackupSet {
                    published_at_nanos: day_start_utc_nanos + 86_400 * 1_000_000_000,
                    contracts: vec![(9, SEG)],
                    process_started_at_nanos: 0,
                },
            ],
            ..PersistedBackupHistory::default()
        };
        assert_eq!(
            contracts_published_on(&hist, ist_day),
            vec![(4, SEG), (5, SEG), (6, 1)]
        );
        assert!(contracts_published_on(&hist, ist_day + 10).is_empty());
    }

    proptest! {
        /// Over random backup sets, numbers, twins and dedup verdicts, within
        /// one segment: a backup contract's packet is kept when live wrote
        /// its number, dropped when live wrote a twin instead, and otherwise
        /// (and for every other contract) the dedup decides.
        #[test]
        fn proptest_live_kept_matches_live_for_backup_and_dedup_elsewhere(
            set in proptest::collection::btree_set(0u64..20, 0..8),
            kept in proptest::collection::btree_set(0u64..200, 0..60),
            packets in proptest::collection::vec((0u64..20, 0u64..200, 0u8..30, any::<bool>()), 0..200),
        ) {
            let contracts: Vec<(u64, u8)> = set.iter().map(|&s| (s, SEG)).collect();
            let seqs: Vec<u64> = kept.iter().copied().collect();
            let mut k = LiveKept::new(&contracts, &seqs);
            k.begin_segment();
            let mut twins = std::collections::BTreeSet::new();
            for (sid, seq, body, _) in &packets {
                k.note_packet(*sid, SEG, Some(*seq), &[*body, *sid as u8]);
                if set.contains(sid) && kept.contains(seq) {
                    twins.insert([*body, *sid as u8]);
                }
            }
            for (sid, seq, body, dedup) in packets {
                let bytes = [body, sid as u8];
                let dropped = k.judge(sid, SEG, Some(seq), &bytes, dedup);
                if !set.contains(&sid) {
                    prop_assert_eq!(dropped, dedup);
                } else if kept.contains(&seq) {
                    prop_assert!(!dropped);
                } else if twins.contains(&bytes) {
                    prop_assert!(dropped);
                } else {
                    prop_assert_eq!(dropped, dedup);
                }
            }
        }
    }

    #[test]
    fn test_published_keys_returns_sorted_published_contracts() {
        let _guard = TEST_PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let set = [
            SubscribeInstrument {
                security_id: 900,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 100,
                segment: ExchangeSegment::NseFno,
            },
        ];
        publish_backup_set(&set, 1_700_000_000_000_000_000);
        let keys = published_keys();
        assert_eq!(keys, vec![(100, SEG), (900, SEG)]);
        publish_backup_set(&[], 1_700_000_001_000_000_000);
        assert!(published_keys().is_empty());
    }

    #[test]
    fn test_dedup_mut_exposes_selected_replay_dedup_table() {
        let ts = 1_700_000_000_000_000_000_i64;
        let history = PersistedBackupHistory {
            publications: vec![PersistedBackupSet {
                published_at_nanos: ts,
                process_started_at_nanos: ts,
                contracts: vec![(500, SEG)],
            }],
            trimmed_through_day: None,
        };
        let mut replay = ReplayBackup::new(&history).expect("non-empty history");
        assert!(replay.select(ts + 1_000));
        assert!(
            !replay.dedup_mut().is_empty(),
            "dedup_mut must expose active replay dedup table after select"
        );
        assert!(
            replay.dedup_mut().holds(500, SEG),
            "dedup_mut table must hold the selected published contract"
        );
    }
}
