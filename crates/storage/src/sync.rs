//! Atomic and mutex primitives visible to the `loom` model checker.
//!
//! With the crate's non-default `loom` feature these resolve to `loom::sync::*`,
//! allowing `loom::model` tests to explore every interleaving of the REAL
//! production WAL structures (`wal_deferred_depth`, `wal_applied_watermark`,
//! `wal_frame_fate`). Without the `loom` feature they are `std::sync::*` with
//! zero runtime overhead or behavioural change.

#[cfg(feature = "loom")]
pub(crate) use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "loom")]
pub(crate) use loom::sync::{Mutex, MutexGuard};

#[cfg(not(feature = "loom"))]
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(feature = "loom"))]
pub(crate) use std::sync::{Mutex, MutexGuard};
