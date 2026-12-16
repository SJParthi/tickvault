#![cfg(test)]

use super::{
    DhanEndpointType, PER_CONN_LAST_TICK_MILLIS, record_connection_tick, session_open_utc_millis,
    slot_delivery_age_secs, worst_connection_tick_age_secs, worst_connection_tick_age_secs_with,
};
use std::sync::atomic::Ordering;

/// `PER_CONN_LAST_TICK_MILLIS` is process-global and every test here seeds
/// ALL of it, so running two in parallel makes each stomp the other's
/// fixture. Caught on the first run of this module: the depth-200 case
/// failed in the suite and passed alone. Serialized behind one lock, the
/// same shape `tv_api_token_prod_guard.rs` uses for the env-var races.
/// Poisoning is tolerated — a panicking sibling must not cascade.
static SLOTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_slots() -> std::sync::MutexGuard<'static, ()> {
    SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Seeds every slot to `now` so the assertions below are deterministic
/// despite `PER_CONN_LAST_TICK_MILLIS` being process-global.
fn seed_all_fresh(now_millis: i64) {
    for slot in &PER_CONN_LAST_TICK_MILLIS {
        slot.store(now_millis, Ordering::Relaxed);
    }
}

/// The 2026-09-02 false page, pinned.
///
/// A depth-200 socket carries ONE option contract. It went 56 minutes
/// without a frame because the strike was quiet, and the alarm called the
/// socket deaf — flipping seven times in an hour. Silence on a
/// one-instrument socket is not evidence about the socket.
#[test]
fn a_silent_depth200_socket_does_not_drive_the_worst_age() {
    let _guard = lock_slots();
    let now = 1_800_000_000_000_i64;
    seed_all_fresh(now);
    let d200 = DhanEndpointType::Depth200.jitter_base();
    // One hour of silence on a depth-200 slot.
    record_connection_tick(d200, now - 3_600_000);

    let worst = worst_connection_tick_age_secs(now).expect("some slot has ticked");
    assert!(
        worst < 60,
        "a quiet depth-200 contract must not drive the deaf-socket gauge; got {worst}s"
    );
}

/// The other half: the gauge must still catch what it exists for. A
/// main-feed socket carries thousands of instruments, so silence there is
/// genuinely diagnostic and MUST still be reported.
#[test]
fn a_silent_main_feed_socket_still_drives_the_worst_age() {
    let _guard = lock_slots();
    let now = 1_800_000_000_000_i64;
    seed_all_fresh(now);
    let main = DhanEndpointType::MainFeed.jitter_base();
    record_connection_tick(main, now - 3_600_000);

    let worst = worst_connection_tick_age_secs(now).expect("some slot has ticked");
    assert_eq!(
        worst, 3_600,
        "a silent MAIN-FEED socket is the case this gauge exists for"
    );
}

/// Depth-20 carries up to 50 instruments, so it keeps its place too.
#[test]
fn a_silent_depth20_socket_still_drives_the_worst_age() {
    let _guard = lock_slots();
    let now = 1_800_000_000_000_i64;
    seed_all_fresh(now);
    let d20 = DhanEndpointType::Depth20.jitter_base();
    record_connection_tick(d20, now - 1_800_000);

    let worst = worst_connection_tick_age_secs(now).expect("some slot has ticked");
    assert_eq!(worst, 1_800, "depth-20 silence stays diagnostic");
}

/// 2026-09-26: the depth account's depth-200 slots (21..26) carry one
/// contract each too, so the same exclusion must cover them. Its depth-20
/// slots (16..21) stay diagnostic, like the primary account's.
#[test]
fn the_depth_accounts_slots_follow_the_same_rules() {
    use tickvault_core::websocket::pool_budget::DhanAccount;
    let _guard = lock_slots();
    let now = 1_800_000_000_000_i64;

    seed_all_fresh(now);
    let depth_d200 = DhanAccount::Depth.jitter_base(DhanEndpointType::Depth200);
    assert_eq!(depth_d200, 21);
    record_connection_tick(depth_d200 + 4, now - 3_600_000);
    let worst = worst_connection_tick_age_secs(now).expect("some slot has ticked");
    assert!(
        worst < 60,
        "a quiet depth-account depth-200 contract must not drive the gauge; got {worst}s"
    );

    seed_all_fresh(now);
    let depth_d20 = DhanAccount::Depth.jitter_base(DhanEndpointType::Depth20);
    assert_eq!(depth_d20, 16);
    record_connection_tick(depth_d20, now - 1_800_000);
    let worst = worst_connection_tick_age_secs(now).expect("some slot has ticked");
    assert_eq!(
        worst, 1_800,
        "depth-account depth-20 silence stays diagnostic"
    );
}

/// 2026-10-12 (a Monday) 10:00:00 IST and 09:15:00 IST, as UTC epoch ms.
const TEN_AM_IST_MS: i64 = 1_791_779_400_000;
const OPEN_IST_MS: i64 = 1_791_776_700_000;

#[test]
fn test_session_open_utc_millis_is_0915_ist_of_the_same_ist_day() {
    assert_eq!(session_open_utc_millis(TEN_AM_IST_MS), OPEN_IST_MS);
    assert_eq!(session_open_utc_millis(OPEN_IST_MS), OPEN_IST_MS);
    // 23:59 IST the same day still maps to that day's open.
    let late = OPEN_IST_MS + (14 * 3_600 + 44 * 60) * 1_000;
    assert_eq!(session_open_utc_millis(late), OPEN_IST_MS);
    // 00:01 IST the next day maps to the next open.
    let next = OPEN_IST_MS + (14 * 3_600 + 46 * 60) * 1_000;
    assert_eq!(session_open_utc_millis(next), OPEN_IST_MS + 86_400_000);
}

