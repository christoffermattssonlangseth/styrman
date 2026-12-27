//! Pairing codes and device tokens.
//!
//! - `styr pair` asks for a one-time code (10 chars, ~49 bits, 5 minutes). It travels
//!   in the QR link; it is useless once redeemed or expired, and 10 wrong guesses
//!   invalidate every outstanding code.
//! - Redeeming it at `POST /v1/pair` mints a device token `sd1.<device-id>.<secret>`
//!   (256-bit secret). Only SHA-256(secret) is stored; checks are constant-time.
//! - After pairing, the token travels only in the `Authorization` header.

use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use styr_core::event::{TimestampMs, now_ms};
use subtle::ConstantTimeEq;

pub const CODE_TTL_MS: i64 = 5 * 60 * 1000;
pub const MAX_FAILURES: u32 = 10;
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 10;
const TOKEN_PREFIX: &str = "sd1";

#[derive(Default)]
pub struct Auth {
    state: Mutex<PairState>,
}

#[derive(Default)]
struct PairState {
    codes: HashMap<String, PairCode>,
    reauth: HashMap<String, ReauthCode>,
    /// One-time codes for other apps (`/v1/app/pair`, docs/apps.md).
    app_codes: HashMap<String, AppCode>,
    failures: u32,
    /// Wrong app codes: apart from `failures`, so an app never costs a phone its code.
    app_failures: u32,
}

/// What an app pairing code was issued for: the app, its folder, the PKCE
/// challenge (None: printed by `styr pair --app` without one), and the person who
/// allowed it (team mode).
#[derive(Clone, Debug)]
pub(crate) struct AppCode {
    pub app: String,
    pub dir: std::path::PathBuf,
    pub challenge: Option<String>,
    pub person: Option<String>,
    pub expires_ms: i64,
}

#[derive(Clone)]
pub(crate) struct PairCode {
    pub expires_ms: i64,
    pub person: Option<String>,
    pub nonce: Option<String>,
}

pub(crate) struct ReauthCode {
    pub nonce: String,
    pub expires_ms: i64,
    pub generation: i64,
}

/// Uppercase, drop spaces and dashes (people retype codes).
pub fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

impl Auth {
    pub fn new_code(&self) -> (String, TimestampMs) {
        self.new_code_for_person(None)
    }

    pub fn new_code_for_person(&self, person_id: Option<String>) -> (String, TimestampMs) {
        self.issue_pairing(person_id, false)
    }

    pub(crate) fn issue_pairing(&self, person: Option<String>, sign_in: bool) -> (String, i64) {
        let code = random_code();
        let expires = now_ms() + CODE_TTL_MS;
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.codes.retain(|_, entry| entry.expires_ms > now_ms());
        st.codes.insert(
            code.clone(),
            PairCode {
                expires_ms: expires,
                person,
                nonce: sign_in.then(new_secret),
            },
        );
        (code, expires)
    }

    /// Consume a code. True exactly once per valid, unexpired code.
    pub fn redeem(&self, code: &str) -> bool {
        self.redeem_with_person(code).is_some()
    }

    /// Consume a code, returning `Some(person_id)` on success or `None` if invalid/expired.
    pub fn redeem_with_person(&self, code: &str) -> Option<Option<String>> {
        let entry = self.pairing(code, true)?;
        entry.nonce.is_none().then_some(entry.person)
    }

    pub(crate) fn pairing(&self, code: &str, consume: bool) -> Option<PairCode> {
        let code = normalize_code(code);
        let now = now_ms();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.codes.retain(|_, entry| entry.expires_ms > now);
        // Compare against every live code in constant time per comparison.
        let hit = st
            .codes
            .keys()
            .find(|k| k.len() == code.len() && bool::from(k.as_bytes().ct_eq(code.as_bytes())))
            .cloned();
        match hit {
            Some(k) => {
                if consume {
                    st.failures = 0;
                    st.codes.remove(&k)
                } else {
                    st.codes.get(&k).cloned()
                }
            }
            None => {
                st.failures += 1;
                if st.failures >= MAX_FAILURES {
                    tracing::warn!("too many failed pairing attempts; all pairing codes revoked");
                    st.codes.clear();
                    st.failures = 0;
                }
                None
            }
        }
    }

