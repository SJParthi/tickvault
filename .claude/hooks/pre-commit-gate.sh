#!/bin/bash
# pre-commit-gate.sh — Fast quality gate for git commit
# Called by PreToolUse hook on Bash commands matching "git commit"
# Exit 2 = BLOCK commit. This is the final checkpoint.
#
# FAST gates only (< 5s total):
#   1. cargo fmt --check
#   2. Banned pattern scanner
#   3. Data integrity guard (price precision)
#   4. O(1) latency & dedup scanner
#   5. Secret scanner
#   6. Cargo.toml version pinning
#   7. Commit message format
#   8. Typos check
#
# Heavy gates (clippy, test, audit, deny) run on PUSH only.
# ALL gates must pass. One failure = commit blocked.
# On success, writes state file for pre-push gate optimization.

set -uo pipefail

INPUT=$(cat)
HOOKS_DIR="$(cd "$(dirname "$0")" && pwd)"
COMMAND=$(echo "$INPUT" | jq -r '.tool_input.command // empty')

# Only gate git commit commands (including env/path/backslash/group wrappers and global git flags like -C/-c)
WRAP_PREFIX='((([^[:space:]]*/)|\\)?(env|command|exec)([[:space:]]+(-[uCa][[:space:]]*("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]+)|--[a-z-]+(=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]+))?|-[A-Za-z]+|--))*[[:space:]]+|[A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)*[[:space:]]+)*(([^[:space:]]*/)|\\)?'
CMD_PREFIX="(^|[;&|({])[[:space:]]*${WRAP_PREFIX}"
GIT_GLOBAL_OPTS='([[:space:]]+(-[Cc][[:space:]]*("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+|--(git-dir|work-tree|namespace|super-prefix)(=|[[:space:]]+)("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+|--[a-z-]+(=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+)?|-[pP]))*'
GIT_COMMIT_RE="${CMD_PREFIX}git${GIT_GLOBAL_OPTS}[[:space:]]+commit([[:space:];&|)}]|\$)"
if ! echo "$COMMAND" | grep -qE "$GIT_COMMIT_RE"; then
  exit 0
fi

CWD=$(echo "$INPUT" | jq -r '.cwd // empty')
if [ -z "$CWD" ]; then
  CWD="."
fi

cd "$CWD" || { echo "  FAIL: Cannot cd to $CWD" >&2; exit 2; }

# Apply any `git -C <dir>` / `git -C<dir>` targets before rev-parse (fail-closed if invalid/missing)
_git_line=$(echo "$COMMAND" | grep -oE "$GIT_COMMIT_RE" | head -1 || true)
_git_prefix_re="^${CMD_PREFIX}git"
_git_opts=""
if [[ "$_git_line" =~ $_git_prefix_re ]]; then
  _git_opts="${_git_line#"${BASH_REMATCH[0]}"}"
  _git_opts="${_git_opts%commit*}"
