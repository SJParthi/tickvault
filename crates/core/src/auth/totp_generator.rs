//! TOTP code generation for Dhan 2FA authentication.
//!
//! Generates 6-digit time-based one-time passwords from a base32-encoded
//! secret stored in AWS SSM. Used during initial authentication and
//! token renewal to satisfy Dhan's mandatory 2FA requirement.

use std::time::{SystemTime, UNIX_EPOCH};

use secrecy::{ExposeSecret, SecretString};
use totp_rs::{Algorithm, Builder as TotpBuilder, Secret as TotpSecret};
use tracing::instrument;

use tickvault_common::constants::{TOTP_DIGITS, TOTP_PERIOD_SECS, TOTP_SKEW};
use tickvault_common::error::ApplicationError;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Generates a TOTP code from the base32-encoded secret.
///
/// Uses SHA-1 algorithm with 6-digit codes and 30-second periods
/// as required by Dhan's authentication system.
///
/// # Arguments
///
/// * `totp_secret` - Base32-encoded TOTP secret from SSM Parameter Store.
///
/// # Returns
///
/// A 6-digit string code valid for the current 30-second window.
///
/// # Errors
///
/// Returns `ApplicationError::TotpGenerationFailed` if the secret is invalid,
/// the parameters are rejected, or the system clock predates the unix epoch.
#[instrument(skip_all)]
pub fn generate_totp_code(totp_secret: &SecretString) -> Result<String, ApplicationError> {
    // The clock is read HERE rather than via `Totp::generate_current()`.
    //
    // totp-rs 6.0.0 changed `generate_current()` to PANIC on a pre-epoch
    // clock instead of returning `Result`. This workspace builds release with
    // `panic = "abort"`, so calling it would convert a previously-HANDLED error
    // into a process abort on the authentication path. Reading the clock here
    // and calling `generate(t)` reproduces the 5.7.x contract exactly: a bad
    // clock stays a typed `TotpGenerationFailed`.
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| ApplicationError::TotpGenerationFailed {
            reason: format!("system clock is before the unix epoch: {err}"),
        })?
        .as_secs();

    generate_totp_code_at_unix_time(totp_secret, unix_secs)
}

/// Least life a code must have left when a login request is built.
///
/// The same rule and value as the scheduled minter Lambda
/// (`dhan_token_minter::MIN_CODE_LIFE_SECS`, sized there from a measured
/// 10,067 ms round trip). The Lambda is built without this crate, so the
/// value is written twice; a test keeps the two equal.
const MIN_CODE_LIFE_SECS: u64 = 12;

/// Seconds to wait so the next code still has [`MIN_CODE_LIFE_SECS`] left:
/// 0 when the current one does, else the rest of its 30 s step. Never more
/// than 11. O(1).
pub(crate) fn fresh_code_wait_secs() -> u64 {
    now_unix_secs().map_or(0, fresh_code_wait_secs_at)
}

/// Seconds until the next 30 s step begins (1 to 30, never 0): after Dhan
/// refused a code, the next try must use a step it has not judged yet. O(1).
pub(crate) fn next_code_wait_secs() -> u64 {
    now_unix_secs().map_or(TOTP_PERIOD_SECS, next_code_wait_secs_at)
}

/// Sleeps for a wait from one of the two functions above. Unit tests record
/// the wait instead (`take_code_waits`), so no test sits out a real step.
pub(crate) async fn wait_for_code(secs: u64) {
    #[cfg(test)]
    CODE_WAITS.with(|waits| waits.borrow_mut().push(secs));
    #[cfg(not(test))]
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
}

#[cfg(test)]
thread_local! {
    static CODE_WAITS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The waits this test thread asked for since the last call.
#[cfg(test)]
pub(crate) fn take_code_waits() -> Vec<u64> {
    CODE_WAITS.with(std::cell::RefCell::take)
}

// ---------------------------------------------------------------------------
// Internal
// ---------------------------------------------------------------------------

/// The clock in whole seconds, `None` when it predates the unix epoch.
fn now_unix_secs() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs())
}

