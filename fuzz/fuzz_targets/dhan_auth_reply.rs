//! Fuzz target: what Dhan's login answers (`generateAccessToken`,
//! `RenewToken`) and the shared token read from the parameter store.
//!
//! Properties beyond "no panic":
//!
//! * a login reply that parses always gives a token that ends after now and
//!   at most 48 hours from now, whatever its `expiryTime` holds;
//! * an expiry read out of a token needs exactly three parts.

#![no_main]

use libfuzzer_sys::fuzz_target;
use tickvault_core::auth::types::{DhanGenerateTokenResponse, TokenState, jwt_exp_epoch_seconds};

/// Real replies are under 4 KiB.
const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if jwt_exp_epoch_seconds(text).is_some() {
        assert_eq!(text.split('.').count(), 3);
    }

    // The input as a whole reply, and as the expiry of a good one.
    let whole = serde_json::from_str::<DhanGenerateTokenResponse>(text).ok();
    let expiry = serde_json::from_str::<serde_json::Value>(text)
        .unwrap_or_else(|_| serde_json::Value::String(text.to_owned()));
    let good = DhanGenerateTokenResponse {
        dhan_client_id: "1".to_owned(),
        access_token: "t".to_owned(),
        expiry_time: expiry,
    };
    for reply in whole.iter().chain(std::iter::once(&good)) {
        let state = TokenState::from_generate_response(reply);
        let life = state.expires_at() - state.issued_at();
        assert!(state.expires_at() > state.issued_at(), "{life}");
        assert!(
            life.num_seconds() <= TokenState::MAX_ACCEPTED_TOKEN_EXPIRY_HOURS * 3_600,
            "{life}"
        );
    }
});
