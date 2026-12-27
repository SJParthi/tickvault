#!/usr/bin/env bash
# block-bypass.sh — PreToolUse Bash hook.
#
# Blocks bypass tactics that defeat the project's gate hierarchy:
#   - `git commit --no-verify`     — skips pre-commit-gate.sh (9 gates)
#   - `git push --no-verify`       — skips pre-push-gate.sh (8 gates)
#   - `git stash` (general)        — sidesteps hook checks on dirty tree
#   - `git push --force` to main/master — destructive, never allowed
#   - `--dangerously-skip-permissions` — Claude CLI escape hatch
#   - `--no-gpg-sign`              — bypasses signing if enabled
#   - `git rebase -i`              — interactive (not supported in CLI hooks)
#   - `git add -i` / `git add -p`  — interactive (not supported)
#
# The settings.json `permissions.deny` list catches the most common
# offenders, but it operates on prefix matching only. This hook scans
# the full command string for patterns the deny list cannot express.
#
# LIMITATIONS (be honest with future operators):
#   - String-matching only. CANNOT detect variable substitution like
#     `X=--no-verify; git commit $X`, subshells `bash -c 'git commit
#     --no-verify'`, or shell aliases. These bypasses succeed silently.
#     Authoritative protection lives in upstream gate scripts.
#   - Best-effort layer for the easy paths Claude Code itself would emit.
#
# Exit codes:
#   0 — pass (no offense found)
#   2 — block (offense found; stderr explains)
#
# Spec: .claude/rules/project/operator-charter-forever.md §H/§I
# Rule: enforcement.md "Never skip hooks via --no-verify"
#
# Routing: invoked by pre-tool-dispatch.sh AFTER the compound-command
# guard and BEFORE the per-command gate routing. Receives the raw
# command string as $1 (already extracted from JSON by dispatcher).

set -uo pipefail

INPUT="${1:-}"
if [ -z "$INPUT" ] && [ ! -t 0 ]; then
    INPUT="$(cat)"
fi

# Extract the command string. Tolerate both raw command and JSON
# stdin formats so this hook is callable from multiple integration points.
# Only treat `{...` as hook JSON when it parses as an object carrying
# `tool_input`; otherwise keep raw `$INPUT` so `{ git commit --no-verify; }`
# never degrades to empty string and slips past the guard.
COMMAND=""
if echo "$INPUT" | grep -q '^{'; then
    if JSON_CMD=$(printf '%s' "$INPUT" | jq -er 'select(type == "object" and has("tool_input")) | (.tool_input.command // "")' 2>/dev/null); then
        COMMAND="$JSON_CMD"
    else
        COMMAND="$INPUT"
    fi
else
    COMMAND="$INPUT"
fi

if [ -z "$COMMAND" ]; then
    exit 0
fi

GIT_GLOBAL_OPTS='([[:space:]]+(-[Cc][[:space:]]*("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+|--(git-dir|work-tree|namespace|super-prefix)(=|[[:space:]]+)("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+|--[a-z-]+(=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]"'\'']+)+)?|-[pP]))*'

# Strip heredoc bodies (fail-closed if delimiter is unclosed) and fold trailing
# `\` line continuations before quote/message stripping so multiline `-m` strings
# and heredoc commit messages containing `-n`, `-nm`, `--no-verify`, or
# `core.hooksPath` never false-positive, while trailing flags/commands remain visible.
_nl=$'\n'
_tab=$'\t'
CMD_NO_HD=""
_hd_delim=""
_hd_tabs=0
_hd_buf=""
_cont=""
_hd_re='(^|[^<])<<(-?)[[:space:]]*(\\?|['"'"'"])([A-Za-z0-9_.-]+)['"'"'"]?'
while IFS= read -r _cline || [ -n "$_cline" ]; do
    if [ -n "$_hd_delim" ]; then
        if [ "$_cline" = "$_hd_delim" ] || { [ "$_hd_tabs" -eq 1 ] && [ "${_cline#"${_cline%%[!$_tab]*}"}" = "$_hd_delim" ]; }; then
            _hd_delim=""
            _hd_tabs=0
            _hd_buf=""
        else
            _hd_buf="${_hd_buf:+${_hd_buf}${_nl}}${_cline}"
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
        _hd_buf=""
        _cline=$(printf '%s\n' "$_cline" | sed -E 's/(^|[^<])<<-?[[:space:]]*(\\[A-Za-z0-9_.-]+|"[A-Za-z0-9_.-]+"|'\''[A-Za-z0-9_.-]+'\''|[A-Za-z0-9_.-]+)/\1 /')
    fi
    CMD_NO_HD="${CMD_NO_HD:+${CMD_NO_HD}${_nl}}${_cline}"
done <<< "$COMMAND"
if [ -n "$_cont" ]; then
    CMD_NO_HD="${CMD_NO_HD:+${CMD_NO_HD}${_nl}}${_cont}"
fi
if [ -n "$_hd_delim" ] && [ -n "$_hd_buf" ]; then
    CMD_NO_HD="${CMD_NO_HD:+${CMD_NO_HD}${_nl}}${_hd_buf}"
