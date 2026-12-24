//! Read-only fetch of one published brutex strategy from
//! `s3://<cold bucket>/strategy-recipes/<name>/` into a local staging folder
//! (rule `brutex-strategy-host-2026-10-29.md`). ListObjectsV2 and GetObject
//! ONLY: this module never puts, copies or deletes in the bucket (a source scan
//! below fails the build if it ever does).
//!
//! What it downloads: the newest `v<N>` folder's own files, its newest
//! parameter snapshot dated on or before the trading day, the manifest,
//! parameters and gate result of every older one (the loader works out from
//! them what the sanity gate compares with), and the newest universe snapshot.
//! The verification itself (manifest, gates, replay) happens on the local copy in
//! `tickvault_trading::brutex_host::loader`. Cold path: once before the open.

// O(1) EXEMPT: begin — cold path: runs once before the market opens (or in the dry-run CLI), never per tick. The strategy crate behind `engine::StrategyEngine` carries the hot-path contract (R4–R6).
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tickvault_trading::brutex_host::manifest::MANIFEST_NAME;
use tickvault_trading::brutex_host::recipe::{GATES_FILE, PARAMS_FILE};
use tickvault_trading::brutex_host::select::{pick_version, usable_snapshot_dates};

use crate::s3_cold::S3Cold;

/// The bucket prefix every strategy lives under.
pub const RECIPE_ROOT_PREFIX: &str = "strategy-recipes/";
/// A single published file larger than this is refused (disk safety).
pub const MAX_RECIPE_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// The whole download is refused past this (disk safety on a 150 GB root).
pub const MAX_RECIPE_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Which keys to download, and where each lands relative to the staging root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadPlan {
    pub version: Option<u32>,
    pub files: Vec<(String, PathBuf, u64)>,
    pub total_bytes: u64,
}

fn segments(rest: &str) -> Vec<&str> {
    rest.split('/').collect()
}

fn safe_relative(rest: &str) -> Option<PathBuf> {
    let parts = segments(rest);
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\\'))
    {
        return None;
    }
    Some(parts.iter().collect())
}

/// Validates a strategy directory name before any S3 listing or local path join
/// (Wave-33 Attacker 2 M1). Rejects empty names, path traversal (`..`, `/`, `\`),
/// hidden dot names (`.` or leading `.`), and control characters. Pure, O(len).
pub fn validate_strategy_name(strategy: &str) -> Result<()> {
    if strategy.is_empty()
        || strategy == "."
        || strategy.starts_with('.')
        || strategy.contains('/')
        || strategy.contains('\\')
        || strategy.contains("..")
        || strategy.bytes().any(|b| b.is_ascii_control())
    {
        bail!("bad strategy name {strategy:?}");
    }
    Ok(())
}

