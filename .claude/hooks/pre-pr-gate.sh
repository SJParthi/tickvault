#!/bin/bash
# pre-pr-gate.sh — Blocks `gh pr create` unless quality gates pass
# Called by PreToolUse hook on Bash commands matching "gh pr create"
# Exit 2 = BLOCK PR creation.
#
# Gates:
#   1. Branch check (not main)
#   2. Branch naming convention
#   3. Clean working tree
#   4. Quality state check (state file or full re-run)
#   5. Commit message format (conventional commits)

set -uo pipefail

INPUT=$(cat)
COMMAND=$(echo "$INPUT" | jq -r '.tool_input.command // empty')

# Gate: gh pr create OR gh api calls that create PRs (REST POST/write or GraphQL createPullRequest)
# Hardened against env/var/path/backslash/group prefixes, shell separators, quotes, query strings, and EOL.
WRAP_PREFIX='((([^[:space:]]*/)|\\)?(env|command|exec)([[:space:]]+(-[uCa][[:space:]]*("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]+)|--[a-z-]+(=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]+))?|-[A-Za-z]+|--))*[[:space:]]+|[A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)*[[:space:]]+)*(([^[:space:]]*/)|\\)?'
CMD_PREFIX="(^|[;&|({])[[:space:]]*${WRAP_PREFIX}"
GH_API_PR_URL_RE='repos/[^[:space:]"'\''?]+/pulls([[:space:]"'\''?]|$)'
GH_API_PR_GQL_RE='([^A-Za-z0-9_]|^)createPullRequest([^A-Za-z0-9_]|$)'
GH_API_WRITE_RE='(-X[[:space:]]*['"'"'"]?POST['"'"'"]?|--method[[:space:]=]+['"'"'"]?POST['"'"'"]?|(^|[[:space:]])(-[fF]|--field|--raw-field|--input)([[:space:]=]|$))'
IS_GH_PR_CREATE=$(echo "$COMMAND" | grep -cE "${CMD_PREFIX}gh[[:space:]]+pr[[:space:]]+create([[:space:];&|)}]|\$)" || true)
IS_GH_API_CMD=$(echo "$COMMAND" | grep -cE "${CMD_PREFIX}gh[[:space:]]+api([[:space:];&|)}]|\$)" || true)
IS_GH_API_PR=0
if [ "$IS_GH_API_CMD" -gt 0 ]; then
  if echo "$COMMAND" | grep -qE "$GH_API_PR_GQL_RE" \
     || (echo "$COMMAND" | grep -qE "$GH_API_PR_URL_RE" && echo "$COMMAND" | grep -qE "$GH_API_WRITE_RE"); then
    IS_GH_API_PR=1
  fi
fi

if [ "$IS_GH_PR_CREATE" -eq 0 ] && [ "$IS_GH_API_PR" -eq 0 ]; then
  exit 0
fi

if [ "$IS_GH_API_PR" -gt 0 ]; then
  echo "╔══════════════════════════════════════════════╗" >&2
  echo "║  BLOCKED: gh api PR bypass detected           ║" >&2
  echo "║  Use 'gh pr create' so quality gates run      ║" >&2
  echo "╚══════════════════════════════════════════════╝" >&2
  exit 2
fi

SCRIPT_HOOKS_DIR="$(cd "$(dirname "$0")" && pwd)"
CWD=$(echo "$INPUT" | jq -r '.cwd // empty')
if [ -z "$CWD" ]; then CWD="."; fi
cd "$CWD" || { echo "  FAIL: Cannot cd to $CWD" >&2; exit 2; }

REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || true)
if [ -n "$REPO_ROOT" ] && [ -d "$REPO_ROOT/.claude/hooks" ]; then
  HOOKS_DIR="$REPO_ROOT/.claude/hooks"
  cd "$REPO_ROOT" || { echo "  FAIL: Cannot cd to repo root $REPO_ROOT" >&2; exit 2; }
  CWD="$REPO_ROOT"
else
  HOOKS_DIR="$SCRIPT_HOOKS_DIR"
fi
STATE_FILE="$HOOKS_DIR/.last-quality-pass"
FAILED=0

echo "╔══════════════════════════════════════════════╗" >&2
echo "║        PRE-PR QUALITY GATE                    ║" >&2
echo "╚══════════════════════════════════════════════╝" >&2

# ─────────────────────────────────────────────
# Strip heredoc bodies & --body/--title values so multiline flags
# (`-H`, `--head`, `-B`, `--base`) on ANY continuation line are parsed cleanly.
# ─────────────────────────────────────────────
CMD_FLAGS=""
HEREDOC_DELIM=""
HEREDOC_STRIP_TABS=0
_tab=$'\t'
_hd_re='<<(-?)[[:space:]]*(\\?|['"'"'"])([A-Za-z0-9_.-]+)['"'"'"]?'
while IFS= read -r _line; do
  if [ -n "$HEREDOC_DELIM" ]; then
    if [ "$_line" = "$HEREDOC_DELIM" ] || { [ "$HEREDOC_STRIP_TABS" -eq 1 ] && [ "${_line#"${_line%%[!$_tab]*}"}" = "$HEREDOC_DELIM" ]; }; then
      HEREDOC_DELIM=""
      HEREDOC_STRIP_TABS=0
    fi
    continue
  fi
  _hd_probe=$(printf '%s\n' "$_line" | sed -E \
    's/("\$\([^)"]*<<-?[[:space:]]*"[A-Za-z0-9_.-]+"|<<-?[[:space:]]*(\\[A-Za-z0-9_.-]+|"[A-Za-z0-9_.-]+"|'\''[A-Za-z0-9_.-]+'\''))|"([^"\\]|\\.)*"|'\''[^'\'']*'\''/\1 _Q_/g')
  if [[ "$_hd_probe" =~ $_hd_re ]]; then
    [ "${BASH_REMATCH[1]}" = "-" ] && HEREDOC_STRIP_TABS=1 || HEREDOC_STRIP_TABS=0
    HEREDOC_DELIM="${BASH_REMATCH[3]}"
    _line="${_hd_probe%%<<*}"
  fi
  CMD_FLAGS="${CMD_FLAGS} ${_line}"
