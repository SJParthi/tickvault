#![cfg(test)]
//! Tests of the owner's trading buttons.

use super::*;
use proptest::prelude::*;
use std::sync::atomic::AtomicUsize;

const T0: i64 = 1_798_000_000 * NANOS_PER_SEC;

static DIRS: AtomicUsize = AtomicUsize::new(0);

fn dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "tv-owner-control-{}-{}",
        std::process::id(),
        DIRS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn started(d: &Path) -> OwnerControl {
    let c = OwnerControl::new();
    assert_eq!(c.load(&d.join("s.json"), T0), LoadedDoc::Absent);
    c
}

fn healthy(c: &OwnerControl, now: i64) {
    c.note_runtime(RuntimeReport {
        at_ist_ns: now,
        seq: c.seq(),
        halt: RuntimeHalt::Owner,
        loss_limit_broken: false,
        open_positions: 0,
    });
}

fn at(secs: i64) -> i64 {
    T0 + secs * NANOS_PER_SEC
}

#[test]
fn test_is_enabled_off_entry_block_blocks_nothing_and_every_press_is_refused() {
    let c = OwnerControl::new();
    assert!(!c.is_enabled());
    assert_eq!(c.entry_block(Some(0), 1), None);
    assert_eq!(c.entry_block(None, 1), None);
    assert_eq!(c.apply(&Action::Stop, "a", T0), Err(Refusal::SwitchedOff));
    assert!(!c.is_stopped(), "a refused press leaves no gate closed");
}