/// Chooses the keys to fetch from a listing of `strategy-recipes/<name>/`.
/// Pure. Keys outside the strategy's prefix, with `..` or empty segments, or
/// over the size limits are refused rather than skipped silently.
pub fn plan_download(
    listing: &[(String, u64)],
    strategy: &str,
    trading_day: &str,
) -> Result<DownloadPlan> {
    validate_strategy_name(strategy)?;
    let prefix = format!("{RECIPE_ROOT_PREFIX}{strategy}/");
    let mut rel: Vec<(&str, &str, u64)> = Vec::new(); // (key, rest, size)
    for (key, size) in listing {
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        if rest.is_empty() || rest.ends_with('/') {
            continue; // folder marker
        }
        if safe_relative(rest).is_none() {
            bail!("refusing key with an unsafe path: {key:?}");
        }
        if *size > MAX_RECIPE_FILE_BYTES {
            bail!("refusing {key}: {size} bytes is over the {MAX_RECIPE_FILE_BYTES}-byte limit");
        }
        rel.push((key.as_str(), rest, *size));
    }
    let versions: Vec<&str> = rel
        .iter()
        .filter_map(|(_, r, _)| segments(r).first().copied())
        .collect();
    let pick = pick_version(versions.iter().copied());
    let Some(version) = pick.newest else {
        return Ok(DownloadPlan {
            version: None,
            files: Vec::new(),
            total_bytes: 0,
        });
    };
    let vname = format!("v{version}");
    let param_dates: Vec<&str> = rel
        .iter()
        .filter_map(|(_, r, _)| {
            let s = segments(r);
            (s.len() == 4 && s[0] == vname && s[1] == "params").then(|| s[2])
        })
        .collect();
    let (params_ok, _) = usable_snapshot_dates(param_dates, trading_day);
    let is_history_file = |name: &str| [MANIFEST_NAME, PARAMS_FILE, GATES_FILE].contains(&name);
    let uni_dates: Vec<&str> = rel
        .iter()
        .filter_map(|(_, r, _)| {
            let s = segments(r);
            (s.len() == 3 && s[0] == "universe").then(|| s[1])
        })
        .collect();
    let (uni_ok, _) = usable_snapshot_dates(uni_dates, trading_day);
    let keep_uni = uni_ok.first().cloned();

    let mut files = Vec::new();
    let mut total: u64 = 0;
    for (key, rest, size) in rel {
        let s = segments(rest);
        let wanted = (s.len() == 2 && s[0] == vname)
            || (s.len() == 4
                && s[0] == vname
                && s[1] == "params"
                && params_ok
                    .iter()
                    .position(|d| d == s[2])
                    .is_some_and(|age| age == 0 || is_history_file(s[3])))
            || (s.len() == 3 && s[0] == "universe" && keep_uni.as_deref() == Some(s[1]));
        if !wanted {
            continue;
        }
        total = total.saturating_add(size);
        if total > MAX_RECIPE_TOTAL_BYTES {
            bail!("refusing the download: over {MAX_RECIPE_TOTAL_BYTES} bytes");
        }
        let local = safe_relative(rest).with_context(|| format!("unsafe key {key}"))?;
        files.push((key.to_owned(), local, size));
    }
    files.sort();
    Ok(DownloadPlan {
        version: Some(version),
        files,
        total_bytes: total,
    })
}

/// Lists, plans and downloads one strategy into `staging_root/<strategy>/`
/// via a sibling staging directory swapped into place only after every key
/// succeeds (so a transient S3 error never wipes a previously healthy copy,
/// while a completed download never leaves files removed upstream). Returns
/// the local strategy folder for the loader. Read-only on S3.
// TEST-EXEMPT: two read-only AWS SDK calls (list + get) around the pure plan_download and swap_staged_strategy_dir, which are tested
pub async fn fetch_strategy(
    s3: &S3Cold,
    strategy: &str,
    trading_day: &str,
    staging_root: &Path,
) -> Result<(PathBuf, DownloadPlan)> {
    // Wave-33 M1: validate `strategy` strictly BEFORE issuing any S3 ListObjectsV2.
    validate_strategy_name(strategy)?;
    let listing = s3
        .list_keys(&format!("{RECIPE_ROOT_PREFIX}{strategy}/"))
        .await?;
    let plan = plan_download(&listing, strategy, trading_day)?;
    let dest = fetch_strategy_into(
        staging_root,
        strategy,
        &plan,
        |key, target, file_cap| async move { s3.get_to_path_capped(&key, &target, file_cap).await },
    )
    .await?;
    Ok((dest, plan))
}

/// Stages all planned files into a sibling temporary directory under
/// `staging_root` and atomically swaps it into `staging_root/<strategy>` only
/// after every download succeeds. On any error, the temporary directory is
/// removed and any pre-existing `staging_root/<strategy>` is left untouched.
async fn fetch_strategy_into<F, Fut>(
    staging_root: &Path,
    strategy: &str,
    plan: &DownloadPlan,
    fetch_file: F,
) -> Result<PathBuf>
where
    F: FnMut(String, PathBuf, u64) -> Fut,
    Fut: std::future::Future<Output = Result<u64>>,
{
    fetch_strategy_into_with_cap(
        staging_root,
        strategy,
        plan,
        MAX_RECIPE_TOTAL_BYTES,
        fetch_file,
    )
    .await
}

