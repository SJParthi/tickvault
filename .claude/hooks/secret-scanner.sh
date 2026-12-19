#!/bin/bash
# secret-scanner.sh — Detects hardcoded secrets in staged files
# Called by pre-commit-gate.sh. Exit 2 = block commit.
# Layer 1 enforcement: no secrets on disk, ever.

set -euo pipefail

PROJECT_DIR="${1:-.}"
STAGED_FILES="${2:-}"

if [ -z "$STAGED_FILES" ]; then
  STAGED_FILES=$(cd "$PROJECT_DIR" && git diff --cached --name-only --diff-filter=ACMR 2>/dev/null || true)
fi

if [ -z "$STAGED_FILES" ]; then
  exit 0
fi

VIOLATIONS=0
REPORT=""

# Deduplicate exact paths once; a failed input pass must not report CLEAN.
if ! STAGED_FILES=$(printf '%s\n' "$STAGED_FILES" | LC_ALL=C sort -u); then
  echo "Secret scan: unable to deduplicate staged paths." >&2
  exit 2
fi

# Preserve the same eligible files, but classify each path only once.
ELIGIBLE_FILES=""
while IFS= read -r file; do
  [ -z "$file" ] && continue
  full_path="$PROJECT_DIR/$file"
  [ ! -f "$full_path" ] && continue

  # Skip binary files and lock files
  if printf '%s\n' "$file" | grep -qE '\.(lock|png|jpg|gif|ico|woff|woff2|ttf|eot)$'; then
    continue
  fi

  # Skip CI workflows that contain detection patterns (not real secrets)
  if printf '%s\n' "$file" | grep -qE '(secret-scan|security-audit)\.yml$'; then
    continue
  fi

  # Skip this scanner itself (contains secret patterns as detection rules)
  if printf '%s\n' "$file" | grep -qE 'secret-scanner\.sh$'; then
    continue
  fi

  # Only scan relevant file types for secrets (including .sh and extensionless like Dockerfile)
  basename_file=$(basename "$file")
  if ! printf '%s\n' "$file" | grep -qE '\.(rs|toml|json|yml|yaml|cfg|conf|ini|properties|sh|env|txt|tf|tfvars|tftpl|html|sql)$' && \
     ! printf '%s\n' "$basename_file" | grep -qiE '^(Dockerfile|Makefile|Justfile|Procfile)$'; then
    continue
  fi

  # Skip test files entirely (test fixtures may have fake secrets)
  if printf '%s\n' "$file" | grep -qE '(_test\.rs|/tests/|/test_|_tests\.rs|/benches/|/fixtures/)'; then
    continue
  fi

  ELIGIBLE_FILES="${ELIGIBLE_FILES}${file}"$'\n'
done <<< "$STAGED_FILES"