done <<< "$COMMAND"
CMD_FLAGS_CLEAN=$(printf '%s\n' "$CMD_FLAGS" | sed -E \
  -e 's/(^|[[:space:]])(--body|--title)(=([^[:space:]"'\''\\]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*|[[:space:]]+("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))|(^|[[:space:]])(-b|-t)([[:space:]]*("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))/ /g')

# ─────────────────────────────────────────────
# Detect -H/--head and -B/--base from command flags only
# ─────────────────────────────────────────────
CURRENT_BRANCH=$(git branch --show-current 2>/dev/null)
HEAD_BRANCH="$CURRENT_BRANCH"
HEAD_FROM_CMD=$(printf '%s\n' "$CMD_FLAGS_CLEAN" | grep -oE '(^|[[:space:]])(--head(=|[[:space:]]+)|-H[[:space:]]*)["'\'']?[A-Za-z0-9_./:-]+["'\'']?' | head -1 | sed -E 's/^[[:space:]]*(--head(=|[[:space:]]+)|-H[[:space:]]*)//; s/^["'\'']//; s/["'\'']$//' || true)
if [ -n "$HEAD_FROM_CMD" ]; then
  HEAD_BRANCH="$HEAD_FROM_CMD"
fi
BASE_FROM_CMD=$(printf '%s\n' "$CMD_FLAGS_CLEAN" | grep -oE '(^|[[:space:]])(--base(=|[[:space:]]+)|-B[[:space:]]*)["'\'']?[A-Za-z0-9_./:-]+["'\'']?' | head -1 | sed -E 's/^[[:space:]]*(--base(=|[[:space:]]+)|-B[[:space:]]*)//; s/^["'\'']//; s/["'\'']$//' || true)

# ─────────────────────────────────────────────
# GATE 1: Branch check — can't PR from main
# ─────────────────────────────────────────────
if [ "$HEAD_BRANCH" = "main" ] || [ "$HEAD_BRANCH" = "master" ]; then
  echo "  FAIL: Cannot create PR from '$HEAD_BRANCH'. Use a feature branch." >&2
  FAILED=1
else
  echo "  PASS: Not on protected branch ($HEAD_BRANCH)" >&2
fi

# ─────────────────────────────────────────────
# GATE 2: Branch naming convention
# ─────────────────────────────────────────────
if [ -n "$HEAD_BRANCH" ]; then
  if ! echo "$HEAD_BRANCH" | grep -qE '^(feature|fix|hotfix|chore|docs|refactor|test|perf|security|claude)/'; then
    echo "  FAIL: Branch '$HEAD_BRANCH' doesn't follow naming convention." >&2
    echo "  Expected: feature/<name> | fix/<desc> | claude/<id>" >&2
    FAILED=1
  else
    echo "  PASS: Branch naming convention" >&2
  fi
fi