async fn fetch_strategy_into_with_cap<F, Fut>(
    staging_root: &Path,
    strategy: &str,
    plan: &DownloadPlan,
    max_total_bytes: u64,
    mut fetch_file: F,
) -> Result<PathBuf>
where
    F: FnMut(String, PathBuf, u64) -> Fut,
    Fut: std::future::Future<Output = Result<u64>>,
{
    validate_strategy_name(strategy)?;
    // Wave-33 M1 / Reviewer 3 #6: never perform a destructive empty-directory
    // swap over a previously healthy local strategy copy when the listing has
    // no version or selects zero files (e.g. only future-dated or stray keys).
    if plan.version.is_none() || plan.files.is_empty() {
        bail!(
            "refusing destructive empty-dir swap for strategy {strategy:?}: \
             no version or empty file list in plan"
        );
    }
    static STAGE_NONCE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dest = staging_root.join(strategy);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = STAGE_NONCE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_dir = staging_root.join(format!(".{strategy}.tmp-{pid}-{nonce}-{seq}"));
    let old_dir = staging_root.join(format!(".{strategy}.old-{pid}-{nonce}-{seq}"));

    let root_owned = staging_root.to_path_buf();
    let tmp_owned = tmp_dir.clone();
    crate::off_worker::off_worker(move || -> Result<()> {
        std::fs::create_dir_all(&root_owned)
            .with_context(|| format!("create {}", root_owned.display()))?;
        if tmp_owned.exists() {
            std::fs::remove_dir_all(&tmp_owned)
                .with_context(|| format!("clear stale {}", tmp_owned.display()))?;
        }
        std::fs::create_dir_all(&tmp_owned)
            .with_context(|| format!("create {}", tmp_owned.display()))?;
        Ok(())
    })?;

    let mut streamed_total: u64 = 0;
    for (key, local, _) in &plan.files {
        let remaining = max_total_bytes.saturating_sub(streamed_total);
        let file_cap = remaining.min(MAX_RECIPE_FILE_BYTES);
        let target = tmp_dir.join(local);
        let written = match fetch_file(key.clone(), target, file_cap).await {
            Ok(bytes) => bytes,
            Err(err) => {
                let cleanup_tmp = tmp_dir.clone();
                crate::off_worker::off_worker(move || {
                    let _gone = std::fs::remove_dir_all(&cleanup_tmp);
                });
                return Err(err);
            }
        };
        streamed_total = streamed_total.saturating_add(written);
        if written > file_cap || streamed_total > max_total_bytes {
            let cleanup_tmp = tmp_dir.clone();
            crate::off_worker::off_worker(move || {
                let _gone = std::fs::remove_dir_all(&cleanup_tmp);
            });
            bail!(
                "refusing the download for {strategy:?}: streamed {streamed_total} bytes exceeds total cap {max_total_bytes}"
            );
        }
    }

    let root_owned = staging_root.to_path_buf();
    let dest_owned = dest.clone();
    let tmp_owned = tmp_dir;
    crate::off_worker::off_worker(move || -> Result<()> {
        swap_staged_strategy_dir(&root_owned, &dest_owned, &tmp_owned, &old_dir)
    })?;
    Ok(dest)
}

/// Atomically replaces `dest` with `tmp_dir` inside `staging_root`, rolling
/// back to the previous `dest` if the swap rename fails, and syncing
/// `staging_root` on success.
fn swap_staged_strategy_dir(
    staging_root: &Path,
    dest: &Path,
    tmp_dir: &Path,
    old_dir: &Path,
) -> Result<()> {
    let _synced = crate::seal_spill::sync_directory(tmp_dir);
    let had_existing = std::fs::symlink_metadata(dest).is_ok();
    if had_existing {
        if std::fs::symlink_metadata(old_dir).is_ok()
            && let Err(err) = std::fs::remove_dir_all(old_dir)
        {
            let _gone = std::fs::remove_dir_all(tmp_dir);
            return Err(err).with_context(|| format!("clear stale backup {}", old_dir.display()));
        }
        if let Err(err) = std::fs::rename(dest, old_dir) {
            let _gone = std::fs::remove_dir_all(tmp_dir);
            return Err(err).with_context(|| {
                format!(
                    "move existing strategy dir {} -> {}",
                    dest.display(),
                    old_dir.display()
                )
            });
        }
    }
    if let Err(err) = std::fs::rename(tmp_dir, dest) {
        if had_existing {
            let _restored = std::fs::rename(old_dir, dest);
        }
        let _gone = std::fs::remove_dir_all(tmp_dir);
        return Err(err).with_context(|| {
            format!(
                "swap staged strategy dir {} -> {}",
                tmp_dir.display(),
                dest.display()
            )
        });
    }
    crate::seal_spill::sync_directory(staging_root)
        .with_context(|| format!("sync {}", staging_root.display()))?;
    if had_existing {
        let _gone = std::fs::remove_dir_all(old_dir);
        let _synced = crate::seal_spill::sync_directory(staging_root);
    }
    Ok(())
}

