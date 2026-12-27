//! Endpoint / path resolution — parity port of the configuration section
//! of the retired reference implementation (placeholder-aware env resolution + the committed
//! `config/claude-mcp-endpoints.toml` fallback).
//!
//! Every accessor is parameterized over an [`Env`] source so unit tests
//! exercise the full precedence chain without mutating process-global env
//! vars (the Rust twin of `test_placeholder_fallback.py` — every legacy
//! assert has a twin in this module's tests).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Env-var lookup abstraction (process env in production, a map in tests).
pub trait Env {
    fn get(&self, key: &str) -> Option<String>;
}

/// The real process environment.
pub struct RealEnv;

impl Env for RealEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// Map-backed env for unit tests.
#[derive(Default)]
pub struct MapEnv(pub BTreeMap<String, String>);

impl Env for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

/// Parsed `config/claude-mcp-endpoints.toml` — mirrors the legacy
/// `_load_endpoints_config` result shape:
/// `{"active": <profile>, "profiles": {<name>: {<kind>: <value>}}}`.
#[derive(Debug, Clone)]
pub struct EndpointsConfig {
    pub active: String,
    pub profiles: BTreeMap<String, BTreeMap<String, toml::Value>>,
}

impl Default for EndpointsConfig {
    fn default() -> Self {
        Self {
            active: "local".to_string(),
            profiles: BTreeMap::new(),
        }
    }
}

/// legacy `_is_resolved`: set (non-blank after trim) AND not a literal `${...}` placeholder.
pub fn is_resolved(value: Option<&str>) -> bool {
    let Some(value) = value else { return false };
    let stripped = value.trim();
    let is_placeholder = stripped.starts_with("${") && stripped.ends_with('}');
    !stripped.is_empty() && !is_placeholder
}

/// legacy `_endpoints_config_path`: env override wins iff set, non-blank, and
/// not a placeholder; else `<repo_root>/config/claude-mcp-endpoints.toml`.
pub fn endpoints_config_path(env: &dyn Env, repo_root: &Path) -> PathBuf {
    if let Some(override_path) = env.get("TICKVAULT_MCP_ENDPOINTS_CONFIG") {
        let stripped = override_path.trim();
        if is_resolved(Some(stripped)) {
            return PathBuf::from(stripped);
        }
    }
    repo_root.join("config").join("claude-mcp-endpoints.toml")
}

/// Maximum bytes read from `claude-mcp-endpoints.toml` (256 KiB); files
/// exceeding this cap fail closed to the default config instead of allocating
/// unbounded memory.
pub const ENDPOINTS_CONFIG_MAX_BYTES: u64 = 256 * 1024;

