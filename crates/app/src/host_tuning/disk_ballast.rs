//! Pure-Rust, zero-unsafe 1 GiB emergency disk ballast (`host-tuning apply`).
//!
//! Pre-allocates real filesystem extents (`fallocate(2)` via `rustix::fs`, never
//! sparse `set_len`) at `/var/lib/tickvault/emergency-ballast.bin` (outside
//! `/opt/tickvault/data`, `0600`, `root:root`) so that if QuestDB or logs ever
//! fill the root volume to 100%, unlinking this single file instantly returns
//! 1 GiB of real space for recovery (`emergency-fs-recover.yml` or
//! `tickvault-host host-tuning release-ballast`).
//!
//! Safety gates prevent the ballast from ever causing false disk-pressure alerts:
//! - Only allocates when free space is at least [`BALLAST_MIN_FREE_BYTES`] (10 GiB,
//!   scaled for the 40 GB gp3 root volume under Quote 73) AND projected post-alloc
//!   disk usage stays strictly below [`BALLAST_MAX_POST_ALLOC_USED_PCT`] (70%,
//!   below `pressure_high_water_pct = 75%`).
//! - Setting `TV_DISK_BALLAST=off` in `/etc/tickvault/host-tuning.env` removes any
//!   existing ballast file and skips allocation.
//! - Always fail-soft: logs one line and returns cleanly so boot is never blocked.

use std::path::Path;

#[cfg(all(target_os = "linux", test))]
use tickvault_storage::disk_health_watcher::{DiskHealthOutcome, probe_disk_free_bytes};

/// Default location on the EC2 root volume (outside `/opt/tickvault/data`).
pub(super) const DEFAULT_BALLAST_PATH: &str = "/var/lib/tickvault/emergency-ballast.bin";
/// Optional path override (`TV_DISK_BALLAST_PATH`) for app-writable or test paths.
pub(super) const BALLAST_PATH_ENV: &str = "TV_DISK_BALLAST_PATH";
/// Rollback environment switch (`TV_DISK_BALLAST=off` deletes & disables ballast).
pub(super) const BALLAST_SWITCH_ENV: &str = "TV_DISK_BALLAST";
/// 1 GiB real allocated extents (2.5% of the 40 GB gp3 root volume, Quote 73).
pub(super) const BALLAST_BYTES: u64 = 1024 * 1024 * 1024;
/// Minimum free bytes required BEFORE allocating (10 GiB on 40 GB gp3 root, Quote 73).
#[cfg(any(target_os = "linux", test))]
pub(super) const BALLAST_MIN_FREE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Maximum allowed projected disk-used percentage AFTER allocating (strictly below 75% pressure).
#[cfg(any(target_os = "linux", test))]
pub(super) const BALLAST_MAX_POST_ALLOC_USED_PCT: u64 = 70;

fn configured_ballast_path(emit: &dyn Fn(&str)) -> std::path::PathBuf {
    let raw = std::env::var(BALLAST_PATH_ENV).ok();
    crate::disk_pressure_boot::resolve_ballast_path(raw.as_deref(), &|value, reason| {
        emit(&format!(
            "<4>disk-ballast: ignoring invalid {BALLAST_PATH_ENV}={value:?} ({reason}) — falling back to {DEFAULT_BALLAST_PATH}"
        ));
    })
}

#[cfg(target_os = "linux")]
fn sync_parent_dirfd(dirfd: &std::fs::File, parent: &Path, emit: &dyn Fn(&str)) {
    if let Err(err) = dirfd.sync_all() {
        emit(&format!(
            "disk-ballast: warning (parent dir fsync failed on {}: {err})",
            parent.display()
        ));
    }
}

