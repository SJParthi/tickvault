#!/bin/bash
# boot-symmetry-guard.sh — every state machine is polled (Phase 6.1 G4)
#
# A `pub fn tick(` or `pub fn poll_*(` under the scanned folders is a state
# machine's clock input: with no caller it is tested and dead.
#   tick    main.rs must build its type (`let mut x = ..T::new(`) and call
#           `x.tick(` on that same variable. A bare `.tick(` proves nothing:
#           every tokio interval has one.
#   poll_*  must be called outside test code in crates/*/src.
#
# Rewritten 2026-12-24. Until then it could not fail: it read the line number
# into LINENO, which bash overwrites, so every declaration was skipped, and
# its boot-path checks (G3) looked for the deleted tick pool and synth tick
# channel. There is one boot path now, so G3 is gone.
#
# Text scan, not a compiler: it cannot tell two types with the same poll_*
# name apart. Exempt with `// BOOT-SYMMETRY-EXEMPT: <reason>` on the line above.
#
# Exit: 0 every declaration has a caller, 1 nothing could be checked, 2 dead.

set -uo pipefail

REPO_ROOT="${CLAUDE_PROJECT_DIR:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
cd "$REPO_ROOT" || { echo "FATAL: cannot cd to $REPO_ROOT — refusing to pass vacuously" >&2; exit 1; }

MAIN_RS="crates/app/src/main.rs"
[ -f "$MAIN_RS" ] || { echo "FATAL: $MAIN_RS missing — refusing to pass vacuously" >&2; exit 1; }

# Code only: no comment lines, no top-level `#[cfg(test)] .. {` block (rustfmt
# closes one with a `}` in column 0). Its readers never use `grep -q`: that
# closes the pipe early, and under pipefail the match would read as a miss.
production_code() {
  awk 'FNR==1{t=c=0} t{if(/^\}/)t=0;next} /^#\[cfg\(test\)\]/{c=1;next} c&&/^#/{next} c{c=0;if(/\{$/)t=1;next} !/^[[:space:]]*\/\//' "$@"
}

CHECKED=0
VIOLATIONS=()
while IFS=: read -r FILE DECL_LINE DECL; do
  [ -n "$DECL" ] || continue
  CHECKED=$((CHECKED + 1))
  FN_NAME=$(printf '%s\n' "$DECL" | sed -E 's/.*pub (async |const )?fn ([a-z0-9_]+).*/\2/')
  sed -n "$((DECL_LINE - 1))p" "$FILE" | grep -q 'BOOT-SYMMETRY-EXEMPT:' && continue
  if [ "$FN_NAME" = "tick" ]; then
    TYPE=$(head -n "$DECL_LINE" "$FILE" | sed -nE 's/^impl(<[^>]*>)? ([A-Za-z0-9_]+).*/\2/p' | tail -1)
    VAR=$(production_code "$MAIN_RS" | sed -nE "s/.*let mut ([a-z0-9_]+) = .*${TYPE:-none}::new\(.*/\1/p" | head -1)
    production_code "$MAIN_RS" | grep -E "(^|[^a-z0-9_])${VAR:-none}\.tick\(" >/dev/null && continue
  else
    CALLER_FILES=$(grep -rlE --include='*.rs' "\.${FN_NAME}\(" crates/*/src | grep -vE '(tests?\.rs$|/tests?/)')
    [ -n "$CALLER_FILES" ] && production_code $CALLER_FILES | grep -E "\.${FN_NAME}\(" >/dev/null && continue
  fi
  VIOLATIONS+=("${FILE}:${DECL_LINE}: ${FN_NAME}() has no production caller")
done < <(grep -nrE --include='*.rs' 'pub (async |const )?fn (poll_[a-z0-9_]+|tick)\b' crates/core/src/websocket crates/storage/src crates/trading/src crates/core/src/pipeline crates/core/src/auth crates/common/src crates/api/src 2>/dev/null)

if [ "$CHECKED" -eq 0 ]; then
  echo "FATAL: no poll_*/tick declaration found — refusing to pass vacuously" >&2
  exit 1
fi
if [ "${#VIOLATIONS[@]}" -gt 0 ]; then
  echo "  FAIL: ${#VIOLATIONS[@]} state machine(s) nobody polls:" >&2
  printf '    %s\n' "${VIOLATIONS[@]}" >&2
  echo "  Wire the caller, or add '// BOOT-SYMMETRY-EXEMPT: <reason>' on the line above." >&2
  exit 2
fi
exit 0