fi

# Strip quoted literals (matching across embedded newlines via slurp) while
# preserving unquoted newlines as command-segment separators.
CMD_NO_QUOTES=$(printf '%s\n' "$CMD_NO_HD" \
    | sed -E 'H;1h;$!d;x; s/"([^"\\]|\\.)*"/ _Q_ /g; s/'\''[^'\'']*'\''/ _Q_ /g')

# Strip commit/PR message values (matching across embedded newlines) while
# preserving `-c 'core.hooksPath=...'`, `GIT_CONFIG_PARAMETERS=...`, and `+refspec`.
CMD_NO_MSG=$(printf '%s\n' "$CMD_NO_HD" \
    | sed -E 'H;1h;$!d;x;
        s/(^|[[:space:]])(--message|--body|--subject)(=([^[:space:]"'\''\\;&|)}]|"([^"\\]|\\.)*"|'\''[^'\'']*'\''|\\.)*|[[:space:]]+("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\;&|)}]|\\.)+))/ /g;
        s/(^|[[:space:]])(-[A-Za-z]*[mbt])([[:space:]]*("([^"\\]|\\.)*"|'\''[^'\'']*'\''|([^[:space:]"'\''\\;&|)}]|\\.)+))/ /g')

SEGMENTS_NO_QUOTES=$(printf '%s\n' "$CMD_NO_QUOTES" | tr ';&|' '\n\n\n')
SEGMENTS_NO_MSG=$(printf '%s\n' "$CMD_NO_MSG" | tr ';&|' '\n\n\n')

# --no-verify (long form) evaluated per command segment after stripping `-- <pathspec>`
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    _seg_flags=$(printf '%s\n' "$_seg" | sed -E 's/(^|[[:space:]])--([[:space:]].*|$)/ /')
    if printf '%s\n' "$_seg_flags" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+(commit|push|merge|rebase|cherry-pick)([[:space:];&|)}]|\$)" \
       && printf '%s\n' "$_seg_flags" | grep -qE '(^|[[:space:]])["'\'']?--no-verify["'\'']?([[:space:];&|)}]|$)'; then
        echo "BLOCKED: --no-verify is forbidden." >&2
        echo "The pre-commit-gate.sh and pre-push-gate.sh enforce 9 + 8 checks" >&2
        echo "respectively that exist to protect SEBI-regulated production code." >&2
        echo "If a gate fails, FIX THE UNDERLYING ISSUE — do not skip the gate." >&2
        echo "See: .claude/rules/project/enforcement.md" >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_MSG"

# Short `-n` / combined short flags (`-nm`, `-anm`, `-amn`) on `git commit`.
# Excludes `-u<mode>` (`-uno`/`-unormal`/`-uall`), `-S<keyid>`, and `-- <pathspec>`.
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    _seg_flags=$(printf '%s\n' "$_seg" \
        | sed -E 's/(^|[[:space:]])--([[:space:]].*|$)/ /; s/(^|[[:space:]])-[Cc]([[:space:]]*[^[:space:];&|)}]+)/ /g')
    if printf '%s\n' "$_seg_flags" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+commit([[:space:];&|)}]|\$)" \
       && printf '%s\n' "$_seg_flags" | grep -qE '(^|[[:space:]])-[apqvsoiezm]*n[A-Za-z]*([[:space:];&|)}]|$)'; then
        echo "BLOCKED: git commit -n / combined short flag (-nm, -anm, ...) is --no-verify and is forbidden." >&2
        echo "The pre-commit-gate.sh enforces 9 checks protecting SEBI-regulated production code." >&2
        echo "If a gate fails, FIX THE UNDERLYING ISSUE — do not skip the gate." >&2
        echo "See: .claude/rules/project/enforcement.md" >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_QUOTES"

# core.hooksPath override via `git -c`, `git --config-env`, `GIT_CONFIG_*`, or `git config`.
# Evaluate `git config` per command segment so a decoy `git config --get user.name; git config core.hooksPath /tmp`
# cannot smuggle a write past the read-only `--get`/`-l` exemption.
_hooks_blocked=0
if printf '%s\n' "$CMD_NO_MSG" | grep -qiE "git${GIT_GLOBAL_OPTS}[[:space:]]+(-c|--config-env)[[:space:]=]*[\"']?core\.hooksPath([[:space:]=]|$)" \
   || printf '%s\n' "$CMD_NO_MSG" | grep -qiE '(^|[[:space:];&|({])GIT_CONFIG_(PARAMETERS|KEY_[0-9]+)=[^[:space:];&|)}]*core\.hooksPath'; then
    _hooks_blocked=1
