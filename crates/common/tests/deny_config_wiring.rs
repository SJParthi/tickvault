//! S3-6: Sanity check for cargo-deny configuration.
//!
//! The full `cargo deny check` runs in CI and as a best-effort pre-push
//! gate. This test runs unconditionally on every `cargo test` and verifies
//! that `deny.toml` at the workspace root exists and contains the key
//! section headers. It does NOT replace `cargo deny check` — it only
//! prevents `deny.toml` from being silently emptied or deleted during
//! unrelated edits.
//!
//! If this test fails, either:
//! - `deny.toml` was removed (restore it from git history)
//! - `deny.toml` was emptied (restore the section headers and re-run
//!   `cargo deny check` locally to fill in the details)
//!
//! Adding new sections? Update `REQUIRED_SECTIONS` below.

use std::path::Path;

const REQUIRED_SECTIONS: &[&str] = &["[graph]", "[advisories]", "[licenses]"];

fn read_deny_toml() -> String {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(std::path::PathBuf::from)
        .expect("workspace root must exist above crates/common"); // APPROVED: test
    let path = workspace_root.join("deny.toml");
    std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "S3-6: deny.toml not found at {} — did the file get deleted? Error: {e}",
            path.display()
        )
    })
}

#[test]
fn deny_config_exists_and_has_required_sections() {
    let content = read_deny_toml();
    for section in REQUIRED_SECTIONS {
        assert!(
            content.contains(section),
            "S3-6: deny.toml is missing required section {section}. \
             Do NOT weaken cargo-deny enforcement without replacing the \
             equivalent check elsewhere."
        );
    }
}

#[test]
fn deny_config_targets_include_linux_and_mac() {
    // 2026-05-18: operator-locked AWS prod instance is t4g.medium (Graviton
    // ARM). deny.toml targets aarch64-unknown-linux-gnu (NOT x86_64) to
    // match production. Dev Mac is aarch64-apple-darwin (M-series).
    let content = read_deny_toml();
    assert!(
        content.contains("aarch64-unknown-linux-gnu"),
        "S3-6: deny.toml must target aarch64 Linux (AWS production — t4g.medium Graviton, operator-locked 2026-05-18)"
    );
    assert!(
        content.contains("aarch64-apple-darwin"),
        "S3-6: deny.toml must target macOS aarch64 (local development)"
    );
}

#[test]
fn deny_config_not_empty() {
    let content = read_deny_toml();
    assert!(
        content.len() > 200,
        "S3-6: deny.toml is suspiciously short ({} bytes) — did someone \
         gut it? Restore from git history.",
        content.len()
    );
}

fn read_audit_toml() -> String {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(std::path::PathBuf::from)
        .expect("workspace root must exist above crates/common"); // APPROVED: test
    let path = workspace_root.join(".cargo/audit.toml");
    std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "S3-6: .cargo/audit.toml not found at {} — restore it from git history. Error: {e}",
            path.display()
        )
    })
}

fn extract_active_rustsec_ids(toml_text: &str) -> std::collections::BTreeSet<String> {
    let mut ids = std::collections::BTreeSet::new();
    for raw_line in toml_text.lines() {
        let code = raw_line.split('#').next().unwrap_or("");
        let mut rest = code;
        while let Some(pos) = rest.find("RUSTSEC-") {
            let candidate = &rest[pos..];
            let end = candidate
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .unwrap_or(candidate.len());
            let id = &candidate[..end];
            if id.len() >= "RUSTSEC-2020-0001".len() {
                ids.insert(id.to_owned());
            }
            rest = &candidate[end..];
        }
    }
    ids
}

#[test]
fn audit_config_exists_denies_unsound_and_matches_deny_toml_ignores() {
    let audit = read_audit_toml();
    let deny = read_deny_toml();

    assert!(
        audit.contains("[advisories]") && audit.contains("[output]"),
        "S3-6: .cargo/audit.toml must retain [advisories] and [output] sections"
    );
    assert!(
        audit.lines().any(|line| {
            let code = line.split('#').next().unwrap_or("");
            code.contains("deny") && code.contains("\"unsound\"")
        }),
        "S3-6: .cargo/audit.toml must keep `deny = [\"unsound\"]` under [output]"
    );

    let deny_ids = extract_active_rustsec_ids(&deny);
    let audit_ids = extract_active_rustsec_ids(&audit);
    for id in &deny_ids {
        assert!(
            audit_ids.contains(id),
            "S3-6: {id} is ignored in deny.toml but missing from .cargo/audit.toml"
        );
    }
    for id in &audit_ids {
        if !deny_ids.contains(id) {
            let marked_audit_only = audit
                .lines()
                .any(|line| line.contains(id) && line.to_ascii_uppercase().contains("AUDIT-ONLY"));
            assert!(
                marked_audit_only,
                "S3-6: {id} is ignored in .cargo/audit.toml without a matching dated reason \
                 in deny.toml (or an explicit `AUDIT-ONLY` marker for phantom lockfile entries)"
            );
        }
    }
}
