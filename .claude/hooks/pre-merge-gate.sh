#!/bin/bash
# pre-merge-gate.sh — Blocks `gh pr merge` unless CI passed
# Called by PreToolUse hook on Bash commands matching "gh pr merge"
# Exit 2 = BLOCK merge.
#
# Gates:
#   1. Block --admin flag (no bypassing branch protection)
#   2. Extract PR number
#   3. Verify CI status via gh API

set -uo pipefail

INPUT=$(cat)
COMMAND=$(echo "$INPUT" | jq -r '.tool_input.command // empty')

# Gate: gh pr merge OR gh api calls that hit /pulls/*/merge or GraphQL mergePullRequest
WRAP_PREFIX='((([^[:space:]]*/)|\\)?(env|command|exec)([[:space:]]+(-[uCa][[:space:]]*("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]+)|--[a-z-]+(=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]+))?|-[A-Za-z]+|--))*[[:space:]]+|[A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)*[[:space:]]+)*(([^[:space:]]*/)|\\)?'
CMD_PREFIX="(^|[;&|({])[[:space:]]*${WRAP_PREFIX}"
IS_GH_PR_MERGE=$(echo "$COMMAND" | grep -cE "${CMD_PREFIX}gh[[:space:]]+pr[[:space:]]+merge([[:space:];&|)}]|\$)" || true)
IS_GH_API_CMD=$(echo "$COMMAND" | grep -cE "${CMD_PREFIX}gh[[:space:]]+api([[:space:];&|)}]|\$)" || true)
IS_GH_API_MERGE=0
if [ "$IS_GH_API_CMD" -gt 0 ] && echo "$COMMAND" | grep -qE '(pulls/[0-9]+/merge|([^A-Za-z0-9_]|^)mergePullRequest([^A-Za-z0-9_]|$))'; then
  IS_GH_API_MERGE=1
fi

if [ "$IS_GH_PR_MERGE" -eq 0 ] && [ "$IS_GH_API_MERGE" -eq 0 ]; then
  exit 0
fi

if [ "$IS_GH_API_MERGE" -gt 0 ]; then
  echo "╔══════════════════════════════════════════════╗" >&2
  echo "║  BLOCKED: gh api merge bypass detected        ║" >&2
  echo "║  Use 'gh pr merge' so CI gates are enforced   ║" >&2
  echo "╚══════════════════════════════════════════════╝" >&2
  exit 2
fi

CWD=$(echo "$INPUT" | jq -r '.cwd // empty')
if [ -z "$CWD" ]; then CWD="."; fi
cd "$CWD" || { echo "  FAIL: Cannot cd to $CWD" >&2; exit 2; }

FAILED=0

echo "╔══════════════════════════════════════════════╗" >&2
echo "║        PRE-MERGE SAFETY GATE                  ║" >&2
echo "╚══════════════════════════════════════════════╝" >&2

# ─────────────────────────────────────────────
# GATE 1: Block --admin flag
# ─────────────────────────────────────────────
if echo "$COMMAND" | grep -q '\-\-admin'; then
  echo "  BLOCKED: --admin flag is banned. CI must pass. No bypassing." >&2
  FAILED=1
else
  echo "  PASS: No --admin bypass" >&2
fi

# ─────────────────────────────────────────────
# EARLY EXIT: Allow --auto (GitHub enforces CI)
# Strip heredoc bodies, quoted strings, and --body/-b/--subject/-t values so
# `--auto` inside a PR subject or body never bypasses Gate 3.
# ─────────────────────────────────────────────
STRIPPED_CMD=""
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
  # Strip complete quoted strings before checking for heredoc openers so `<<`
  # inside a quoted subject/body (e.g. `1 << SOD_BITS`) never truncates `--auto`.
  _hd_probe=$(printf '%s\n' "$_line" | sed -E \
    's/("\$\([^)"]*<<-?[[:space:]]*"[A-Za-z0-9_.-]+"|<<-?[[:space:]]*(\\[A-Za-z0-9_.-]+|"[A-Za-z0-9_.-]+"|'\''[A-Za-z0-9_.-]+'\''))|"([^"\\]|\\.)*"|'\''[^'\'']*'\''/\1 _Q_/g')
  if [[ "$_hd_probe" =~ $_hd_re ]]; then
    if [ "${BASH_REMATCH[1]}" = "-" ]; then
      HEREDOC_STRIP_TABS=1
    else
      HEREDOC_STRIP_TABS=0
    fi
    HEREDOC_DELIM="${BASH_REMATCH[3]}"
    _line="${_hd_probe%%<<*}"
  fi
  STRIPPED_CMD="${STRIPPED_CMD} ${_line}"
done <<< "$COMMAND"
STRIPPED_FLAGS=$(printf '%s\n' "$STRIPPED_CMD" | sed -E \
  -e 's/("([^"\\]|\\.)*"|'\''[^'\'']*'\'')/_Q_/g' \
  -e 's/(^|[[:space:]])(--body|--subject)(=([^[:space:]\\]|\\.)*|[[:space:]]+([^[:space:]\\]|\\.)+)|(^|[[:space:]])(-b|-t)([[:space:]]*([^[:space:]\\]|\\.)+)/ /g')