fi
_re_c='^-C[[:space:]]*("([^"]*)"|'\''([^'\'']*)'\''|([^[:space:]"'\'']+))'
_re_other='^(-c[[:space:]]*("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+|--(git-dir|work-tree|namespace|super-prefix)(=|[[:space:]]+)("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+|--[a-z-]+(=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+)?|-[pP]|[^[:space:]]+)'
while true; do
  _git_opts="${_git_opts#"${_git_opts%%[![:space:]]*}"}"
  [ -z "$_git_opts" ] && break
  if [[ "$_git_opts" =~ $_re_c ]]; then
    _git_c_dir="${BASH_REMATCH[2]}${BASH_REMATCH[3]}${BASH_REMATCH[4]}"
    if [ -n "$_git_c_dir" ]; then
      cd -- "$_git_c_dir" || { echo "  FAIL: Cannot cd to git -C target '$_git_c_dir' (from cwd=$CWD)" >&2; exit 2; }
      CWD="$(pwd)"
    fi
    _git_opts="${_git_opts#"${BASH_REMATCH[0]}"}"
  elif [[ "$_git_opts" =~ $_re_other ]]; then
    _git_opts="${_git_opts#"${BASH_REMATCH[0]}"}"
  else
    break
  fi
done

REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || true)
if [ -z "$REPO_ROOT" ]; then
  echo "  FAIL: pre-commit gate: not inside a git repository (cwd=$CWD) — refusing to pass silently" >&2
  exit 2
fi
cd "$REPO_ROOT" || { echo "  FAIL: pre-commit gate: cannot cd to repo root $REPO_ROOT" >&2; exit 2; }
CWD="$REPO_ROOT"

# Parse commit subcommand flags/pathspecs after stripping heredoc bodies and quoted values
# so `-a`/`-am`/`--all`, `--amend`, and explicit `<pathspec>` commits cannot bypass the gate
# when the git index (`git diff --cached`) is empty or only partially staged.
_nl=$'\n'
_commit_flat=""
_hd_delim=""
_hd_tabs=0
_tab=$'\t'
_cont=""
_hd_re='(^|[^<])<<(-?)[[:space:]]*(\\?|['"'"'"])([A-Za-z0-9_.-]+)['"'"'"]?'
while IFS= read -r _cline || [ -n "$_cline" ]; do
  if [ -n "$_hd_delim" ]; then
    if [ "$_cline" = "$_hd_delim" ] || { [ "$_hd_tabs" -eq 1 ] && [ "${_cline#"${_cline%%[!$_tab]*}"}" = "$_hd_delim" ]; }; then
      _hd_delim=""
      _hd_tabs=0
    fi
    continue
  fi
  if [ -n "$_cont" ]; then
    _cline="${_cont} ${_cline}"
    _cont=""
  fi
  if [[ "$_cline" =~ (^|[^\\])(\\\\)*\\$ ]]; then
    _cont="${_cline%\\}"
    continue
  fi
  _hd_probe=$(printf '%s\n' "$_cline" | sed -E \
    's/("\$\([^)"]*<<-?[[:space:]]*(\\[A-Za-z0-9_.-]+|"[A-Za-z0-9_.-]+"|'\''[A-Za-z0-9_.-]+'\''|[A-Za-z0-9_.-]+)|<<-?[[:space:]]*(\\[A-Za-z0-9_.-]+|"[A-Za-z0-9_.-]+"|'\''[A-Za-z0-9_.-]+'\''))|"([^"\\]|\\.)*"|'\''[^'\'']*'\''/\1 _Q_/g')
  if [[ "$_hd_probe" =~ $_hd_re ]]; then
    [ "${BASH_REMATCH[2]}" = "-" ] && _hd_tabs=1 || _hd_tabs=0
    _hd_delim="${BASH_REMATCH[4]}"
    _cline=$(printf '%s\n' "$_cline" | sed -E 's/(^|[^<])<<-?[[:space:]]*(\\[A-Za-z0-9_.-]+|"[A-Za-z0-9_.-]+"|'\''[A-Za-z0-9_.-]+'\''|[A-Za-z0-9_.-]+)/\1 /')
  fi
  _commit_flat="${_commit_flat:+${_commit_flat}${_nl}}${_cline}"
done <<< "$COMMAND"
if [ -n "$_cont" ]; then
  _commit_flat="${_commit_flat:+${_commit_flat}${_nl}}${_cont}"
fi

_commit_tail=""
if [[ "$_commit_flat" =~ git${GIT_GLOBAL_OPTS}[[:space:]]+commit([[:space:]]|$) ]]; then
  _commit_tail="${_commit_flat#*"${BASH_REMATCH[0]}"}"
fi

