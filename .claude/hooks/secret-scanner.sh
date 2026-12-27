#!/bin/bash
# secret-scanner.sh — Detects hardcoded secrets in staged files
# Called by pre-commit-gate.sh. Exit 2 = block commit.
# Layer 1 enforcement: no secrets on disk, ever.

set -euo pipefail

PROJECT_DIR="${1:-.}"
STAGED_FILES="${2:-}"

if [ -z "$STAGED_FILES" ]; then STAGED_FILES=$(cd "$PROJECT_DIR" && git diff --cached --name-only --diff-filter=ACMR 2>/dev/null || true); fi
if [ -z "$STAGED_FILES" ]; then exit 0; fi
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
  # Skip binary files, lock files, CI pattern workflows, and this scanner itself
  if printf '%s\n' "$file" | grep -qE '\.(lock|png|jpg|gif|ico|woff|woff2|ttf|eot)$|(secret-scan|security-audit)\.yml$|secret-scanner\.sh$'; then continue; fi
  # Block staged private-key or live .env* files (allow .env.example/.template/.sample) before test skips
  basename_file=$(basename "$file")
  if printf '%s\n' "$file" | grep -qiE '\.(pem|key)$' || \
     (printf '%s\n' "$basename_file" | grep -qiE '^\.env(\..+)?$' && \
      ! printf '%s\n' "$basename_file" | grep -qiE '^\.env\.(example|template|sample)$'); then
    REPORT="${REPORT}\n  [SECRET] Sensitive key/env file staged in $file:\n    line 1 (source omitted)"
    VIOLATIONS=$((VIOLATIONS + 1))
  fi
  # Skip test files entirely (test fixtures may have fake secrets)
  if printf '%s\n' "$file" | grep -qE '(_test\.rs|/tests/|/test_|_tests\.rs|/benches/|/fixtures/)'; then continue; fi
  # Only scan relevant file types for secrets (including .sh, .pem, .key, .env.*, extensionless like Dockerfile)
  if ! printf '%s\n' "$file" | grep -qiE '\.(rs|toml|json|yml|yaml|cfg|conf|ini|properties|sh|env|txt|tf|tfvars|tftpl|html|sql|pem|key)$' && \
     ! printf '%s\n' "$basename_file" | grep -qiE '^(Dockerfile|Makefile|Justfile|Procfile|\.env(\..+)?)$'; then continue; fi
  ELIGIBLE_FILES="${ELIGIBLE_FILES}${file}"$'\n'
done <<< "$STAGED_FILES"

