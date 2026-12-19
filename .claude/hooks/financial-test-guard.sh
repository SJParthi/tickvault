#!/bin/bash
# financial-test-guard.sh — Ensures price/money/order functions have proper test types
# Called by pre-push-gate.sh. Exit 2 = block push.
#
# Financial functions (identified by name patterns) MUST have:
#   1. At least one standard #[test]
#   2. Property-based test (proptest/quickcheck) OR boundary test
#      (test name contains boundary/edge/limit/overflow/min/max/zero/negative)
#
# RATCHETING: Counts violations across full workspace. Count can only go DOWN.
# This prevents shipping NEW financial logic without boundary tests while
# allowing gradual cleanup of existing code.
#
# Scope: crates/trading/, crates/storage/, crates/core/src/pipeline/
# Exemptions: "// FINANCIAL-TEST-EXEMPT: <reason>" on the preceding line

set -uo pipefail

PROJECT_DIR="${1:-.}"
# 2026-08-10: was `|| exit 0` — a failed cd exited SUCCESS with no output, so
# a bad working directory became a silent vacuous pass. That is the same
# fail-open class both of these files were rewritten to eliminate for their
# zero-count and missing-baseline cases; this was the last one left in a guard
# that now gates merges. `plan-gate.sh` already does it this way.
cd "$PROJECT_DIR" || { echo "FATAL: cannot cd to $PROJECT_DIR — refusing to pass vacuously" >&2; exit 1; }

HOOKS_DIR="$(cd "$(dirname "$0")" && pwd)"
BASELINE_FILE="$HOOKS_DIR/.financial-test-baseline"

# Financial crate paths
FINANCIAL_PATHS="crates/trading crates/storage crates/core/src/pipeline"

# Function name patterns that identify financial functions (ERE for grep -iE)
FINANCIAL_NAME_PATTERNS="price|pnl|profit|loss|margin|order|position|strike|premium|lot|quantity|fill|trade|candle|ohlc|tick.*persist|calculate.*fee|calculate.*charge|slippage|exposure"
VIOLATIONS=0; TOTAL_FINANCIAL_FNS=0

for scan_path in $FINANCIAL_PATHS; do
  [ ! -d "$PROJECT_DIR/$scan_path" ] && continue

  rs_files=$(find "$PROJECT_DIR/$scan_path" -name '*.rs' -not -path '*/target/*' -not -name '*_test.rs' -not -path '*/tests/*' -not -path '*/benches/*' 2>/dev/null)

  while IFS= read -r rs_file; do
    [ -z "$rs_file" ] && continue
    [ ! -f "$rs_file" ] && continue

    rel_path="${rs_file#$PROJECT_DIR/}"
    crate_dir=$(echo "$rel_path" | sed -n 's|\(crates/[^/]*\)/.*|\1|p')
    [ -z "$crate_dir" ] && continue

    # Find financial pub fn declarations (with exemption check)
    financial_fns=$(awk '
      /^[[:space:]]*\/\/ FINANCIAL-TEST-EXEMPT:/ { exempt=1; next }
      /^[[:space:]]*(pub|pub\(crate\)) (async |const |unsafe )*fn / {
        if (exempt) { exempt=0; next }
        print NR": "$0
        exempt=0
      }
      { exempt=0 }
    ' "$rs_file" | grep -iE "$FINANCIAL_NAME_PATTERNS" || true)

    while IFS= read -r fn_line; do
      [ -z "$fn_line" ] && continue

      fn_name=$(echo "$fn_line" | sed -n 's/.*fn \([a-z_][a-z0-9_]*\).*/\1/p')
      [ -z "$fn_name" ] && continue
      # Skip structural
      case "$fn_name" in
        new|default|from|into|try_from|try_into|fmt|drop|clone)
          continue
          ;;
      esac
      TOTAL_FINANCIAL_FNS=$((TOTAL_FINANCIAL_FNS + 1))

      # Check 1: Has at least one standard test
      has_test=$(grep -rE "#\[(tokio::)?test\]" "$PROJECT_DIR/$crate_dir" --include='*.rs' -l 2>/dev/null | \
        xargs grep -l "fn test_.*${fn_name}\|test.*${fn_name}" 2>/dev/null || true)

      if [ -z "$has_test" ]; then
        VIOLATIONS=$((VIOLATIONS + 1))
        continue
      fi

      # Check 2: Has property-based OR boundary test
      has_proptest=$(grep -rl "proptest!\|#\[proptest\]\|quickcheck!\|#\[quickcheck\]" "$PROJECT_DIR/$crate_dir" --include='*.rs' 2>/dev/null | \
        xargs -r sed -s -n '/proptest!\|#\[proptest\]\|quickcheck!\|#\[quickcheck\]/,$p' 2>/dev/null | grep -i "$fn_name" | head -n1 || true)

      has_boundary=$(grep -rE "#\[(tokio::)?test\]" "$PROJECT_DIR/$crate_dir" --include='*.rs' -A1 2>/dev/null | \
        grep -iE "fn test_.*${fn_name}.*(boundary|edge|limit|overflow|underflow|min_val|max_val|zero|negative|saturat|extreme|f32_max|f64_max|i32_max|u32_max|huge|tiny)" || true)

      if [ -z "$has_proptest" ] && [ -z "$has_boundary" ]; then
        VIOLATIONS=$((VIOLATIONS + 1))
      fi
    done <<< "$financial_fns"
  done <<< "$rs_files"