// O(1) EXEMPT: end
#[cfg(test)]
mod tests {
    use super::*;

    fn k(s: &str, n: u64) -> (String, u64) {
        (format!("strategy-recipes/demo/{s}"), n)
    }

    #[test]
    fn test_plan_download_picks_newest_version_params_history_and_newest_universe() {
        let listing = vec![
            k("v1/recipe.json", 10),
            k("v3/recipe.json", 10),
            k("v3/manifest.json", 5),
            k("v3/params/2026-10-27/params.json", 3),
            k("v3/params/2026-10-27/check_candles.csv", 700),
            k("v3/params/2026-10-28/gates.json", 2),
            k("v3/params/2026-10-28/params.json", 3),
            k("v3/params/2026-10-28/check_candles.csv", 700),
            k("v3/params/2026-10-29/check_candles.csv", 7),
            k("v3/params/2026-10-29/params.json", 3),
            k("v3/params/2026-10-31/params.json", 3),
            k("universe/2026-10-28/universe.json", 4),
            k("universe/2026-10-29/universe.json", 4),
            ("strategy-recipes/other/v9/recipe.json".to_owned(), 1),
        ];
        let p = plan_download(&listing, "demo", "2026-10-30").unwrap();
        assert_eq!(p.version, Some(3));
        let keys: Vec<&str> = p.files.iter().map(|(k, _, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "strategy-recipes/demo/universe/2026-10-29/universe.json",
                "strategy-recipes/demo/v3/manifest.json",
                "strategy-recipes/demo/v3/params/2026-10-27/params.json",
                "strategy-recipes/demo/v3/params/2026-10-28/gates.json",
                "strategy-recipes/demo/v3/params/2026-10-28/params.json",
                "strategy-recipes/demo/v3/params/2026-10-29/check_candles.csv",
                "strategy-recipes/demo/v3/params/2026-10-29/params.json",
                "strategy-recipes/demo/v3/recipe.json",
            ]
        );
        assert_eq!(p.total_bytes, 4 + 5 + 3 + 2 + 3 + 7 + 3 + 10);
    }

    #[test]
    fn test_plan_download_refuses_unsafe_keys_and_oversize() {
        assert!(plan_download(&[k("v1/../../etc/passwd", 1)], "demo", "2026-10-30").is_err());
        assert!(plan_download(&[k("v1//x", 1)], "demo", "2026-10-30").is_err());
        assert!(
            plan_download(
                &[k("v1/big.csv", MAX_RECIPE_FILE_BYTES + 1)],
                "demo",
                "2026-10-30"
            )
            .is_err()
        );
        let many: Vec<(String, u64)> = (0..5)
            .map(|i| k(&format!("v1/f{i}.csv"), MAX_RECIPE_FILE_BYTES))
            .collect();
        assert!(plan_download(&many, "demo", "2026-10-30").is_err());
        assert!(plan_download(&[], "../x", "2026-10-30").is_err());
    }

    #[test]
    fn test_plan_download_with_no_version_downloads_nothing() {
        let p = plan_download(
            &[
                k("universe/2026-10-29/universe.json", 1),
                k("v0/recipe.json", 1),
            ],
            "demo",
            "2026-10-30",
        )
        .unwrap();
        assert_eq!(p.version, None);
        assert!(p.files.is_empty());
    }

