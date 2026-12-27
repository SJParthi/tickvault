---
paths:
  - "crates/**/tests/**"
  - "crates/**/*test*"
  - "crates/**/benches/**"
---

# Testing Rules

> **Scope default:** `.claude/rules/project/testing-scope.md` — the 22-test
> standard runs **only** for crates touched in the current diff. Workspace-wide
> execution happens on `/full-qa`, `FULL_QA=1`, or post-merge CI. This saves
> tokens and session time while preserving every rule in this file for the
> changed crate(s).

## Before Every Commit
1. `cargo fmt` — format all code
2. `cargo clippy -- -D warnings` — zero warnings
3. `cargo test` — 100% pass
4. `cargo audit` — zero known CVEs

## CI Pipeline Order
Compile → Lint → Test → Security → Performance → Coverage
Any failure = RED. No exceptions.

## Test Naming
```
fn test_<module>_<function>_<scenario>_<expected_outcome>()
```

## Coverage Thresholds
- Single source of truth: `quality/crate-coverage-thresholds.toml` — ratcheted
  per-crate LINE-coverage floors (app 87.2 · core 94.5 · storage 93.7 ·
  trading 97.1 · api 98.6 · common 99.4 · default 63.0; raised 2026-11-13, B3,
  and 2026-12-27, Wave 45;
  test code inside src counts as covered in these, so a second check floors
  production-only coverage from the `[production]` table). Floors only move up
  (`coverage_threshold_lockdown.rs` ratchet); 100% remains the target.
  (storage 91.2 → 90.1 on 2026-07-17: truthful re-baseline after the stage-2
  dead-WS sweep deleted ~12K LoC of heavily-tested dead tick-chain code —
  measured 90.26% on PR #1631; dated record in the TOML + the lockdown test.)
- ~~Enforced post-merge by `scripts/coverage-gate.sh` (CI job `coverage-and-perf`);~~
  **⚠ CORRECTED 2026-10-11:** enforced on every PR by `scripts/coverage-gate.sh`
  (CI job `coverage-and-perf`, which is in the `all-green` needs list, so a floor
  breach blocks merge), and again on the merge commit;
  `make coverage` runs the SAME per-crate gate locally.

## Required Test Types (22 Categories — Mechanical Enforcement, SCOPED)
**Canonical definition:** `docs/standards/22-test-types.md` (single source of truth).
**Enforcement:** `scripts/test-coverage-guard.sh` (consolidated guard).
**Called by:** `.claude/hooks/pre-push-gate.sh` Gate 11.

**SCOPED BY DEFAULT:** On `git push`, only changed crates are checked.
Full workspace check only when explicitly requested or on CI PR merge.

1. Smoke Tests — basic construction/defaults (ALL crates)
2. Happy-Path Functionality — core logic works correctly (ALL crates)
3. Error Scenario Tests — every `Result::Err` and `Option::None` path (ALL crates)
4. Edge Case Tests — empty, single, exact boundaries (ALL crates)
5. Stress/Boundary Tests — MAX, zero, overflow, capacity limits
6. Property-Based Tests — `proptest` for invariant verification
7. DHAT Allocation Tests — zero heap allocs on hot path (core)
8. Snapshot/Golden Tests — output comparison against baselines (core)
9. Deterministic Replay — same input, same output (core)
10. Backpressure Tests — channel full, buffer saturated (core)
11. Timeout/Backoff Tests — formula verification
12. Graceful Degradation — system continues when components fail (core)
13. Panic Safety Tests — functions must not panic on garbage input (ALL crates)
14. Financial Overflow/Boundary — price arithmetic at extremes (trading)
15. Loom Concurrency — exhaustive interleaving verification (trading)
16. Serialization/Deserialization — JSON, TOML, CSV round-trip
17. Round-Trip Tests — data survives encode/decode cycle
18. Display/Debug Format — format trait correctness
19. Security Tests — no secrets in logs/errors/messages (core)
20. Deduplication Tests — 4-layer dedup chain verification (core)
21. Schema Validation — Dhan API schema drift detection (common)
22. Integration Tests — end-to-end in `tests/` directory (ALL crates)

**Per-crate requirements:** core=19, trading=13, common=12, storage=8, api=5, app=2.
**Scoped mode:** Missing type in a CHANGED crate blocks push.
**Full mode:** Missing any type across workspace blocks push.

## Documentation
- Every `pub fn/struct/enum/trait` gets doc comment (WHAT and WHY)
- Hot-path items: include `# Performance` section
- `cargo doc --no-deps` must build with zero warnings

## Weekly CI Tests (Not Per-Commit)

These test types run weekly (Monday) in CI, not on every push:

### ASan/TSan (D3)
- **AddressSanitizer:** `RUSTFLAGS="-Zsanitizer=address" cargo +nightly test`
- **ThreadSanitizer:** `RUSTFLAGS="-Zsanitizer=thread" cargo +nightly test`
- Detects memory safety violations and data races
- Requires nightly Rust (sanitizers not stable yet)

### Mutation Testing (D4)
- `cargo mutants --workspace` — verifies test quality by injecting mutations
- Survived mutants = test gap = hard fail
- Currently configured for trading crate (`crates/trading/tests/mutation_killer.rs`)
- Phase 2: expand to core + storage crates

### Fuzz Testing
- `cargo +nightly fuzz run tick_parser` — binary protocol crash testing
- `cargo +nightly fuzz run config_parser` — TOML parsing robustness
- Run for minimum 1 hour per target per week

### Loom Concurrency
- `cargo test -p tickvault-core --features loom --test loom_activity_watchdog --test loom_ghost_register --test loom_ws_decoupling`
- Each core loom file drives the REAL production type (audit H3, 2026-10-06); `loom_tick_dedup` was deleted because every model in it was a hand-written copy of code that no longer exists
- Feature-gated: replaces std atomics with Loom mocks for exhaustive interleaving
- NOT in standard `cargo test` — requires separate compilation

## Regression Test Policy (D2)

When a bug is found and fixed:
1. Write a test that FAILS without the fix
2. Name it `test_regression_<issue>_<description>`
3. Add comment: `// Regression: <date> — <brief description>`
4. Deterministic replay tests (`crates/core/tests/deterministic_replay.rs`) serve as
   the primary regression suite for tick processing invariants

## Deep Reference
- **22 test types (canonical):** `docs/standards/22-test-types.md` (single source of truth)
- Testing standards: `docs/standards/testing-standards.md`
- Quality gates: `docs/standards/quality-gates.md` (read for CI/benchmarks)
- Quality taxonomy: `docs/standards/quality-taxonomy.md` (98 dimensions)