/// Walks every directory component of `path`'s parent via
/// `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and creates
/// missing trailing directories via `mkdirat` so root-owned ballast creation
/// can never follow an intermediate or leaf directory symlink (Wave 44 H4).
#[cfg(target_os = "linux")]
fn ensure_ballast_parent_dir(path: &Path) -> std::io::Result<(std::fs::File, std::ffi::OsString)> {
    use std::path::Component;
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ballast path has no parent directory",
        ));
    };
    let Some(leaf) = path.file_name().filter(|n| !n.is_empty()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ballast path has no leaf filename",
        ));
    };
    for comp in parent.components() {
        match comp {
            Component::ParentDir => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "ballast parent path must not contain '..'",
                ));
            }
            Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsupported path prefix in ballast parent",
                ));
            }
            Component::RootDir | Component::CurDir | Component::Normal(_) => {}
        }
    }
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    let mut cur: Option<std::fs::File> = None;
    for comp in parent.components() {
        match comp {
            Component::RootDir => {
                let fd = rustix::fs::openat(rustix::fs::CWD, "/", flags, rustix::fs::Mode::empty())
                    .map_err(std::io::Error::from)?;
                cur = Some(std::fs::File::from(fd));
            }
            Component::CurDir => {
                if cur.is_none() {
                    let fd =
                        rustix::fs::openat(rustix::fs::CWD, ".", flags, rustix::fs::Mode::empty())
                            .map_err(std::io::Error::from)?;
                    cur = Some(std::fs::File::from(fd));
                }
            }
            Component::ParentDir => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "ballast parent path must not contain '..'",
                ));
            }
            Component::Normal(seg) => {
                let open_next = |parent_fd: Option<&std::fs::File>| match parent_fd {
                    Some(dirfd) => rustix::fs::openat(dirfd, seg, flags, rustix::fs::Mode::empty()),
                    None => {
                        rustix::fs::openat(rustix::fs::CWD, seg, flags, rustix::fs::Mode::empty())
                    }
                };
                let fd = match open_next(cur.as_ref()) {
                    Ok(fd) => fd,
                    Err(rustix::io::Errno::NOENT) => {
                        let mode = rustix::fs::Mode::from_raw_mode(0o755);
                        let mk = match cur.as_ref() {
                            Some(dirfd) => rustix::fs::mkdirat(dirfd, seg, mode),
                            None => rustix::fs::mkdirat(rustix::fs::CWD, seg, mode),
                        };
                        match mk {
                            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                            Err(errno) => return Err(std::io::Error::from(errno)),
                        }
                        open_next(cur.as_ref()).map_err(std::io::Error::from)?
                    }
                    Err(errno) => return Err(std::io::Error::from(errno)),
                };
                cur = Some(std::fs::File::from(fd));
            }
            Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsupported path prefix in ballast parent",
                ));
            }
        }
    }
    let dirfd = cur.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ballast path has no resolvable parent directory",
        )
    })?;
    Ok((dirfd, leaf.to_os_string()))
}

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
    let path = configured_ballast_path(emit);
    apply_disk_ballast_at(&path, BALLAST_BYTES, switch.as_deref(), emit);
}

/// Unlinks the emergency disk ballast file (`host-tuning release-ballast`).
pub(super) fn release_disk_ballast(emit: &dyn Fn(&str)) -> i32 {
    let path = configured_ballast_path(emit);
    release_ballast_at(&path, emit)
}