#[test]
fn test_apply_stop_is_stopped_until_resume_and_old_signals_never_fire() {
    let d = dir();
    let c = started(&d);
    let slot = c.strategy_slot("alpha");
    assert_eq!(c.entry_block(slot, T0), None);
    let a = c.apply(&Action::Stop, "r1", at(1)).unwrap();
    assert!(a.saved && !a.repeated);
    assert!(c.is_stopped());
    assert_eq!(
        c.entry_block(slot, i64::MAX - 1),
        Some(EntryBlock::StoppedAll)
    );
    healthy(&c, at(2));
    let r = c
        .apply(&Action::Resume { seq: a.seq }, "r2", at(3))
        .unwrap();
    assert!(r.saved);
    assert!(!c.is_stopped());
    assert_eq!(
        c.entry_block(slot, at(2)),
        Some(EntryBlock::StoppedAll),
        "a signal decided before the resume stays refused"
    );
    assert_eq!(c.entry_block(slot, at(3)), None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_load_seq_and_snapshot_keep_a_stop_and_a_pause_across_a_restart() {
    let d = dir();
    let c = started(&d);
    c.apply(&Action::Stop, "r1", at(1)).unwrap();
    c.apply(
        &Action::Pause {
            recipe: "alpha".into(),
        },
        "r2",
        at(2),
    )
    .unwrap();
    let again = OwnerControl::new();
    assert!(matches!(
        again.load(&d.join("s.json"), at(9)),
        LoadedDoc::Doc(_)
    ));
    assert!(again.is_stopped());
    assert_eq!(again.seq(), 2);
    let s = again.snapshot();
    assert_eq!(s.doc.stop.map(|x| x.since_ist_ns), Some(at(1)));
    assert_eq!(s.doc.paused.len(), 1);
    // A new version of the strategy has the same name, so it stays paused.
    let slot = again.strategy_slot("alpha");
    healthy(&again, at(10));
    again
        .apply(&Action::Resume { seq: 2 }, "r3", at(10))
        .unwrap();
    assert_eq!(again.entry_block(slot, at(11)), Some(EntryBlock::Paused));
    assert_eq!(again.entry_block(again.strategy_slot("beta"), at(11)), None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_read_doc_unreadable_file_starts_stopped() {
    for body in ["", "{}", "{\"version\":1}\n0000", "not json\nffff"] {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("s.json");
        std::fs::write(&p, body).unwrap();
        assert!(matches!(read_doc(&p), LoadedDoc::Unreadable(_)), "{body:?}");
        let c = OwnerControl::new();
        assert!(matches!(c.load(&p, T0), LoadedDoc::Unreadable(_)));
        assert!(c.is_stopped(), "{body:?} must start stopped");
        // The owner can still release it once the runtime is healthy.
        healthy(&c, T0);
        let seq = c.seq();
        assert!(c.apply(&Action::Resume { seq }, "r", T0).is_ok());
        assert!(matches!(read_doc(&p), LoadedDoc::Doc(_)));
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn test_write_doc_round_trips_and_one_flipped_byte_is_refused() {
    let d = dir();
    let p = d.join("s.json");
    let doc = ControlDoc {
        version: DOC_VERSION,
        seq: 7,
        ..ControlDoc::default()
    };
    write_doc(&p, &doc).unwrap();
    assert_eq!(read_doc(&p), LoadedDoc::Doc(Box::new(doc)));
    let mut bytes = std::fs::read(&p).unwrap();
    let i = bytes.iter().position(|b| *b == b'7').unwrap();
    bytes[i] = b'8';
    std::fs::write(&p, bytes).unwrap();
    assert!(matches!(read_doc(&p), LoadedDoc::Unreadable(_)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_resume_refused_for_every_other_cause() {
    let d = dir();
    let c = started(&d);
    let seq = c.apply(&Action::Stop, "r1", at(1)).unwrap().seq;
    let resume = Action::Resume { seq };
    assert_eq!(c.apply(&resume, "r2", at(2)), Err(Refusal::RuntimeSilent));
    let report = |halt, loss| RuntimeReport {
        at_ist_ns: at(2),
        seq,
        halt,
        loss_limit_broken: loss,
        open_positions: 0,
    };
    c.note_runtime(report(RuntimeHalt::Other, false));
    assert_eq!(
        c.apply(&resume, "r2", at(2)),
        Err(Refusal::HaltedForOtherReason)
    );
    c.note_runtime(report(RuntimeHalt::Owner, true));
    assert_eq!(c.apply(&resume, "r2", at(2)), Err(Refusal::LossLimitBroken));
    c.note_runtime(report(RuntimeHalt::Owner, false));
    assert_eq!(
        c.apply(
            &resume,
            "r2",
            at(2) + (RUNTIME_SILENT_SECS + 1) * NANOS_PER_SEC
        ),
        Err(Refusal::RuntimeSilent),
        "an old report is no report"
    );
    assert!(c.is_stopped());
    assert!(c.apply(&resume, "r2", at(2)).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_late_resume_never_releases_a_newer_stop_and_a_repeat_is_harmless() {
    let d = dir();
    let c = started(&d);
    let first = c.apply(&Action::Stop, "s1", at(1)).unwrap().seq;
    let second = c.apply(&Action::Stop, "s2", at(2)).unwrap().seq;
    healthy(&c, at(3));
    assert_eq!(
        c.apply(&Action::Resume { seq: first }, "r1", at(3)),
        Err(Refusal::StaleView)
    );
    assert!(c.is_stopped());
    c.apply(&Action::Resume { seq: second }, "r2", at(3))
        .unwrap();
    let again = c.apply(&Action::Stop, "s2", at(4)).unwrap();
    assert!(again.repeated);
    assert!(!c.is_stopped(), "a re-sent old stop does not stop again");
    assert_eq!(c.entry_block(c.strategy_slot("a"), at(5)), None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_needs_save_unsaved_stop_holds_and_retry_save_writes_it_but_unsaved_resume_does_not_release()
{
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let c = started(&d.join("sub"));
    // A file where the folder should be: every save fails.
    std::fs::write(d.join("sub"), "x").unwrap();
    let a = c.apply(&Action::Stop, "s1", at(1)).unwrap();
    assert!(!a.saved);
    assert!(c.needs_save() && c.is_stopped());
    assert!(!c.retry_save());
    healthy(&c, at(2));
    assert_eq!(
        c.apply(&Action::Resume { seq: a.seq }, "r1", at(2)),
        Err(Refusal::NotSaved)
    );
    assert!(c.is_stopped());
    std::fs::remove_file(d.join("sub")).unwrap();
    assert!(c.retry_save());
    assert!(!c.needs_save());
    match read_doc(&d.join("sub").join("s.json")) {
        LoadedDoc::Doc(doc) => assert!(doc.stop.is_some()),
        other => panic!("{other:?}"),
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_finish_close_ends_only_its_own_close_and_close_pending_clears() {
    let d = dir();
    let c = started(&d);
    c.note_runtime(RuntimeReport {
        at_ist_ns: at(1),
        seq: 0,
        halt: RuntimeHalt::None,
        loss_limit_broken: false,
        open_positions: 3,
    });
    c.apply(&Action::CloseAll, "c1", at(1)).unwrap();
    assert!(c.is_stopped(), "close everything also stops");
    assert_eq!(c.close_pending(), Some(at(1)));
    c.apply(&Action::CloseAll, "c2", at(2)).unwrap();
    assert_eq!(
        c.close_pending(),
        Some(at(1)),
        "a second press joins the first"
    );
    assert!(!c.finish_close(at(2), CloseOutcome::Flat, at(3)));
    assert!(c.finish_close(at(1), CloseOutcome::Flat, at(3)));
    assert_eq!(c.close_pending(), None);
    assert!(c.needs_save());
    let close = c.snapshot().doc.close.unwrap();
    assert_eq!(close.open_at_request, Some(3));
    assert_eq!(close.outcome, Some(CloseOutcome::Flat));
    assert!(c.is_stopped(), "a finished close stays stopped");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_strategy_slot_full_table_blocks_unknown_names_only_while_enabled() {
    let d = dir();
    let c = started(&d);
    for i in 0..MAX_STRATEGY_SLOTS {
        assert_eq!(c.strategy_slot(&format!("s{i}")), Some(i));
    }
    assert_eq!(c.strategy_slot("s3"), Some(3));
    assert_eq!(c.strategy_slot("extra"), None);
    assert_eq!(c.entry_block(None, at(1)), Some(EntryBlock::Paused));
    assert_eq!(
        c.apply(
            &Action::Pause {
                recipe: "extra".into()
            },
            "p",
            at(1)
        ),
        Err(Refusal::TooManyStrategies)
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_register_strategy_and_is_running_tell_a_mistyped_name() {
    let c = OwnerControl::new();
    let slot = c.register_strategy("alpha");
    assert_eq!(slot, c.strategy_slot("alpha"));
    assert!(c.is_running("alpha"));
    assert!(!c.is_running("alhpa"));
    // A name only a pause used has a slot and still is not running.
    assert!(c.strategy_slot("alhpa").is_some());
    assert!(!c.is_running("alhpa"));
}

/// Regression (2026-12-24): a save stuck on a slow disk holds the lock, and
/// the order runtime waited behind it to report the end of a close.
#[test]
fn test_regression_finish_close_never_waits_behind_a_stuck_save() {
    let d = dir();
    let c = started(&d);
    c.apply(&Action::CloseAll, "c1", at(1)).unwrap();
    let held = c.lock();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| tx.send(c.finish_close(at(1), CloseOutcome::Flat, at(2))));
        let answer = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert_eq!(answer, Ok(false), "not ended, and not waited for");
    });
    assert_eq!(c.close_pending(), Some(at(1)), "still asked for");
    assert!(c.finish_close(at(1), CloseOutcome::Flat, at(3)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_apply_resume_says_when_it_ends_an_unfinished_close() {
    let d = dir();
    let c = started(&d);
    let seq = c.apply(&Action::CloseAll, "c1", at(1)).unwrap().seq;
    healthy(&c, at(2));
    let r = c.apply(&Action::Resume { seq }, "r1", at(2)).unwrap();
    assert!(r.close_dropped);
    assert_eq!(c.close_pending(), None);
    let seq = c.apply(&Action::Stop, "s1", at(3)).unwrap().seq;
    healthy(&c, at(4));
    let r = c.apply(&Action::Resume { seq }, "r2", at(4)).unwrap();
    assert!(!r.close_dropped);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_valid_token_refuses_shell_and_path_characters() {
    assert!(valid_token("gap-up_v2.1", 64));
    for bad in ["", "a b", "a/b", "a;b", "a\"b", "é", "a\n"] {
        assert!(!valid_token(bad, 64), "{bad:?}");
    }
    assert!(!valid_token(&"a".repeat(65), 64));
}

#[test]
fn test_note_runtime_and_runtime_report_age_and_clock_step() {
    let c = OwnerControl::new();
    assert_eq!(c.runtime(at(0)), None, "never reported");
    healthy(&c, at(0));
    assert!(c.runtime(at(RUNTIME_SILENT_SECS)).is_some());
    assert_eq!(c.runtime(at(RUNTIME_SILENT_SECS + 1)), None);
    assert_eq!(
        c.runtime(at(-RUNTIME_SILENT_SECS - 1)),
        None,
        "clock stepped back"
    );
}

#[test]
fn test_action_as_str_scope_and_refusal_plain_have_words() {
    for (a, name, scope) in [
        (Action::Stop, "stop", "all"),
        (Action::CloseAll, "close-all", "all"),
        (Action::Resume { seq: 1 }, "resume", "all"),
        (Action::Pause { recipe: "x".into() }, "pause", "x"),
        (
            Action::Unpause {
                recipe: "x".into(),
                seq: 1,
            },
            "unpause",
            "x",
        ),
    ] {
        assert_eq!((a.as_str(), a.scope()), (name, scope));
    }
    assert!(Refusal::NotSaved.plain().contains("stays"));
}

proptest! {
    /// Any order of presses, repeats, restarts and failed reports: the gate
    /// is closed exactly while the last word was a stop, and a restart reads
    /// the same state back.
    #[test]
    fn proptest_presses_in_any_order_agree_with_a_simple_model(
        ops in proptest::collection::vec((0u8..7, 0u8..4, any::<bool>()), 1..40)
    ) {
        let d = dir();
        let path = d.join("s.json");
        let mut c = OwnerControl::new();
        c.load(&path, T0);
        let (mut stopped, mut paused) = (false, [false; 3]);
        let mut seen: Vec<String> = Vec::new();
        for (i, (op, pick, stale)) in ops.into_iter().enumerate() {
            let now = at(i as i64 * 10 + 10);
            let name = format!("s{}", pick % 3);
            let k = usize::from(pick % 3);
            healthy(&c, now);
            let seq = if stale { c.seq().wrapping_sub(1) } else { c.seq() };
            let id = format!("r{i}");
            match op {
                0 => { c.apply(&Action::Stop, &id, now).unwrap(); stopped = true; }
                1 => {
                    let r = c.apply(&Action::Resume { seq }, &id, now);
                    prop_assert_eq!(r.is_ok(), stopped && !stale);
                    if r.is_ok() { stopped = false; }
                }
                2 => {
                    c.apply(&Action::Pause { recipe: name }, &id, now).unwrap();
                    paused[k] = true;
                }
                3 => {
                    let r = c.apply(&Action::Unpause { recipe: name, seq }, &id, now);
                    prop_assert_eq!(r.is_ok(), paused[k] && !stale);
                    if r.is_ok() { paused[k] = false; }
                }
                4 => {
                    c = OwnerControl::new();
                    c.load(&path, now);
                }
                5 => { c.apply(&Action::CloseAll, &id, now).unwrap(); stopped = true; }
                _ => if let Some(old) = seen.last() {
                    let before = c.seq();
                    let r = c.apply(&Action::Stop, old, now).unwrap();
                    prop_assert!(r.repeated);
                    prop_assert_eq!(c.seq(), before);
                },
            }
            if op == 0 || op == 5 { seen.push(id); }
            prop_assert_eq!(c.is_stopped(), stopped);
            let later = now + 1;
            for (j, p) in paused.iter().enumerate() {
                let slot = c.strategy_slot(&format!("s{j}"));
                let want = if stopped {
                    Some(EntryBlock::StoppedAll)
                } else if *p {
                    Some(EntryBlock::Paused)
                } else {
                    None
                };
                prop_assert_eq!(c.entry_block(slot, later), want);
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Every refusal the owner can meet has its own plain words.
#[test]
fn test_plain_says_something_different_for_every_refusal() {
    let all = [
        Refusal::SwitchedOff,
        Refusal::NotReady,
        Refusal::BadRequestId,
        Refusal::BadStrategyName,
        Refusal::StaleView,
        Refusal::NotStopped,
        Refusal::TooManyStrategies,
        Refusal::RuntimeSilent,
        Refusal::HaltedForOtherReason,
        Refusal::LossLimitBroken,
        Refusal::NotSaved,
    ];
    let said: std::collections::HashSet<_> = all.iter().map(|r| r.plain()).collect();
    assert_eq!(said.len(), all.len());
    assert!(said.iter().all(|s| s.ends_with('.') && s.len() > 20));
}

/// A file too large, a folder in its place, another version and a signed line
/// that is not ours are all "unreadable", never "absent".
#[test]
fn test_read_doc_refuses_a_large_a_foreign_and_an_unreadable_file() {
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("s.json");
    let why = |p: &Path| match read_doc(p) {
        LoadedDoc::Unreadable(w) => w,
        other => panic!("{other:?}"),
    };
    let signed = |json: &str| format!("{json}\n{:016x}\n", checksum(json.as_bytes()));
    let limit = usize::try_from(MAX_FILE_BYTES).unwrap();
    std::fs::write(&p, vec![b'x'; limit + 1]).unwrap();
    assert!(why(&p).contains("too large"));
    std::fs::write(&p, signed("{\"not\":\"ours\"}")).unwrap();
    assert!(!why(&p).is_empty());
    let newer = ControlDoc {
        version: DOC_VERSION + 1,
        ..ControlDoc::default()
    };
    std::fs::write(&p, signed(&serde_json::to_string(&newer).unwrap())).unwrap();
    assert!(why(&p).contains("unknown version"));
    // A folder where the file belongs, and a path below a plain file.
    assert!(!why(&d).is_empty());
    assert!(!why(&p.join("below")).is_empty());
    assert!(write_doc(Path::new("/"), &ControlDoc::default()).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

/// More paused names on disk than `MAX_PAUSED_RECORDS`: it starts with
/// everything stopped, and says so.
#[test]
fn test_load_more_pauses_than_slots_starts_stopped() {
    let d = dir();
    let p = d.join("s.json");
    let doc = ControlDoc {
        version: DOC_VERSION,
        seq: 5,
        paused: (0..=MAX_PAUSED_RECORDS)
            .map(|i| PauseRecord {
                recipe: format!("s{i}"),
                since_ist_ns: T0,
            })
            .collect(),
        ..ControlDoc::default()
    };
    write_doc(&p, &doc).unwrap();
    let c = OwnerControl::default();
    c.load(&p, T0);
    assert!(c.is_stopped());
    assert_eq!(
        c.snapshot().doc.stop.map(|s| s.cause),
        Some("too_many_paused_strategies".to_owned())
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// Presses that name nothing, or a state the page no longer shows, change
/// nothing; an old request id is forgotten only after many newer ones.
#[test]
fn test_apply_refuses_bad_names_stale_pages_and_remembers_recent_ids() {
    let d = dir();
    let c = started(&d);
    let pause = |n: &str| Action::Pause { recipe: n.into() };
    let unpause = |n: &str, seq| Action::Unpause {
        recipe: n.into(),
        seq,
    };
    assert_eq!(
        c.apply(&pause("a b"), "r1", at(1)),
        Err(Refusal::BadStrategyName)
    );
    assert_eq!(
        c.apply(&unpause("a b", 0), "r2", at(1)),
        Err(Refusal::BadStrategyName)
    );
    let seq = c.apply(&pause("alpha"), "r3", at(1)).unwrap().seq;
    assert_eq!(
        c.apply(&unpause("alpha", seq + 1), "r4", at(2)),
        Err(Refusal::StaleView)
    );
    assert_eq!(
        c.apply(&unpause("beta", seq), "r5", at(2)),
        Err(Refusal::NotStopped)
    );
    assert_eq!(
        c.apply(&Action::Resume { seq }, "r6", at(2)),
        Err(Refusal::NotStopped)
    );
    assert_eq!(c.seq(), seq, "nothing above changed the state");
    for i in 0..=RECENT_REQUESTS {
        c.apply(&pause("alpha"), &format!("n{i}"), at(3)).unwrap();
    }
    let kept = c.snapshot().doc.recent;
    assert_eq!(kept.len(), RECENT_REQUESTS);
    assert!(!kept.contains(&"r3".to_owned()));
    let last = format!("n{RECENT_REQUESTS}");
    assert!(c.apply(&pause("alpha"), &last, at(4)).unwrap().repeated);
    let _ = std::fs::remove_dir_all(&d);
}

/// Regression (24 Dec 2026 audit): which stop was already told to the phone
/// was kept in memory only. It is now in the state file: a new press is
/// untold, a pause is not a new press, and the file holds the field only until
/// the message went out.
#[test]
fn test_note_stop_told_and_stop_told_follow_the_press_across_a_restart() {
    let d = dir();
    let p = d.join("s.json");
    let c = started(&d);
    assert!(!c.stop_told(), "no stop");
    let a = c.apply(&Action::Stop, "s1", at(1)).unwrap();
    assert!(!c.stop_told());
    assert!(std::fs::read_to_string(&p).unwrap().contains("untold_seq"));
    let reload = || {
        let again = OwnerControl::new();
        assert!(matches!(again.load(&p, at(9)), LoadedDoc::Doc(_)));
        assert!(again.is_stopped());
        again
    };
    assert!(!reload().stop_told(), "died before the message");

    assert!(c.note_stop_told(a.seq));
    assert!(c.stop_told() && c.needs_save());
    assert!(c.retry_save());
    assert!(!std::fs::read_to_string(&p).unwrap().contains("untold_seq"));
    assert!(reload().stop_told());

    // A pause under the stop is no new stop; pressing stop again is.
    let pause = Action::Pause {
        recipe: "alpha".into(),
    };
    c.apply(&pause, "p1", at(2)).unwrap();
    assert!(c.stop_told());
    let b = c.apply(&Action::CloseAll, "c1", at(3)).unwrap();
    assert!(!c.stop_told());
    assert!(c.note_stop_told(a.seq));
    assert!(!c.stop_told(), "an older press never tells a newer one");
    assert!(c.note_stop_told(b.seq) && c.stop_told());
    // Nothing is noted while a press holds the lock.
    let held = c.lock();
    assert!(!c.note_stop_told(b.seq));
    drop(held);
    let _ = std::fs::remove_dir_all(&d);
}

/// A state file that cannot be read is a fault, not the owner's old stop: it
/// is told at every start, and a note never writes over the file.
#[test]
fn test_note_stop_told_leaves_an_unreadable_file_alone() {
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("s.json");
    std::fs::write(&p, "damaged").unwrap();
    let c = OwnerControl::new();
    assert!(matches!(c.load(&p, T0), LoadedDoc::Unreadable(_)));
    assert!(c.is_stopped() && !c.stop_told());
    assert!(c.note_stop_told(c.seq()) && c.stop_told());
    assert!(!c.needs_save());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "damaged");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_wave42_owner_control_unknown_pause_does_not_exhaust_slots() {
    let d = dir();
    let c = started(&d);

    // H6: pausing many non-running/unknown strategy names must NOT permanently
    // consume `OnceLock` slots in `slot_names`.
    for i in 0..48 {
        let name = format!("unknown_recipe_{i}");
        let res = c
            .apply(
                &Action::Pause {
                    recipe: name.clone(),
                },
                &format!("unk-p-{i}"),
                at(1),
            )
            .expect("pausing an unknown recipe must succeed without burning a slot");
        assert!(res.saved);
        assert!(!c.is_running(&name));
    }

    // All MAX_STRATEGY_SLOTS (32) real strategies can still register slots!
    for i in 0..MAX_STRATEGY_SLOTS {
        let real = format!("real_strat_{i}");
        assert_eq!(
            c.register_strategy(&real),
            Some(i),
            "slot {i} must remain free after pausing 48 unknown recipes"
        );
        assert!(c.is_running(&real));
        assert_eq!(c.entry_block(Some(i), at(2)), None);
    }

    // Separate instance: pausing a not-yet-started recipe stores it in `doc.paused`
    // only, and when `register_strategy` binds its real slot later, it inherits
    // the paused state immediately (even after unpausing many unknown names).
    let d2 = dir();
    let c2 = started(&d2);
    for i in 0..40 {
        let typo = format!("typo_{i}");
        let a = c2
            .apply(
                &Action::Pause {
                    recipe: typo.clone(),
                },
                &format!("tp-{i}"),
                at(1),
            )
            .unwrap();
        c2.apply(
            &Action::Unpause {
                recipe: typo,
                seq: a.seq,
            },
            &format!("tu-{i}"),
            at(2),
        )
        .unwrap();
    }
    c2.apply(
        &Action::Pause {
            recipe: "late_starter".into(),
        },
        "pause-late",
        at(3),
    )
    .unwrap();
    let slot = c2
        .register_strategy("late_starter")
        .expect("slot must be free");
    assert_eq!(slot, 0, "first real strategy must get slot 0");
    assert_eq!(
        c2.entry_block(Some(slot), at(10)),
        Some(EntryBlock::Paused),
        "register_strategy must copy existing pause state from doc.paused"
    );

    // M2: monotonic `all_open_from` and `slot_open_from` across backward clock steps.
    let s1 = c2.apply(&Action::Stop, "m2-stop1", at(20)).unwrap().seq;
    healthy(&c2, at(30));
    c2.apply(&Action::Resume { seq: s1 }, "m2-res1", at(30))
        .unwrap();
    assert_eq!(
        c2.entry_block(Some(slot), at(29)),
        Some(EntryBlock::StoppedAll)
    );
    let s2 = c2.apply(&Action::Stop, "m2-stop2", at(31)).unwrap().seq;
    // Clock steps backward to at(15): resume must NOT roll `all_open_from` back.
    healthy(&c2, at(15));
    c2.apply(&Action::Resume { seq: s2 }, "m2-res2", at(15))
        .unwrap();
    assert_eq!(
        c2.entry_block(Some(slot), at(29)),
        Some(EntryBlock::StoppedAll),
        "backward clock step on resume must never admit pre-resume signals"
    );

    // Same monotonic guarantee for `slot_open_from` on Unpause.
    let seq_u1 = c2.seq();
    c2.apply(
        &Action::Unpause {
            recipe: "late_starter".into(),
            seq: seq_u1,
        },
        "m2-unp1",
        at(50),
    )
    .unwrap();
    assert_eq!(c2.entry_block(Some(slot), at(49)), Some(EntryBlock::Paused));
    let seq_p2 = c2
        .apply(
            &Action::Pause {
                recipe: "late_starter".into(),
            },
            "m2-p2",
            at(51),
        )
        .unwrap()
        .seq;
    c2.apply(
        &Action::Unpause {
            recipe: "late_starter".into(),
            seq: seq_p2,
        },
        "m2-unp2",
        at(40), // backward clock step
    )
    .unwrap();
    assert_eq!(
        c2.entry_block(Some(slot), at(49)),
        Some(EntryBlock::Paused),
        "backward clock step on unpause must never admit pre-unpause signals"
    );
    assert_eq!(c2.entry_block(Some(slot), at(50)), None);

    // M2: `close_from` uses `i64::MIN` sentinel so timestamp `0` is preserved.
    let d3 = dir();
    let c3 = started(&d3);
    assert_eq!(c3.close_pending(), None);
    c3.apply(&Action::CloseAll, "close-at-zero", 0).unwrap();
    assert_eq!(
        c3.close_pending(),
        Some(0),
        "close_pending must not alias timestamp 0 with empty sentinel"
    );
    assert!(c3.finish_close(0, CloseOutcome::Flat, 1));
    assert_eq!(c3.close_pending(), None);

    // M2: `write_doc` treats bare filename with empty `path.parent()` as `.`.
    let bare = PathBuf::from(format!(
        "tv-wave42-bare-{}-{}.json",
        std::process::id(),
        DIRS.fetch_add(1, Ordering::Relaxed)
    ));
    let doc = ControlDoc {
        version: DOC_VERSION,
        seq: 1,
        ..ControlDoc::default()
    };
    let write_res = write_doc(&bare, &doc);
    let read_back = read_doc(&bare);
    let _ = std::fs::remove_file(&bare);
    let _ = std::fs::remove_file(bare.with_extension("json.tmp"));
    assert!(
        write_res.is_ok(),
        "bare filename write_doc must succeed: {write_res:?}"
    );
    assert_eq!(read_back, LoadedDoc::Doc(Box::new(doc)));

    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&d2);
    let _ = std::fs::remove_dir_all(&d3);
}

#[test]
fn test_wave42_adversarial_unknown_pauses_survive_load_and_cap_at_max_paused_records() {
    let d = dir();
    let p = d.join("s.json");
    let c = started(&d);

    // Pause 48 unknown strategy names (exceeds MAX_STRATEGY_SLOTS = 32, within MAX_PAUSED_RECORDS = 64).
    for i in 0..48 {
        let applied = c
            .apply(
                &Action::Pause {
                    recipe: format!("unknown_pause_{i}"),
                },
                &format!("p48-{i}"),
                at(1),
            )
            .expect("48 unknown pauses must succeed");
        assert!(applied.saved);
    }

    // Restart / reload from disk: 48 unknown paused names must survive WITHOUT
    // latching a surprise global stop-all.
    let reloaded = OwnerControl::new();
    assert!(matches!(reloaded.load(&p, at(10)), LoadedDoc::Doc(_)));
    assert!(
        !reloaded.is_stopped(),
        "48 unknown paused names must not trigger global stop-all on restart"
    );
    assert_eq!(reloaded.snapshot().doc.stop, None);
    assert_eq!(reloaded.snapshot().doc.paused.len(), 48);

    // Late-registering one of those paused recipes enforces its pause on demand,
    // while an unpaused strategy remains unblocked.
    let paused_slot = reloaded
        .register_strategy("unknown_pause_7")
        .expect("slot must still be free after reload");
    let active_slot = reloaded
        .register_strategy("active_real_strategy")
        .expect("slot must still be free after reload");
    assert_eq!(
        reloaded.entry_block(Some(paused_slot), at(11)),
        Some(EntryBlock::Paused)
    );
    assert_eq!(reloaded.entry_block(Some(active_slot), at(11)), None);

    // Fill up to exactly MAX_PAUSED_RECORDS (64) distinct pauses.
    for i in 48..MAX_PAUSED_RECORDS {
        let applied = reloaded
            .apply(
                &Action::Pause {
                    recipe: format!("unknown_pause_{i}"),
                },
                &format!("p64-{i}"),
                at(12),
            )
            .expect("pause up to MAX_PAUSED_RECORDS must succeed");
        assert!(applied.saved);
    }
    assert_eq!(reloaded.snapshot().doc.paused.len(), MAX_PAUSED_RECORDS);

    // Re-pausing an already-paused recipe at the cap remains idempotent.
    assert!(
        reloaded
            .apply(
                &Action::Pause {
                    recipe: "unknown_pause_0".into(),
                },
                "p64-repeat-existing",
                at(13),
            )
            .is_ok()
    );
    assert_eq!(reloaded.snapshot().doc.paused.len(), MAX_PAUSED_RECORDS);

    // A 65th distinct pause is refused cleanly with TooManyStrategies.
    assert_eq!(
        reloaded.apply(
            &Action::Pause {
                recipe: "unknown_pause_65th".into(),
            },
            "p65-refused",
            at(14),
        ),
        Err(Refusal::TooManyStrategies)
    );
    assert_eq!(reloaded.snapshot().doc.paused.len(), MAX_PAUSED_RECORDS);

    // Reloading the exact MAX_PAUSED_RECORDS (64) file still starts unstopped.
    let reloaded_at_cap = OwnerControl::new();
    assert!(matches!(
        reloaded_at_cap.load(&p, at(20)),
        LoadedDoc::Doc(_)
    ));
    assert!(!reloaded_at_cap.is_stopped());
    assert_eq!(
        reloaded_at_cap.snapshot().doc.paused.len(),
        MAX_PAUSED_RECORDS
    );

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_wave43_entry_block_i64_max_bypass_and_disabled_negative_ts() {
    // Disabled control must NEVER block any timestamp, including negative & extreme values.
    let disabled = OwnerControl::new();
    assert!(!disabled.is_enabled());
    for ts in [i64::MIN, -1, 0, 1, i64::MAX] {
        assert_eq!(disabled.entry_block(Some(0), ts), None, "ts={ts}");
        assert_eq!(disabled.entry_block(None, ts), None, "ts={ts}");
    }

    // StoppedAll & Paused must block even `decided_ist_ns == i64::MAX` (no BLOCKED bypass).
    let d = dir();
    let c = started(&d);
    let slot = c.strategy_slot("alpha");
    c.apply(&Action::Stop, "s-max", at(1)).unwrap();
    assert_eq!(
        c.entry_block(slot, i64::MAX),
        Some(EntryBlock::StoppedAll),
        "i64::MAX decision timestamp must not bypass StoppedAll"
    );
    healthy(&c, at(2));
    c.apply(&Action::Resume { seq: c.seq() }, "r-max", at(2))
        .unwrap();
    c.apply(
        &Action::Pause {
            recipe: "alpha".into(),
        },
        "p-max",
        at(3),
    )
    .unwrap();
    assert_eq!(
        c.entry_block(slot, i64::MAX),
        Some(EntryBlock::Paused),
        "i64::MAX decision timestamp must not bypass Paused"
    );
    // Resuming/unpausing at i64::MAX must not alias `BLOCKED` and falsely re-lock.
    c.apply(&Action::Stop, "s-edge", at(4)).unwrap();
    healthy(&c, i64::MAX);
    c.apply(&Action::Resume { seq: c.seq() }, "r-edge", i64::MAX)
        .unwrap();
    assert!(
        !c.is_stopped(),
        "Resume at i64::MAX must not leave is_stopped()==true"
    );
    c.apply(
        &Action::Unpause {
            recipe: "alpha".into(),
            seq: c.seq(),
        },
        "u-edge",
        i64::MAX,
    )
    .unwrap();
    assert_eq!(c.entry_block(slot, i64::MAX), None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_wave43_close_all_at_i64_min_and_load_seq_zero_guard() {
    let d = dir();
    let c = started(&d);
    c.apply(&Action::CloseAll, "close-min", i64::MIN).unwrap();
    assert_eq!(
        c.close_pending(),
        Some(i64::MIN),
        "CloseAll at i64::MIN must remain visible in close_pending (no deadlock)"
    );
    assert!(c.finish_close(i64::MIN, CloseOutcome::Flat, i64::MIN.saturating_add(1)));
    assert_eq!(c.close_pending(), None);

    // Unreadable file loaded at `now_ist_ns in 0..NANOS_PER_SEC` must produce `seq >= 1`.
    let d2 = dir();
    std::fs::create_dir_all(&d2).unwrap();
    let p2 = d2.join("corrupt.json");
    std::fs::write(&p2, "corrupt").unwrap();
    for ts in [0, 1, NANOS_PER_SEC - 1, -1, i64::MIN] {
        let ctrl = OwnerControl::new();
        assert!(matches!(ctrl.load(&p2, ts), LoadedDoc::Unreadable(_)));
        assert!(
            ctrl.seq() >= 1,
            "unreadable load at ts={ts} must never yield seq==0 (got {})",
            ctrl.seq()
        );
    }
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&d2);
}

#[test]
fn test_wave43_dedup_paused_on_load_and_unpause_clears_all_copies() {
    let d = dir();
    let p = d.join("s.json");
    let doc = ControlDoc {
        version: DOC_VERSION,
        seq: 3,
        paused: vec![
            PauseRecord {
                recipe: "dup".into(),
                since_ist_ns: at(1),
            },
            PauseRecord {
                recipe: "dup".into(),
                since_ist_ns: at(2),
            },
            PauseRecord {
                recipe: "other".into(),
                since_ist_ns: at(3),
            },
        ],
        ..ControlDoc::default()
    };
    write_doc(&p, &doc).unwrap();
    let c = OwnerControl::new();
    assert!(matches!(c.load(&p, at(5)), LoadedDoc::Doc(_)));
    assert_eq!(
        c.snapshot().doc.paused.len(),
        2,
        "duplicate paused records on disk must be deduplicated on load"
    );
    let slot = c.register_strategy("dup");
    assert_eq!(c.entry_block(slot, at(6)), Some(EntryBlock::Paused));
    c.apply(
        &Action::Unpause {
            recipe: "dup".into(),
            seq: c.seq(),
        },
        "u-dup",
        at(7),
    )
    .unwrap();
    assert_eq!(
        c.entry_block(slot, at(8)),
        None,
        "Unpause must not leave a shadow duplicate pause"
    );
    assert!(
        !c.snapshot().doc.paused.iter().any(|r| r.recipe == "dup"),
        "all copies of unpaused recipe must be gone"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_wave43_duplicate_stop_request_id_does_not_slam_gate_pre_lock() {
    let d = dir();
    let c = started(&d);
    let slot = c.register_strategy("alpha");
    let stop_seq = c.apply(&Action::Stop, "dup-stop-1", at(1)).unwrap().seq;
    healthy(&c, at(2));
    c.apply(&Action::Resume { seq: stop_seq }, "res-1", at(2))
        .unwrap();
    assert!(!c.is_stopped());

    // Hold `inner` to simulate a slow disk write while a replayed duplicate
    // `Stop` with `"dup-stop-1"` enters `apply()`. It must NOT slam `all_gate`
    // to BLOCKED before acquiring `inner`.
    let held = c.lock();
    std::thread::scope(|s| {
        let handle = s.spawn(|| c.apply(&Action::Stop, "dup-stop-1", at(3)));
        // Yield briefly so the worker reaches `self.lock()` after the pre-lock check.
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(
            !c.is_stopped(),
            "replayed duplicate Stop request_id must not slam all_gate before acquiring inner"
        );
        assert_eq!(c.entry_block(slot, at(3)), None);
        drop(held);
        let res = handle.join().unwrap().unwrap();
        assert!(res.repeated);
    });
    assert!(!c.is_stopped());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_wave43_runtime_report_concurrent_reads_never_tear() {
    let c = std::sync::Arc::new(OwnerControl::new());
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let report_a = RuntimeReport {
        at_ist_ns: at(10),
        seq: 11,
        halt: RuntimeHalt::Owner,
        loss_limit_broken: true,
        open_positions: 7,
    };
    let report_b = RuntimeReport {
        at_ist_ns: at(11),
        seq: 99,
        halt: RuntimeHalt::None,
        loss_limit_broken: false,
        open_positions: 0,
    };
    c.note_runtime(report_a);

    let c_w = std::sync::Arc::clone(&c);
    let done_w = std::sync::Arc::clone(&done);
    let writer = std::thread::spawn(move || {
        for i in 0..20_000u32 {
            c_w.note_runtime(if i % 2 == 0 { report_a } else { report_b });
        }
        done_w.store(true, Ordering::Release);
    });

    while !done.load(Ordering::Acquire) {
        if let Some(r) = c.runtime(at(11)) {
            assert!(
                r == report_a || r == report_b,
                "torn RuntimeReport observed: {r:?}"
            );
        }
    }
    writer.join().unwrap();
}

#[cfg(unix)]
#[test]
fn test_wave43_read_doc_rejects_symlink_and_write_doc_sets_0600_unique_tmp() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let real = d.join("real.json");
    let link = d.join("link.json");
    let doc = ControlDoc {
        version: DOC_VERSION,
        seq: 42,
        ..ControlDoc::default()
    };
    write_doc(&real, &doc).unwrap();
    let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "owner-control state file must have 0o600 mode");
    // No leftover fixed `.json.tmp` file.
    assert!(!real.with_extension("json.tmp").exists());

    // Symlink must be rejected by O_NOFOLLOW as Unreadable (never followed).
    symlink(&real, &link).unwrap();
    assert!(
        matches!(read_doc(&link), LoadedDoc::Unreadable(_)),
        "read_doc must reject symlink targets via O_NOFOLLOW"
    );

    // Non-regular target (directory) must be rejected cleanly.
    let subdir = d.join("subdir");
    std::fs::create_dir_all(&subdir).unwrap();
    assert!(matches!(read_doc(&subdir), LoadedDoc::Unreadable(_)));

    // Invalid UTF-8 bytes must return Unreadable.
    let bad_utf8 = d.join("bad_utf8.json");
    std::fs::write(&bad_utf8, [0xffu8, 0xfe, 0xfd]).unwrap();
    assert!(matches!(read_doc(&bad_utf8), LoadedDoc::Unreadable(_)));

    // Oversized file (> MAX_FILE_BYTES) must return Unreadable without reading unbounded data.
    let huge = d.join("huge.json");
    std::fs::write(&huge, vec![b'a'; (MAX_FILE_BYTES + 16) as usize]).unwrap();
    assert!(matches!(read_doc(&huge), LoadedDoc::Unreadable(_)));

    // write_doc must fail with InvalidInput for a path with no parent ("/").
    let no_parent_err = write_doc(Path::new("/"), &doc).unwrap_err();
    assert_eq!(no_parent_err.kind(), std::io::ErrorKind::InvalidInput);

    // write_doc rename failure (destination is a non-empty directory) must return Err
    // and clean up its temporary file cleanly.
    let occupied_dir = d.join("occupied_dest");
    std::fs::create_dir_all(&occupied_dir).unwrap();
    std::fs::write(occupied_dir.join("sentinel"), b"x").unwrap();
    assert!(write_doc(&occupied_dir, &doc).is_err());
    let leftover_tmps = std::fs::read_dir(&d)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0, "rename error must remove tmp file");
    remove_stray_tmp(&d.join("nonexistent-stray.tmp"));

    // Non-ready apply, try_lock WouldBlock on note_stop_told/finish_close, and retry_save no-op.
    let unready = OwnerControl::new();
    unready.enabled.store(true, Ordering::Release);
    assert_eq!(
        unready.apply(&Action::Stop, "not-ready-1", at(1)),
        Err(Refusal::NotReady)
    );
    assert!(unready.retry_save());
    let held = unready.lock();
    assert!(!unready.note_stop_told(1));
    assert!(!unready.finish_close(at(1), CloseOutcome::Flat, at(2)));
    drop(held);

    let _ = std::fs::remove_dir_all(&d);
}
