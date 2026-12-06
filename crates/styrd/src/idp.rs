//! OIDC ID-token verification for Google and Microsoft Entra ID (v2.0), plus a
//! small `Cache-Control`-aware JWKS cache.
//!
//! Pure verification (`verify`) does no I/O; `JwksCache` fetches JWKS over HTTPS
//! and fails closed on any fetch or verification error.

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

pub use jsonwebtoken::jwk::JwkSet as Jwks;

pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
pub const MICROSOFT_JWKS_URL: &str = "https://login.microsoftonline.com/common/discovery/v2.0/keys";

/// Personal Microsoft account tenant ("consumers"). Rejected unless explicitly
/// allowed in a future release.
// TODO: allow personal Microsoft accounts when explicitly configured.
pub(crate) const MICROSOFT_PERSONAL_TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

const LEEWAY_SECS: i64 = 120;
const DEFAULT_JWKS_TTL: Duration = Duration::from_secs(3600);
const MIN_JWKS_TTL: Duration = Duration::from_secs(60);
const MAX_JWKS_TTL: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Google,
    Microsoft,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Google => "google",
            Provider::Microsoft => "microsoft",
        }
    }

    pub fn jwks_url(self) -> &'static str {
        match self {
            Provider::Google => GOOGLE_JWKS_URL,
            Provider::Microsoft => MICROSOFT_JWKS_URL,
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "google" => Ok(Provider::Google),
            "microsoft" => Ok(Provider::Microsoft),
            other => Err(format!(
                "unknown identity provider '{other}' (expected google or microsoft)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub provider: Provider,
    /// Google: `sub`; Microsoft: `"<tid>:<oid>"`.
    pub subject: String,
    /// Lowercased email when present.
    pub email: Option<String>,
    pub email_verified: bool,
    /// Google: `hd` (Workspace domain); Microsoft: `tid` (Entra tenant ID).
    pub org: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expect {
    pub client_ids: Vec<String>,
    pub nonce: String,
    pub allow_microsoft_personal: bool,
    /// Current Unix timestamp in seconds.
    pub now: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdpError {
    #[error("invalid token header: {0}")]
    InvalidHeader(String),
    #[error("unsupported signing algorithm: {0}")]
    UnsupportedAlgorithm(String),
    #[error("token header is missing kid")]
    MissingKid,
    #[error("unknown signing key id: {0}")]
    UnknownKid(String),
    #[error("invalid signing key: {0}")]
    InvalidKey(String),
    #[error("invalid token: {0}")]
    InvalidToken(String),
    #[error("invalid issuer: {0}")]
    InvalidIssuer(String),
    #[error("token audience does not match any allowed client id")]
    InvalidAudience,
    #[error("token nonce mismatch")]
    InvalidNonce,
    #[error("token has expired")]
    TokenExpired,
    #[error("token is not yet valid")]
    TokenNotYetValid,
    #[error("personal Microsoft accounts are not allowed")]
    PersonalAccountNotAllowed,
    #[error("token is missing required claim: {0}")]
    MissingClaim(&'static str),
    #[error("could not fetch JWKS: {0}")]
    JwksFetch(String),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    fn contains_any(&self, allowed: &[String]) -> bool {
        match self {
            Audience::One(a) => allowed.iter().any(|c| c == a),
            Audience::Many(list) => list.iter().any(|a| allowed.iter().any(|c| c == a)),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum BoolClaim {
    Bool(bool),
    String(String),
}

impl BoolClaim {
    fn as_bool(&self) -> bool {
        match self {
            BoolClaim::Bool(b) => *b,
            BoolClaim::String(s) => s.eq_ignore_ascii_case("true"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawClaims {
    iss: Option<String>,
    aud: Option<Audience>,
    sub: Option<String>,
    exp: Option<i64>,
    nbf: Option<i64>,
    iat: Option<i64>,
    nonce: Option<String>,
    email: Option<String>,
    email_verified: Option<BoolClaim>,
    hd: Option<String>,
    tid: Option<String>,
    oid: Option<String>,
    preferred_username: Option<String>,
    name: Option<String>,
}

fn clean_opt(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn clean_lower(s: Option<String>) -> Option<String> {
    clean_opt(s).map(|v| v.to_ascii_lowercase())
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Verify an OIDC ID token against `jwks` and `expect`.
///
/// Enforces RS256 only (rejects `none` and `HS*`), signature by `kid`, provider
/// issuer rules, audience membership in `expect.client_ids`, `exp`/`nbf`/`iat`
/// with 120 s leeway against `expect.now`, and exact `nonce` equality.
pub fn verify(
    provider: Provider,
    id_token: &str,
    jwks: &JwkSet,
    expect: &Expect,
) -> Result<Identity, IdpError> {
    let header = decode_header(id_token).map_err(|e| IdpError::InvalidHeader(e.to_string()))?;
    if header.alg != Algorithm::RS256 {
        return Err(IdpError::UnsupportedAlgorithm(format!("{:?}", header.alg)));
    }
    let kid = header
        .kid
        .as_deref()
        .filter(|k| !k.is_empty())
        .ok_or(IdpError::MissingKid)?;
    let jwk = jwks
        .find(kid)
        .ok_or_else(|| IdpError::UnknownKid(kid.to_owned()))?;
    let key = DecodingKey::from_jwk(jwk).map_err(|e| IdpError::InvalidKey(e.to_string()))?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.validate_aud = false;
    validation.required_spec_claims.clear();

    let claims = decode::<RawClaims>(id_token, &key, &validation)
        .map_err(|e| IdpError::InvalidToken(e.to_string()))?
        .claims;

    // Timestamps (120 s leeway against expect.now).
    let exp = claims.exp.ok_or(IdpError::MissingClaim("exp"))?;
    if expect.now > exp.saturating_add(LEEWAY_SECS) {
        return Err(IdpError::TokenExpired);
    }
    if let Some(nbf) = claims.nbf
        && expect.now < nbf.saturating_sub(LEEWAY_SECS)
    {
        return Err(IdpError::TokenNotYetValid);
    }
    if let Some(iat) = claims.iat
        && expect.now < iat.saturating_sub(LEEWAY_SECS)
    {
        return Err(IdpError::TokenNotYetValid);
    }

    // Audience.
    let aud = claims.aud.as_ref().ok_or(IdpError::InvalidAudience)?;
    if expect.client_ids.is_empty() || !aud.contains_any(&expect.client_ids) {
        return Err(IdpError::InvalidAudience);
    }

    // Nonce.
    if expect.nonce.is_empty() {
        return Err(IdpError::InvalidNonce);
    }
    let nonce = claims.nonce.as_deref().ok_or(IdpError::InvalidNonce)?;
    if !ct_eq_str(nonce, &expect.nonce) {
        return Err(IdpError::InvalidNonce);
    }

    let iss = claims.iss.as_deref().ok_or(IdpError::MissingClaim("iss"))?;
    let name = clean_opt(claims.name);

    match provider {
        Provider::Google => {
            if iss != "https://accounts.google.com" && iss != "accounts.google.com" {
                return Err(IdpError::InvalidIssuer(iss.to_owned()));
            }
            let subject = clean_opt(claims.sub).ok_or(IdpError::MissingClaim("sub"))?;
            let email = clean_lower(claims.email);
            let email_verified = claims
                .email_verified
                .as_ref()
                .is_some_and(BoolClaim::as_bool);
            let org = clean_lower(claims.hd);
            Ok(Identity {
                provider,
                subject,
                email,
                email_verified,
                org,
                name,
            })
        }
        Provider::Microsoft => {
            let tid = clean_lower(claims.tid).ok_or(IdpError::MissingClaim("tid"))?;
            if tid == MICROSOFT_PERSONAL_TENANT && !expect.allow_microsoft_personal {
                return Err(IdpError::PersonalAccountNotAllowed);
            }
            let expected_iss = format!("https://login.microsoftonline.com/{tid}/v2.0");
            if iss != expected_iss {
                return Err(IdpError::InvalidIssuer(iss.to_owned()));
            }
            let oid = if tid == MICROSOFT_PERSONAL_TENANT {
                clean_opt(claims.oid).or_else(|| clean_opt(claims.sub))
            } else {
                clean_opt(claims.oid)
            }
            .ok_or(IdpError::MissingClaim("oid"))?;
            let email =
                clean_lower(claims.email).or_else(|| clean_lower(claims.preferred_username));
            Ok(Identity {
                provider,
                subject: format!("{tid}:{oid}"),
                email,
                // Entra ID does not guarantee email verification; callers must
                // scope trust to an allowed tenant (`org`).
                email_verified: false,
                org: Some(tid),
                name,
            })
        }
    }
}

/// Parse `max-age=<seconds>` from an HTTP `Cache-Control` header, defaulting to 1 h.
pub fn parse_max_age(cache_control: Option<&str>) -> Duration {
    let Some(header) = cache_control else {
        return DEFAULT_JWKS_TTL;
    };
    for part in header.split(',') {
        let part = part.trim();
        if let Some(val) = part
            .strip_prefix("max-age=")
            .or_else(|| part.strip_prefix("MAX-AGE="))
            && let Ok(secs) = val.trim().parse::<u64>()
        {
            return Duration::from_secs(secs).clamp(MIN_JWKS_TTL, MAX_JWKS_TTL);
        }
    }
    DEFAULT_JWKS_TTL
}

struct CachedJwks {
    jwks: JwkSet,
    expires_at: Instant,
}

/// Caches Google and Microsoft JWKS documents in memory by `Cache-Control: max-age`
/// (default 1 h), refetching once on an unknown `kid`.
pub struct JwksCache {
    client: reqwest::Client,
    entries: Mutex<HashMap<Provider, CachedJwks>>,
}

impl Default for JwksCache {
    fn default() -> Self {
        Self::new()
    }
}

impl JwksCache {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            client,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Verify `id_token` using cached JWKS, refetching once if `kid` is unknown.
    /// Fails closed on any network or parse error.
    pub async fn verify_with(
        &self,
        provider: Provider,
        id_token: &str,
        expect: &Expect,
    ) -> Result<Identity, IdpError> {
        self.verify_with_fetcher(provider, id_token, expect, |p| self.fetch_http(p))
            .await
    }

    async fn verify_with_fetcher<F, Fut>(
        &self,
        provider: Provider,
        id_token: &str,
        expect: &Expect,
        fetch: F,
    ) -> Result<Identity, IdpError>
    where
        F: Fn(Provider) -> Fut,
        Fut: std::future::Future<Output = Result<(JwkSet, Duration), IdpError>>,
    {
        let (jwks, from_cache) = self.get_or_fetch(provider, false, &fetch).await?;
        match verify(provider, id_token, &jwks, expect) {
            Ok(id) => Ok(id),
            Err(IdpError::UnknownKid(_)) if from_cache => {
                let (fresh, _) = self.get_or_fetch(provider, true, &fetch).await?;
                verify(provider, id_token, &fresh, expect)
            }
            Err(e) => Err(e),
        }
    }

    async fn get_or_fetch<F, Fut>(
        &self,
        provider: Provider,
        force_refresh: bool,
        fetch: &F,
    ) -> Result<(JwkSet, bool), IdpError>
    where
        F: Fn(Provider) -> Fut,
        Fut: std::future::Future<Output = Result<(JwkSet, Duration), IdpError>>,
    {
        if !force_refresh {
            let guard = self.entries.lock().await;
            if let Some(entry) = guard.get(&provider)
                && Instant::now() < entry.expires_at
            {
                return Ok((entry.jwks.clone(), true));
            }
        }
        let (jwks, ttl) = fetch(provider).await?;
        let mut guard = self.entries.lock().await;
        guard.insert(
            provider,
            CachedJwks {
                jwks: jwks.clone(),
                expires_at: Instant::now() + ttl,
            },
        );
        Ok((jwks, false))
    }

    async fn fetch_http(&self, provider: Provider) -> Result<(JwkSet, Duration), IdpError> {
        let resp = self
            .client
            .get(provider.jwks_url())
            .send()
            .await
            .map_err(|e| IdpError::JwksFetch(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(IdpError::JwksFetch(format!("HTTP {}", resp.status())));
        }
        let ttl = parse_max_age(
            resp.headers()
                .get(reqwest::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
        );
        let jwks = resp
            .json::<JwkSet>()
            .await
            .map_err(|e| IdpError::JwksFetch(e.to_string()))?;
        Ok((jwks, ttl))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Throwaway 2048-bit RSA keys generated exclusively for unit tests.
    const KEY1_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\n\
MIIEpQIBAAKCAQEAqhcVAd3u2ZspGysNXUL9y6UcuCvquZbZ9q9/7MxZWQ/QhdTP\n\
XYm0YJvblRuQN3+4T1MnPUk03hspja4o02A/3AHC9NQI3yJSMdxo35Id1/Z79E/l\n\
FrBmPKbqIj1tnuF1r4mKGaEHqh5MXiZabUS71HUZemCYAKeqrhRsvCUMFLTsVD4h\n\
zWkq0qBeR5OfsNdKgzTf9x8C2SQH08WUMv7PJlmGRjsfwjtP2rK7AI7mYZdGsjYH\n\
uOOzigxgRW/Qas8H/s/6k0ONwrP0pOhmN8mKlMqmNi+i4eYXsKv4oQjEve7VJPz6\n\
+jaXsyF6wGk4Xt60rIR0BWgf71LfBwJcMoAU9wIDAQABAoIBAQCdoJyASWtz0L5s\n\
hh5xgobvdgnCiDiUW7+NRKFaExruVaCalljCR76ZFXeOnKevNzbYlKg1vKU4/JUq\n\
zu7YzUcBHcTN3b6HAyiHOssZ/jCYFr5S8MPOnhVxOgKbTrBLYIgO8HjCPaB7wG5n\n\
hkWhI+SqBQdiiSf0221qvFT0m6SxfmMNkvpfjzES9Zed5sMxCDrb1Eyws7VneRFd\n\
6C/HvwaOyKPkDWO6GZLB/RNMKQIQg+kGkmgThXcDEbrfk97GwXjx/N28sxR9I0Ul\n\
1nlZmaM1Mm3yGQtHpqCNwxvPAttMt7o1QFqU+R2dIZgAhaQhESG4z5CLZMC8AngK\n\
ozxwyRcxAoGBANC3D1SLruiFiDctD3qvRG442Gny5RPcdzezDudemjGEncHncK6E\n\
kMNaslKPkiWGYf/JhlC+3GembQLuf7eGwClKD9/Iq4KIPd833UMeC4k9T6i816gN\n\
Sk/hwdt1Q3ZT4ETOZQSPaNwIinH7DdVw4R+YzUsCYCUEs97DyHw1sw1ZAoGBANCf\n\
4Ee45ZUnyMbsQkJNLl/lbFHqLPwJNnjwoEtrqKHoGBtu3aFOmuuK2yMv+Bpsa5kZ\n\
m8MkPWGpaOgY4Hdlzd3yBm8CcrXk5JVy3KHB/DuKFEcSCZhwtm99MeOrQ6Rk8aYl\n\
nNCU6cCL3IxKxuNav/wXt/JpFZPJzU+2F8zgX1rPAoGAFGhRz2p5B7NGxl5ZjR1m\n\
C4DzaCifzXlZDtErO+Q8H2tgIX2HvwinPvK3TOtM1u501pXV1D9VPa1AK3E2e7Np\n\
RqA/PRpZ6sF3i0PjFpTxe9HK4CzWyU/DXFwuoE6u8frxisjDh9ad4iXTo6FwkNYg\n\
rP471IG+9N+o1rc9+yclAsECgYEAq5PBNdtn3ZrBsnAeMj8ds7qQsnHgm0vMY/yq\n\
KD0bjETAhtdQKVjnam5huXe7GagvedOo2f3VCZv1bmT/PtMYU7+38NZXlybvo8W6\n\
lMJgemseMDEyeQ/BysFxJWf2Ep7+aoGmjZjbAgNE2JCrL9Kz8FVlcFVibJBcbYE5\n\
48JoSdsCgYEAn17f7PsV/iUUG4QiD8E/b2z7cBS38dw6wiTTzS8Z0cIIVtuPneZ1\n\
0YbH9yE+icFuENuP1YssuZtdthxnA1Z8/woRVpluBc3zo+j6Vs7Pc5dCYjJhUxIl\n\
fs+itaC55MC9MrUlx/jsWfzwkMM9xseKY6tOHV4PJiL8D46yjMZahfg=\n\
-----END RSA PRIVATE KEY-----";

    const KEY1_N: &str = "qhcVAd3u2ZspGysNXUL9y6UcuCvquZbZ9q9_7MxZWQ_QhdTPXYm0YJvblRuQN3-4T1MnPUk03hspja4o02A_3AHC9NQI3yJSMdxo35Id1_Z79E_lFrBmPKbqIj1tnuF1r4mKGaEHqh5MXiZabUS71HUZemCYAKeqrhRsvCUMFLTsVD4hzWkq0qBeR5OfsNdKgzTf9x8C2SQH08WUMv7PJlmGRjsfwjtP2rK7AI7mYZdGsjYHuOOzigxgRW_Qas8H_s_6k0ONwrP0pOhmN8mKlMqmNi-i4eYXsKv4oQjEve7VJPz6-jaXsyF6wGk4Xt60rIR0BWgf71LfBwJcMoAU9w";

    const KEY2_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\n\
MIIEpAIBAAKCAQEAvhTv7VVl9xSjxfYfnz922oxU6NW9/48Tk8nAYJ8ZOuyuTVsa\n\
rqflkjr9aYLdKlgwDpetUgzMMbo6vHWqNBOAqwgAi+HToylaVSfOYzQBO9cMPTpS\n\
z6ozO3W7O31NSaTgS1UowX4G+RZHt+pEUhfdlUsKGdnsTKxUI+Mm9Yygrk5i6qoq\n\
y5FFI5DjU4JXs4k65KisBN/MkABgy0pCOW40IJ+RCDoDzpSmWYHi65rzoPuR7+Xx\n\
l2l+cXwdDRqSEsOjIXsriG9SdarQZcsRY6yD63BBA0gcJTFdjxrc7+1RtMFd4Bhf\n\
i3jjeAeUEyWmra8bkeSmsiFL8f2lorQr0iYCgQIDAQABAoIBAQCRaEbaEZf82Ucn\n\
as5p7gynxu41Zzz/QJ5DUfTedRbB4si72FOjBEE0CfhNPJSfjfLFVvZ5a9zQtZu1\n\
C3X2fGzTaT2xxEE38axutBLIBMJk2m88b19mCNdERx3BtmrnST9joXOaASSoa4jV\n\
glpdSnBxgoPpnrGLPdDn2x60fK12aKA+YMaq3WPL6UgwzSnsdR7giEs9IW/AGs3B\n\
SLMCL2Cev4TuCBi19s1jPp1KwAQJvIZOnqYMqJHt9Sd/gxJ0ZWN2Jsyd2AeEvukL\n\
QNvIMPt9TsUYkga9SL1G0GaVwysSRdJKRHOi88f4YQ1JEi3TVyKekvR83r5vMv5F\n\
4MeYSXY5AoGBAPpwsk1+2QgWQvgpIJDkJ1p10wLHg9o0dKHaCR/gKTQpBVRIfkeI\n\
KlyRNKsTRCaiDw0Zn+CWMU8FsNpgy1qo8fPxhgq+I5XT16bWXnzLe0XDIlKc9vBN\n\
Qk0JbjJ9MTmT8znv0picIW9JcvE0PMYOcgaWi7hk3FM2aZ/kRAAfQsRrAoGBAMJN\n\
NhWs3HBahD00BAf6k5CFWPSxi3jHUSLkmUHpU7EVjjAjfsr7HrU1duSlYa7zlcMr\n\
R1wpvXJkjtMrDjP5c0eNShffDgkPOwafO9nHmw634ekCwjVLL6A8kFwGSb/XwovS\n\
LBKIJ/sXCQgBe28uvdfPRZfKoiUd+tXvIwb1YG/DAoGANLNIYhRiWVhN6WjGKJdK\n\
TLfkmn4fmehV7sUyDFogcZB8RZsnr6fQuj/4JFPekH6jyi7tPNZ+M9HPwHSD9mT8\n\
3Uei3FncpSe6BqqvoXU0UJ7adyX+tNydKhbk8Iz1sdcXZMa5u1GHm6KKJIXIkCj0\n\
B7zgVAItdvlJStM/GAN8ClcCgYEAoOLCF+yMk1PAD9WUSO8JZS+lWufwbs/LtTLI\n\
XDVRoV4R4HZjtLt+z9k3W1g9rFnx9itN6Vh+j8wIH36VQiAZfnPVmDKQMpwz6eXL\n\
7yZClEtaelBYczyQcQP1HN3wDzQe2RvsdmPbhyOpzME9bfCsLZhpLakR3d4XJzHe\n\
NRLVCXUCgYA+UfG+YGBkNOooOs6L0plbGzQMgV6eM2SQEer2LZ1FLIaIfmU5+FdV\n\
gt9yXQKvNebq5bXux8U+g+42dQw78qlVSYmT03tnyD7h9a2fT4OkPrY8T4jFtmyH\n\
1gdsCS05NXuQQzj9w3eUC2DIjZB/3J0x1P9Hno9az9XK3YM8XZktUg==\n\
-----END RSA PRIVATE KEY-----";

    const KEY2_N: &str = "vhTv7VVl9xSjxfYfnz922oxU6NW9_48Tk8nAYJ8ZOuyuTVsarqflkjr9aYLdKlgwDpetUgzMMbo6vHWqNBOAqwgAi-HToylaVSfOYzQBO9cMPTpSz6ozO3W7O31NSaTgS1UowX4G-RZHt-pEUhfdlUsKGdnsTKxUI-Mm9Yygrk5i6qoqy5FFI5DjU4JXs4k65KisBN_MkABgy0pCOW40IJ-RCDoDzpSmWYHi65rzoPuR7-Xxl2l-cXwdDRqSEsOjIXsriG9SdarQZcsRY6yD63BBA0gcJTFdjxrc7-1RtMFd4Bhfi3jjeAeUEyWmra8bkeSmsiFL8f2lorQr0iYCgQ";

    const NOW: i64 = 1_800_000_000;

    fn jwks(keys: &[(&str, &str)]) -> JwkSet {
        let list: Vec<_> = keys
            .iter()
            .map(|(kid, n)| {
                json!({
                    "kty": "RSA",
                    "alg": "RS256",
                    "use": "sig",
                    "kid": kid,
                    "n": n,
                    "e": "AQAB"
                })
            })
            .collect();
        serde_json::from_value(json!({ "keys": list })).unwrap()
    }

    fn sign_rs256(kid: Option<&str>, pem: &str, claims: &serde_json::Value) -> String {
        let mut h = Header::new(Algorithm::RS256);
        h.kid = kid.map(str::to_owned);
        let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
        encode(&h, claims, &key).unwrap()
    }

    pub(crate) async fn seed_google(cache: &JwksCache) {
        cache.entries.lock().await.insert(
            Provider::Google,
            CachedJwks {
                jwks: jwks(&[("k1", KEY1_N)]),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
    }

    pub(crate) fn google_token(audience: &str, nonce: &str, subject: &str, email: &str) -> String {
        sign_rs256(
            Some("k1"),
            KEY1_PEM,
            &json!({
                "iss": "https://accounts.google.com", "aud": audience, "nonce": nonce,
                "exp": styr_core::event::now_ms() / 1000 + 300, "sub": subject,
                "email": email, "email_verified": true
            }),
        )
    }

    fn expect() -> Expect {
        Expect {
            client_ids: vec!["client-ios-1".into()],
            nonce: "nonce-xyz".into(),
            allow_microsoft_personal: false,
            now: NOW,
        }
    }

    #[test]
    fn google_valid_token_both_issuers() {
        let set = jwks(&[("k1", KEY1_N)]);
        for iss in ["https://accounts.google.com", "accounts.google.com"] {
            let tok = sign_rs256(
                Some("k1"),
                KEY1_PEM,
                &json!({
                    "iss": iss,
                    "aud": "client-ios-1",
                    "sub": "10987654321",
                    "email": "Alice@Acme.com",
                    "email_verified": true,
                    "hd": "Acme.com",
                    "name": "Alice Smith",
                    "nonce": "nonce-xyz",
                    "iat": NOW - 10,
                    "exp": NOW + 3600,
                }),
            );
            let id = verify(Provider::Google, &tok, &set, &expect()).unwrap();
            assert_eq!(
                id,
                Identity {
                    provider: Provider::Google,
                    subject: "10987654321".into(),
                    email: Some("alice@acme.com".into()),
                    email_verified: true,
                    org: Some("acme.com".into()),
                    name: Some("Alice Smith".into()),
                }
            );
        }
    }

    #[test]
    fn microsoft_valid_token_and_email_fallback() {
        let set = jwks(&[("k1", KEY1_N)]);
        let tid = "11111111-2222-3333-4444-555555555555";
        let tok = sign_rs256(
            Some("k1"),
            KEY1_PEM,
            &json!({
                "iss": format!("https://login.microsoftonline.com/{tid}/v2.0"),
                "aud": "client-ios-1",
                "tid": tid,
                "oid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "preferred_username": "Anna.Berg@KI.SE",
                "email_verified": true,
                "name": "Anna Berg",
                "nonce": "nonce-xyz",
                "nbf": NOW - 5,
                "iat": NOW - 5,
                "exp": NOW + 3600,
            }),
        );
        let id = verify(Provider::Microsoft, &tok, &set, &expect()).unwrap();
        assert_eq!(
            id,
            Identity {
                provider: Provider::Microsoft,
                subject: format!("{tid}:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
                email: Some("anna.berg@ki.se".into()),
                email_verified: false,
                org: Some(tid.into()),
                name: Some("Anna Berg".into()),
            }
        );
    }

    #[test]
    fn microsoft_rejects_personal_tenant_and_issuer_mismatch() {
        let set = jwks(&[("k1", KEY1_N)]);
        let personal = sign_rs256(
            Some("k1"),
            KEY1_PEM,
            &json!({
                "iss": format!("https://login.microsoftonline.com/{MICROSOFT_PERSONAL_TENANT}/v2.0"),
                "aud": "client-ios-1",
                "tid": MICROSOFT_PERSONAL_TENANT,
                "oid": "oid-1",
                "nonce": "nonce-xyz",
                "exp": NOW + 60,
            }),
        );
        assert_eq!(
            verify(Provider::Microsoft, &personal, &set, &expect()),
            Err(IdpError::PersonalAccountNotAllowed)
        );

        let mismatch = sign_rs256(
            Some("k1"),
            KEY1_PEM,
            &json!({
                "iss": "https://login.microsoftonline.com/other-tenant/v2.0",
                "aud": "client-ios-1",
                "tid": "11111111-2222-3333-4444-555555555555",
                "oid": "oid-1",
                "nonce": "nonce-xyz",
                "exp": NOW + 60,
            }),
        );
        assert!(matches!(
            verify(Provider::Microsoft, &mismatch, &set, &expect()),
            Err(IdpError::InvalidIssuer(_))
        ));
    }

    #[test]
    fn rejects_non_rs256_wrong_sig_missing_or_unknown_kid() {
        use base64::Engine;
        let set = jwks(&[("k1", KEY1_N)]);

        // alg: none
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let none_tok = format!(
            "{}.{}.",
            b64.encode(r#"{"alg":"none","kid":"k1"}"#),
            b64.encode(r#"{"iss":"https://accounts.google.com","aud":"client-ios-1","sub":"1","nonce":"nonce-xyz","exp":9999999999}"#)
        );
        assert!(matches!(
            verify(Provider::Google, &none_tok, &set, &expect()),
            Err(IdpError::UnsupportedAlgorithm(_) | IdpError::InvalidHeader(_))
        ));

        // alg: HS256
        let mut h = Header::new(Algorithm::HS256);
        h.kid = Some("k1".into());
        let hs_tok = encode(
            &h,
            &json!({"iss": "https://accounts.google.com", "aud": "client-ios-1", "sub": "1", "nonce": "nonce-xyz", "exp": NOW + 60}),
            &EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();
        assert!(matches!(
            verify(Provider::Google, &hs_tok, &set, &expect()),
            Err(IdpError::UnsupportedAlgorithm(_))
        ));

        // Missing kid
        let no_kid = sign_rs256(
            None,
            KEY1_PEM,
            &json!({"iss": "https://accounts.google.com", "aud": "client-ios-1", "sub": "1", "nonce": "nonce-xyz", "exp": NOW + 60}),
        );
        assert_eq!(
            verify(Provider::Google, &no_kid, &set, &expect()),
            Err(IdpError::MissingKid)
        );

        // Unknown kid
        let unknown_kid = sign_rs256(
            Some("k2"),
            KEY2_PEM,
            &json!({"iss": "https://accounts.google.com", "aud": "client-ios-1", "sub": "1", "nonce": "nonce-xyz", "exp": NOW + 60}),
        );
        assert_eq!(
            verify(Provider::Google, &unknown_kid, &set, &expect()),
            Err(IdpError::UnknownKid("k2".into()))
        );

        // Signed with key 2 while claiming kid k1
        let bad_sig = sign_rs256(
            Some("k1"),
            KEY2_PEM,
            &json!({"iss": "https://accounts.google.com", "aud": "client-ios-1", "sub": "1", "nonce": "nonce-xyz", "exp": NOW + 60}),
        );
        assert!(matches!(
            verify(Provider::Google, &bad_sig, &set, &expect()),
            Err(IdpError::InvalidToken(_))
        ));
    }

    #[test]
    fn enforces_audience_nonce_and_time_leeway() {
        let set = jwks(&[("k1", KEY1_N)]);
        let make = |exp: i64, nbf: i64, aud: &str, nonce: &str| {
            sign_rs256(
                Some("k1"),
                KEY1_PEM,
                &json!({
                    "iss": "https://accounts.google.com",
                    "aud": aud,
                    "sub": "u1",
                    "nonce": nonce,
                    "nbf": nbf,
                    "exp": exp,
                }),
            )
        };

        // Within 120s leeway succeeds.
        assert!(
            verify(
                Provider::Google,
                &make(NOW - 120, NOW + 120, "client-ios-1", "nonce-xyz"),
                &set,
                &expect()
            )
            .is_ok()
        );
        // Past 120s leeway fails.
        assert_eq!(
            verify(
                Provider::Google,
                &make(NOW - 121, NOW, "client-ios-1", "nonce-xyz"),
                &set,
                &expect()
            ),
            Err(IdpError::TokenExpired)
        );
        assert_eq!(
            verify(
                Provider::Google,
                &make(NOW + 600, NOW + 121, "client-ios-1", "nonce-xyz"),
                &set,
                &expect()
            ),
            Err(IdpError::TokenNotYetValid)
        );
        // Wrong aud and nonce.
        assert_eq!(
            verify(
                Provider::Google,
                &make(NOW + 600, NOW, "wrong-client", "nonce-xyz"),
                &set,
                &expect()
            ),
            Err(IdpError::InvalidAudience)
        );
        assert_eq!(
            verify(
                Provider::Google,
                &make(NOW + 600, NOW, "client-ios-1", "wrong-nonce"),
                &set,
                &expect()
            ),
            Err(IdpError::InvalidNonce)
        );
    }

    #[test]
    fn parse_max_age_handles_directives_and_defaults() {
        assert_eq!(parse_max_age(None), DEFAULT_JWKS_TTL);
        assert_eq!(
            parse_max_age(Some("public, max-age=1800, must-revalidate")),
            Duration::from_secs(1800)
        );
        assert_eq!(parse_max_age(Some("max-age=5")), MIN_JWKS_TTL);
        assert_eq!(parse_max_age(Some("no-cache")), DEFAULT_JWKS_TTL);
    }

    #[tokio::test]
    async fn jwks_cache_caches_refetches_once_on_unknown_kid_and_fails_closed() {
        let cache = JwksCache::new();
        let calls = AtomicUsize::new(0);

        let tok1 = sign_rs256(
            Some("k1"),
            KEY1_PEM,
            &json!({"iss": "https://accounts.google.com", "aud": "client-ios-1", "sub": "u1", "nonce": "nonce-xyz", "exp": NOW + 60}),
        );
        let tok2 = sign_rs256(
            Some("k2"),
            KEY2_PEM,
            &json!({"iss": "https://accounts.google.com", "aud": "client-ios-1", "sub": "u2", "nonce": "nonce-xyz", "exp": NOW + 60}),
        );

        let fetch = |_p: Provider| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Ok((jwks(&[("k1", KEY1_N)]), Duration::from_secs(3600)))
                } else {
                    Ok((
                        jwks(&[("k1", KEY1_N), ("k2", KEY2_N)]),
                        Duration::from_secs(3600),
                    ))
                }
            }
        };

        // First call fetches (calls=1); second uses cache (calls=1).
        assert_eq!(
            cache
                .verify_with_fetcher(Provider::Google, &tok1, &expect(), &fetch)
                .await
                .unwrap()
                .subject,
            "u1"
        );
        assert_eq!(
            cache
                .verify_with_fetcher(Provider::Google, &tok1, &expect(), &fetch)
                .await
                .unwrap()
                .subject,
            "u1"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Unknown kid k2 triggers one refetch (calls=2) and succeeds.
        assert_eq!(
            cache
                .verify_with_fetcher(Provider::Google, &tok2, &expect(), &fetch)
                .await
                .unwrap()
                .subject,
            "u2"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Fetch failure fails closed.
        let fresh_cache = JwksCache::new();
        let err = fresh_cache
            .verify_with_fetcher(Provider::Google, &tok1, &expect(), |_| async {
                Err(IdpError::JwksFetch("offline".into()))
            })
            .await;
        assert!(matches!(err, Err(IdpError::JwksFetch(_))));
    }
}