fn release_ballast_at(path: &Path, emit: &dyn Fn(&str)) -> i32 {
    use crate::disk_pressure_boot::BallastReleaseOutcome;

    match crate::disk_pressure_boot::release_ballast_file_anchored(path) {
        BallastReleaseOutcome::Released => {
            emit(&format!(
                "disk-ballast: released {} (emergency disk headroom reclaimed)",
                path.display()
            ));
            0
        }
        BallastReleaseOutcome::AlreadyAbsent => {
            emit(&format!(
                "disk-ballast: {} already absent (nothing to release)",
                path.display()
            ));
            0
        }
        BallastReleaseOutcome::RefusedNonRegular => {
            emit(&format!(
                "<3>disk-ballast: refusing to unlink non-regular path {}",
                path.display()
            ));
            1
        }
        BallastReleaseOutcome::PermissionDenied => {
            emit(&format!(
                "<3>disk-ballast: permission denied removing {}",
                path.display()
            ));
            1
        }
        BallastReleaseOutcome::Failed(err) => {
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
    use std::os::unix::fs::MetadataExt as _;

    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        emit("disk-ballast: skipped (path has no parent directory)");
        return;
    };

    // Anchor every subsequent operation to a parent `dirfd` walked component by
    // component with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` (and
    // `mkdirat` for missing trailing segments) to eliminate parent/ancestor/leaf
    // TOCTOU and symlink traversal (Wave 44 H4).
    let (dirfd, leaf) = match ensure_ballast_parent_dir(path) {
        Ok(pair) => pair,
        Err(err) => {
            emit(&format!(
                "<3>disk-ballast: refusing parent directory for {} ({err})",
                path.display()
            ));
            return;
        }
    };

    // Fast path + existing-allocation inspection via anchored `statat(AT_SYMLINK_NOFOLLOW)`.
    let existing_alloc =
        match rustix::fs::statat(&dirfd, &leaf, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => {
                if rustix::fs::FileType::from_raw_mode(st.st_mode)
                    != rustix::fs::FileType::RegularFile
                {
                    emit(&format!(
                        "<3>disk-ballast: refusing non-regular path {}",
                        path.display()
                    ));
                    return;
                }
                let allocated_bytes = u64::try_from(st.st_blocks).unwrap_or(0).saturating_mul(512);
                let file_len = u64::try_from(st.st_size).unwrap_or(0);
                if file_len >= target_bytes && allocated_bytes >= target_bytes {
                    emit(&format!(
                        "disk-ballast: ok ({allocated_bytes} bytes real extents at {})",
                        path.display()
                    ));
                    return;
                }
                allocated_bytes
            }
            Err(errno) if errno == rustix::io::Errno::NOENT => 0,
            Err(errno) => {
                emit(&format!(
                    "disk-ballast: skipped (cannot stat {}: {})",
                    path.display(),
                    std::io::Error::from(errno)
                ));
                return;
            }
        };

    // Wave 44 H4: probe volume free/total bytes directly on the verified `dirfd`
    // (`fstatvfs`) rather than re-resolving `parent` by path.
    let (free_bytes, total_bytes) = match rustix::fs::fstatvfs(&dirfd) {
        Ok(stat) => {
            let block_size = stat.f_frsize;
            let free_bytes = stat.f_bavail.saturating_mul(block_size);
            let total_bytes = stat.f_blocks.saturating_mul(block_size);
            (free_bytes, total_bytes)
        }
        Err(errno) => {
            emit(&format!(
                "disk-ballast: skipped (disk probe fstatvfs failed: {})",
                std::io::Error::from(errno)
            ));
            return;
        }
    };

    let additional_needed = target_bytes.saturating_sub(existing_alloc);
    if !allocation_is_safe(free_bytes, total_bytes, additional_needed) {
        emit(&format!(
            "disk-ballast: skipped (headroom guard: free={free_bytes}B total={total_bytes}B need={additional_needed}B)"
        ));
        return;
    }

    // Anchored `openat` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` eliminates
    // parent and leaf symlink/FIFO TOCTOU races when running as root.
    let file_fd = match rustix::fs::openat(
        &dirfd,
        &leaf,
        rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::WRONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::from_raw_mode(0o600),
    ) {
        Ok(fd) => fd,
        Err(errno) => {
            emit(&format!(
                "disk-ballast: skipped (cannot open {}: {})",
                path.display(),
                std::io::Error::from(errno)
            ));
            return;
        }
    };
    let file = std::fs::File::from(file_fd);
    // Verify the opened descriptor itself (`fstat`) is a regular file.
    match file.metadata() {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            emit(&format!(
                "<3>disk-ballast: refusing non-regular opened descriptor at {}",
                path.display()
            ));
            return;
        }
        Err(err) => {
            emit(&format!(
                "disk-ballast: skipped (cannot fstat {}: {err})",
                path.display()
            ));
            return;
        }
    }

    if let Err(err) =
        rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, target_bytes)
    {
        emit(&format!(
            "disk-ballast: skipped (fallocate failed on {}: {err})",
            path.display()
        ));
        drop(file);
        if let Err(rm_err) = rustix::fs::unlinkat(&dirfd, &leaf, rustix::fs::AtFlags::empty()) {
            emit(&format!(
                "disk-ballast: cleanup failed for {}: {}",
                path.display(),
                std::io::Error::from(rm_err)
            ));
        } else {
            sync_parent_dirfd(&dirfd, parent, emit);
        }
        return;
    }
    if let Err(err) = file.sync_all() {
        emit(&format!(
            "disk-ballast: warning (sync_all failed on {}: {err})",
            path.display()
        ));
    }
    sync_parent_dirfd(&dirfd, parent, emit);

    let real_bytes = file
        .metadata()
        .map_or(0, |m| m.blocks().saturating_mul(512));
    if real_bytes < target_bytes {
        emit(&format!(
            "<3>disk-ballast: filesystem returned sparse allocation ({real_bytes}B < {target_bytes}B) — removing"
        ));
        drop(file);
        if let Err(rm_err) = rustix::fs::unlinkat(&dirfd, &leaf, rustix::fs::AtFlags::empty()) {
            emit(&format!(
                "disk-ballast: cleanup failed for {}: {}",
                path.display(),
                std::io::Error::from(rm_err)
            ));
        } else {
            sync_parent_dirfd(&dirfd, parent, emit);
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
        assert_eq!(BALLAST_BYTES, gib);
        assert_eq!(BALLAST_MIN_FREE_BYTES, 10 * gib);
        assert_eq!(BALLAST_MAX_POST_ALLOC_USED_PCT, 70);
        // Healthy 40 GiB gp3 volume with 24 GiB free (40% used -> 42.5% after 1 GiB): safe.
        assert!(allocation_is_safe(24 * gib, 40 * gib, BALLAST_BYTES));
        // Below 10 GiB free floor: refused.
        assert!(!allocation_is_safe(9 * gib, 40 * gib, BALLAST_BYTES));
        // 13 GiB free on 40 GiB -> 12 GiB free after 1 GiB = 70.0% used (not strictly < 70%): refused.
        assert!(!allocation_is_safe(13 * gib, 40 * gib, BALLAST_BYTES));
        // 14 GiB free on 40 GiB -> 13 GiB free after 1 GiB = 67.5% used (< 70%): safe.
        assert!(allocation_is_safe(14 * gib, 40 * gib, BALLAST_BYTES));
        // Healthy 150 GiB volume with 90 GiB free: safe.
        assert!(allocation_is_safe(90 * gib, 150 * gib, BALLAST_BYTES));
        // Small 20 GiB volume where post-alloc used is < 70% (60% / 55%), so
        // `BALLAST_MIN_FREE_BYTES` (10 GiB) is the SOLE gate (kills `<` -> `<=` or removal).
        assert!(!allocation_is_safe(9 * gib, 20 * gib, BALLAST_BYTES));
        assert!(allocation_is_safe(10 * gib, 20 * gib, BALLAST_BYTES));
        // Zero total volume: refused.
        assert!(!allocation_is_safe(100 * gib, 0, BALLAST_BYTES));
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

        // Only expect allocation if this test host's /tmp passes the 10 GiB / <70% safety gate.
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

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_ballast_refuses_symlink_on_apply_and_release() {
        let dir = std::env::temp_dir().join(format!("tv-ballast-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"precious-data").expect("write victim");
        let link = dir.join("emergency-ballast.bin");
        std::os::unix::fs::symlink(&victim, &link).expect("create symlink");

        let logs = Mutex::new(Vec::<String>::new());
        let emit = |msg: &str| logs.lock().expect("log lock").push(msg.to_string());

        apply_disk_ballast_at(&link, 65_536, None, &emit);
        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"precious-data",
            "apply must never follow or overwrite symlink target"
        );
        assert_eq!(
            release_ballast_at(&link, &emit),
            1,
            "release must refuse non-regular symlink path"
        );
        assert!(
            link.symlink_metadata().is_ok(),
            "symlink itself left untouched on refusal"
        );
        assert_eq!(
            std::fs::read(&victim).expect("victim still intact"),
            b"precious-data"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_ballast_refuses_symlink_parent_dir_on_apply_and_release() {
        let dir = std::env::temp_dir().join(format!("tv-ballast-symparent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real_parent = dir.join("real");
        std::fs::create_dir_all(&real_parent).expect("mkdir real");
        let victim = real_parent.join("emergency-ballast.bin");
        std::fs::write(&victim, b"untouched-parent-victim").expect("seed victim");
        let sym_parent = dir.join("sym-parent");
        std::os::unix::fs::symlink(&real_parent, &sym_parent).expect("symlink parent");
        let target = sym_parent.join("emergency-ballast.bin");

        let logs = Mutex::new(Vec::<String>::new());
        let emit = |msg: &str| logs.lock().expect("log lock").push(msg.to_string());

        apply_disk_ballast_at(&target, 65_536, None, &emit);
        assert_eq!(
            std::fs::read(&victim).expect("victim intact after apply"),
            b"untouched-parent-victim"
        );
        assert_eq!(
            release_ballast_at(&target, &emit),
            1,
            "release must refuse symlink parent dir"
        );
        assert_eq!(
            std::fs::read(&victim).expect("victim intact after release"),
            b"untouched-parent-victim"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_ballast_refuses_intermediate_symlink_ancestor_on_apply_and_release() {
        let dir =
            std::env::temp_dir().join(format!("tv-ballast-symancestor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real_root = dir.join("real-root");
        let real_sub = real_root.join("sub");
        std::fs::create_dir_all(&real_sub).expect("mkdir real_sub");
        let victim = real_sub.join("emergency-ballast.bin");
        std::fs::write(&victim, b"untouched-ancestor-victim").expect("seed victim");
        let sym_mid = dir.join("sym-mid");
        std::os::unix::fs::symlink(&real_root, &sym_mid).expect("symlink ancestor");
        // Final parent `sub` is a real directory, but intermediate component `sym-mid` is a symlink!
        let target = sym_mid.join("sub").join("emergency-ballast.bin");

        let logs = Mutex::new(Vec::<String>::new());
        let emit = |msg: &str| logs.lock().expect("log lock").push(msg.to_string());

        apply_disk_ballast_at(&target, 65_536, None, &emit);
        assert_eq!(
            std::fs::read(&victim).expect("victim intact after apply"),
            b"untouched-ancestor-victim"
        );
        // Also test when trailing dir does not yet exist under symlink ancestor: must refuse without creating inside real_root.
        let uncreated_target = sym_mid.join("new-sub").join("emergency-ballast.bin");
        apply_disk_ballast_at(&uncreated_target, 65_536, None, &emit);
        assert!(
            !real_root.join("new-sub").exists(),
            "apply must not mkdir through an intermediate symlink ancestor"
        );
        assert_eq!(
            release_ballast_at(&target, &emit),
            1,
            "release must refuse intermediate symlink ancestor"
        );
        assert_eq!(
            std::fs::read(&victim).expect("victim intact after release"),
            b"untouched-ancestor-victim"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_ensure_ballast_parent_dir_rejects_parent_dir_without_creating_prefix() {
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let base = temp_root.join(format!("tv-ballast-dotdot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir base");

        let uncreated_prefix = base.join("must-not-be-created");
        let bad_path = uncreated_prefix
            .join("..")
            .join("other")
            .join("emergency-ballast.bin");
        let err = ensure_ballast_parent_dir(&bad_path).expect_err("must reject '..'");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            !uncreated_prefix.exists(),
            "pre-scan must reject '..' before mkdirat creates any prefix directory"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