    /// A one-time app pairing code (`APP_CODE_TTL_MS`, single use).
    pub(crate) fn issue_app_code(&self, mut entry: AppCode) -> (String, i64) {
        let code = random_code();
        let now = now_ms();
        entry.expires_ms = now + styr_core::app_api::APP_CODE_TTL_MS;
        let expires = entry.expires_ms;
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.app_codes.retain(|_, e| e.expires_ms > now);
        st.app_codes.insert(code.clone(), entry);
        (code, expires)
    }

    /// Consume an app code: once, unexpired. `MAX_FAILURES` misses wipe every
    /// outstanding app code (phone codes have their own count).
    pub(crate) fn redeem_app_code(&self, code: &str) -> Option<AppCode> {
        let code = normalize_code(code);
        let now = now_ms();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.app_codes.retain(|_, e| e.expires_ms > now);
        let hit = st
            .app_codes
            .keys()
            .find(|k| k.len() == code.len() && bool::from(k.as_bytes().ct_eq(code.as_bytes())))
            .cloned();
        match hit {
            Some(k) => {
                st.app_failures = 0;
                st.app_codes.remove(&k)
            }
            None => {
                st.app_failures += 1;
                if st.app_failures >= MAX_FAILURES {
                    tracing::warn!("too many failed app pairing attempts; all app codes revoked");
                    st.app_codes.clear();
                    st.app_failures = 0;
                }
                None
            }
        }
    }

    pub(crate) fn issue_reauth(&self, device: &str, generation: i64) -> (String, i64) {
        let nonce = new_secret();
        let now = now_ms();
        let expires_ms = now + CODE_TTL_MS;
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.reauth.retain(|_, entry| entry.expires_ms > now);
        st.reauth.insert(
            device.to_owned(),
            ReauthCode {
                nonce: nonce.clone(),
                expires_ms,
                generation,
            },
        );
        (nonce, expires_ms)
    }

    pub(crate) fn redeem_reauth(&self, device: &str) -> Option<ReauthCode> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reauth
            .remove(device)
            .filter(|entry| entry.expires_ms > now_ms())
    }
}

fn random_code() -> String {
    let bytes: [u8; CODE_LEN] = rand::random();
    bytes
        .iter()
        .map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

/// PKCE (S256): base64url-no-pad(SHA-256(verifier)) equals `challenge`, compared in
/// constant time. Verifiers are 43 to 128 characters (RFC 7636).
pub fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    if !(43..=128).contains(&verifier.len()) {
        return false;
    }
    let computed = pkce_challenge(verifier);
    let challenge = challenge.trim_end_matches('=');
    computed.len() == challenge.len() && bool::from(computed.as_bytes().ct_eq(challenge.as_bytes()))
}

/// The S256 challenge for a PKCE verifier: base64url-no-pad(SHA-256(verifier)).
pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// An app token `sa1.<id>.<secret>` → (id, secret). Never a phone token.
pub fn parse_app_token(token: &str) -> Option<(&str, &str)> {
    let mut it = token.splitn(3, '.');
    let (p, id, secret) = (it.next()?, it.next()?, it.next()?);
    (p == styr_core::app_api::APP_TOKEN_PREFIX && !id.is_empty() && !secret.is_empty())
        .then_some((id, secret))
}

pub fn make_app_token(id: &str, secret: &str) -> String {
    format!("{}.{id}.{secret}", styr_core::app_api::APP_TOKEN_PREFIX)
}

