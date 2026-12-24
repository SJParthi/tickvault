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

  # Skip test files entirely (test fixtures may have fake secrets)
  if printf '%s\n' "$file" | grep -qE '(_test\.rs|/tests/|/test_|_tests\.rs|/benches/|/fixtures/)'; then
    continue
  fi

  # Block staged private-key or live .env* files (allow .env.example/.template/.sample)
  basename_file=$(basename "$file")
  if printf '%s\n' "$file" | grep -qiE '\.(pem|key)$' || \
     (printf '%s\n' "$basename_file" | grep -qiE '^\.env(\..+)?$' && \
      ! printf '%s\n' "$basename_file" | grep -qiE '^\.env\.(example|template|sample)$'); then
    REPORT="${REPORT}\n  [SECRET] Sensitive key/env file staged in $file:\n    line 1 (source omitted)"
    VIOLATIONS=$((VIOLATIONS + 1))
  fi

  # Only scan relevant file types for secrets (including .sh, .pem, .key, .env.*, extensionless like Dockerfile)
  if ! printf '%s\n' "$file" | grep -qiE '\.(rs|toml|json|yml|yaml|cfg|conf|ini|properties|sh|env|txt|tf|tfvars|tftpl|html|sql|pem|key)$' && \
     ! printf '%s\n' "$basename_file" | grep -qiE '^(Dockerfile|Makefile|Justfile|Procfile|\.env(\..+)?)$'; then
    continue
  fi

  ELIGIBLE_FILES="${ELIGIBLE_FILES}${file}"$'\n'
done <<< "$STAGED_FILES"

scan_secret() {
  local pattern="$1" description="$2" cfg_pattern="${3:-$1}"

  while IFS= read -r file; do
    [ -z "$file" ] && continue
    local full_path="$PROJECT_DIR/$file" pat="$cfg_pattern"
    [ ! -f "$full_path" ] && continue
    case "$file" in *.rs) pat="$pattern" ;; esac
    # Most file/pattern pairs have no hit; do not start the filter pipeline.
    grep -qiE -- "$pat" "$full_path" 2>/dev/null || continue

    # -E (ERE) is required for {N}/{N,} quantifiers (e.g. (AKIA|ASIA)[0-9A-Z]{16}).
    # 2026-08-10 SECURITY FIX (audit item 8): exclusions before sed match the
    # RAW line (comment-scoped or code identifiers); exclusions after sed match
    # code only after conservative comment stripping (keeping https:// and URL
    # #fragments) so a trailing '// stub for tests' comment cannot excuse a real secret.
    local matches
    matches=$(grep -n -i -E -- "$pat" "$full_path" 2>/dev/null \
      | grep -v 'secret-scan-ignore' \
      | grep -vE '^[0-9]+:[[:space:]]*(// test|/// |#\[doc|#\[cfg\(test\)\])' \
      | sed -E 's@([^:])//.*$@\1@; s@[[:space:]]+#.*$@@' \
      | grep -vE 'ssm_parameter|Parameter|secret_manager|SecretManager|Secret<|get_secret|fetch_secret|fetch_ssm_secret|rotate_secret|_SECRET: &str' \
      | grep -vE 'REDACTED|placeholder|example|dummy|mock|test_|fake|stub|fixture|test-' \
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

# API keys and tokens (double/single-quoted in Rust; quoted, unquoted, JSON, YAML in configs)
scan_secret 'api[_-]key.*=.*["'\''][A-Za-z0-9]' 'Hardcoded API key' 'api[_-]key["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]'
scan_secret 'api[_-]secret.*=.*["'\''][A-Za-z0-9]' 'Hardcoded API secret' 'api[_-]secret["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]'
scan_secret 'access[_-]token.*=.*["'\''][A-Za-z0-9]' 'Hardcoded access token' 'access[_-]token["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]'
scan_secret 'auth[_-]token.*=.*["'\''][A-Za-z0-9]' 'Hardcoded auth token' 'auth[_-]token["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]'

# AWS credentials (permanent AKIA and temporary STS ASIA keys)
scan_secret '(AKIA|ASIA)[0-9A-Z]{16}' 'AWS Access Key ID'
scan_secret 'aws_secret_access_key.*=.*["'\''][A-Za-z0-9/+=]' 'AWS Secret Access Key' 'aws_secret_access_key["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9/+=]'

# Dhan-specific, and a bare three-part JWT whatever its key name. The PIN and the
# TOTP seed need a quoted literal value, so a lookup or a variable never matches.
scan_secret 'client[_-]id.*=.*["'\''][0-9]{10,}' 'Hardcoded Dhan client ID' 'client[_-]id["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[0-9]{10,}'
scan_secret 'dhan.*token.*=.*["'\'']eyJ|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}' 'Hardcoded Dhan JWT token' 'dhan.*token["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?eyJ|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}'
scan_secret '((client[_-]secret|(^|[^a-z0-9])pin)["'\'']?[[:space:]]*[:=][[:space:]]*["'\''][0-9]{4,8}|totp[_-]?(secret|seed)["'\'']?[[:space:]]*[:=][[:space:]]*["'\''][A-Z2-7]{16,})["'\'']' 'Hardcoded broker PIN or TOTP seed'
# Generic secrets (exclude ${...} / $(...) env-var interpolations)
scan_secret 'password.*=.*["'\''][^"'\''$]' 'Hardcoded password' 'password["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[^"'\''[:space:]${<[?]'
scan_secret 'passwd.*=.*["'\''][^"'\''$]' 'Hardcoded password' 'passwd["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[^"'\''[:space:]${<[?]'
scan_secret 'private[_-]key.*=.*["'\''][A-Za-z0-9/+=]' 'Hardcoded private key' 'private[_-]key["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9/+=]'
scan_secret 'BEGIN.*PRIVATE KEY' 'Embedded private key'
# Require a space or quote after "bearer" so identifiers like `bearer_token_path` do not false-positive.
scan_secret 'bearer[ "'\''][A-Za-z0-9_/+.=-]{20,}' 'Hardcoded bearer token'

# Provider token shapes (Telegram, GitHub, sk- API keys)
scan_secret 'bot[0-9]{8,}:|(^|[^0-9])[0-9]{8,10}:AA[A-Za-z0-9_-]{30,}' 'Hardcoded Telegram bot token'
scan_secret '(gh[opsru]_|github_pat_)[A-Za-z0-9_]{20,}' 'GitHub personal access token'
scan_secret '(^|[^A-Za-z0-9_-])sk-([A-Za-z0-9]{20,}|ant-[A-Za-z0-9_-]{20,})' 'Hardcoded sk- API key'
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