if printf '%s\n' "$STRIPPED_FLAGS" | grep -qE '(^|[[:space:]])--auto([[:space:];&|)}]|$)'; then
  if [ "$FAILED" -ne 0 ]; then
    echo "  BLOCKED: --admin + --auto is not allowed." >&2
    exit 2
  fi
  echo "  INFO: Auto-merge requested — GitHub will enforce CI before merging." >&2
  echo "" >&2
  echo "╔══════════════════════════════════════════════╗" >&2
  echo "║  AUTO-MERGE ALLOWED — GitHub enforces CI     ║" >&2
  echo "╚══════════════════════════════════════════════╝" >&2
  exit 0
fi

# ─────────────────────────────────────────────
# GATE 2: Extract PR number and -R/--repo context (even with flags before PR number)
# ─────────────────────────────────────────────
REPO_CLEAN=$(printf '%s\n' "$STRIPPED_CMD" | sed -E \
  -e 's/(^|[[:space:]])(--body|--subject)(=([^[:space:]"'\''\\]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*|[[:space:]]+("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))|(^|[[:space:]])(-b|-t)([[:space:]]*("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))/ /g')

REPO_FLAG=$(printf '%s\n' "$REPO_CLEAN" | grep -oE '(^|[[:space:]])(--repo(=|[[:space:]]+)|-R[[:space:]]*)["'\'']?([A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+["'\'']?' | head -1 | sed -E 's/^[[:space:]]*(--repo(=|[[:space:]]+)|-R[[:space:]]*)//; s/^["'\'']//; s/["'\'']$//' || true)

AFTER_MERGE=$(printf '%s\n' "$REPO_CLEAN" | sed -E 's/^.*gh[[:space:]]+pr[[:space:]]+merge([[:space:]]+|$)//')
AFTER_MERGE=$(printf '%s\n' "$AFTER_MERGE" | sed -E \
  -e 's/(^|[[:space:]])(--repo|--body-file|--match-head-commit|--author-email)(=([^[:space:]"'\''\\]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*|[[:space:]]+("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))|(^|[[:space:]])(-R|-F)([[:space:]]*("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))/ /g')

PR_NUM=""
for _tok in $AFTER_MERGE; do
  _tok="${_tok%;}"
  _tok="${_tok%\}}"
  _tok="${_tok%)}"
  _tok="${_tok#\"}"
  _tok="${_tok%\"}"
  _tok="${_tok#\'}"
  _tok="${_tok%\'}"
  case "$_tok" in
    ""|--|-*) continue ;;
    \#[0-9]*|[0-9]*)
      _cand="${_tok#\#}"
      if [[ "$_cand" =~ ^[0-9]+$ ]]; then
        PR_NUM="$_cand"
        break
      fi
      ;;
    */pull/[0-9]*)
      _cand="${_tok##*/pull/}"
      _cand="${_cand%%[/?#]*}"
      if [[ "$_cand" =~ ^[0-9]+$ ]]; then
        PR_NUM="$_cand"
        break
      fi
      ;;
  esac
done

if [ -z "$PR_NUM" ]; then
  echo "  INFO: No PR number in command — gh will use current branch's PR" >&2
fi

# ─────────────────────────────────────────────
# GATE 3: CI status check via gh API
# ─────────────────────────────────────────────
echo "  Checking CI status..." >&2

GH_ARGS=()
if [ -n "$PR_NUM" ]; then
  GH_ARGS+=("$PR_NUM")
fi
if [ -n "$REPO_FLAG" ]; then
  GH_ARGS+=(--repo "$REPO_FLAG")
fi

# Get check results (timeout 30s — API call should be fast)
CHECKS_OUTPUT=$(timeout 30 gh pr checks "${GH_ARGS[@]}" 2>&1)
CHECKS_EXIT=$?

if [ "$CHECKS_EXIT" -eq 124 ]; then
  echo "  FAIL: gh pr checks timed out (30s) — blocking merge" >&2
  FAILED=1
elif [ "$CHECKS_EXIT" -ne 0 ]; then
  # gh pr checks exits non-zero if any check is not passing
  # Parse output to find failures
  FAILED_CHECKS=$(echo "$CHECKS_OUTPUT" | grep -E 'fail|pending' | head -10)
  if [ -n "$FAILED_CHECKS" ]; then
    echo "  FAIL: CI checks not all passing:" >&2
    echo "$FAILED_CHECKS" | while IFS= read -r line; do
      echo "    $line" >&2
    done
    FAILED=1
  else
    # gh pr checks failed for other reasons (no PR, auth issues, network)
    # For a trading system: unknown CI status = BLOCK, not proceed
    echo "  FAIL: Could not verify CI status (network/auth/no PR):" >&2
    echo "  $CHECKS_OUTPUT" | head -5 >&2
    echo "  CI verification is mandatory. Fix the issue and retry." >&2
    FAILED=1
  fi
else
  echo "  PASS: All CI checks passed" >&2
fi

# ─────────────────────────────────────────────
# FINAL VERDICT
# ─────────────────────────────────────────────
echo "" >&2
if [ "$FAILED" -ne 0 ]; then
  echo "╔══════════════════════════════════════════════╗" >&2
  echo "║  MERGE BLOCKED — CI must pass first          ║" >&2
  echo "╚══════════════════════════════════════════════╝" >&2
  exit 2
fi

echo "╔══════════════════════════════════════════════╗" >&2
echo "║  ALL GATES PASSED — Merge allowed             ║" >&2
echo "╚══════════════════════════════════════════════╝" >&2
exit 0