done
[ "$TOTAL_FINANCIAL_FNS" -eq 0 ] && { echo "FATAL: financial-test-guard matched 0 functions — scanner regex broken" >&2; exit 1; }

# ── RATCHETING ──
if [ ! -f "$BASELINE_FILE" ]; then
  # FAIL CLOSED in CI (2026-08-07) — see test-count-guard.sh for the full
  # rationale. A ratchet with no baseline compares nothing and passes
  # vacuously; the baseline is tracked in git now.
  if [ -n "${CI:-}" ]; then
    echo "  FAIL: financial-test baseline missing in CI: $BASELINE_FILE" >&2
    echo "  This guard is a RATCHET; with no baseline it cannot compare and would pass vacuously." >&2
    echo "  The baseline is tracked in git — restore it rather than regenerating." >&2
    exit 1
  fi
  # First run (local dev only): establish baseline
  echo "$VIOLATIONS" > "$BASELINE_FILE"
  echo "  PASS: Financial test baseline established: $VIOLATIONS gaps (ratchet — can only go DOWN)" >&2
  exit 0
fi

BASELINE=$(cat "$BASELINE_FILE" | tr -d ' \n')

if [ "$VIOLATIONS" -gt "$BASELINE" ]; then
  ADDED=$((VIOLATIONS - BASELINE))
  echo "  FAIL: Financial test gaps INCREASED by $ADDED (was $BASELINE, now $VIOLATIONS)" >&2
  echo "  New financial functions MUST have: unit test + boundary/property test." >&2
  echo "  Exempt: '// FINANCIAL-TEST-EXEMPT: <reason>' on preceding line." >&2
  echo "  Override baseline: echo $VIOLATIONS > $BASELINE_FILE" >&2
  exit 2
fi

if [ "$VIOLATIONS" -lt "$BASELINE" ]; then
  # Baseline is TRACKED IN GIT since 2026-08-07 so the ratchet is real in CI.
  # Auto-writing it here would dirty every working tree on every machine whose
  # count differs -- exactly the breakage that forced the 2026-07-13 untracking
  # (see .claude/rules/project/enforcement.md). Ratchet movement is now a
  # deliberate, PR-visible edit, same discipline as
  # quality/crate-coverage-thresholds.toml. Improvement still PASSES.
  echo "  PASS: Financial test gaps decreased ($BASELINE -> $VIOLATIONS)." >&2
  echo "  Ratchet it in THIS PR:  echo $VIOLATIONS > $BASELINE_FILE" >&2
else
  echo "  PASS: Financial test gaps stable ($VIOLATIONS)" >&2
fi
exit 0