pub fn new_secret() -> String {
    let bytes: [u8; 32] = rand::random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn hash_secret(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

pub fn make_token(device_id: &str, secret: &str) -> String {
    format!("{TOKEN_PREFIX}.{device_id}.{secret}")
}

/// `sd1.<id>.<secret>` → (id, secret).
pub fn parse_token(token: &str) -> Option<(&str, &str)> {
    let mut it = token.splitn(3, '.');
    let (p, id, secret) = (it.next()?, it.next()?, it.next()?);
    (p == TOKEN_PREFIX && !id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

pub fn secret_matches(secret: &str, stored_hash: &[u8]) -> bool {
    let h = hash_secret(secret);
    h.len() == stored_hash.len() && bool::from(h.as_slice().ct_eq(stored_hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_one_time_and_forgiving_about_format() {
        let a = Auth::default();
        let (code, exp) = a.new_code();
        assert_eq!(code.len(), CODE_LEN);
        assert!(exp > now_ms());
        let typed = format!("{}-{} ", code[..5].to_lowercase(), &code[5..]);
        assert!(a.redeem(&typed));
        assert!(!a.redeem(&code), "second use fails");
    }

    #[test]
    fn too_many_failures_revoke_outstanding_codes() {
        let a = Auth::default();
        let (code, _) = a.new_code();
        for _ in 0..MAX_FAILURES {
            assert!(!a.redeem("WRONGWRONG"));
        }
        assert!(!a.redeem(&code), "brute force wiped the live code");
    }

    #[test]
    fn app_codes_are_one_time_and_tokens_never_pass_as_phone_tokens() {
        let a = Auth::default();
        let entry = AppCode {
            app: "lunta".into(),
            dir: "/tmp/x".into(),
            challenge: None,
            person: None,
            expires_ms: 0,
        };
        let (code, exp) = a.issue_app_code(entry);
        assert!(exp > now_ms());
        assert!(!a.redeem(&code), "an app code is no phone code");
        assert!(a.redeem_app_code(&code).is_some());
        assert!(a.redeem_app_code(&code).is_none(), "second use fails");
        let token = make_app_token("01APP", "secret");
        assert_eq!(parse_token(&token), None);
        assert_eq!(parse_app_token(&token), Some(("01APP", "secret")));
        assert_eq!(parse_app_token(&make_token("01DEV", "s")), None);
    }

    #[test]
    fn wrong_app_codes_leave_phone_codes_alone() {
        let a = Auth::default();
        let (phone, _) = a.issue_pairing(None, false);
        let entry = AppCode {
            app: "lunta".into(),
            dir: "/tmp/x".into(),
            challenge: None,
            person: None,
            expires_ms: 0,
        };
        let (app, _) = a.issue_app_code(entry);
        for _ in 0..MAX_FAILURES {
            assert!(a.redeem_app_code("WRONGWRONG").is_none());
        }
        assert!(a.redeem_app_code(&app).is_none(), "brute force wiped the app code");
        assert!(a.redeem(&phone), "the phone's code still works");
    }

    #[test]
    fn expired_app_codes_fail() {
        let a = Auth::default();
        let entry = AppCode {
            app: "lunta".into(),
            dir: "/tmp/x".into(),
            challenge: None,
            person: None,
            expires_ms: 0,
        };
        let (code, _) = a.issue_app_code(entry);
        a.state.lock().unwrap().app_codes.get_mut(&code).unwrap().expires_ms = now_ms() - 1;
        assert!(a.redeem_app_code(&code).is_none(), "expired");
    }

    #[test]
    fn pkce_s256() {
        // RFC 7636 appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(pkce_matches(verifier, challenge));
        assert!(!pkce_matches(verifier, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cN"));
        assert!(!pkce_matches("short", challenge));
    }

    #[test]
    fn tokens_roundtrip_and_verify() {
        let secret = new_secret();
        assert!(secret.len() >= 43);
        let token = make_token("01DEVICE", &secret);
        assert_eq!(parse_token(&token), Some(("01DEVICE", secret.as_str())));
        assert!(secret_matches(&secret, &hash_secret(&secret)));
        assert!(!secret_matches("nope", &hash_secret(&secret)));
        assert_eq!(parse_token("sd1.only"), None);
        assert_eq!(parse_token("xx1.a.b"), None);
    }
}