    /// The bucket is read-only to tickvault: this file may call only List and Get.
    #[test]
    fn test_fetch_strategy_never_calls_a_write_api() {
        let src = include_str!("strategy_recipe_fetch.rs");
        let code = src.split("#[cfg(test)]").next().unwrap_or("");
        for banned in [
            "put_object",
            "put_if_absent",
            "delete_object",
            ".delete(",
            "copy_object",
            "upload_part",
            "create_multipart",
        ] {
            assert!(
                !code.contains(banned),
                "strategy_recipe_fetch must stay read-only; found {banned}"
            );
        }
    }

    #[tokio::test]
    async fn test_fetch_strategy_into_preserves_existing_dest_on_partial_failure_and_swaps_atomically()
     {
        let root = std::env::temp_dir().join(format!(
            "tv-recipe-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let existing = root.join("demo").join("v1");
        std::fs::create_dir_all(&existing).expect("mkdir existing");
        std::fs::write(existing.join("recipe.json"), b"old-healthy-v1").expect("seed old");

        let plan = DownloadPlan {
            version: Some(2),
            files: vec![
                (
                    "strategy-recipes/demo/v2/recipe.json".to_owned(),
                    PathBuf::from("v2/recipe.json"),
                    10,
                ),
                (
                    "strategy-recipes/demo/v2/manifest.json".to_owned(),
                    PathBuf::from("v2/manifest.json"),
                    10,
                ),
            ],
            total_bytes: 20,
        };

        // 1. Mid-download failure on key #2 must leave existing healthy `demo/v1/recipe.json` intact.
        let mut calls = 0usize;
        let err = fetch_strategy_into(&root, "demo", &plan, |_key, target, _cap| {
            calls += 1;
            let call = calls;
            async move {
                if let Some(p) = target.parent() {
                    std::fs::create_dir_all(p)?;
                }
                if call == 1 {
                    let bytes = b"new-v2";
                    std::fs::write(&target, bytes)?;
                    Ok(bytes.len() as u64)
                } else {
                    anyhow::bail!("simulated S3 503 on second file")
                }
            }
        })
        .await
        .expect_err("mid-download failure must propagate");
        assert!(err.to_string().contains("503"));
        assert_eq!(
            std::fs::read(root.join("demo/v1/recipe.json")).expect("old copy preserved"),
            b"old-healthy-v1",
            "failed refresh must never wipe the prior healthy strategy directory"
        );
        assert!(
            !root.join("demo/v2").exists(),
            "partial download must not appear under dest"
        );

        // 2. Successful download swaps atomically and removes stale v1 files.
        let dest = fetch_strategy_into(&root, "demo", &plan, |key, target, _cap| async move {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            let bytes = key.as_bytes();
            std::fs::write(&target, bytes)?;
            Ok(bytes.len() as u64)
        })
        .await
        .expect("complete download swaps into dest");
        assert_eq!(dest, root.join("demo"));
        assert!(!dest.join("v1/recipe.json").exists(), "stale v1 removed");
        assert_eq!(
            std::fs::read(dest.join("v2/recipe.json")).expect("v2 recipe"),
            b"strategy-recipes/demo/v2/recipe.json"
        );
        assert_eq!(
            std::fs::read(dest.join("v2/manifest.json")).expect("v2 manifest"),
            b"strategy-recipes/demo/v2/manifest.json"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_wave33_m1_validate_strategy_name_empty_version_and_cumulative_cap() {
        for bad in ["", ".", "..", ".hidden", "../escape", "a/b", "a\\b", "a\0b"] {
            assert!(validate_strategy_name(bad).is_err(), "must reject {bad:?}");
        }
        assert!(validate_strategy_name("demo_strat-1").is_ok());

        let root = std::env::temp_dir().join(format!(
            "tv-recipe-m1-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let existing = root.join("demo").join("v1");
        std::fs::create_dir_all(&existing).expect("mkdir existing");
        std::fs::write(existing.join("recipe.json"), b"keep-me").expect("seed");

        // 1. plan.version == None MUST refuse destructive empty-dir swap.
        let empty_plan = DownloadPlan {
            version: None,
            files: Vec::new(),
            total_bytes: 0,
        };
        let err = fetch_strategy_into(&root, "demo", &empty_plan, |_k, _t, _c| async { Ok(0) })
            .await
            .expect_err("no-version plan must refuse destructive swap");
        assert!(err.to_string().contains("no version"));
        assert_eq!(
            std::fs::read(existing.join("recipe.json")).expect("existing preserved"),
            b"keep-me"
        );

        // 1b. Wave-33 Reviewer 3 #6: plan.version.is_some() && plan.files.is_empty()
        //     (e.g., listing contains only future-dated params or stray keys under v2)
        //     MUST ALSO refuse destructive empty-dir swap and preserve existing dest!
        let future_only_plan = plan_download(
            &[
                k("v2/params/2099-01-01/params.json", 10),
                k("v2/nested/stray.txt", 5),
            ],
            "demo",
            "2026-10-30",
        )
        .expect("plan builds");
        assert_eq!(future_only_plan.version, Some(2));
        assert!(future_only_plan.files.is_empty());
        let err_empty_files =
            fetch_strategy_into(&root, "demo", &future_only_plan, |_k, _t, _c| async {
                Ok(0)
            })
            .await
            .expect_err("version-present empty-files plan must refuse destructive swap");
        assert!(err_empty_files.to_string().contains("empty file list"));
        assert_eq!(
            std::fs::read(existing.join("recipe.json")).expect("existing still preserved"),
            b"keep-me"
        );

        // 2. Cumulative streamed bytes exceeding total cap must abort and preserve dest.
        let plan = DownloadPlan {
            version: Some(2),
            files: vec![
                (
                    "strategy-recipes/demo/v2/a.bin".to_owned(),
                    PathBuf::from("v2/a.bin"),
                    4,
                ),
                (
                    "strategy-recipes/demo/v2/b.bin".to_owned(),
                    PathBuf::from("v2/b.bin"),
                    4,
                ),
            ],
            total_bytes: 8,
        };
        let mut seen_caps = Vec::new();
        let err = fetch_strategy_into_with_cap(&root, "demo", &plan, 10, |_k, target, cap| {
            seen_caps.push(cap);
            async move {
                if let Some(p) = target.parent() {
                    std::fs::create_dir_all(p)?;
                }
                let payload = [b'x'; 6];
                std::fs::write(&target, payload)?;
                Ok(payload.len() as u64)
            }
        })
        .await
        .expect_err("streamed total > cap must fail");
        assert!(err.to_string().contains("exceeds total cap"));
        assert_eq!(seen_caps, vec![10, 4], "second file receives remaining cap");
        assert_eq!(
            std::fs::read(existing.join("recipe.json")).expect("existing still preserved"),
            b"keep-me"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_swap_staged_strategy_dir_cleans_tmp_dir_when_backup_rename_fails() {
        let root = std::env::temp_dir().join(format!(
            "tv-recipe-swap-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dest = root.join("demo");
        let tmp_dir = root.join(".demo.tmp-test");
        // Put old_dir under a non-existent parent so rename(dest, old_dir) fails.
        let old_dir = root.join("missing-parent").join(".demo.old-test");
        std::fs::create_dir_all(&dest).expect("mkdir dest");
        std::fs::write(dest.join("keep.txt"), b"healthy").expect("seed dest");
        std::fs::create_dir_all(&tmp_dir).expect("mkdir tmp");
        std::fs::write(tmp_dir.join("new.txt"), b"staged").expect("seed tmp");

        let err = swap_staged_strategy_dir(&root, &dest, &tmp_dir, &old_dir)
            .expect_err("rename into missing parent must fail");
        assert!(err.to_string().contains("move existing strategy dir"));
        assert!(
            !tmp_dir.exists(),
            "tmp_dir must be removed when rename(dest, old_dir) fails"
        );
        assert_eq!(
            std::fs::read(dest.join("keep.txt")).expect("dest untouched"),
            b"healthy"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