# ─────────────────────────────────────────────
# GATE 3: Clean working tree
# ─────────────────────────────────────────────
if [ -n "$(git status --porcelain 2>/dev/null)" ]; then
  echo "  FAIL: Uncommitted changes detected. Commit or stash first." >&2
  FAILED=1
else
  echo "  PASS: Working tree clean" >&2
fi

# ─────────────────────────────────────────────
# GATE 4: Quality state check
# ─────────────────────────────────────────────
HEAD_HASH=$(git rev-parse HEAD 2>/dev/null)
QUALITY_FRESH=false

if [ -f "$STATE_FILE" ]; then
  SAVED_HASH=$(awk '{print $1}' "$STATE_FILE")
  SAVED_TIME=$(awk '{print $2}' "$STATE_FILE")
  NOW=$(date +%s)
  AGE=$(( NOW - SAVED_TIME ))

  if [ "$SAVED_HASH" = "$HEAD_HASH" ] && [ "$AGE" -lt 300 ]; then
    echo "  PASS: Quality gates verified (${AGE}s ago on ${HEAD_HASH:0:7})" >&2
    QUALITY_FRESH=true
  fi
fi

if [ "$QUALITY_FRESH" = "false" ]; then
  echo "  Quality state stale or missing — running full verification..." >&2

  # Check if any .rs files exist
  RS_EXISTS=$(find crates -name '*.rs' 2>/dev/null | head -1)
  if [ -n "$RS_EXISTS" ]; then

    # 4a: cargo fmt --check
    echo "  [4a/4e] cargo fmt --check..." >&2
    FMT_OUT=$(timeout 60 cargo fmt --all -- --check 2>&1)
    FMT_EXIT=$?
    if [ "$FMT_EXIT" -eq 124 ]; then
      echo "  FAIL: cargo fmt timed out (60s) — blocking PR" >&2
      FAILED=1
    elif [ "$FMT_EXIT" -ne 0 ]; then
      echo "  FAIL: cargo fmt:" >&2
      echo "$FMT_OUT" | tail -10 >&2
      FAILED=1
    else
      echo "  PASS: cargo fmt" >&2
    fi

    # 4b: cargo clippy
    echo "  [4b/4e] cargo clippy..." >&2
    CLIPPY_OUT=$(timeout 120 cargo clippy --workspace --all-targets -- -D warnings 2>&1)
    CLIPPY_EXIT=$?
    if [ "$CLIPPY_EXIT" -eq 124 ]; then
      echo "  FAIL: cargo clippy timed out (120s) — blocking PR" >&2
      FAILED=1
    elif [ "$CLIPPY_EXIT" -ne 0 ]; then
      echo "  FAIL: cargo clippy:" >&2
      echo "$CLIPPY_OUT" | tail -20 >&2
      FAILED=1
    else
      echo "  PASS: cargo clippy" >&2
    fi

    # 4c: cargo test
    echo "  [4c/4e] cargo test..." >&2
    TEST_OUT=$(timeout 120 cargo test --workspace 2>&1)
    TEST_EXIT=$?
    if [ "$TEST_EXIT" -eq 124 ]; then
      echo "  FAIL: cargo test timed out (120s) — blocking PR" >&2
      FAILED=1
    elif [ "$TEST_EXIT" -ne 0 ]; then
      echo "  FAIL: cargo test:" >&2
      echo "$TEST_OUT" | tail -20 >&2
      FAILED=1
    else
      echo "  PASS: cargo test" >&2
    fi

    # 4d: Banned pattern scan (branch-scoped)
    # 2026-07-16 gate-integrity fix (operator-approved): the scanner takes a
    # NEWLINE-separated file list ($2) — the old `tr '\n' ' '` form made it
    # scan ZERO files. Branch-scoped here; full tree runs in ci.yml Repo Guards.
    echo "  [4d/4e] Banned pattern scan..." >&2
    PR_BASE=$(git merge-base origin/main HEAD 2>/dev/null || true)
    if [ -z "$PR_BASE" ]; then
      # fail-closed (review r2 F1): a degraded clone (missing origin/main)
      # must never fall back to a full-tree scan — that re-creates the
      # killed-hook fail-open on exactly the clones where the branch range
      # cannot be proven.
      echo "  FAIL: cannot resolve branch range (origin/main missing) — run: git fetch origin main" >&2
      FAILED=1
    else
      # fail-closed (final review B-MED): a git-diff failure (partial clone
      # offline, corrupt object) must never masquerade as "no changes" → PASS
      CHANGED_BRANCH_ALL=$(git diff --name-only "$PR_BASE"..HEAD 2>/dev/null)
      DIFF_EXIT=$?
      CHANGED_RS=$(printf '%s\n' "$CHANGED_BRANCH_ALL" | grep -E '^crates/.*\.rs$' || true)
      RS_COUNT=$(printf '%s\n' "$CHANGED_RS" | sed '/^$/d' | wc -l | tr -d ' ')
      if [ "$DIFF_EXIT" -ne 0 ]; then
        echo "  FAIL: git diff failed (exit $DIFF_EXIT) — cannot enumerate branch range; refusing to skip scans" >&2
        FAILED=1
      elif [ "$RS_COUNT" -eq 0 ]; then
        echo "  PASS: Banned pattern scan (no .rs changes on branch; full tree scanned in CI)" >&2
      elif [ -x "$HOOKS_DIR/banned-pattern-scanner.sh" ]; then
        BANNED_TIMEOUT=$(( 60 + RS_COUNT / 2 ))
        BANNED_OUT=$(timeout "$BANNED_TIMEOUT" "$HOOKS_DIR/banned-pattern-scanner.sh" "$CWD" "$CHANGED_RS" 2>&1)
        BANNED_EXIT=$?
        if [ "$BANNED_EXIT" -eq 124 ]; then
          echo "  FAIL: Banned pattern scan timed out (${BANNED_TIMEOUT}s) — blocking" >&2
          FAILED=1
        elif [ "$BANNED_EXIT" -ne 0 ]; then
          echo "$BANNED_OUT" | tail -20 >&2
          echo "  FAIL: Banned patterns found in branch changes ($RS_COUNT .rs file(s) scanned)." >&2
          FAILED=1
        else
          echo "  PASS: Banned pattern scan ($RS_COUNT .rs file(s) on branch)" >&2
        fi
      else
        echo "  SKIP: Banned pattern scanner not available" >&2
      fi
    fi

    # 4e: Test count guard
    echo "  [4e/4e] Test count guard..." >&2
    if [ -x "$HOOKS_DIR/test-count-guard.sh" ]; then
      if ! timeout 30 "$HOOKS_DIR/test-count-guard.sh" "$CWD" 2>&1; then
        FAILED=1
      fi
    else
      echo "  SKIP: test-count-guard.sh not executable" >&2
    fi
  fi