else
    while IFS= read -r _seg; do
        [ -z "$_seg" ] && continue
        if printf '%s\n' "$_seg" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+config([[:space:];&|)}]|\$)" \
           && printf '%s\n' "$_seg" | grep -qiE '(^|[[:space:]])["'\'']?core\.hooksPath([[:space:]=;"'\''&|)}]|$)' \
           && ! printf '%s\n' "$_seg" | grep -qE '(^|[[:space:]])(--get|--get-all|--get-regexp|--show-origin|-l|--list)([[:space:];&|)}]|$)'; then
            _hooks_blocked=1
            break
        fi
    done <<< "$SEGMENTS_NO_MSG"
fi
if [ "$_hooks_blocked" -eq 1 ]; then
    echo "BLOCKED: overriding core.hooksPath is forbidden." >&2
    echo "Git hooks exist to protect SEBI-regulated production code and may not be redirected or disabled." >&2
    echo "See: .claude/rules/project/enforcement.md" >&2
    exit 2
fi

# --dangerously-skip-permissions on the claude CLI
if printf '%s\n' "$CMD_NO_MSG" | grep -q -- '--dangerously-skip-permissions'; then
    echo "BLOCKED: --dangerously-skip-permissions is forbidden." >&2
    echo "Permission prompts exist to protect against accidental destructive ops." >&2
    echo "If you need a permission moved to the allowlist, edit settings.json." >&2
    exit 2
fi

# --no-gpg-sign on git commit / rebase (evaluated per segment; continuations already folded)
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    _seg_flags=$(printf '%s\n' "$_seg" | sed -E 's/(^|[[:space:]])--([[:space:]].*|$)/ /')
    if printf '%s\n' "$_seg_flags" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+(commit|rebase|cherry-pick|merge)([[:space:];&|)}]|\$)" \
       && printf '%s\n' "$_seg_flags" | grep -qE '(^|[[:space:]])--no-gpg-sign([[:space:];&|)}]|$)'; then
        echo "BLOCKED: --no-gpg-sign is forbidden by operator-charter §A bullet 'pre-commit fast gate'." >&2
        echo "If signing is broken, fix the underlying GPG config — do not skip." >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_QUOTES"

# General `git stash` push/pop/apply/save (allows `git stash list/show/branch`
# which are read-only). Evaluated per segment so a decoy `git stash list` cannot mask `git stash push`.
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    if printf '%s\n' "$_seg" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+stash([[:space:]]+(push|pop|apply|save))?([[:space:];&|)}]|\$)" \
       && ! printf '%s\n' "$_seg" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+stash[[:space:]]+(list|show|branch)([[:space:];&|)}]|\$)"; then
        echo "BLOCKED: git stash push/pop/apply/save is forbidden." >&2
        echo "Stashing sidesteps the pre-commit gate on the staged tree." >&2
        echo "If you need to switch branches with WIP, commit to a WIP branch instead." >&2
        echo "See: operator-charter-forever.md 'Mechanical enforcement chain'." >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_QUOTES"

# `git push --force` / `-f` / `--force-with-lease[=...]` / `+refspec` to main/master — destructive, never authorized
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    if printf '%s\n' "$_seg" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+push([[:space:];&|)}]|\$)" \
       && (
            (printf '%s\n' "$_seg" | grep -qE '(^|[[:space:]])(--force|--force-with-lease(=[^[:space:];&|)}]+)?|-[A-Za-z]*f[A-Za-z]*)([[:space:];&|)}]|$)' \
             && printf '%s\n' "$_seg" | grep -qE '(^|[^A-Za-z0-9_/-])(refs/heads/)?(main|master)($|[^A-Za-z0-9_/-])') \
         || printf '%s\n' "$_seg" | grep -qE '(^|[[:space:]])['"'"'"]?\+([^[:space:]'"'"'"]*:)?(refs/heads/)?(main|master)['"'"'"]?([[:space:];&|)}]|$)'
       ); then
        echo "BLOCKED: force-push to main/master is forbidden — operator never authorized this." >&2
        echo "If you genuinely need a force-push to a feature branch, use --force-with-lease." >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_MSG"

# Interactive git flags that hang in non-TTY CLI hook context.
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    if printf '%s\n' "$_seg" | grep -qE "git${GIT_GLOBAL_OPTS}[[:space:]]+(rebase|add)([[:space:]]+[^[:space:]]+)*[[:space:]]+(-i|--interactive)([[:space:];&|)}]|\$)" \
       && ! printf '%s\n' "$_seg" | grep -qE '\-\-no-edit'; then
        echo "BLOCKED: interactive git flag (-i / --interactive) is unsupported in this environment." >&2
        echo "Use non-interactive: 'git rebase' without -i, 'git add <files>' instead of '-i'." >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_QUOTES"

# `gh pr merge --admin` — bypasses branch protection
while IFS= read -r _seg; do
    [ -z "$_seg" ] && continue
    if printf '%s\n' "$_seg" | grep -qE '(([^[:space:]]*/)|\\)?gh[[:space:]]+pr[[:space:]]+merge([[:space:];&|)}]|$)' \
       && printf '%s\n' "$_seg" | grep -qE '(^|[[:space:]])--admin([[:space:];&|)}]|$)'; then
        echo "BLOCKED: 'gh pr merge --admin' bypasses branch protection." >&2
        echo "The PR-completion 10-step loop requires CI gating; --admin skips it." >&2
        echo "See: .claude/rules/project/pr-completion-protocol.md" >&2
        exit 2
    fi
done <<< "$SEGMENTS_NO_QUOTES"

exit 0