# Pure-bash Rust production extractor: strips #[cfg(test)]/#[test] items (same-line, multi-line, string-brace safe)
rs_prod_lines() {
  local f="$1" skip=0 depth=0 n=0 line s o c lb="{" rb="}"
  while IFS= read -r line || [ -n "$line" ]; do
    n=$((n + 1))
    if [ "$skip" -eq 0 ]; then
      if ! [[ "$line" =~ ^[[:space:]]*#\[(cfg\(test\)|test)\] ]]; then printf '%d:%s\n' "$n" "$line"; continue; fi
      skip=1; depth=0
    fi
    s="$line"
    while [[ "$s" =~ ^[[:space:]]*#\[[^]]*\](.*)$ ]]; do s="${BASH_REMATCH[1]}"; done
    if [[ "$s" =~ ^[[:space:]]*($|//|/\*|\*) ]]; then continue; fi
    s="${s//\\\\/}"; s="${s//\\\"/}"; s="${s//\'\{\'/}"; s="${s//\'\}\'/}"
    while [[ "$s" =~ \"[^\"]*\" ]]; do s="${s/"${BASH_REMATCH[0]}"/}"; done
    s="${s%%//*}"
    if [ "$depth" -gt 0 ] || [[ "$s" == *"{"* ]]; then
      o="${s//[^$lb]/}"; c="${s//[^$rb]/}"; depth=$((depth + ${#o} - ${#c}))
      if [ "$depth" -le 0 ]; then skip=0; depth=0; fi
    elif [[ "$s" =~ \;[[:space:]]*$ ]]; then
      skip=0; depth=0
    fi
  done < "$f"
}

scan_secret() {
  local pattern="$1" description="$2" cfg_pattern="${3:-$1}" rs_struct_pat="${4:-}"
  while IFS= read -r file; do
    [ -z "$file" ] && continue
    local full_path="$PROJECT_DIR/$file" pat="$cfg_pattern" raw_matches="" matches sm
    [ ! -f "$full_path" ] && continue
    case "$file" in *.rs) pat="$pattern" ;; esac
    # Provider secrets & `=` patterns scan full files; only Rust struct `:` patterns use rs_prod_lines.
    if grep -qiE -- "$pat" "$full_path" 2>/dev/null; then
      raw_matches=$(grep -n -i -E -- "$pat" "$full_path" 2>/dev/null || true)
    fi
    if [[ "$file" == *.rs ]] && [ -n "$rs_struct_pat" ] && grep -qiE -- "$rs_struct_pat" "$full_path" 2>/dev/null; then
      if grep -qE '^[[:space:]]*#\[(cfg\(test\)|test)\]' "$full_path" 2>/dev/null; then
        sm=$(rs_prod_lines "$full_path" | grep -i -E -- "$rs_struct_pat" 2>/dev/null || true)
      else
        sm=$(grep -n -i -E -- "$rs_struct_pat" "$full_path" 2>/dev/null || true)
      fi
      if [ -n "$sm" ]; then raw_matches=$(printf '%s\n%s\n' "$raw_matches" "$sm" | sed '/^$/d' | sort -t: -k1,1n -u); fi
    fi
    [ -z "$raw_matches" ] && continue
    # 2026-08-10 SECURITY FIX (audit item 8): pre-sed matches RAW line; post-sed strips comments (keeping https://).
    matches=$(printf '%s\n' "$raw_matches" \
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

# API keys and tokens (full-file `=` in Rust & `[:=]` in configs; prod-only Rust struct `:`)
scan_secret 'api[_-]key.*=.*["'\''][A-Za-z0-9]' 'Hardcoded API key' 'api[_-]key["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]' 'api[_-]key[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][A-Za-z0-9_./+=-]{4,}'
scan_secret 'api[_-]secret.*=.*["'\''][A-Za-z0-9]' 'Hardcoded API secret' 'api[_-]secret["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]' 'api[_-]secret[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][A-Za-z0-9_./+=-]{4,}'
scan_secret 'access[_-]token.*=.*["'\''][A-Za-z0-9]' 'Hardcoded access token' 'access[_-]token["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]' 'access[_-]token[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][A-Za-z0-9_./+=-]{4,}'
scan_secret 'auth[_-]token.*=.*["'\''][A-Za-z0-9]' 'Hardcoded auth token' 'auth[_-]token["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9]' 'auth[_-]token[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][A-Za-z0-9_./+=-]{4,}'

# AWS credentials (permanent AKIA and temporary STS ASIA keys — always full-file)
scan_secret '(AKIA|ASIA)[0-9A-Z]{16}' 'AWS Access Key ID'
scan_secret 'aws_secret_access_key.*=.*["'\''][A-Za-z0-9/+=]' 'AWS Secret Access Key' 'aws_secret_access_key["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9/+=]' 'aws_secret_access_key[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][A-Za-z0-9/+=]{4,}'

# Dhan-specific, bare 3-part JWT (always full-file), broker PIN and TOTP seed
scan_secret 'client[_-]id.*=.*["'\''][0-9]{10,}' 'Hardcoded Dhan client ID' 'client[_-]id["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[0-9]{10,}' 'client[_-]id[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][0-9]{10,}'
scan_secret 'dhan.*token.*=.*["'\'']eyJ|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}' 'Hardcoded Dhan JWT token' 'dhan.*token["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?eyJ|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}' 'dhan.*token[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\'']eyJ'
scan_secret '((client[_-]secret|(^|[^a-z0-9])pin)["'\'']?[[:space:]]*[:=][[:space:]]*["'\''][0-9]{4,8}|totp[_-]?(secret|seed)["'\'']?[[:space:]]*[:=][[:space:]]*["'\''][A-Z2-7]{16,})["'\'']' 'Hardcoded broker PIN or TOTP seed'

# Generic secrets (exclude ${...} / $(...) env-var interpolations)
scan_secret 'password.*=.*["'\''][^"'\''$]' 'Hardcoded password' 'password["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[^"'\''[:space:]${<[?]' 'password[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][^"'\''$]{4,}'
scan_secret 'passwd.*=.*["'\''][^"'\''$]' 'Hardcoded password' 'passwd["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[^"'\''[:space:]${<[?]' 'passwd[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][^"'\''$]{4,}'
scan_secret 'private[_-]key.*=.*["'\''][A-Za-z0-9/+=]' 'Hardcoded private key' 'private[_-]key["'\'']?[[:space:]]*[:=][[:space:]]*["'\'']?[A-Za-z0-9/+=]' 'private[_-]key[[:space:]]*:[[:space:]]*(Some\(|String::from\()?["'\''][A-Za-z0-9/+=]{4,}'
scan_secret 'BEGIN.*PRIVATE KEY' 'Embedded private key'
# Require a space or quote after "bearer" so identifiers like `bearer_token_path` do not false-positive.
scan_secret 'bearer[ "'\''][A-Za-z0-9_/+.=-]{20,}' 'Hardcoded bearer token'

# Provider token shapes (Telegram, GitHub, sk- API keys — always full-file)
scan_secret 'bot[0-9]{8,}:|(^|[^0-9])[0-9]{8,10}:AA[A-Za-z0-9_-]{30,}' 'Hardcoded Telegram bot token'
scan_secret '(gh[opsru]_|github_pat_)[A-Za-z0-9_]{20,}' 'GitHub personal access token'
scan_secret '(^|[^A-Za-z0-9_-])sk-([A-Za-z0-9]{20,}|ant-[A-Za-z0-9_-]{20,})' 'Hardcoded sk- API key'

# Connection strings with credentials
scan_secret 'postgresql://[^:]*:[^@]*@' 'Database connection string with password'
scan_secret 'redis://:[^@]*@' 'Redis connection string with password'

if [ "$VIOLATIONS" -gt 0 ]; then
  echo "" >&2; echo "BLOCKED: $VIOLATIONS potential secret(s) found in staged files:" >&2
  echo -e "$REPORT" >&2; echo "" >&2
  echo "Secrets must come from AWS SSM Parameter Store, never hardcoded." >&2
  echo "Use Secret<String> wrapper. See docs/standards/secret-rotation.md" >&2
  exit 2
fi
echo "  Secret scan: CLEAN" >&2
exit 0