scan_secret() {
  local pattern="$1"
  local description="$2"

  while IFS= read -r file; do
    [ -z "$file" ] && continue
    local full_path="$PROJECT_DIR/$file"
    [ ! -f "$full_path" ] && continue
    # Most file/pattern pairs have no hit; do not start the filter pipeline.
    grep -qiE -- "$pattern" "$full_path" 2>/dev/null || continue

    # -E (ERE) is required: several patterns use {N}/{N,} quantifiers which
    # are literal text under plain grep (BRE) and would never match — e.g.
    # the AWS Access Key ID pattern AKIA[0-9A-Z]{16}.
    # 2026-08-10 SECURITY FIX (audit item 8). The exclusions before sed below
    # match the RAW line, because those exclusions are deliberately
    # comment-scoped ('// test', '/// ', '#[doc', '#[cfg(test)]') or are code
    # identifiers. The exclusions after sed are bare English words; those were
    # being matched against the whole line too — so a REAL secret was excused
    # by a word in a trailing comment.
    #
    # PROVEN before the fix: access_token = "AAAA1111BBBB2222CCCC3333" was
    # CAUGHT bare, and reported CLEAN with '// stub for tests' appended. Same
    # secret, same file — one comment defeated the scanner, locally AND in the
    # CI lane that reuses this script.
    #
    # Genuine fixtures do NOT depend on these words: test paths are already
    # excluded wholesale above (/tests/, _test.rs, /test_, _tests.rs,
    # /benches/, /fixtures/), so this layer only ever governed PRODUCTION
    # files, where a real secret must never be excused by a comment.
    #
    # The strip is deliberately conservative: '//' is ignored when preceded by
    # ':' so URLs (https://...) are never truncated, and '#' only counts as a
    # comment when preceded by whitespace so URL fragments survive. Both
    # choices fail toward MORE detection, never less.
    local matches
    matches=$(grep -n -i -E -- "$pattern" "$full_path" 2>/dev/null \
      | grep -v 'secret-scan-ignore' \
      | grep -v -E '^[0-9]+:[[:space:]]*// test' \
      | grep -v -E '^[0-9]+:[[:space:]]*/// ' \
      | grep -v -E '^[0-9]+:[[:space:]]*#\[doc' \
      | grep -v -E '^[0-9]+:[[:space:]]*#\[cfg\(test\)\]' \
      | sed -E 's@([^:])//.*$@\1@; s@[[:space:]]+#.*$@@' \
      | grep -v 'ssm_parameter' \
      | grep -v 'Parameter' \
      | grep -v 'secret_manager' \
      | grep -v 'SecretManager' \
      | grep -v 'Secret<' \
      | grep -v 'get_secret' \
      | grep -v 'fetch_secret' \
      | grep -v 'fetch_ssm_secret' \
      | grep -v 'rotate_secret' \
      | grep -v '_SECRET: &str' \
      | grep -v 'REDACTED' \
      | grep -v 'placeholder' \
      | grep -v 'example' \
      | grep -v 'dummy' \
      | grep -v 'mock' \
      | grep -v 'test_' \
      | grep -v 'fake' \
      | grep -v 'stub' \
      | grep -v 'fixture' \
      | grep -v 'test-' \
      || true)

    if [ -n "$matches" ]; then
      REPORT="${REPORT}\n  [SECRET] $description in $file:"
      while IFS= read -r match; do
        # Report the source location only; even a short snippet can expose a key.
        REPORT="${REPORT}\n    line ${match%%:*} (source omitted)"
        VIOLATIONS=$((VIOLATIONS + 1))
      done <<< "$matches"
    fi
  done <<< "$ELIGIBLE_FILES"
}

echo "=== Secret Scanner ===" >&2

# API keys and tokens
scan_secret 'api[_-]key.*=.*"[A-Za-z0-9]' 'Hardcoded API key'
scan_secret 'api[_-]secret.*=.*"[A-Za-z0-9]' 'Hardcoded API secret'
scan_secret 'access[_-]token.*=.*"[A-Za-z0-9]' 'Hardcoded access token'
scan_secret 'auth[_-]token.*=.*"[A-Za-z0-9]' 'Hardcoded auth token'

# AWS credentials
scan_secret 'AKIA[0-9A-Z]{16}' 'AWS Access Key ID'
scan_secret 'aws_secret_access_key.*=.*"' 'AWS Secret Access Key'

# Dhan-specific
scan_secret 'client[_-]id.*=.*"[0-9]{10,}' 'Hardcoded Dhan client ID'
scan_secret 'dhan.*token.*=.*"eyJ' 'Hardcoded Dhan JWT token'

# Generic secrets
scan_secret 'password.*=.*"[^"]' 'Hardcoded password'
scan_secret 'passwd.*=.*"[^"]' 'Hardcoded password'
scan_secret 'private[_-]key.*=.*"' 'Hardcoded private key'
scan_secret 'BEGIN.*PRIVATE KEY' 'Embedded private key'
# Require a space or quote after "bearer" so identifiers like
# `bearer_token_path` do not false-positive — only a real token value
# (`Bearer eyJ...`, `bearer = "..."`) follows a space/quote.
scan_secret 'bearer[ "][A-Za-z0-9_/+.=-]{20,}' 'Hardcoded bearer token'

# Telegram bot tokens
scan_secret 'bot[0-9]{8,}:' 'Hardcoded Telegram bot token'

# Connection strings with credentials
scan_secret 'postgresql://[^:]*:[^@]*@' 'Database connection string with password'
scan_secret 'redis://:[^@]*@' 'Redis connection string with password'

if [ "$VIOLATIONS" -gt 0 ]; then
  echo "" >&2
  echo "BLOCKED: $VIOLATIONS potential secret(s) found in staged files:" >&2
  echo -e "$REPORT" >&2
  echo "" >&2
  echo "Secrets must come from AWS SSM Parameter Store, never hardcoded." >&2
  echo "Use Secret<String> wrapper. See docs/standards/secret-rotation.md" >&2
  exit 2
fi

echo "  Secret scan: CLEAN" >&2
exit 0
