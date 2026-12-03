//! Pure-Rust, zero-unsafe 3 GiB emergency disk ballast (`host-tuning apply`).
//!
//! Pre-allocates real filesystem extents (`fallocate(2)` via `rustix::fs`, never
//! sparse `set_len`) at `/var/lib/tickvault/emergency-ballast.bin` (outside
//! `/opt/tickvault/data`, `0600`, `root:root`) so that if QuestDB or logs ever
//! fill the root volume to 100%, unlinking this single file instantly returns
//! 3 GiB of real space for recovery (`emergency-fs-recover.yml` or
//! `tickvault-host host-tuning release-ballast`).
//!
//! Safety gates prevent the ballast from ever causing false disk-pressure alerts:
//! - Only allocates when free space is at least [`BALLAST_MIN_FREE_BYTES`] (25 GiB,
//!   keeping headroom above the 20 GiB CloudWatch alarm) AND projected post-alloc
//!   disk usage stays strictly below [`BALLAST_MAX_POST_ALLOC_USED_PCT`] (70%,
//!   below `pressure_high_water_pct = 75%`).
//! - Setting `TV_DISK_BALLAST=off` in `/etc/tickvault/host-tuning.env` removes any
//!   existing ballast file and skips allocation.
//! - Always fail-soft: logs one line and returns cleanly so boot is never blocked.

use std::path::Path;

#[cfg(target_os = "linux")]
use tickvault_storage::disk_health_watcher::{DiskHealthOutcome, probe_disk_free_bytes};

/// Default location on the EC2 root volume (outside `/opt/tickvault/data`).
pub(super) const DEFAULT_BALLAST_PATH: &str = "/var/lib/tickvault/emergency-ballast.bin";
/// Rollback environment switch (`TV_DISK_BALLAST=off` deletes & disables ballast).
pub(super) const BALLAST_SWITCH_ENV: &str = "TV_DISK_BALLAST";
/// 3 GiB real allocated extents (2.0% of the 150 GB gp3 volume).
pub(super) const BALLAST_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// Minimum free bytes required BEFORE allocating (25 GiB > 20 GiB alarm + 3 GiB ballast).
#[cfg(any(target_os = "linux", test))]
pub(super) const BALLAST_MIN_FREE_BYTES: u64 = 25 * 1024 * 1024 * 1024;
/// Maximum allowed projected disk-used percentage AFTER allocating (strictly below 75% pressure).
#[cfg(any(target_os = "linux", test))]
pub(super) const BALLAST_MAX_POST_ALLOC_USED_PCT: u64 = 70;

/// Pure decision on whether allocating `additional_bytes` on a volume with
/// `(free_bytes, total_bytes)` is safe.
#[cfg(any(target_os = "linux", test))]
pub(super) fn allocation_is_safe(free_bytes: u64, total_bytes: u64, additional_bytes: u64) -> bool {
    if total_bytes == 0 || free_bytes < BALLAST_MIN_FREE_BYTES || free_bytes < additional_bytes {
        return false;
    }
    let post_free = free_bytes.saturating_sub(additional_bytes);
    let post_used = total_bytes.saturating_sub(post_free);
    // Strict `< 70%`: `post_used * 100 < total_bytes * 70` (using u128 to avoid overflow).
    u128::from(post_used).saturating_mul(100)
        < u128::from(total_bytes).saturating_mul(u128::from(BALLAST_MAX_POST_ALLOC_USED_PCT))
}

/// Applies the emergency disk ballast policy during `host-tuning apply`.
/// Always fail-soft.
pub(super) fn apply_disk_ballast(emit: &dyn Fn(&str)) {
    let switch = std::env::var(BALLAST_SWITCH_ENV).ok();
    apply_disk_ballast_at(
        Path::new(DEFAULT_BALLAST_PATH),
        BALLAST_BYTES,
        switch.as_deref(),
        emit,
    );
}

/// Unlinks the emergency disk ballast file (`host-tuning release-ballast`).
pub(super) fn release_disk_ballast(emit: &dyn Fn(&str)) -> i32 {
    release_ballast_at(Path::new(DEFAULT_BALLAST_PATH), emit)
}

fn release_ballast_at(path: &Path, emit: &dyn Fn(&str)) -> i32 {
    match std::fs::remove_file(path) {
        Ok(()) => {
            emit(&format!(
                "disk-ballast: released {} (emergency disk headroom reclaimed)",
                path.display()
            ));
            0
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            emit(&format!(
                "disk-ballast: {} already absent (nothing to release)",
                path.display()
            ));
            0
        }
        Err(err) => {
            emit(&format!(
                "<3>disk-ballast: failed to remove {}: {err}",
                path.display()
            ));
            1
        }
    }
}

fn apply_disk_ballast_at(
    path: &Path,
    target_bytes: u64,
    switch: Option<&str>,
    emit: &dyn Fn(&str),
) {
    if switch.is_some_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        let _ = release_ballast_at(path, emit);
        emit("disk-ballast: disabled via TV_DISK_BALLAST=off");
        return;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, target_bytes);
        emit("disk-ballast: skipped (non-Linux host)");
    }

    #[cfg(target_os = "linux")]
    {
        apply_linux_ballast(path, target_bytes, emit);
    }
}