fn read_endpoints_config_capped(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let file = crate::tools::open_regular_nofollow(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// legacy `_load_endpoints_config`: best-effort parse; missing, non-regular,
/// oversized, or malformed file falls back to `{"active": "local", "profiles": {}}` —
/// the MCP server must never crash because the config is absent.
pub fn load_endpoints_config(path: &Path) -> EndpointsConfig {
    let mut result = EndpointsConfig::default();
    let Some(raw) = read_endpoints_config_capped(path, ENDPOINTS_CONFIG_MAX_BYTES) else {
        return result;
    };
    // toml 1.x: documents parse as `toml::Table` (`toml::Value::from_str`
    // parses a single VALUE expression, not a document).
    let Ok(parsed) = raw.parse::<toml::Table>() else {
        return result;
    };
    if let Some(active) = parsed.get("active").and_then(|v| v.as_str()) {
        result.active = active.to_string();
    }
    if let Some(profiles) = parsed.get("profiles").and_then(|v| v.as_table()) {
        for (name, cfg) in profiles {
            if let Some(table) = cfg.as_table() {
                let entries: BTreeMap<String, toml::Value> =
                    table.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                result.profiles.insert(name.clone(), entries);
            }
        }
    }
    result
}

/// legacy `_active_profile`.
pub fn active_profile(env: &dyn Env, cfg: &EndpointsConfig) -> String {
    let override_val = env.get("TICKVAULT_MCP_PROFILE");
    if is_resolved(override_val.as_deref()) {
        return override_val.unwrap_or_default();
    }
    cfg.active.clone()
}

/// legacy `_endpoint_url` — the 4-tier precedence order:
/// explicit > resolved env var > active-profile config > hardcoded default.
pub fn endpoint_url(
    env: &dyn Env,
    cfg: &EndpointsConfig,
    kind: &str,
    env_var: &str,
    default: &str,
    explicit: Option<&str>,
) -> String {
    if let Some(explicit) = explicit {
        // legacy truthiness: an empty explicit string falls through.
        if !explicit.is_empty() {
            return explicit.to_string();
        }
    }
    let from_env = env.get(env_var);
    if is_resolved(from_env.as_deref()) {
        return from_env.unwrap_or_default();
    }
    let profile = active_profile(env, cfg);
    if let Some(profile_cfg) = cfg.profiles.get(&profile)
        && let Some(from_config) = profile_cfg.get(kind).and_then(|v| v.as_str())
        && !from_config.is_empty()
    {
        return from_config.to_string();
    }
    default.to_string()
}

/// Lexical dot-normalization matching legacy `pathlib`'s parse-time
/// behavior: `.` components are dropped (`Path("a/./b")` == `Path("a/b")`,
/// `Path("")` == `Path(".")`), while `..` is KEPT verbatim — pathlib
/// pure-path construction/joins never resolve parent components. Purely
/// lexical: no filesystem access, no symlink/canonicalization.
///
/// POSIX `//`-root (review r4 LOW-1): pathlib preserves EXACTLY two
/// leading slashes (POSIX grants `//` implementation-defined meaning);
/// one or three-plus collapse to a single `/`, and interior runs always
/// collapse. Verified live on the box legacy:
/// `PurePosixPath('//a/b')` -> `//a/b`, `'///a/b'` -> `/a/b`,
/// `'/a//b'` -> `/a/b`, `'//'` -> `//`, `'///'` -> `/`. Rust's
/// `components()` collapses ALL leading slashes to one RootDir, so the
/// double-slash root is re-attached from the raw byte prefix. This fn
/// processes ARG-derived paths (grep_codebase `path`, app_log_tail date
/// join) since review r3, so the edge is client-reachable, not just
/// config/env-reachable.
pub(crate) fn pathlib_lexical(path: &Path) -> PathBuf {
    let leading_slashes = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .take_while(|&&b| b == b'/')
        .count();
    let out: PathBuf = path
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    if leading_slashes == 2 {
        // `out` starts with the single collapsed `/` root; prepend one
        // more to restore pathlib's preserved `//` root.
        let mut s = std::ffi::OsString::from("/");
        s.push(out.as_os_str());
        return PathBuf::from(s);
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// legacy `_logs_dir`. Every branch mirrors the legacy runtime's `Path(...)`
/// construction, which drops `.` components at parse time — the shipped
/// default `logs_dir_local = "./data/logs"` must join to
/// `<root>/data/logs`, never `<root>/./data/logs` (the joined string
/// echoes into tool outputs: `dir` / `path` / `log_dir` fields).
pub fn logs_dir(env: &dyn Env, cfg: &EndpointsConfig, repo_root: &Path) -> PathBuf {
    let override_val = env.get("TICKVAULT_LOGS_DIR");
    if is_resolved(override_val.as_deref()) {
        return pathlib_lexical(Path::new(&override_val.unwrap_or_default()));
    }
    let profile = active_profile(env, cfg);
    if let Some(profile_cfg) = cfg.profiles.get(&profile)
        && let Some(from_config) = profile_cfg.get("logs_dir_local").and_then(|v| v.as_str())
        && !from_config.is_empty()
    {
        let cfg_path = PathBuf::from(from_config);
        if cfg_path.is_absolute() {
            return pathlib_lexical(&cfg_path);
        }
        return pathlib_lexical(&repo_root.join(cfg_path));
    }
    pathlib_lexical(&repo_root.join("data").join("logs"))
}

/// legacy `_logs_source`: "http" or "local".
pub fn logs_source(env: &dyn Env, cfg: &EndpointsConfig) -> String {
    let override_val = env.get("TICKVAULT_LOGS_SOURCE");
    if is_resolved(override_val.as_deref()) {
        let v = override_val.unwrap_or_default();
        if v == "http" || v == "local" {
            return v;
        }
    }
    let profile = active_profile(env, cfg);
    if let Some(profile_cfg) = cfg.profiles.get(&profile)
        && let Some(source) = profile_cfg.get("logs_source").and_then(|v| v.as_str())
        && (source == "http" || source == "local")
    {
        return source.to_string();
    }
    "local".to_string()
}

/// legacy `_machine_logs_dir` — `data/logs/machine/` with the 2026-07-05
/// grace-window fallback to the legacy top-level dir.
pub fn machine_logs_dir(logs_dir: &Path) -> PathBuf {
    let machine = logs_dir.join("machine");
    if machine.is_dir() {
        return machine;
    }
    logs_dir.to_path_buf()
}

/// legacy `_state_dir`.
pub fn state_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(".claude").join("state")
}

/// Repo-root resolution (DELIBERATE DEVIATION from the retired reference implementation, documented
/// in lib.rs): `TICKVAULT_MCP_REPO_ROOT` env override (if resolved), else
/// walk up from the current dir looking for `.mcp.json` or
/// `config/claude-mcp-endpoints.toml`, else the current dir. The
/// `.mcp.json` launcher runs from the repo root, so this resolves to the
/// same root `__file__` gives the legacy server.
pub fn resolve_repo_root(env: &dyn Env) -> PathBuf {
    let override_val = env.get("TICKVAULT_MCP_REPO_ROOT");
    if is_resolved(override_val.as_deref()) {
        return PathBuf::from(override_val.unwrap_or_default());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut dir = cwd.clone();
    let is_regular =
        |p: PathBuf| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
    loop {
        if is_regular(dir.join(".mcp.json"))
            || is_regular(dir.join("config").join("claude-mcp-endpoints.toml"))
        {
            return dir;
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => return cwd,
        }
    }
}

/// Everything the tools need, resolved once at startup (the legacy server
/// caches the parsed config per process the same way).
pub struct Ctx {
    pub repo_root: PathBuf,
    pub cfg: EndpointsConfig,
}

impl Ctx {
    pub fn from_process_env() -> Self {
        let env = RealEnv;
        let repo_root = resolve_repo_root(&env);
        let cfg_path = endpoints_config_path(&env, &repo_root);
        let cfg = load_endpoints_config(&cfg_path);
        Self { repo_root, cfg }
    }

    pub fn env(&self) -> RealEnv {
        RealEnv
    }

    pub fn logs_dir(&self) -> PathBuf {
        logs_dir(&RealEnv, &self.cfg, &self.repo_root)
    }

    pub fn machine_logs_dir(&self) -> PathBuf {
        machine_logs_dir(&self.logs_dir())
    }
}

// ---------------------------------------------------------------------------
// Tests — Rust twins of scripts/mcp-servers/tickvault-logs/
// test_placeholder_fallback.py (every legacy assert has a twin here) plus
// precedence-chain coverage.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> MapEnv {
        MapEnv(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn cfg_with_profile(active: &str, name: &str, pairs: &[(&str, &str)]) -> EndpointsConfig {
        let mut cfg = EndpointsConfig {
            active: active.to_string(),
            profiles: BTreeMap::new(),
        };
        let table: BTreeMap<String, toml::Value> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), toml::Value::String(v.to_string())))
            .collect();
        cfg.profiles.insert(name.to_string(), table);
        cfg
    }

    // --- test_placeholder_fallback.py twin: _is_resolved cases -----------
    #[test]
    fn is_resolved_rejects_none() {
        assert!(!is_resolved(None));
    }

    #[test]
    fn is_resolved_rejects_empty() {
        assert!(!is_resolved(Some("")));
    }

    #[test]
    fn is_resolved_rejects_placeholder() {
        assert!(!is_resolved(Some("${FOO}")));
    }

    #[test]
    fn is_resolved_rejects_padded_placeholder() {
        assert!(!is_resolved(Some("  ${FOO}  ")));
    }

    #[test]
    fn is_resolved_accepts_url() {
        assert!(is_resolved(Some("http://127.0.0.1:9000")));
    }

    #[test]
    fn is_resolved_accepts_path() {
        assert!(is_resolved(Some("/data/logs")));
    }

    // --- twin: placeholder env falls through to the TOML config ----------
    #[test]
    fn placeholder_env_falls_through_to_config_for_endpoint_url() {
        let env = env(&[("TICKVAULT_QUESTDB_URL", "${TICKVAULT_QUESTDB_URL}")]);
        let cfg = cfg_with_profile("local", "local", &[("questdb_url", "http://cfg:9000")]);
        let url = endpoint_url(
            &env,
            &cfg,
            "questdb_url",
            "TICKVAULT_QUESTDB_URL",
            "http://127.0.0.1:9000",
            None,
        );
        assert_eq!(url, "http://cfg:9000");
    }

    #[test]
    fn placeholder_profile_env_falls_through_to_config_active() {
        let env = env(&[("TICKVAULT_MCP_PROFILE", "${TICKVAULT_MCP_PROFILE}")]);
        let cfg = cfg_with_profile("aws-prod", "aws-prod", &[]);
        assert_eq!(active_profile(&env, &cfg), "aws-prod");
    }

    #[test]
    fn placeholder_logs_dir_falls_through_to_config() {
        let env = env(&[("TICKVAULT_LOGS_DIR", "${TICKVAULT_LOGS_DIR}")]);
        let cfg = cfg_with_profile("local", "local", &[("logs_dir_local", "data/logs")]);
        let root = Path::new("/repo");
        assert_eq!(logs_dir(&env, &cfg, root), PathBuf::from("/repo/data/logs"));
    }

    #[test]
    fn placeholder_logs_source_falls_through_to_config() {
        let env = env(&[("TICKVAULT_LOGS_SOURCE", "${TICKVAULT_LOGS_SOURCE}")]);
        let cfg = cfg_with_profile("local", "local", &[("logs_source", "http")]);
        assert_eq!(logs_source(&env, &cfg), "http");
    }

    // --- twin: real env values WIN over the config ------------------------
    #[test]
    fn real_env_wins_over_config_for_endpoint_url() {
        let env = env(&[("TICKVAULT_QUESTDB_URL", "http://env:9000")]);
        let cfg = cfg_with_profile("local", "local", &[("questdb_url", "http://cfg:9000")]);
        let url = endpoint_url(
            &env,
            &cfg,
            "questdb_url",
            "TICKVAULT_QUESTDB_URL",
            "http://127.0.0.1:9000",
            None,
        );
        assert_eq!(url, "http://env:9000");
    }

    #[test]
    fn real_env_wins_for_profile_logs_dir_and_source() {
        let env = env(&[
            ("TICKVAULT_MCP_PROFILE", "mac-dev"),
            ("TICKVAULT_LOGS_DIR", "/abs/override"),
            ("TICKVAULT_LOGS_SOURCE", "http"),
        ]);
        let cfg = cfg_with_profile("local", "local", &[("logs_source", "local")]);
        assert_eq!(active_profile(&env, &cfg), "mac-dev");
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/repo")),
            PathBuf::from("/abs/override")
        );
        assert_eq!(logs_source(&env, &cfg), "http");
    }

    // --- precedence completion -------------------------------------------
    #[test]
    fn explicit_beats_env_and_config() {
        let env = env(&[("TICKVAULT_QUESTDB_URL", "http://env:9000")]);
        let cfg = cfg_with_profile("local", "local", &[("questdb_url", "http://cfg:9000")]);
        let url = endpoint_url(
            &env,
            &cfg,
            "questdb_url",
            "TICKVAULT_QUESTDB_URL",
            "http://d",
            Some("http://explicit:1"),
        );
        assert_eq!(url, "http://explicit:1");
    }

    #[test]
    fn default_used_when_nothing_else_resolves() {
        let env = MapEnv::default();
        let cfg = EndpointsConfig::default();
        let url = endpoint_url(
            &env,
            &cfg,
            "questdb_url",
            "TICKVAULT_QUESTDB_URL",
            "http://127.0.0.1:9000",
            None,
        );
        assert_eq!(url, "http://127.0.0.1:9000");
        assert_eq!(logs_source(&env, &cfg), "local");
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/r")),
            PathBuf::from("/r/data/logs")
        );
    }

    #[test]
    fn invalid_logs_source_env_value_falls_through() {
        // legacy: `_is_resolved(override) and override in {"http", "local"}`
        let env = env(&[("TICKVAULT_LOGS_SOURCE", "carrier-pigeon")]);
        let cfg = EndpointsConfig::default();
        assert_eq!(logs_source(&env, &cfg), "local");
    }

    #[test]
    fn absolute_config_logs_dir_is_not_rejoined() {
        let env = MapEnv::default();
        let cfg = cfg_with_profile("local", "local", &[("logs_dir_local", "/abs/logs")]);
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/repo")),
            PathBuf::from("/abs/logs")
        );
    }

    // --- pathlib dot-normalization parity (hostile-review r1 finding 1) ---
    #[test]
    fn logs_dir_shipped_dotted_relative_value_joins_like_pathlib() {
        // The LITERAL shipped default in config/claude-mcp-endpoints.toml is
        // "./data/logs". legacy: Path("/repo") / "./data/logs" drops the
        // leading `.` at construction => "/repo/data/logs". The Rust join
        // must produce the identical string (it echoes into tool outputs).
        let env = MapEnv::default();
        let cfg = cfg_with_profile("local", "local", &[("logs_dir_local", "./data/logs")]);
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/repo")),
            PathBuf::from("/repo/data/logs")
        );
    }

    #[test]
    fn logs_dir_dot_normalization_keeps_parent_components() {
        // pathlib drops ONLY `.`; `..` is kept verbatim in pure-path joins
        // (no lexical parent resolution, no symlink resolution).
        let env = MapEnv::default();
        let cfg = cfg_with_profile(
            "local",
            "local",
            &[("logs_dir_local", "./sub/../data/./logs")],
        );
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/repo")),
            PathBuf::from("/repo/sub/../data/logs")
        );
    }

    #[test]
    fn logs_dir_absolute_dotted_config_value_is_dot_normalized() {
        // legacy Path("/abs/./data/logs") == Path("/abs/data/logs").
        let env = MapEnv::default();
        let cfg = cfg_with_profile("local", "local", &[("logs_dir_local", "/abs/./data/logs")]);
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/repo")),
            PathBuf::from("/abs/data/logs")
        );
    }

    #[test]
    fn logs_dir_env_override_is_dot_normalized() {
        // legacy Path(override) also drops `.` at construction.
        let env = env(&[("TICKVAULT_LOGS_DIR", "/x/./y")]);
        let cfg = EndpointsConfig {
            active: "local".to_string(),
            profiles: BTreeMap::new(),
        };
        assert_eq!(
            logs_dir(&env, &cfg, Path::new("/repo")),
            PathBuf::from("/x/y")
        );
    }

    #[test]
    fn pathlib_lexical_empty_and_lone_dot_match_legacy() {
        // legacy Path("") == Path(".") == PosixPath("."): both normalize
        // to "." here so the echoed string can never be empty.
        assert_eq!(pathlib_lexical(Path::new("")), PathBuf::from("."));
        assert_eq!(pathlib_lexical(Path::new(".")), PathBuf::from("."));
        assert_eq!(pathlib_lexical(Path::new("./")), PathBuf::from("."));
    }

    #[test]
    fn pathlib_lexical_drops_leading_curdir_on_relative_path() {
        // The MUTATION-KILLING case for the CurDir filter (review round-2):
        // Rust's `components()` already drops NON-leading `.` segments, so
        // only a LEADING `./` on a relative path ever reaches the filter —
        // and Path equality is component-wise, so without the filter this
        // returns `./data/logs` != `data/logs` and the assert fails.
        assert_eq!(
            pathlib_lexical(Path::new("./data/logs")),
            PathBuf::from("data/logs")
        );
    }

    #[test]
    fn pathlib_lexical_preserves_double_slash_root_like_pathlib() {
        // Review r4 LOW-1. Verified live on the box legacy:
        //   PurePosixPath('//a/b')   -> //a/b   (exactly-2 root preserved)
        //   PurePosixPath('///a/b')  -> /a/b    (>=3 collapse)
        //   PurePosixPath('/a//b')   -> /a/b    (interior runs collapse)
        //   PurePosixPath('//')      -> //
        //   PurePosixPath('///')     -> /
        //   PurePosixPath('//a//b//')-> //a/b
        //   PurePosixPath('////a')   -> /a
        assert_eq!(pathlib_lexical(Path::new("//a/b")), PathBuf::from("//a/b"));
        assert_eq!(pathlib_lexical(Path::new("///a/b")), PathBuf::from("/a/b"));
        assert_eq!(pathlib_lexical(Path::new("/a//b")), PathBuf::from("/a/b"));
        assert_eq!(pathlib_lexical(Path::new("//")), PathBuf::from("//"));
        assert_eq!(pathlib_lexical(Path::new("///")), PathBuf::from("/"));
        assert_eq!(
            pathlib_lexical(Path::new("//a//b//")),
            PathBuf::from("//a/b")
        );
        assert_eq!(pathlib_lexical(Path::new("////a")), PathBuf::from("/a"));
        // PathBuf equality is component-wise and Rust collapses `//`, so
        // the asserts above could pass vacuously — pin the raw strings.
        assert_eq!(
            pathlib_lexical(Path::new("//a/b")).as_os_str(),
            std::ffi::OsStr::new("//a/b")
        );
        assert_eq!(
            pathlib_lexical(Path::new("///a/b")).as_os_str(),
            std::ffi::OsStr::new("/a/b")
        );
    }

    // --- config loading fallbacks -----------------------------------------
    #[test]
    fn missing_config_file_falls_back_to_local_default() {
        let cfg = load_endpoints_config(Path::new("/definitely/not/here.toml"));
        assert_eq!(cfg.active, "local");
        assert!(cfg.profiles.is_empty());
    }

    #[test]
    fn malformed_config_file_falls_back_to_local_default() {
        let dir = std::env::temp_dir().join("tv-logs-mcp-cfg-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.toml");
        std::fs::write(&path, "this is [not toml").unwrap();
        let cfg = load_endpoints_config(&path);
        assert_eq!(cfg.active, "local");
        assert!(cfg.profiles.is_empty());
    }

    #[test]
    fn parses_active_and_profiles() {
        let dir = std::env::temp_dir().join("tv-logs-mcp-cfg-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("good.toml");
        std::fs::write(
            &path,
            "active = \"mac-dev\"\n[profiles.mac-dev]\nquestdb_url = \"http://m:9000\"\n",
        )
        .unwrap();
        let cfg = load_endpoints_config(&path);
        assert_eq!(cfg.active, "mac-dev");
        assert_eq!(
            cfg.profiles["mac-dev"]["questdb_url"].as_str(),
            Some("http://m:9000")
        );
    }

    #[test]
    fn endpoints_config_path_placeholder_override_ignored() {
        let e = env(&[("TICKVAULT_MCP_ENDPOINTS_CONFIG", "${X}")]);
        let p = endpoints_config_path(&e, Path::new("/repo"));
        assert_eq!(p, PathBuf::from("/repo/config/claude-mcp-endpoints.toml"));
        let e2 = env(&[("TICKVAULT_MCP_ENDPOINTS_CONFIG", "/custom.toml")]);
        assert_eq!(
            endpoints_config_path(&e2, Path::new("/repo")),
            PathBuf::from("/custom.toml")
        );
    }

    #[test]
    fn machine_dir_grace_window_falls_back_to_top_level() {
        let base = std::env::temp_dir().join("tv-logs-mcp-machine-test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // No machine/ subdir yet -> legacy top-level.
        assert_eq!(machine_logs_dir(&base), base);
        std::fs::create_dir_all(base.join("machine")).unwrap();
        assert_eq!(machine_logs_dir(&base), base.join("machine"));
    }

    #[test]
    fn test_load_endpoints_config_valid_and_missing_paths() {
        let missing = load_endpoints_config(Path::new("/nonexistent/tv-cfg.toml"));
        assert_eq!(missing.active, "local");
        assert!(missing.profiles.is_empty());
        let dir = std::env::temp_dir().join(format!("tv-cfg-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ep.toml");
        std::fs::write(
            &file,
            "active = \"prod\"\n[profiles.prod]\nlogs_source = \"http\"\n",
        )
        .unwrap();
        let loaded = load_endpoints_config(&file);
        assert_eq!(loaded.active, "prod");
        assert_eq!(
            loaded.profiles["prod"]["logs_source"].as_str(),
            Some("http")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_active_profile_override_vs_config_default() {
        let cfg = cfg_with_profile("aws-prod", "aws-prod", &[]);
        assert_eq!(active_profile(&MapEnv::default(), &cfg), "aws-prod");
        assert_eq!(
            active_profile(&env(&[("TICKVAULT_MCP_PROFILE", "custom")]), &cfg),
            "custom"
        );
        assert_eq!(
            active_profile(&env(&[("TICKVAULT_MCP_PROFILE", "${UNRESOLVED}")]), &cfg),
            "aws-prod"
        );
    }

    #[test]
    fn test_endpoint_url_precedence_and_empty_explicit() {
        let cfg = cfg_with_profile("local", "local", &[("api", "http://cfg:3001")]);
        let e = env(&[("TV_API", "http://env:3001")]);
        assert_eq!(
            endpoint_url(
                &e,
                &cfg,
                "api",
                "TV_API",
                "http://def:3001",
                Some("http://exp:3001")
            ),
            "http://exp:3001"
        );
        assert_eq!(
            endpoint_url(&e, &cfg, "api", "TV_API", "http://def:3001", Some("")),
            "http://env:3001"
        );
        assert_eq!(
            endpoint_url(
                &MapEnv::default(),
                &cfg,
                "api",
                "TV_API",
                "http://def:3001",
                None
            ),
            "http://cfg:3001"
        );
        assert_eq!(
            endpoint_url(
                &MapEnv::default(),
                &EndpointsConfig::default(),
                "api",
                "TV_API",
                "http://def:3001",
                None
            ),
            "http://def:3001"
        );
    }

    #[test]
    fn test_logs_source_override_profile_and_invalid_fallback() {
        let cfg = cfg_with_profile("local", "local", &[("logs_source", "http")]);
        assert_eq!(logs_source(&MapEnv::default(), &cfg), "http");
        assert_eq!(
            logs_source(&env(&[("TICKVAULT_LOGS_SOURCE", "local")]), &cfg),
            "local"
        );
        assert_eq!(
            logs_source(&env(&[("TICKVAULT_LOGS_SOURCE", "bogus")]), &cfg),
            "http"
        );
    }

    #[test]
    fn test_machine_logs_dir_free_fn_and_ctx_method() {
        let base = std::env::temp_dir().join(format!("tv-machine-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let logs = base.join("data").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        assert_eq!(machine_logs_dir(&logs), logs);
        let ctx = Ctx {
            repo_root: base.clone(),
            cfg: EndpointsConfig::default(),
        };
        assert_eq!(ctx.machine_logs_dir(), logs);
        std::fs::create_dir_all(logs.join("machine")).unwrap();
        assert_eq!(machine_logs_dir(&logs), logs.join("machine"));
        assert_eq!(ctx.machine_logs_dir(), logs.join("machine"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_state_dir_appends_claude_state() {
        assert_eq!(
            state_dir(Path::new("/repo/root")),
            PathBuf::from("/repo/root/.claude/state")
        );
    }

    #[test]
    fn test_resolve_repo_root_uses_env_override_and_ignores_placeholder() {
        let overridden = resolve_repo_root(&env(&[("TICKVAULT_MCP_REPO_ROOT", "/custom/root")]));
        assert_eq!(overridden, PathBuf::from("/custom/root"));
        let placeholder = resolve_repo_root(&env(&[("TICKVAULT_MCP_REPO_ROOT", "${ROOT}")]));
        assert!(!placeholder.as_os_str().is_empty());
    }

    #[test]
    fn test_from_process_env_builds_ctx() {
        let ctx = Ctx::from_process_env();
        assert!(!ctx.repo_root.as_os_str().is_empty());
        assert!(!ctx.cfg.active.is_empty());
    }

    #[test]
    fn test_w32_a5_01_is_resolved_and_endpoints_config_path_whitespace_and_placeholder_permutations()
     {
        for unresolved in [
            None,
            Some(""),
            Some(" "),
            Some("\t\r\n  "),
            Some("${}"),
            Some("${FOO}"),
            Some("  ${FOO}  "),
            Some("\t${TICKVAULT_MCP_ENDPOINTS_CONFIG}\n"),
        ] {
            assert!(
                !is_resolved(unresolved),
                "expected unresolved for {unresolved:?}"
            );
        }
        for resolved in [
            Some("a"),
            Some("  /custom/path.toml  "),
            Some("${UNCLOSED"),
            Some("PREFIX_${FOO}"),
            Some("${FOO}_SUFFIX"),
            Some("http://127.0.0.1:9000"),
        ] {
            assert!(is_resolved(resolved), "expected resolved for {resolved:?}");
        }

        let default_path = PathBuf::from("/repo/config/claude-mcp-endpoints.toml");
        for blank_or_placeholder in ["", "   ", "\t\n", "${X}", "  ${TICKVAULT_CFG} \n"] {
            let e = env(&[("TICKVAULT_MCP_ENDPOINTS_CONFIG", blank_or_placeholder)]);
            assert_eq!(
                endpoints_config_path(&e, Path::new("/repo")),
                default_path,
                "input={blank_or_placeholder:?}"
            );
        }
        let padded = env(&[("TICKVAULT_MCP_ENDPOINTS_CONFIG", "  /opt/custom.toml \n")]);
        assert_eq!(
            endpoints_config_path(&padded, Path::new("/repo")),
            PathBuf::from("/opt/custom.toml")
        );

        // Whitespace-only env vars must also fall through in active_profile / endpoint_url / logs_dir / logs_source / resolve_repo_root.
        let ws_env = env(&[
            ("TICKVAULT_MCP_PROFILE", "   \t "),
            ("TICKVAULT_QUESTDB_URL", " \n "),
            ("TICKVAULT_LOGS_DIR", "   "),
            ("TICKVAULT_LOGS_SOURCE", " \t "),
        ]);
        let cfg = cfg_with_profile(
            "aws-prod",
            "aws-prod",
            &[
                ("questdb_url", "http://cfg:9000"),
                ("logs_dir_local", "data/logs"),
                ("logs_source", "http"),
            ],
        );
        assert_eq!(active_profile(&ws_env, &cfg), "aws-prod");
        assert_eq!(
            endpoint_url(
                &ws_env,
                &cfg,
                "questdb_url",
                "TICKVAULT_QUESTDB_URL",
                "http://default:9000",
                None
            ),
            "http://cfg:9000"
        );
        assert_eq!(
            logs_dir(&ws_env, &cfg, Path::new("/repo")),
            PathBuf::from("/repo/data/logs")
        );
        assert_eq!(logs_source(&ws_env, &cfg), "http");
    }
}