fi

# ─────────────────────────────────────────────
# GATE 5: Commit message format
# ─────────────────────────────────────────────
echo "  Checking commit message format..." >&2

# Determine base branch from the PR command flags (-B/--base flag) or default to main
BASE_BRANCH="main"
if [ -n "$BASE_FROM_CMD" ]; then
  BASE_BRANCH="$BASE_FROM_CMD"
fi

# Get commits since divergence from base (first-parent only to skip merged-in history)
MERGE_BASE=$(git merge-base "origin/$BASE_BRANCH" HEAD 2>/dev/null || true)
if [ -n "$MERGE_BASE" ]; then
  COMMITS=$(git log --first-parent "$MERGE_BASE"..HEAD --format='%s' 2>/dev/null)
else
  COMMITS=$(git log --first-parent -10 --format='%s' 2>/dev/null)
fi

BAD_MSGS=""
while IFS= read -r msg; do
  [ -z "$msg" ] && continue
  # Allow: conventional commits, merge commits, revert commits
  if ! echo "$msg" | grep -qE '^(Merge|Revert)' && \
     ! echo "$msg" | grep -qE '^(feat|fix|refactor|test|docs|chore|perf|security|ci|build|style|bench|revert)(\([a-z0-9_/,-]+\))?: .+'; then
    BAD_MSGS="${BAD_MSGS}  - ${msg}\n"
  fi
done <<< "$COMMITS"

if [ -n "$BAD_MSGS" ]; then
  echo "  FAIL: Non-conventional commit messages found:" >&2
  echo -e "$BAD_MSGS" >&2
  echo "  Expected: <type>(<scope>): <description>" >&2
  echo "  Valid types: feat, fix, refactor, test, docs, chore, perf, security" >&2
  FAILED=1
else
  echo "  PASS: All commit messages follow convention" >&2
fi

# ─────────────────────────────────────────────
# FINAL VERDICT
# ─────────────────────────────────────────────
echo "" >&2
if [ "$FAILED" -ne 0 ]; then
  echo "╔══════════════════════════════════════════════╗" >&2
  echo "║  PR CREATION BLOCKED — Fix violations above  ║" >&2
  echo "╚══════════════════════════════════════════════╝" >&2
  exit 2
fi

echo "╔══════════════════════════════════════════════╗" >&2
echo "║  ALL GATES PASSED — PR creation allowed       ║" >&2
echo "╚══════════════════════════════════════════════╝" >&2
exit 0