#[cfg(target_os = "linux")]
fn apply_linux_ballast(path: &Path, target_bytes: u64, emit: &dyn Fn(&str)) {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    // Fast path: already allocated with real non-sparse blocks.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_file() {
            emit(&format!(
                "<3>disk-ballast: refusing non-regular path {}",
                path.display()
            ));
            return;
        }
        let allocated_bytes = meta.blocks().saturating_mul(512);
        if meta.len() >= target_bytes && allocated_bytes >= target_bytes {
            emit(&format!(
                "disk-ballast: ok ({} bytes real extents at {})",
                allocated_bytes,
                path.display()
            ));
            return;
        }
    }

    let Some(parent) = path.parent() else {
        emit("disk-ballast: skipped (path has no parent directory)");
        return;
    };
    if let Err(err) = std::fs::create_dir_all(parent) {
        emit(&format!(
            "disk-ballast: skipped (cannot create {}: {err})",
            parent.display()
        ));
        return;
    }

    let (free_bytes, total_bytes) = match probe_disk_free_bytes(parent) {
        DiskHealthOutcome::Ok {
            free_bytes,
            total_bytes,
        } => (free_bytes, total_bytes),
        DiskHealthOutcome::ProbeFailed { reason } => {
            emit(&format!(
                "disk-ballast: skipped (disk probe failed: {reason})"
            ));
            return;
        }
    };

    let existing_alloc = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map_or(0, |m| m.blocks().saturating_mul(512));
    let additional_needed = target_bytes.saturating_sub(existing_alloc);
    if !allocation_is_safe(free_bytes, total_bytes, additional_needed) {
        emit(&format!(
            "disk-ballast: skipped (headroom guard: free={free_bytes}B total={total_bytes}B need={additional_needed}B)"
        ));
        return;
    }

    let file = match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
    {
        Ok(f) => f,
        Err(err) => {
            emit(&format!(
                "disk-ballast: skipped (cannot open {}: {err})",
                path.display()
            ));
            return;
        }
    };

    if let Err(err) =
        rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, target_bytes)
    {
        emit(&format!(
            "disk-ballast: skipped (fallocate failed on {}: {err})",
            path.display()
        ));
        if let Err(rm_err) = std::fs::remove_file(path) {
            emit(&format!(
                "disk-ballast: cleanup failed for {}: {rm_err}",
                path.display()
            ));
        }
        return;
    }
    if let Err(err) = file.sync_all() {
        emit(&format!(
            "disk-ballast: warning (sync_all failed on {}: {err})",
            path.display()
        ));
    }

    let real_bytes = file
        .metadata()
        .map_or(0, |m| m.blocks().saturating_mul(512));
    if real_bytes < target_bytes {
        emit(&format!(
            "<3>disk-ballast: filesystem returned sparse allocation ({real_bytes}B < {target_bytes}B) — removing"
        ));
        drop(file);
        if let Err(rm_err) = std::fs::remove_file(path) {
            emit(&format!(
                "disk-ballast: cleanup failed for {}: {rm_err}",
                path.display()
            ));
        }
        return;
    }

    emit(&format!(
        "disk-ballast: allocated {real_bytes}B real extents at {}",
        path.display()
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::sync::Mutex;

    #[test]
    fn test_allocation_is_safe_enforces_free_floor_and_70pct_ceiling() {
        let gib = 1024 * 1024 * 1024_u64;
        // Healthy 150 GiB volume with 90 GiB free (40% used -> 42% after 3 GiB): safe.
        assert!(allocation_is_safe(90 * gib, 150 * gib, 3 * gib));
        // Below 25 GiB free floor: refused.
        assert!(!allocation_is_safe(24 * gib, 150 * gib, 3 * gib));
        // 48 GiB free on 150 GiB -> 45 GiB free after 3 GiB = 70.0% used (not strictly < 70%): refused.
        assert!(!allocation_is_safe(48 * gib, 150 * gib, 3 * gib));
        // 49 GiB free on 150 GiB -> 46 GiB free after 3 GiB = 69.3% used (< 70%): safe.
        assert!(allocation_is_safe(49 * gib, 150 * gib, 3 * gib));
        // Zero total volume: refused.
        assert!(!allocation_is_safe(100 * gib, 0, 3 * gib));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_ballast_switch_off_and_release_remove_file() {
        let dir = std::env::temp_dir().join(format!("tv-ballast-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("emergency-ballast.bin");
        std::fs::write(&file, vec![0u8; 4096]).expect("seed file");

        let logs = Mutex::new(Vec::<String>::new());
        let emit = |msg: &str| logs.lock().expect("log lock").push(msg.to_string());

        apply_disk_ballast_at(&file, 65_536, Some("off"), &emit);
        assert!(
            !file.exists(),
            "TV_DISK_BALLAST=off must remove existing file"
        );
        assert_eq!(release_ballast_at(&file, &emit), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_ballast_allocates_real_extents_when_volume_has_headroom() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = std::env::temp_dir().join(format!("tv-ballast-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("emergency-ballast.bin");

        let logs = Mutex::new(Vec::<String>::new());
        let emit = |msg: &str| logs.lock().expect("log lock").push(msg.to_string());

        // Only expect allocation if this test host's /tmp passes the 25 GiB / <70% safety gate.
        let safe = match probe_disk_free_bytes(&dir) {
            DiskHealthOutcome::Ok {
                free_bytes,
                total_bytes,
            } => allocation_is_safe(free_bytes, total_bytes, 65_536),
            DiskHealthOutcome::ProbeFailed { .. } => false,
        };
        apply_disk_ballast_at(&file, 65_536, None, &emit);
        if safe {
            let meta = std::fs::symlink_metadata(&file).expect("ballast created");
            assert!(meta.len() >= 65_536);
            assert!(
                meta.blocks().saturating_mul(512) >= 65_536,
                "must allocate real extents, not a sparse file"
            );
            // Second run hits fast-path idempotently.
            apply_disk_ballast_at(&file, 65_536, None, &emit);
            assert_eq!(release_ballast_at(&file, &emit), 0);
            assert!(!file.exists());
        } else {
            assert!(!file.exists(), "must skip when volume lacks headroom");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