/// Pure half of [`fresh_code_wait_secs`].
const fn fresh_code_wait_secs_at(unix_secs: u64) -> u64 {
    let left = next_code_wait_secs_at(unix_secs);
    if left < MIN_CODE_LIFE_SECS { left } else { 0 }
}

/// Pure half of [`next_code_wait_secs`].
const fn next_code_wait_secs_at(unix_secs: u64) -> u64 {
    TOTP_PERIOD_SECS - (unix_secs % TOTP_PERIOD_SECS)
}

/// Generates the TOTP code for an EXPLICIT unix timestamp (seconds).
///
/// Deliberately time-injected: this is the seam that lets the known-answer
/// tests below pin exact code values against the RFC 6238 vectors. A silent
/// change to the algorithm, digit count, time step, or dynamic truncation
/// fails those tests instead of shipping.
fn generate_totp_code_at_unix_time(
    totp_secret: &SecretString,
    unix_secs: u64,
) -> Result<String, ApplicationError> {
    let secret = TotpSecret::try_from_base32(totp_secret.expose_secret()).map_err(|err| {
        ApplicationError::TotpGenerationFailed {
            reason: format!("invalid base32 secret: {err}"),
        }
    })?;

    let totp = TotpBuilder::new()
        .with_algorithm(Algorithm::SHA1)
        .with_digits(TOTP_DIGITS as u8)
        .with_skew(u16::from(TOTP_SKEW))
        .with_step_duration(TOTP_PERIOD_SECS)
        .with_secret(secret)
        .with_issuer(Some("tickvault"))
        .with_account_name("dhan-auth")
        .build()
        .map_err(|err| ApplicationError::TotpGenerationFailed {
            reason: format!("TOTP initialization failed: {err}"),
        })?;

    Ok(totp.generate(unix_secs).to_string())
}
// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use secrecy::SecretString;

    use super::*;

    /// A valid base32 secret for testing (32 characters = 160 bits).
    const TEST_TOTP_SECRET: &str = "OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN";

    #[test]
    fn test_fresh_code_wait_secs_waits_only_when_the_code_is_nearly_spent() {
        // One whole step, second by second: the code is used only with at
        // least MIN_CODE_LIFE_SECS left, and the wait ends on a new step.
        for second in 0..TOTP_PERIOD_SECS {
            let now = 1_800_000_000 + second;
            let left = TOTP_PERIOD_SECS - second;
            let wait = fresh_code_wait_secs_at(now);
            if left >= MIN_CODE_LIFE_SECS {
                assert_eq!(wait, 0, "{left}s left is enough");
            } else {
                assert_eq!(wait, left, "{left}s left is too little");
                assert_eq!((now + wait) % TOTP_PERIOD_SECS, 0);
            }
        }
        assert!(fresh_code_wait_secs() < MIN_CODE_LIFE_SECS);
    }

    #[test]
    fn test_next_code_wait_secs_always_reaches_a_new_step() {
        for second in 0..TOTP_PERIOD_SECS {
            let now = 1_800_000_000 + second;
            let wait = next_code_wait_secs_at(now);
            assert!((1..=TOTP_PERIOD_SECS).contains(&wait));
            assert_eq!((now + wait) % TOTP_PERIOD_SECS, 0);
        }
        assert!((1..=TOTP_PERIOD_SECS).contains(&next_code_wait_secs()));
    }

    #[tokio::test]
    async fn test_wait_for_code_and_take_code_waits_record_each_wait_once() {
        let _ = take_code_waits();
        wait_for_code(7).await;
        wait_for_code(30).await;
        assert_eq!(take_code_waits(), vec![7, 30]);
        assert!(take_code_waits().is_empty());
    }

    /// The scheduled minter Lambda is built without this crate, so its copy
    /// of the rule is compared by source text.
    #[test]
    fn test_code_life_rule_matches_the_scheduled_minter() {
        let lambda = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../aws-lambdas/src/dhan_token_minter.rs"
        ))
        .expect("the minter source is in the workspace");
        for line in [
            format!("const MIN_CODE_LIFE_SECS: u64 = {MIN_CODE_LIFE_SECS};"),
            format!("const TOTP_STEP_SECS: u64 = {TOTP_PERIOD_SECS};"),
        ] {
            assert!(lambda.contains(&line), "the minter no longer has `{line}`");
        }
    }

    #[test]
    fn test_totp_generates_six_digit_code() {
        let secret = SecretString::from(TEST_TOTP_SECRET.to_string());
        let code = generate_totp_code(&secret).expect("should generate code");

        assert_eq!(code.len(), TOTP_DIGITS);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_totp_code_is_deterministic_within_window() {
        let secret = SecretString::from(TEST_TOTP_SECRET.to_string());
        let code1 = generate_totp_code(&secret).expect("should generate code");
        let code2 = generate_totp_code(&secret).expect("should generate code");

        // Two calls within the same 30-second window should produce the same code
        assert_eq!(code1, code2);
    }

    #[test]
    fn test_totp_invalid_base32_returns_error() {
        let secret = SecretString::from("!!!not-valid-base32!!!".to_string());
        let result = generate_totp_code(&secret);

        assert!(result.is_err());
        match result.unwrap_err() {
            ApplicationError::TotpGenerationFailed { reason } => {
                assert!(reason.contains("invalid base32"));
            }
            other => panic!("expected TotpGenerationFailed, got: {other}"),
        }
    }

    #[test]
    fn test_totp_empty_secret_returns_error() {
        let secret = SecretString::from(String::new());
        let result = generate_totp_code(&secret);

        assert!(result.is_err());
    }

    #[test]
    fn test_totp_valid_secret_generates_six_digit_numeric_code() {
        // A different valid base32 secret with >= 128 bits (26+ base32 chars).
        let secret = SecretString::from("JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string());
        let code = generate_totp_code(&secret).expect("valid base32 should produce a code");

        assert_eq!(
            code.len(),
            TOTP_DIGITS,
            "TOTP code must be exactly {TOTP_DIGITS} digits"
        );
        assert!(
            code.chars().all(|c| c.is_ascii_digit()),
            "TOTP code must be all digits, got: {code}"
        );
    }

    #[test]
    fn test_totp_secret_with_whitespace_is_handled() {
        // Interior spaces are not RFC 4648 base32 characters — must return a
        // typed TotpGenerationFailed error without panicking.
        let secret = SecretString::from("OBWG C2LO FVZX I4TJ NZTS 243F MNZG K5BN".to_string());
        let err = generate_totp_code(&secret).expect_err("spaces inside base32 must fail");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { ref reason } if !reason.is_empty()),
            "expected TotpGenerationFailed with non-empty reason, got: {err}"
        );
    }

    #[test]
    fn test_totp_secret_with_leading_trailing_whitespace() {
        // Leading/trailing whitespace is not valid base32 unless trimmed upstream.
        let secret = SecretString::from("  OBWGC2LOFVZXI4TJNZTS243FMNZGK5BN  ".to_string());
        let err = generate_totp_code(&secret).expect_err("surrounding whitespace must fail");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { ref reason } if !reason.is_empty()),
            "expected TotpGenerationFailed with non-empty reason, got: {err}"
        );
    }

    #[test]
    fn test_totp_secret_with_lowercase_base32() {
        // totp-rs 6.x enforces uppercase RFC 4648 base32: lowercase secrets
        // must fail cleanly with TotpGenerationFailed while the uppercase
        // equivalent produces a valid 6-digit code.
        let lower = SecretString::from("obwgc2lofvzxi4tjnzts243fmnzgk5bn".to_string());
        let err = generate_totp_code_at_unix_time(&lower, 1_700_000_000)
            .expect_err("lowercase base32 must be rejected by strict decoder");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { ref reason } if reason.contains("invalid base32")),
            "expected TotpGenerationFailed(invalid base32), got: {err}"
        );
        let upper = SecretString::from(TEST_TOTP_SECRET.to_string());
        let upper_code =
            generate_totp_code_at_unix_time(&upper, 1_700_000_000).expect("uppercase base32");
        assert_eq!(upper_code.len(), TOTP_DIGITS);
        assert!(upper_code.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_totp_short_secret_produces_code_or_error() {
        // A very short base32 string (8 chars = 40 bits) is rejected by the
        // 128-bit minimum key length check in totp-rs.
        let secret = SecretString::from("MFRGGZDF".to_string());
        let err = generate_totp_code(&secret).expect_err("40-bit secret must be rejected");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { ref reason } if !reason.is_empty()),
            "expected TotpGenerationFailed, got: {err}"
        );
    }

    #[test]
    fn test_totp_single_char_secret_returns_error() {
        // A single character base32 string — too short / invalid for TOTP.
        let secret = SecretString::from("A".to_string());
        let err = generate_totp_code(&secret).expect_err("single-char secret must fail");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { ref reason } if !reason.is_empty()),
            "expected TotpGenerationFailed, got: {err}"
        );
    }

    #[test]
    fn test_totp_with_padding_chars() {
        // Short padded base32 (8 data chars = 40 bits) must be rejected cleanly
        // with TotpGenerationFailed rather than panicking.
        let secret = SecretString::from("OBWGC2LO======".to_string());
        let err = generate_totp_code(&secret).expect_err("short padded secret must fail");
        assert!(
            matches!(err, ApplicationError::TotpGenerationFailed { ref reason } if !reason.is_empty()),
            "expected TotpGenerationFailed, got: {err}"
        );
    }

    #[test]
    fn test_totp_max_length_secret_no_panic() {
        // Very long valid base32 secret (256 chars = 1280 bits) must generate a
        // valid 6-digit numeric TOTP code.
        let long_secret = "OBWGC2LOFVZXI4TJ".repeat(16);
        let secret = SecretString::from(long_secret);
        let code = generate_totp_code(&secret).expect("long valid base32 must succeed");
        assert_eq!(code.len(), TOTP_DIGITS);
        assert!(
            code.chars().all(|c| c.is_ascii_digit()),
            "expected 6 ASCII digits, got: {code}"
        );
    }

    #[test]
    fn test_totp_invalid_base32_char_8_returns_error() {
        // '8' is not a valid base32 character (base32 uses A-Z and 2-7).
        let secret = SecretString::from("88888888".to_string());
        let result = generate_totp_code(&secret);
        assert!(
            result.is_err(),
            "'8' is not valid base32, should return error"
        );
    }

    #[test]
    fn test_totp_error_variant_is_totp_generation_failed() {
        let secret = SecretString::from("!!!invalid!!!".to_string());
        let result = generate_totp_code(&secret);
        match result {
            Err(ApplicationError::TotpGenerationFailed { reason }) => {
                assert!(!reason.is_empty(), "error reason should not be empty");
            }
            Err(other) => panic!("expected TotpGenerationFailed, got: {other}"),
            Ok(_) => panic!("expected error for invalid secret"),
        }
    }

    // -----------------------------------------------------------------------
    // Pinned known-answer tests (KAT)
    //
    // Every other test in this module asserts SHAPE only ("6 digits, numeric,
    // does not panic"). Shape tests cannot see an algorithm change — a swap to
    // SHA-256, a different time step, or a broken dynamic truncation all still
    // produce "6 numeric digits". The tests below pin EXACT code values for
    // FIXED (secret, timestamp) pairs, so any such change fails the build.
    // -----------------------------------------------------------------------

    /// The RFC 6238 Appendix B seed: ASCII "12345678901234567890" (20 bytes),
    /// base32-encoded. Verified against the raw ASCII bytes by
    /// `test_rfc6238_seed_base32_literal_decodes_to_the_ascii_seed`.
    const RFC6238_SHA1_SEED_BASE32: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    /// The official RFC 6238 Appendix B SHA-1 vectors: (unix seconds, 8-digit code).
    const RFC6238_SHA1_VECTORS: [(u64, &str); 6] = [
        (59, "94287082"),
        (1_111_111_109, "07081804"),
        (1_111_111_111, "14050471"),
        (1_234_567_890, "89005924"),
        (2_000_000_000, "69279037"),
        (20_000_000_000, "65353130"),
    ];

    #[test]
    fn test_rfc6238_seed_base32_literal_decodes_to_the_ascii_seed() {
        // Self-verifies the constant above: a typo in the base32 literal would
        // silently move every KAT below onto a different secret.
        let decoded = TotpSecret::try_from_base32(RFC6238_SHA1_SEED_BASE32)
            .expect("RFC 6238 seed must be valid base32");
        assert_eq!(
            decoded.as_bytes(),
            b"12345678901234567890",
            "RFC6238_SHA1_SEED_BASE32 must decode to the RFC 6238 Appendix B ASCII seed"
        );
    }

    #[test]
    fn test_rfc6238_sha1_official_eight_digit_vectors_are_exact() {
        // Pins the underlying algorithm (HMAC-SHA1 counter, dynamic truncation,
        // zero-padded formatting) against the published RFC 6238 answers,
        // independently of the 6-digit choice this crate ships with.
        let secret = TotpSecret::try_from_base32(RFC6238_SHA1_SEED_BASE32)
            .expect("RFC 6238 seed must be valid base32");
        let totp = TotpBuilder::new()
            .with_algorithm(Algorithm::SHA1)
            .with_digits(8)
            .with_skew(u16::from(TOTP_SKEW))
            .with_step_duration(TOTP_PERIOD_SECS)
            .with_secret(secret)
            .with_issuer(Some("tickvault"))
            .with_account_name("dhan-auth")
            .build()
            .expect("RFC 6238 parameters must build");

        for (unix_secs, expected) in RFC6238_SHA1_VECTORS {
            assert_eq!(
                totp.generate(unix_secs).to_string(),
                expected,
                "RFC 6238 SHA-1 vector at t={unix_secs} must be exactly {expected}"
            );
        }
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_matches_rfc6238_truncated_to_six_digits() {
        // The SAME official vectors through the REAL production path.
        // Truncation is `value % 10^digits`, and 10^6 divides 10^8, so the
        // 6-digit code is exactly the last 6 digits of the official 8-digit
        // answer (zero-padded) — see the t=1234567890 row.
        let secret = SecretString::from(RFC6238_SHA1_SEED_BASE32.to_string());

        let expected_six: [(u64, &str); 6] = [
            (59, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
            (20_000_000_000, "353130"),
        ];

        for ((unix_secs, expected), (vec_secs, eight)) in
            expected_six.into_iter().zip(RFC6238_SHA1_VECTORS)
        {
            assert_eq!(unix_secs, vec_secs, "KAT tables must stay aligned");
            assert_eq!(
                expected,
                &eight[2..],
                "the 6-digit expectation must be the last 6 digits of the official 8-digit answer"
            );

            let code = generate_totp_code_at_unix_time(&secret, unix_secs)
                .expect("RFC 6238 seed must produce a code");
            assert_eq!(
                code, expected,
                "generate_totp_code_at_unix_time at t={unix_secs} must be exactly {expected}"
            );
        }
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_pins_our_own_secret_vectors() {
        // Our own 6-digit / 30-second golden vectors on the module's test
        // secret, on and around 30-second step boundaries.
        let secret = SecretString::from(TEST_TOTP_SECRET.to_string());

        // Timestamps are 30-second-STEP-ALIGNED where noted, so the pairs
        // (aligned, aligned+29) provably sit inside one step.
        let timestamps: [u64; 6] = [0, 29, 30, 59, 1_700_000_010, 1_700_000_040];
        let expected: [&str; 6] = [
            "379080", // t=0        step 0
            "379080", // t=29       step 0 — same code, proves the step window
            "514961", // t=30       step 1
            "514961", // t=59       step 1 — same code
            "878957", // t=1700000010 step 56666667 (30-aligned)
            "502753", // t=1700000040 step 56666668
        ];

        let actual: Vec<String> = timestamps
            .into_iter()
            .map(|t| {
                generate_totp_code_at_unix_time(&secret, t)
                    .expect("valid base32 secret must produce a code")
            })
            .collect();

        assert_eq!(
            actual, expected,
            "pinned codes for timestamps {timestamps:?} must match exactly"
        );
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_is_constant_within_a_step_and_changes_across_it() {
        // Pins the 30-second step boundary itself: a change to TOTP_PERIOD_SECS
        // (or to the counter derivation) moves these equalities.
        let secret = SecretString::from(TEST_TOTP_SECRET.to_string());
        let step = TOTP_PERIOD_SECS;

        let first =
            generate_totp_code_at_unix_time(&secret, 1_700_000_010).expect("should generate code");
        let same_step = generate_totp_code_at_unix_time(&secret, 1_700_000_010 + step - 1)
            .expect("should generate code");
        let next_step = generate_totp_code_at_unix_time(&secret, 1_700_000_010 + step)
            .expect("should generate code");

        assert_eq!(first, same_step, "codes must be constant within one step");
        assert_ne!(first, next_step, "codes must change across a step boundary");
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_rejects_invalid_base32() {
        // The typed-error contract survives on the time-injected seam too.
        let secret = SecretString::from("!!!not-valid-base32!!!".to_string());
        match generate_totp_code_at_unix_time(&secret, 59) {
            Err(ApplicationError::TotpGenerationFailed { reason }) => {
                assert!(reason.contains("invalid base32"), "got: {reason}");
            }
            Err(other) => panic!("expected TotpGenerationFailed, got: {other}"),
            Ok(code) => panic!("expected error for invalid base32, got: {code}"),
        }
    }

    #[test]
    fn test_generate_totp_code_at_unix_time_rejects_too_short_secret() {
        // A well-formed base32 string under 128 bits must be REFUSED by the
        // builder as a typed error — never a panic.
        let secret = SecretString::from("MFRGGZDF".to_string());
        match generate_totp_code_at_unix_time(&secret, 59) {
            Err(ApplicationError::TotpGenerationFailed { reason }) => {
                assert!(
                    reason.contains("TOTP initialization failed"),
                    "a short secret must fail at builder validation, got: {reason}"
                );
            }
            Err(other) => panic!("expected TotpGenerationFailed, got: {other}"),
            Ok(code) => panic!("expected error for a 40-bit secret, got: {code}"),
        }
    }

    #[test]
    fn test_generate_totp_code_uses_current_clock_and_matches_the_time_injected_seam() {
        // Proves the public wrapper is the same computation as the pinned seam,
        // just fed by the system clock.
        let secret = SecretString::from(TEST_TOTP_SECRET.to_string());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("test host clock must be after the unix epoch")
            .as_secs();

        let via_public = generate_totp_code(&secret).expect("should generate code");
        let via_seam = generate_totp_code_at_unix_time(&secret, now).expect("should generate code");

        // Equal unless the call straddled a step boundary; re-derive in that case.
        if via_public != via_seam {
            let later = generate_totp_code_at_unix_time(&secret, now + TOTP_PERIOD_SECS)
                .expect("should generate code");
            assert!(
                via_public == later || via_public == via_seam,
                "public wrapper must match the seam for the current or adjacent step"
            );
        }
    }
}
