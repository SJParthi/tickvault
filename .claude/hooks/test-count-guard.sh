#!/bin/bash
# test-count-guard.sh — Ratcheting test count baseline
# Prevents accidental test deletion. Count can only go UP.
# Called by: pre-commit (Gate 8), pre-push (Gate 5), pre-PR (Gate 5)
#
# Baseline stored in .claude/hooks/.test-count-baseline (tracked in git)
#
# 2026-08-22 — SECOND BLIND SPOT, covered elsewhere, recorded here so nobody
# assumes this file handles it: counting ATTRIBUTES cannot see a test that is
# still present but no longer runs. Adding #[ignore] leaves the #[test]
# attribute in place, so the total is unchanged and this guard prints "stable"
# while the test is parked. The house rule bans skipping as well as deleting;
# this file enforces the deleting half only.
# The skipping half lives in crates/common/tests/ignored_test_guard.rs, which
# requires every #[ignore] to state a reason AND keeps the ignored set on a
# shrink-only allowlist keyed by (file, fn) — because a reason string alone
# lets a real gate be parked behind a plausible excuse.
# Manual override: echo <count> > .claude/hooks/.test-count-baseline

set -uo pipefail

PROJECT_DIR="${1:-.}"
# 2026-08-10: was `|| exit 0` — a failed cd exited SUCCESS with no output, so
# a bad working directory became a silent vacuous pass. That is the same
# fail-open class both of these files were rewritten to eliminate for their
# zero-count and missing-baseline cases; this was the last one left in a guard
# that now gates merges. `plan-gate.sh` already does it this way.
cd "$PROJECT_DIR" || { echo "FATAL: cannot cd to $PROJECT_DIR — refusing to pass vacuously" >&2; exit 1; }

HOOKS_DIR="$(cd "$(dirname "$0")" && pwd)"
BASELINE_FILE="$HOOKS_DIR/.test-count-baseline"

# Count test functions across all crates.
#
# 2026-08-10 FIX — BLIND SPOT: this counted ONLY `#[test]`. The string
# `#[tokio::test]` does NOT contain `#[test]` (verified: grep -c '#\[test\]'
# against a file holding `#[tokio::test]` returns 0), so every async test was
# invisible to the ratchet. At the time of this fix that was 1,166 test
# functions — roughly an eighth of the suite — which could have been deleted
# wholesale without the "count may only increase" guard noticing.
#
# Both forms are now counted. 2026-12-24: the attribute must open its line.
# Before, a comment or a string that names it counted as a test (104 of them),
# so a comment could stand in for a deleted test.
SYNC_COUNT=$(grep -rhE '^[[:space:]]*#\[test\]' crates/ --include='*.rs' 2>/dev/null | wc -l | tr -d ' ')
ASYNC_COUNT=$(grep -rhE '^[[:space:]]*#\[(tokio|async_std)::test' crates/ --include='*.rs' 2>/dev/null | wc -l | tr -d ' ')
CURRENT_COUNT=$(( SYNC_COUNT + ASYNC_COUNT ))

if [ -z "$CURRENT_COUNT" ] || [ "$CURRENT_COUNT" -eq 0 ]; then
  # 2026-08-10: was `WARNING ... exit 0` — a VACUOUS PASS. A zero count does not
  # mean "no tests to check", it means the count MECHANISM broke (wrong working
  # directory, crates/ renamed, grep unavailable). Passing there is the exact
  # false-OK this repo forbids: the guard reports green having compared nothing.
  echo "  FAIL: test-count guard counted ZERO tests." >&2
  echo "  That is a broken COUNT, not an empty suite — crates/ has thousands." >&2
  echo "  Check the working directory and that crates/ exists." >&2
  exit 1
fi

if [ ! -f "$BASELINE_FILE" ]; then
  # FAIL CLOSED in CI (2026-08-07). Auto-establishing a baseline is correct on
  # a developer machine seeing the repo for the first time, but in CI it is a
  # false-OK: the guard would "pass" without ever having compared anything.
  # The baseline is tracked in git now, so its absence in CI means it was
  # deleted or the checkout is broken — either way, not something to paper over.
  if [ -n "${CI:-}" ]; then
    echo "  FAIL: test-count baseline missing in CI: $BASELINE_FILE" >&2
    echo "  This guard is a RATCHET; with no baseline it cannot compare and would pass vacuously." >&2
    echo "  The baseline is tracked in git — restore it rather than regenerating." >&2
    exit 1
  fi
  # First run (local dev only): establish baseline
  echo "$CURRENT_COUNT" > "$BASELINE_FILE"
  echo "  PASS: Test count baseline established: $CURRENT_COUNT tests" >&2
  exit 0
fi

BASELINE=$(cat "$BASELINE_FILE" | tr -d ' \n')

if [ "$CURRENT_COUNT" -lt "$BASELINE" ]; then
  DROPPED=$((BASELINE - CURRENT_COUNT))
  echo "  FAIL: Test count dropped by $DROPPED (was $BASELINE, now $CURRENT_COUNT)" >&2
  echo "  If tests were intentionally removed, update baseline:" >&2
  echo "    echo $CURRENT_COUNT > $BASELINE_FILE" >&2
  exit 2
fi

# The baseline is TRACKED IN GIT since 2026-08-07 and moved by hand: writing it
# here would dirty every working tree whose count differs (the 2026-07-13
# untracking; see .claude/rules/project/enforcement.md).
# 2026-12-24: a floor left far behind protects nothing (it was 1,082 tests
# behind, so that many could go unnoticed), so falling more than 100 behind
# fails too. The slack lets changes that add tests merge side by side.
if [ "$((CURRENT_COUNT - BASELINE))" -gt 100 ]; then
  echo "  FAIL: the floor ($BASELINE) is more than 100 tests behind ($CURRENT_COUNT). Raise it in this PR: echo $CURRENT_COUNT > $BASELINE_FILE" >&2
  exit 2
else
  echo "  PASS: $CURRENT_COUNT tests (floor $BASELINE)" >&2
fi

exit 0