# Truncate _commit_tail before the first unquoted shell separator (&&, ||, ;, |, &, >, <, ), }, or newline)
# so chained commands / redirections never leak into COMMIT_ALL or PATHSPEC_ARGS.
_trunc=""
_q=""
_esc=0
_i=0
_len=${#_commit_tail}
while [ "$_i" -lt "$_len" ]; do
  _ch="${_commit_tail:_i:1}"
  if [ "$_esc" -eq 1 ]; then
    _trunc="${_trunc}${_ch}"
    _esc=0
  elif [ "$_q" = "'" ]; then
    _trunc="${_trunc}${_ch}"
    if [ "$_ch" = "'" ]; then _q=""; fi
  elif [ "$_q" = '"' ]; then
    _trunc="${_trunc}${_ch}"
    if [ "$_ch" = '\' ]; then _esc=1; elif [ "$_ch" = '"' ]; then _q=""; fi
  else
    if [ "$_ch" = '\' ]; then
      _trunc="${_trunc}${_ch}"
      _esc=1
    elif [ "$_ch" = "'" ] || [ "$_ch" = '"' ]; then
      _trunc="${_trunc}${_ch}"
      _q="$_ch"
    elif [ "$_ch" = ';' ] || [ "$_ch" = '|' ] || [ "$_ch" = '&' ] || [ "$_ch" = ')' ] || [ "$_ch" = '}' ] || [ "$_ch" = "$_nl" ]; then
      break
    elif [ "$_ch" = '>' ] || [ "$_ch" = '<' ]; then
      if [[ "$_trunc" =~ ^(.*[[:space:]])[0-9]+$ ]]; then
        _trunc="${BASH_REMATCH[1]}"
      elif [[ "$_trunc" =~ ^[0-9]+$ ]]; then
        _trunc=""
      fi
      break
    else
      _trunc="${_trunc}${_ch}"
    fi
  fi
  _i=$((_i + 1))
done
_commit_tail="$_trunc"

_commit_unquoted=$(printf '%s\n' "$_commit_tail" | sed -E 'H;1h;$!d;x; s/"([^"\\]|\\.)*"/ _Q_ /g; s/'\''[^'\'']*'\''/ _Q_ /g')
_commit_flags_only=$(printf '%s\n' "$_commit_unquoted" | sed -E 's/[[:space:]]+--([[:space:]].*|$)/ /')

COMMIT_ALL=0
if printf '%s\n' "$_commit_flags_only" | grep -qE '(^|[[:space:]])(--all|-[pqvsoiezn]*a[A-Za-z]*)([[:space:];&|)}]|$)'; then
  COMMIT_ALL=1
fi
COMMIT_AMEND=0
if printf '%s\n' "$_commit_flags_only" | grep -qE '(^|[[:space:]])--amend([[:space:];&|)}]|$)'; then
  COMMIT_AMEND=1
fi

# Strip option+value pairs (marking removed slots with `-_` so optional-arg `-u`/`-S`
# never become adjacent to a following pathspec).
_pathspec_scan=$(printf '%s\n' "$_commit_tail" | sed -E 'H;1h;$!d;x;
  s/(^|[[:space:]])(--message|--file|--reuse-message|--reedit-message|--fixup|--squash|--template|--author|--date|--cleanup|--trailer|--pathspec-from-file)(=([^[:space:]"'\''\\]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*|[[:space:]]+("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))/ -_ /g;
  s/(^|[[:space:]])(--untracked-files|--gpg-sign)(=([^[:space:]"'\''\\]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*)/ -_ /g;
  s/(^|[[:space:]])(-[A-Za-z]*[mFCct])([[:space:]]*("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))/ -_ /g;
  s/(^|[[:space:]])-u([[:space:]]+(no|normal|all)([[:space:]]|$)|=[^[:space:]]+|[^[:space:]]+)/ -_ \4/g')
PATHSPEC_ARGS=()
_after_dd=0
_prev_was_S=0
for _tok in $_pathspec_scan; do
  if [ "$_after_dd" -eq 0 ] && [ "$_tok" = "--" ]; then
    _after_dd=1
    _prev_was_S=0
    continue
  fi
  _tok="${_tok%;}"
  _tok="${_tok%\}}"
  _tok="${_tok%)}"
  _tok="${_tok#\"}"
  _tok="${_tok%\"}"
  _tok="${_tok#\'}"
  _tok="${_tok%\'}"
  [ -z "$_tok" ] && continue
  if [ "$_after_dd" -eq 0 ]; then
    if [ "$_prev_was_S" -eq 1 ]; then
      _prev_was_S=0
      if [[ "$_tok" != -* ]] && [ ! -e "$_tok" ] && ! git ls-files --error-unmatch -- "$_tok" >/dev/null 2>&1; then
        continue
      fi
    fi
    if [ "$_tok" = "-S" ]; then
      _prev_was_S=1
      continue
    fi
    case "$_tok" in
      -*) continue ;;
    esac
  fi
  PATHSPEC_ARGS+=("$_tok")
done

# Collect every file this commit will actually record (index + -a/-am + --amend + pathspecs).
ALL_STAGED=$(git diff --cached --name-only --diff-filter=ACMR 2>/dev/null || true)
if [ "$COMMIT_ALL" -eq 1 ]; then
  _wt_mod=$(git diff --name-only --diff-filter=ACMR 2>/dev/null || true)
  [ -n "$_wt_mod" ] && ALL_STAGED=$(printf '%s\n%s\n' "$ALL_STAGED" "$_wt_mod")
fi
if [ "$COMMIT_AMEND" -eq 1 ]; then
  _head_files=$(git diff-tree --root --no-commit-id --name-only -r --diff-filter=ACMR HEAD 2>/dev/null || true)
  [ -n "$_head_files" ] && ALL_STAGED=$(printf '%s\n%s\n' "$ALL_STAGED" "$_head_files")
fi
if [ "${#PATHSPEC_ARGS[@]}" -gt 0 ]; then
  _ps_files=$(git diff --name-only --diff-filter=ACMR -- "${PATHSPEC_ARGS[@]}" 2>/dev/null || true)
  _ps_cached=$(git diff --cached --name-only --diff-filter=ACMR -- "${PATHSPEC_ARGS[@]}" 2>/dev/null || true)
  if [ -z "$_ps_files" ] && [ -z "$_ps_cached" ]; then
    # Fail-closed if a pathspec used shell quoting/globs we could not expand directly.
    _ps_files=$(git diff --name-only --diff-filter=ACMR 2>/dev/null || true)
  fi
  [ -n "$_ps_files" ] && ALL_STAGED=$(printf '%s\n%s\n' "$ALL_STAGED" "$_ps_files")
fi
ALL_STAGED=$(printf '%s\n' "$ALL_STAGED" | sed '/^$/d' | LC_ALL=C sort -u || true)
RS_STAGED=$(printf '%s\n' "$ALL_STAGED" | grep '\.rs$' || true)

# If no files staged/modified/amended, allow commit (might be a docs-only or empty commit)
if [ -z "$ALL_STAGED" ] && [ "$COMMIT_AMEND" -eq 0 ]; then
  exit 0
fi

FAILED=0

echo "╔══════════════════════════════════════════════╗" >&2
echo "║      PRE-COMMIT FAST GATE (9 Gates)          ║" >&2
echo "╚══════════════════════════════════════════════╝" >&2

# ─────────────────────────────────────────────
# GATE 1: cargo fmt only (fast, no clippy/test — those run on push)
# ─────────────────────────────────────────────
if [ -n "$RS_STAGED" ]; then

  echo "  [1/8] cargo fmt --check..." >&2
  FMT_OUT=$(timeout 60 cargo fmt --all -- --check 2>&1)
  FMT_EXIT=$?
  if [ "$FMT_EXIT" -eq 124 ]; then
    echo "  FAIL: cargo fmt timed out (60s) — treating as failure" >&2
    FAILED=1
  elif [ "$FMT_EXIT" -ne 0 ]; then
    echo "  FAIL: cargo fmt check failed:" >&2
    echo "$FMT_OUT" | tail -20 >&2
    echo "  Run 'cargo fmt --all' to fix." >&2
    FAILED=1
  else
    echo "  PASS: cargo fmt" >&2
  fi

  # Gate 2: Banned pattern scanner
  echo "  [2/8] Banned pattern scan..." >&2
  SCAN_OUT=$(timeout 30 "$HOOKS_DIR/banned-pattern-scanner.sh" "$CWD" "$RS_STAGED" 2>&1)
  SCAN_EXIT=$?
  if [ "$SCAN_EXIT" -eq 124 ]; then
    echo "  FAIL: Banned pattern scanner timed out (30s)" >&2
    FAILED=1
  elif [ "$SCAN_EXIT" -ne 0 ]; then
    echo "$SCAN_OUT" >&2
    FAILED=1
  fi

  # Gate 3: Data integrity guard (price precision preservation)
  echo "  [3/8] Data integrity guard..." >&2
  INTEGRITY_OUT=$(timeout 30 "$HOOKS_DIR/data-integrity-guard.sh" "$CWD" "$RS_STAGED" 2>&1)
  INTEGRITY_EXIT=$?
  if [ "$INTEGRITY_EXIT" -eq 124 ]; then
    echo "  FAIL: Data integrity guard timed out (30s)" >&2
    FAILED=1
  elif [ "$INTEGRITY_EXIT" -ne 0 ]; then
    echo "$INTEGRITY_OUT" >&2
    FAILED=1
  fi

  # Gate 4: O(1) latency & dedup scanner
  echo "  [4/8] O(1) latency & dedup scan..." >&2
  DEDUP_OUT=$(timeout 30 "$HOOKS_DIR/dedup-latency-scanner.sh" "$CWD" "$RS_STAGED" 2>&1)
  DEDUP_EXIT=$?
  if [ "$DEDUP_EXIT" -eq 124 ]; then
    echo "  FAIL: O(1) latency scanner timed out (30s)" >&2
    FAILED=1
  elif [ "$DEDUP_EXIT" -ne 0 ]; then
    echo "$DEDUP_OUT" >&2
    FAILED=1
  fi

else
  echo "  [1/8] No .rs files staged — skipping fmt" >&2
  echo "  [2-4/8] No .rs files staged — skipping Rust scanners" >&2
fi

# ─────────────────────────────────────────────
# GATE 5: Secret scanner (runs on ALL staged files, not just .rs)
# ─────────────────────────────────────────────
echo "  [5/8] Secret scan..." >&2
# 2026-07-16 operator-authorized: env knob + staged-count scaling (284 files→95s,
# 10→61s); staged sets are small so /8 suffices (full-tree pre-push uses /2).
# Findings always block; exit-124 still blocks; no skip path.
STAGED_COUNT=$(printf '%s\n' "$ALL_STAGED" | sed '/^$/d' | wc -l | tr -d ' ')
SECRET_TIMEOUT=$(( ${TICKVAULT_SECRET_SCAN_TIMEOUT_SECS:-60} + STAGED_COUNT / 8 ))
[ "$SECRET_TIMEOUT" -lt 60 ] && SECRET_TIMEOUT=60
SECRET_OUT=$(timeout "$SECRET_TIMEOUT" "$HOOKS_DIR/secret-scanner.sh" "$CWD" "$ALL_STAGED" 2>&1)
SECRET_EXIT=$?
if [ "$SECRET_EXIT" -eq 124 ]; then
  echo "  FAIL: Secret scanner timed out (${SECRET_TIMEOUT}s)" >&2
  FAILED=1
elif [ "$SECRET_EXIT" -ne 0 ]; then
  echo "$SECRET_OUT" >&2
  FAILED=1
fi

# ─────────────────────────────────────────────
# GATE 6: Cargo.toml version pinning (no ^, ~, *, >= in deps)
# ─────────────────────────────────────────────
TOML_STAGED=$(echo "$ALL_STAGED" | grep 'Cargo\.toml$' || true)
if [ -n "$TOML_STAGED" ]; then
  echo "  [6/8] Cargo.toml version pinning check..." >&2
  TOML_VIOLATIONS=0
  while IFS= read -r toml_file; do
    [ -z "$toml_file" ] && continue
    local_toml="$CWD/$toml_file"
    [ ! -f "$local_toml" ] && continue

    # A bare "1.2.3" IS the banned "^1.2.3": cargo defaults an unadorned
    # version to a caret range. Grepping only for the literal sigil therefore
    # banned the SPELLING and not the BEHAVIOUR, so 65 of 77 workspace deps
    # passed this gate green while the lockfile silently drifted underneath
    # them -- measured 2026-08-18: tokio 1.52.3 -> 1.53.1, rustls 0.23.40 ->
    # 0.23.43, rkyv 0.8.16 -> 0.8.18, 21 crates in total. Same failure class
    # as the 2026-08-01 pip correction in rust-only-forever-lock: a ban that
    # permits the ecosystem default is not a ban.
    #
    # Detect BOTH forms. `sigil` = an explicit ^ ~ * >= range.
    # `bare`  = `name = "1.2.3"` or `name = { version = "1.2.3", ... }`,
    #           i.e. a version literal that does not start with '='.
    # SECTION-AWARE, deliberately. A flat file-wide grep also matches
    # `edition = "2024"`, `resolver = "2"`, `rust-version = "1.95.0"` and the
    # package's OWN `version = "0.1.0"` -- none of which is a dependency. A
    # gate whose first act is four false positives per manifest gets muted,
    # and a muted gate is worth less than no gate. So only dependency tables
    # are scanned.
    #
    # `# SECURITY-FLOOR: <reason>` on the PRECEDING line exempts one entry,
    # mirroring the house `// APPROVED:` / `// DATA-INTEGRITY-EXEMPT:`
    # convention. It exists for a real case: crates/common pins four
    # transitive CVE remediations (aws-lc-sys, aws-lc-rs, rustls-webpki,
    # rand) where a caret FLOOR is the correct semantic -- you want "at
    # least the fixed version", and an `=` there would pin the tree to a
    # version that later CVEs move past.
    pin_matches=$(awk '
      /^[[:space:]]*\[/ {
        # A dependency table is [dependencies], [dev-dependencies],
        # [build-dependencies], [workspace.dependencies], or any
        # [target."cfg(...)".dependencies] variant.
        indeps = ($0 ~ /dependencies\]/) ? 1 : 0
        next
      }
      { prev_was_floor = floor_next; floor_next = ($0 ~ /^[[:space:]]*#[[:space:]]*SECURITY-FLOOR:/) ? 1 : 0 }
      !indeps { next }
      /^[[:space:]]*#/ { next }
      prev_was_floor { next }
      # name = "1.2.3"  |  name = { version = "1.2.3", ... }  -- any literal
      # whose first character is not "=" is a RANGE, caret included.
      /^[[:space:]]*[A-Za-z0-9_-]+[[:space:]]*=[[:space:]]*("[0-9]|\{[^}]*version[[:space:]]*=[[:space:]]*"[0-9])/ { print FILENAME ":" FNR ": " $0; next }
      /version[[:space:]]*=[[:space:]]*"[\^~*>]/ { print FILENAME ":" FNR ": " $0 }
    ' "$local_toml" 2>/dev/null || true)
    if [ -n "$pin_matches" ]; then
      echo "  FAIL: Unpinned versions in $toml_file:" >&2
      echo "$pin_matches" >&2
      TOML_VIOLATIONS=$((TOML_VIOLATIONS + 1))
    fi
  done <<< "$TOML_STAGED"

  if [ "$TOML_VIOLATIONS" -gt 0 ]; then
    echo "  All Cargo.toml dependencies must use exact versions. ^, ~, *, >= are BANNED." >&2
    FAILED=1
  else
    echo "  PASS: Cargo.toml versions pinned" >&2
  fi
else
  echo "  [6/8] No Cargo.toml staged — skipping version pin check" >&2
fi

# ─────────────────────────────────────────────
# GATE 7: Commit message format (conventional commits)
# ─────────────────────────────────────────────
echo "  [7/8] Commit message format..." >&2
# Extract the commit SUBJECT from the git commit command.
#
# Three forms reach this hook, and pr-completion-protocol.md MANDATES two of
# them (heredoc and -F) for any body citing a section sign, because a
# double-quoted -m expands $2 / $36 as positional parameters. The original
# extractor understood only the third, so:
#   -F <file>  -> extracted nothing, printed SKIP, and the gate never ran
#   heredoc    -> extracted the literal "$(cat <<" and would FAIL a good subject
# The three commits that failed the Commit Lint merge gate on PR #1794 went in
# through the -F skip. This reads all three.
COMMIT_MSG=""

# Form 1: -F <path> / --file <path> (read the subject out of the file)
MSG_FILE=$(echo "$COMMAND" | sed -n 's/.*[[:space:]]\(-F\|--file\)[[:space:]]\{1,\}\([^[:space:]"'"'"']\{1,\}\).*/\2/p' | head -1 || true)
if [ -n "$MSG_FILE" ] && [ -f "$MSG_FILE" ]; then
  COMMIT_MSG=$(head -1 "$MSG_FILE" || true)
fi

# Form 2: heredoc -m "$(cat <<'EOF' ... EOF )" -- subject is the next line
if [ -z "$COMMIT_MSG" ] && echo "$COMMAND" | grep -q '<<'; then
  COMMIT_MSG=$(echo "$COMMAND" | awk '/<</ {found=1; next} found {print; exit}' || true)
fi

# Form 3: plain -m / -am / --message "subject" or 'subject' (first subject, non-greedy)
if [ -z "$COMMIT_MSG" ]; then
  _m_src=$(printf '%s\n' " $_commit_tail" | sed -E 'H;1h;$!d;x; s/(^|[[:space:]])(--author|--date|--trailer|--template|--file|--reuse-message|--reedit-message|--fixup|--squash|--cleanup|--pathspec-from-file)(=([^[:space:]"'\''\\]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*|[[:space:]]+("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\]|\\.)+))/ /g')
  _first_m=$(printf '%s\n' "$_m_src" | tr '\n' ' ' | grep -oE '[[:space:]](-[A-Za-z]*m[[:space:]]*|--message(=|[[:space:]]+))("([^"\\]|\\.)*"|'\''[^'\'']*'\'')' 2>/dev/null | head -1 || true)
  if [ -n "$_first_m" ]; then
    COMMIT_MSG=$(printf '%s\n' "$_first_m" | sed -E 's/^[[:space:]]*(-[A-Za-z]*m|--message)(=|[[:space:]]*)//; s/^"//; s/"$//; s/^'\''//; s/'\''$//')
  fi
fi
if [ -n "$COMMIT_MSG" ]; then
  # Extract first line only
  FIRST_LINE=$(echo "$COMMIT_MSG" | head -1)
  # Allow: conventional commits, merge commits, revert commits
  if echo "$FIRST_LINE" | grep -qE '^(Merge|Revert) '; then
    echo "  PASS: Merge/Revert commit" >&2
  elif echo "$FIRST_LINE" | grep -qE '^(feat|fix|refactor|test|docs|chore|perf|security|ci|build|style|bench|revert)(\([a-z0-9_/,-]+\))?: .+'; then
    echo "  PASS: Conventional commit format" >&2
  else
    echo "  FAIL: Commit message does not follow conventional format." >&2
    echo "  Expected: <type>(<scope>): <description>" >&2
    echo "  Got: $FIRST_LINE" >&2
    FAILED=1
  fi
else
  echo "  SKIP: Could not extract commit message from command" >&2
fi

# ─────────────────────────────────────────────
# GATE 9: S6-Step9 commit-time invariant tests (DEDUP + depth + Bible lockdown)
# Phase 6.6: cheapest mechanical enforcement we can run at commit time.
# Catches dedup key drift, depth byte-offset drift, Bible reintroduction.
# Each test is < 1s on a warm cache.
# ─────────────────────────────────────────────
echo "  [9/9] S6 invariants — DEDUP + depth + Bible lockdown..." >&2
INVARIANT_FAILED=0
# Stage-2 dead-WS sweep (2026-07-17): `dedup_uniqueness_proptest` RETIRED —
# its subjects (`tick_persistence::{tick_dedup_key, tick_payload_hash}`) were
# deleted with the dead Dhan tick chain. Composite-key dedup discipline for
# the SURVIVING tables stays pinned by `dedup_segment_meta_guard` (runs in
# the storage test suite + CI).
for INV_TEST in bible_deletion_lockdown:tickvault-common; do
  TEST_NAME="${INV_TEST%%:*}"
  CRATE="${INV_TEST##*:}"
  INV_OUT=$(timeout 60 cargo test -p "$CRATE" --test "$TEST_NAME" 2>&1)
  INV_EXIT=$?
  # 2026-08-10: distinguish "the invariant is VIOLATED" from "we could not
  # RUN it in 60s". Both used to print "invariant test failed at commit
  # time", which sends the committer hunting a violation that does not
  # exist. Observed live: a concurrent `cargo test` in another shell holds
  # the cargo artifact-directory lock, this build blocks on it, `timeout`
  # fires at 60s (exit 124), and the invariant — which passes in 0.00s once
  # the lock is free — was reported as failing.
  #
  # A timeout still BLOCKS the commit. It is not downgraded to a warning:
  # an un-run invariant is unverified, and treating unverified as OK is the
  # false-OK this repo forbids. Only the DIAGNOSIS changes, so the fix is
  # "retry, do not go hunting".
  if [ "$INV_EXIT" -eq 124 ]; then
    echo "$INV_OUT" | tail -5 >&2
    echo "  FAIL: invariant test $TEST_NAME TIMED OUT after 60s — it was not run, so it is unverified." >&2
    echo "        This is usually the cargo build lock, not a violated invariant:" >&2
    echo "        another cargo/rust-analyzer process is holding target/. Look for" >&2
    echo "        'Blocking waiting for file lock' above. Wait for it to finish (or" >&2
    echo "        stop it) and re-commit; verify by hand with:" >&2
    echo "          cargo test -p $CRATE --test $TEST_NAME" >&2
    INVARIANT_FAILED=1
  elif [ "$INV_EXIT" -ne 0 ]; then
    echo "$INV_OUT" | tail -10 >&2
    echo "  FAIL: invariant test $TEST_NAME failed at commit time" >&2
    INVARIANT_FAILED=1
  fi
done
if [ "$INVARIANT_FAILED" -ne 0 ]; then
  FAILED=1
else
  echo "  PASS: 1 commit-time invariant green (depth_invariants_proptest retired with PR #4; dedup_uniqueness_proptest retired with the stage-2 dead-WS sweep 2026-07-17)" >&2
fi

# ─────────────────────────────────────────────
# GATE 8: Typos check (staged files)
# ─────────────────────────────────────────────
echo "  [8/8] Typos check..." >&2
if command -v typos > /dev/null 2>&1; then
  # Check all files being committed (staged + -am + --amend + pathspecs)
  TYPO_FILES=$(printf '%s\n' "$ALL_STAGED" | grep -E '\.(rs|toml|md|yml|yaml|sh)$' || true)
  if [ -n "$TYPO_FILES" ]; then
    TYPOS_OUT=""
    TYPOS_FAIL=0
    while IFS= read -r tf; do
      [ -z "$tf" ] && continue
      [ ! -f "$tf" ] && continue
      RESULT=$(timeout 10 typos "$tf" 2>&1 || true)
      if [ -n "$RESULT" ]; then
        TYPOS_OUT="${TYPOS_OUT}${RESULT}\n"
        TYPOS_FAIL=1
      fi
    done <<< "$TYPO_FILES"
    if [ "$TYPOS_FAIL" -ne 0 ]; then
      echo "  FAIL: Typos found:" >&2
      echo -e "$TYPOS_OUT" | head -20 >&2
      FAILED=1
    else
      echo "  PASS: No typos in staged files" >&2
    fi
  else
    echo "  SKIP: No checkable files staged" >&2
  fi
else
  echo "  SKIP: typos not installed (install: cargo install typos-cli)" >&2
fi

# ─────────────────────────────────────────────
# FINAL VERDICT
# ─────────────────────────────────────────────
echo "" >&2
if [ "$FAILED" -ne 0 ]; then
  echo "╔══════════════════════════════════════════════╗" >&2
  echo "║  COMMIT BLOCKED — Fix violations above       ║" >&2
  echo "╚══════════════════════════════════════════════╝" >&2
  exit 2
fi

# Write state file for pre-PR gate optimization
HEAD_HASH=$(git rev-parse HEAD 2>/dev/null || echo "unknown")
TEST_COUNT=$(grep -r '#\[test\]' crates/ --include='*.rs' 2>/dev/null | wc -l | tr -d ' ')
echo "$HEAD_HASH $(date +%s) $TEST_COUNT" > "$HOOKS_DIR/.last-quality-pass"

echo "╔══════════════════════════════════════════════╗" >&2
echo "║  ALL 9 GATES PASSED — Commit allowed           ║" >&2
echo "╚══════════════════════════════════════════════╝" >&2
exit 0