#[test]
fn test_slot_delivery_age_secs_never_delivering_socket_ages_from_subscribe_or_open() {
    // Delivered: the last frame wins, as before.
    assert_eq!(
        slot_delivery_age_secs(TEN_AM_IST_MS, TEN_AM_IST_MS - 7_000, Some(1)),
        Some(7)
    );
    // Never subscribed: an unused slot is not a fault.
    assert_eq!(slot_delivery_age_secs(TEN_AM_IST_MS, 0, None), None);
    // Dialled at 08:30, nothing by 10:00: aged from 09:15, not 08:30.
    let dialled_0830 = OPEN_IST_MS - 45 * 60 * 1_000;
    assert_eq!(
        slot_delivery_age_secs(TEN_AM_IST_MS, 0, Some(dialled_0830)),
        Some(45 * 60)
    );
    // Before 09:15 the pre-open silence is not a fault.
    assert_eq!(
        slot_delivery_age_secs(OPEN_IST_MS - 60_000, 0, Some(dialled_0830)),
        None
    );
    // Subscribed mid-session: aged from the subscribe.
    assert_eq!(
        slot_delivery_age_secs(TEN_AM_IST_MS, 0, Some(TEN_AM_IST_MS - 600_000)),
        Some(600)
    );
    // A clock stepped back reads 0, never a wrapped huge age.
    assert_eq!(
        slot_delivery_age_secs(TEN_AM_IST_MS, TEN_AM_IST_MS + 5_000, None),
        Some(0)
    );
}

/// PR54, pinned: a depth-20 socket that subscribed at the morning dial and
/// never sent a frame drives the deaf-socket gauge. Before PR54 it was
/// skipped as "never ticked" and paged nothing.
#[test]
fn test_worst_connection_tick_age_secs_with_a_never_delivering_depth20_socket_pages() {
    let _guard = lock_slots();
    let now = TEN_AM_IST_MS;
    let dead_d20 = DhanEndpointType::Depth20.jitter_base() + 1;
    let quiet_d200 = DhanEndpointType::Depth200.jitter_base() + 1;
    seed_all_fresh(now);
    PER_CONN_LAST_TICK_MILLIS[usize::from(dead_d20)].store(0, Ordering::Relaxed);
    PER_CONN_LAST_TICK_MILLIS[usize::from(quiet_d200)].store(0, Ordering::Relaxed);
    let dialled_0900 = OPEN_IST_MS - 15 * 60 * 1_000;
    let subscribed = |slot: u8| (slot == dead_d20 || slot == quiet_d200).then_some(dialled_0900);
    assert_eq!(
        worst_connection_tick_age_secs_with(now, subscribed),
        Some(45 * 60),
        "the never-delivering depth-20 socket is 45 minutes deaf at 10:00"
    );
    // Without its subscribe stamp it is an unused slot, skipped as before.
    assert_eq!(
        worst_connection_tick_age_secs_with(now, |_| None),
        Some(0),
        "an unused slot never drives the gauge"
    );
    // A depth-200 slot stays excluded even when it never delivered.
    let only_d200 = |slot: u8| (slot == quiet_d200).then_some(dialled_0900);
    PER_CONN_LAST_TICK_MILLIS[usize::from(dead_d20)].store(now, Ordering::Relaxed);
    assert_eq!(worst_connection_tick_age_secs_with(now, only_d200), Some(0));
    seed_all_fresh(now);
}

#[test]
fn test_record_connection_tick_stamps_slot_increments_frames_and_ignores_oob() {
    let _guard = lock_slots();
    let slot = DhanEndpointType::MainFeed.jitter_base() + 2;
    let idx = usize::from(slot);
    let frames_before = super::PER_CONN_FRAMES[idx].load(Ordering::Relaxed);
    let t1 = 1_800_123_456_000_i64;
    let t2 = t1 + 5_000;

    record_connection_tick(slot, t1);
    assert_eq!(
        PER_CONN_LAST_TICK_MILLIS[idx].load(Ordering::Relaxed),
        t1,
        "first stamp must write recv_millis to the connection slot"
    );
    assert_eq!(
        super::PER_CONN_FRAMES[idx].load(Ordering::Relaxed),
        frames_before + 1,
        "first stamp must increment the slot frame counter"
    );

    record_connection_tick(slot, t2);
    assert_eq!(
        PER_CONN_LAST_TICK_MILLIS[idx].load(Ordering::Relaxed),
        t2,
        "subsequent stamp must overwrite with the newer recv_millis"
    );
    assert_eq!(
        super::PER_CONN_FRAMES[idx].load(Ordering::Relaxed),
        frames_before + 2,
        "subsequent stamp must increment the slot frame counter again"
    );

    // Out-of-range indices must be silently dropped without panicking or
    // wrapping into an existing slot.
    record_connection_tick(super::MAX_TOTAL_DHAN_CONNECTIONS, t2 + 1_000);
    record_connection_tick(u8::MAX, t2 + 2_000);
    assert_eq!(
        PER_CONN_LAST_TICK_MILLIS[idx].load(Ordering::Relaxed),
        t2,
        "out-of-range connection indices must never clobber valid slots"
    );
    assert_eq!(
        super::PER_CONN_FRAMES[idx].load(Ordering::Relaxed),
        frames_before + 2,
        "out-of-range connection indices must never increment valid frame counters"
    );
}
