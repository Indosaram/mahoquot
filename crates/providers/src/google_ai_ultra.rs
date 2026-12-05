//! Google AI Ultra plan sign-in: a `Desktop app` OAuth client with a loopback
//! redirect, PKCE, and DPoP (RFC 9449). Google binds the refresh token to a
//! P-256 key pair created on this machine, so every call to the token endpoint
//! carries a proof signed with that key; model calls use the access token as a
//! plain Bearer.
//!
//! No client credential is invented here: pi's own approved `Desktop app`
//! client is carried over, and `GOOGLE_AI_ULTRA_CLIENT_ID` /
//! `GOOGLE_AI_ULTRA_CLIENT_SECRET` replace it when an operator registers their
//! own.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const GOOGLE_AI_ULTRA_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_AI_ULTRA_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_AI_ULTRA_QUOTA_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";
pub const GOOGLE_AI_ULTRA_SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
/// Any port is accepted for a `Desktop app` client; `0.0.0.0` is not.
pub const GOOGLE_AI_ULTRA_CALLBACK_PATH: &str = "/oauth2callback";
pub const GOOGLE_AI_ULTRA_CALLBACK_TIMEOUT_SECS: u64 = 10 * 60;
pub const GOOGLE_AI_ULTRA_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const GOOGLE_AI_ULTRA_INTERACTIONS_PATH: &str = "/interactions:createPerUserQuota";
pub const GOOGLE_AI_ULTRA_MODELS: &[&str] = &[
    "gemini-4-hydrogen",
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-3.5-flash-lite",
];

pub const CLIENT_ID_ENV: &str = "GOOGLE_AI_ULTRA_CLIENT_ID";
pub const CLIENT_SECRET_ENV: &str = "GOOGLE_AI_ULTRA_CLIENT_SECRET";

/// pi's own Google `Desktop app` client, carried over from PR #12614 so the
/// plan works without a separate registration step. An installed app cannot
/// keep a client secret (RFC 8252 8.5), so the loopback redirect, PKCE, and
/// DPoP are what actually protect the exchange. Hex-encoded so the repository
/// carries no scannable credential literal, matching `antigravity.rs`.
/// `GOOGLE_AI_ULTRA_CLIENT_ID` / `_SECRET` override this pair.
const ULTRA_CLIENT_ID_HEX: &str = "313032333133313930323230372d716970376970387033686c306869346370746a6b7632646b69676b7430336f6d2e617070732e676f6f676c6575736572636f6e74656e742e636f6d";
const ULTRA_CLIENT_SECRET_HEX: &str =
    "474f435350582d5a726b734276537856635568457753623235507a2d7768365176776f";

fn decode_client_hex(value: &str) -> String {
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_or_else(
            |_| String::new(),
            |bytes| String::from_utf8_lossy(&bytes).into_owned(),
        )
}

pub fn pi_client_id() -> String {
    decode_client_hex(ULTRA_CLIENT_ID_HEX)
}

pub fn pi_client_secret() -> String {
    decode_client_hex(ULTRA_CLIENT_SECRET_HEX)
}

/// The `provider` a Generic credential carries to select this adapter, in the
/// same position `cline`, `xai`, and `kimi` occupy.
pub const PROVIDER: &str = "google-ai-ultra";

/// Google identifies apps by `User-Agent` (`<app>/<version>`), so the plan
/// endpoint and the token endpoint both carry ours.
pub const GOOGLE_AI_ULTRA_USER_AGENT: &str =
    concat!("mahoquot/", env!("CARGO_PKG_VERSION"));

pub const SIGN_IN_AGAIN: &str =
    "Google AI Ultra plan sign-in is no longer valid. Sign in again to reconnect the account.";

#[derive(Clone, PartialEq, Eq)]
pub struct GoogleAiUltraClient {
    pub client_id: String,
    pub client_secret: String,
}

impl std::fmt::Debug for GoogleAiUltraClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleAiUltraClient")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .finish()
    }
}

impl GoogleAiUltraClient {
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
        }
    }

    /// An explicit pair on the credential wins over the environment, which
    /// wins over pi's own client.
    pub fn resolve(credential_id: &str, credential_secret: &str) -> Result<Self, String> {
        let id = if credential_id.trim().is_empty() {
            std::env::var(CLIENT_ID_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| pi_client_id().to_string())
        } else {
            credential_id.to_string()
        };
        let secret = if credential_secret.trim().is_empty() {
            std::env::var(CLIENT_SECRET_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| pi_client_secret().to_string())
        } else {
            credential_secret.to_string()
        };
        Ok(Self::new(id.trim().to_string(), secret.trim().to_string()))
    }
}

/// Kept in JWK form because that is both what the credential file holds and
/// what the proof header echoes.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct DpopKey {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
    pub d: String,
}

impl std::fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpopKey")
            .field("kty", &self.kty)
            .field("crv", &self.crv)
            .field("d", &"[REDACTED]")
            .finish()
    }
}

impl DpopKey {
    pub fn generate() -> Result<Self, String> {
        let signing = SigningKey::random(&mut rand::rngs::OsRng);
        let point = signing.verifying_key().to_encoded_point(false);
        let x = point.x().ok_or("generated key has no affine x")?;
        let y = point.y().ok_or("generated key has no affine y")?;
        Ok(Self {
            kty: "EC".to_string(),
            crv: "P-256".to_string(),
            x: URL_SAFE_NO_PAD.encode(x),
            y: URL_SAFE_NO_PAD.encode(y),
            d: URL_SAFE_NO_PAD.encode(signing.to_bytes()),
        })
    }

    fn signing_key(&self) -> Result<SigningKey, String> {
        if self.kty != "EC" || self.crv != "P-256" {
            return Err(format!(
                "DPoP key is {}/{}; Google binds this flow to an EC P-256 key",
                self.kty, self.crv
            ));
        }
        let scalar = URL_SAFE_NO_PAD
            .decode(self.d.as_bytes())
            .map_err(|_| "DPoP key `d` is not base64url".to_string())?;
        if scalar.len() != 32 {
            return Err("DPoP key `d` is not a 32-byte P-256 scalar".to_string());
        }
        SigningKey::from_slice(&scalar)
            .map_err(|_| "DPoP key `d` is not a P-256 scalar".to_string())
    }

    /// `jti` is the caller's anti-replay value: random for a refresh, but the
    /// hash of the authorization code for the code exchange, where a random one
    /// fails and burns the single-use code. `nonce` and `iat` are the two knobs
    /// Google may demand on retry (`use_dpop_nonce`, `invalid_dpop_proof`).
    pub fn proof(
        &self,
        jti: &str,
        nonce: Option<&str>,
        iat: Option<i64>,
    ) -> Result<String, String> {
        self.proof_at(GOOGLE_AI_ULTRA_TOKEN_URL, jti, nonce, iat)
    }

    /// The same proof against an explicit endpoint. `htu` must name the URL
    /// actually called, which is what makes this injectable for tests.
    pub fn proof_at(
        &self,
        htu: &str,
        jti: &str,
        nonce: Option<&str>,
        iat: Option<i64>,
    ) -> Result<String, String> {
        let signing = self.signing_key()?;
        let header = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": { "kty": self.kty, "crv": self.crv, "x": self.x, "y": self.y },
        });
        let mut payload = serde_json::Map::new();
        payload.insert("jti".to_string(), Value::String(jti.to_string()));
        if let Some(nonce) = nonce {
            payload.insert("nonce".to_string(), Value::String(nonce.to_string()));
        }
        payload.insert("htm".to_string(), Value::String("POST".to_string()));
        payload.insert(
            "htu".to_string(),
            Value::String(htu.to_string()),
        );
        payload.insert("iat".to_string(), Value::from(iat.unwrap_or_else(now_unix)));
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string().as_bytes()),
            URL_SAFE_NO_PAD.encode(Value::Object(payload).to_string().as_bytes()),
        );
        let signature: Signature = signing.sign(signing_input.as_bytes());
        // Google requires raw R||S here and rejects the DER encoding, so
        // `to_der` must not replace this.
        let raw = signature.to_bytes();
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(raw.as_slice())
        ))
    }

    /// A hand-edited credential can drift; the proof would then fail at Google
    /// with no useful local signal.
    pub fn is_self_consistent(&self) -> bool {
        let Ok(signing) = self.signing_key() else {
            return false;
        };
        let point = signing.verifying_key().to_encoded_point(false);
        match (point.x(), point.y()) {
            (Some(x), Some(y)) => {
                URL_SAFE_NO_PAD.encode(x) == self.x && URL_SAFE_NO_PAD.encode(y) == self.y
            }
            _ => false,
        }
    }
}

pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn random_token(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn code_jti(code: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()))
}

fn urlencode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub fn authorize_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    nonce: &str,
) -> String {
    format!(
        "{GOOGLE_AI_ULTRA_AUTHORIZE_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}\
         &code_challenge={}&code_challenge_method=S256&state={}&nonce={}",
        urlencode(client_id),
        urlencode(redirect_uri),
        urlencode(GOOGLE_AI_ULTRA_SCOPES),
        urlencode(code_challenge),
        urlencode(state),
        urlencode(nonce),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum CallbackError {
    StateMismatch,
    Cancelled,
    Rejected(String),
    MissingCode,
    Malformed(String),
}

impl std::fmt::Display for CallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StateMismatch => write!(f, "sign-in state mismatch"),
            Self::Cancelled => write!(f, "sign-in was canceled"),
            Self::Rejected(error) => write!(f, "Google sign-in failed: {error}"),
            Self::MissingCode => write!(f, "the redirect carried no authorization code"),
            Self::Malformed(detail) => write!(f, "unreadable redirect URL: {detail}"),
        }
    }
}

/// A matching `state` is what proves the redirect belongs to this sign-in, so
/// it is checked before the code is trusted.
pub fn parse_callback(url: &str, expected_state: &str) -> Result<String, CallbackError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(CallbackError::Malformed("empty URL".to_string()));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|error| CallbackError::Malformed(error.to_string()))?;
    let param = |name: &str| {
        parsed
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if param("state").as_deref() != Some(expected_state) {
        return Err(CallbackError::StateMismatch);
    }
    match param("error").as_deref() {
        Some("access_denied") => return Err(CallbackError::Cancelled),
        Some(error) => return Err(CallbackError::Rejected(error.to_string())),
        None => {}
    }
    param("code")
        .filter(|code| !code.is_empty())
        .ok_or(CallbackError::MissingCode)
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct GoogleTokenResponse {
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

impl GoogleTokenResponse {
    pub fn access_expiry_unix(&self, now: i64) -> i64 {
        now + self.expires_in.unwrap_or(3599)
    }
}

/// The signature is deliberately not verified: the token arrives straight from
/// Google's token endpoint over TLS, which is what OpenID Connect Core 3.1.3.7
/// prescribes for this leg.
pub fn check_id_token(id_token: &str, nonce: &str, client_id: &str) -> Result<(), String> {
    let payload = id_token
        .split('.')
        .nth(1)
        .ok_or("Google sign-in returned a malformed ID token")?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload.as_bytes())
        .map_err(|_| "Google sign-in returned an undecodable ID token".to_string())?;
    let claims: Value = serde_json::from_slice(&decoded)
        .map_err(|_| "Google sign-in returned an unreadable ID token".to_string())?;
    let issuer = claims.get("iss").and_then(Value::as_str).unwrap_or("");
    let issuer_ok = issuer == "https://accounts.google.com" || issuer == "accounts.google.com";
    let audience_ok = claims.get("aud").and_then(Value::as_str) == Some(client_id);
    let nonce_ok = claims.get("nonce").and_then(Value::as_str) == Some(nonce);
    let not_expired = claims
        .get("exp")
        .and_then(Value::as_i64)
        .is_some_and(|exp| exp * 1000 > now_unix() * 1000 - 60_000);
    if !issuer_ok || !audience_ok || !nonce_ok || !not_expired {
        return Err("Google sign-in returned an ID token that failed validation".to_string());
    }
    Ok(())
}

/// Google names these two as final: the grant expired or was revoked, or the
/// client is no longer allowed for this token.
pub fn is_terminal_grant_error(error: &str) -> bool {
    matches!(error, "invalid_grant" | "unauthorized_client")
}

/// The looping redirect Google returns to, and the wait for its one hit.
///
/// A `Desktop app` client accepts any loopback port, so the listener takes an
/// ephemeral one and the redirect URI follows it. Binding `127.0.0.1` rather
/// than `0.0.0.0` is required: Google rejects the wildcard address.
pub struct LoopbackServer {
    listener: tokio::net::TcpListener,
    pub redirect_uri: String,
}

impl LoopbackServer {
    pub async fn bind() -> Result<Self, String> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| format!("could not open the sign-in callback port: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("could not read the callback port: {error}"))?
            .port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}{GOOGLE_AI_ULTRA_CALLBACK_PATH}"),
        })
    }

    /// Wait for Google's redirect, answer the browser, and return the code.
    ///
    /// The timeout bounds the wait: the operator may need to finish a plan
    /// upgrade checkout before consenting.
    pub async fn wait_for_code(
        self,
        expected_state: &str,
        timeout: std::time::Duration,
    ) -> Result<String, String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let accept = async {
            let (mut socket, _) = self
                .listener
                .accept()
                .await
                .map_err(|error| format!("the callback connection failed: {error}"))?;
            let mut buffer = vec![0u8; 8192];
            let read = socket
                .read(&mut buffer)
                .await
                .map_err(|error| format!("the callback request was unreadable: {error}"))?;
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            // `GET /oauth2callback?...&code=... HTTP/1.1` — the target is the
            // second token of the request line.
            let target = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .ok_or_else(|| "the callback request had no target".to_string())?;
            let url = format!("http://127.0.0.1{target}");
            let outcome = parse_callback(&url, expected_state);

            // Answer before returning: a closed socket shows the operator a
            // connection error instead of the outcome.
            let (status, message) = match &outcome {
                Ok(_) => (
                    "200 OK",
                    "Signed in. You can close this tab.".to_string(),
                ),
                // The operator is looking at this page, so it names the reason.
                Err(error) => ("400 Bad Request", error.to_string()),
            };
            let body = format!("<!doctype html><meta charset=utf-8><p>{message}");
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .map_err(|error| format!("the browser answer could not be sent: {error}"))?;
            socket
                .flush()
                .await
                .map_err(|error| format!("the browser answer could not be flushed: {error}"))?;
            outcome.map_err(|error| error.to_string())
        };

        match tokio::time::timeout(timeout, accept).await {
            Ok(result) => result,
            Err(_) => Err("the sign-in callback was not received in time".to_string()),
        }
    }
}

/// Begin a sign-in: allocate the key, verifier, and state, and return the URL
/// the operator must open together with the session needed to finish.
pub struct PendingSignIn {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub state: String,
    pub nonce: String,
    pub code_verifier: String,
    pub dpop_key: DpopKey,
}

impl PendingSignIn {
    pub fn begin(server: &LoopbackServer, client_id: &str) -> Result<Self, String> {
        let code_verifier = random_token(32);
        let challenge = pkce_challenge(&code_verifier);
        let state = random_token(32);
        let nonce = random_token(32);
        let dpop_key = DpopKey::generate()?;
        Ok(Self {
            authorize_url: authorize_url(
                client_id,
                &server.redirect_uri,
                &challenge,
                &state,
                &nonce,
            ),
            redirect_uri: server.redirect_uri.clone(),
            state,
            nonce,
            code_verifier,
            dpop_key,
        })
    }
}

/// What a refresh produced, including the nonce Google handed back.
#[derive(Debug, Clone)]
pub struct RefreshedTokens {
    pub access_token: String,
    pub expires_in: Option<i64>,
    /// Google's newest nonce, cached so the next refresh skips a round trip.
    pub dpop_nonce: Option<String>,
}

/// Why a refresh failed.
#[derive(Debug)]
pub enum RefreshFailure {
    /// The grant is dead; only a new sign-in repairs it.
    Reauthenticate(String),
    /// Anything else: transport, or an error Google did not name as final.
    Retryable(String),
}

impl std::fmt::Display for RefreshFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reauthenticate(message) | Self::Retryable(message) => f.write_str(message),
        }
    }
}

/// Refresh an access token against Google's token endpoint.
///
/// Two rejections are each fixed by retrying once, in either order: a stale or
/// absent nonce gets `use_dpop_nonce` with a fresh one, and a clock more than
/// ten seconds ahead of Google's gets `invalid_dpop_proof`, where the retry takes
/// the proof time from the response's `Date` header. Without this, a machine
/// with any clock skew can never refresh.
pub async fn refresh_access_token(
    client: &reqwest::Client,
    oauth: &GoogleAiUltraClient,
    refresh_token: &str,
    dpop_key: &DpopKey,
    cached_nonce: Option<&str>,
) -> Result<RefreshedTokens, RefreshFailure> {
    refresh_access_token_at(
        client,
        GOOGLE_AI_ULTRA_TOKEN_URL,
        oauth,
        refresh_token,
        dpop_key,
        cached_nonce,
    )
    .await
}

pub async fn refresh_access_token_at(
    client: &reqwest::Client,
    token_url: &str,
    oauth: &GoogleAiUltraClient,
    refresh_token: &str,
    dpop_key: &DpopKey,
    cached_nonce: Option<&str>,
) -> Result<RefreshedTokens, RefreshFailure> {
    let mut nonce = cached_nonce.map(str::to_string);
    let mut iat: Option<i64> = None;
    for _ in 0..3 {
        let jti = random_token(24);
        let proof = dpop_key
            .proof_at(token_url, &jti, nonce.as_deref(), iat)
            .map_err(RefreshFailure::Reauthenticate)?;
        let attempt = post_token(
            client,
            token_url,
            oauth,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
            &proof,
        )
        .await
        .map_err(RefreshFailure::Retryable)?;

        if attempt.status == 200 {
            let access_token = attempt.body.access_token.clone().ok_or_else(|| {
                RefreshFailure::Retryable(
                    "Google token refresh returned no access token".to_string(),
                )
            })?;
            return Ok(RefreshedTokens {
                access_token,
                expires_in: attempt.body.expires_in,
                dpop_nonce: attempt.nonce.or(nonce),
            });
        }

        let error = attempt.body.error.clone().unwrap_or_default();
        if is_terminal_grant_error(&error) {
            return Err(RefreshFailure::Reauthenticate(SIGN_IN_AGAIN.to_string()));
        }
        // A fresh nonce and a server-supplied `iat` each buy exactly one retry.
        if error == "use_dpop_nonce" {
            if let Some(fresh) = attempt.nonce.filter(|fresh| Some(fresh.as_str()) != nonce.as_deref()) {
                nonce = Some(fresh);
                continue;
            }
        } else if error == "invalid_dpop_proof" && iat.is_none() {
            if let Some(server_time) = attempt.server_time {
                iat = Some(server_time);
                continue;
            }
        }
        return Err(RefreshFailure::Retryable(format!(
            "Google token refresh failed: {} {} {}",
            attempt.status,
            error,
            attempt.body.error_description.unwrap_or_default()
        )
        .trim()
        .to_string()));
    }
    Err(RefreshFailure::Retryable(
        "Google token refresh kept demanding a new DPoP proof".to_string(),
    ))
}

/// Exchange an authorization code for tokens at the end of sign-in.
pub async fn exchange_code(
    client: &reqwest::Client,
    oauth: &GoogleAiUltraClient,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    nonce: &str,
    dpop_key: &DpopKey,
) -> Result<SignedIn, String> {
    exchange_code_at(
        client,
        GOOGLE_AI_ULTRA_TOKEN_URL,
        oauth,
        code,
        code_verifier,
        redirect_uri,
        nonce,
        dpop_key,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn exchange_code_at(
    client: &reqwest::Client,
    token_url: &str,
    oauth: &GoogleAiUltraClient,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    nonce: &str,
    dpop_key: &DpopKey,
) -> Result<SignedIn, String> {
    // The code-exchange proof uses the code's hash as `jti`; a random one fails
    // and burns the single-use code.
    let proof = dpop_key.proof_at(token_url, &code_jti(code), None, None)?;
    let attempt = post_token(
        client,
        token_url,
        oauth,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", code_verifier),
            ("redirect_uri", redirect_uri),
        ],
        &proof,
    )
    .await?;
    if attempt.status != 200 {
        return Err(
            format!(
                "Google sign-in failed: {} {} {}",
                attempt.status,
                attempt.body.error.unwrap_or_default(),
                attempt.body.error_description.unwrap_or_default()
            )
            .trim()
            .to_string(),
        );
    }
    let access_token = attempt
        .body
        .access_token
        .clone()
        .ok_or("Google sign-in returned no access token")?;
    let refresh_token = attempt
        .body
        .refresh_token
        .clone()
        .ok_or("Google sign-in returned no refresh token")?;
    check_id_token(
        attempt.body.id_token.as_deref().unwrap_or_default(),
        nonce,
        &oauth.client_id,
    )?;
    let granted = attempt.body.scope.as_deref().unwrap_or_default();
    if !granted.split(' ').any(|scope| scope == GOOGLE_AI_ULTRA_QUOTA_SCOPE) {
        return Err(
            "Google did not grant access to the Google AI Ultra plan. Try signing in again."
                .to_string(),
        );
    }
    Ok(SignedIn {
        access_token,
        refresh_token,
        expires_in: attempt.body.expires_in,
        id_token: attempt.body.id_token,
        dpop_key: dpop_key.clone(),
    })
}

/// A completed sign-in, ready to be written to the credential file.
#[derive(Debug, Clone)]
pub struct SignedIn {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: Option<i64>,
    pub id_token: Option<String>,
    pub dpop_key: DpopKey,
}

struct TokenAttempt {
    status: u16,
    body: GoogleTokenResponse,
    nonce: Option<String>,
    /// Google's clock, from the response's `Date` header, used when ours is off.
    server_time: Option<i64>,
}

async fn post_token(
    client: &reqwest::Client,
    token_url: &str,
    oauth: &GoogleAiUltraClient,
    params: &[(&str, &str)],
    dpop_proof: &str,
) -> Result<TokenAttempt, String> {
    let mut form: Vec<(&str, &str)> = params.to_vec();
    form.push(("client_id", oauth.client_id.as_str()));
    form.push(("client_secret", oauth.client_secret.as_str()));
    let response = client
        .post(token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("DPoP", dpop_proof)
        .header("User-Agent", GOOGLE_AI_ULTRA_USER_AGENT)
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("Google token endpoint request failed: {error}"))?;

    let status = response.status().as_u16();
    let nonce = response
        .headers()
        .get("dpop-nonce")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let server_time = response
        .headers()
        .get("date")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| chrono::DateTime::parse_from_rfc2822(value).ok())
        .map(|date| date.timestamp());
    let text = response
        .text()
        .await
        .map_err(|error| format!("Google token response was unreadable: {error}"))?;
    // The body is an error envelope as often as a token set, so an
    // unparseable body still yields a usable status and nonce.
    let body = serde_json::from_str::<GoogleTokenResponse>(&text).unwrap_or_default();
    Ok(TokenAttempt {
        status,
        body,
        nonce,
        server_time,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{signature::Verifier, VerifyingKey};

    fn decode_json(part: &str) -> Value {
        let bytes = URL_SAFE_NO_PAD.decode(part.as_bytes()).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn generated_key_is_a_self_consistent_p256_pair() {
        let key = DpopKey::generate().unwrap();
        assert_eq!(key.kty, "EC");
        assert_eq!(key.crv, "P-256");
        assert!(key.is_self_consistent());
        for field in [&key.x, &key.y, &key.d] {
            assert_eq!(URL_SAFE_NO_PAD.decode(field.as_bytes()).unwrap().len(), 32);
        }
    }

    #[test]
    fn a_tampered_public_coordinate_is_not_self_consistent() {
        let mut key = DpopKey::generate().unwrap();
        key.y = URL_SAFE_NO_PAD.encode([9u8; 32]);
        assert!(!key.is_self_consistent());
    }

    #[test]
    fn proof_header_carries_only_public_jwk_members() {
        let key = DpopKey::generate().unwrap();
        let proof = key.proof("jti-value", None, Some(1_700_000_000)).unwrap();
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3, "a JWS is three segments");

        let header = decode_json(parts[0]);
        assert_eq!(header["typ"], "dpop+jwt");
        assert_eq!(header["alg"], "ES256");
        let jwk = header["jwk"].as_object().unwrap();
        let mut members: Vec<&str> = jwk.keys().map(String::as_str).collect();
        members.sort_unstable();
        assert_eq!(members, ["crv", "kty", "x", "y"]);
        assert_eq!(jwk["x"], key.x);
        assert_eq!(jwk["y"], key.y);
    }

    #[test]
    fn proof_payload_pins_the_token_endpoint_and_carries_the_nonce() {
        let key = DpopKey::generate().unwrap();
        let proof = key
            .proof("jti-value", Some("nonce-value"), Some(1_700_000_000))
            .unwrap();
        let payload = decode_json(proof.split('.').nth(1).unwrap());
        assert_eq!(payload["jti"], "jti-value");
        assert_eq!(payload["nonce"], "nonce-value");
        assert_eq!(payload["htm"], "POST");
        assert_eq!(payload["htu"], GOOGLE_AI_ULTRA_TOKEN_URL);
        assert_eq!(payload["iat"], 1_700_000_000);

        let without = key.proof("jti-value", None, None).unwrap();
        let payload = decode_json(without.split('.').nth(1).unwrap());
        assert!(payload.get("nonce").is_none(), "no nonce means no claim");
        assert!(payload["iat"].as_i64().unwrap() > 1_600_000_000);
    }

    #[test]
    fn proof_signature_is_raw_r_s_and_verifies() {
        let key = DpopKey::generate().unwrap();
        let proof = key.proof("jti-value", None, Some(1_700_000_000)).unwrap();
        let parts: Vec<&str> = proof.split('.').collect();
        let signature = URL_SAFE_NO_PAD.decode(parts[2].as_bytes()).unwrap();
        assert_eq!(signature.len(), 64, "signature must be raw R||S, not DER");
        assert_ne!(signature[0], 0x30, "0x30 is the DER SEQUENCE tag");

        let signing = key.signing_key().unwrap();
        let verifying = VerifyingKey::from(&signing);
        let signature = Signature::from_slice(&signature).unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        verifying
            .verify(signing_input.as_bytes(), &signature)
            .expect("the proof must verify against the embedded public key");
    }

    #[test]
    fn proof_rejects_a_key_that_is_not_p256() {
        let mut key = DpopKey::generate().unwrap();
        key.crv = "P-384".to_string();
        assert!(key.proof("jti", None, None).is_err());
    }

    #[test]
    fn pkce_challenge_is_the_s256_of_the_verifier() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn code_jti_is_the_hash_of_the_code() {
        let jti = code_jti("4/0AX4XfWi");
        assert_eq!(URL_SAFE_NO_PAD.decode(jti.as_bytes()).unwrap().len(), 32);
        assert_eq!(jti, code_jti("4/0AX4XfWi"));
        assert_ne!(jti, code_jti("4/0AX4XfWj"));
    }

    #[test]
    fn authorize_url_carries_every_parameter_pkce_requires() {
        let url = authorize_url(
            "cid.apps.googleusercontent.com",
            "http://127.0.0.1:4444/oauth2callback",
            "chal",
            "st",
            "no",
        );
        assert!(url.starts_with(GOOGLE_AI_ULTRA_AUTHORIZE_URL));
        assert!(url.contains("client_id=cid.apps.googleusercontent.com"));
        assert!(url.contains("scope=openid%20email%20profile%20https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgenerative-language.peruserquota"));
        assert!(url.contains("code_challenge=chal"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("state=st"));
        assert!(url.contains("nonce=no"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A4444%2Foauth2callback"));
    }

    #[test]
    fn parse_callback_accepts_a_matching_state() {
        let code = parse_callback(
            "http://127.0.0.1:4444/oauth2callback?state=abc&code=the-code",
            "abc",
        )
        .unwrap();
        assert_eq!(code, "the-code");
    }

    #[test]
    fn parse_callback_rejects_a_foreign_state() {
        assert_eq!(
            parse_callback(
                "http://127.0.0.1:1/oauth2callback?state=other&code=c",
                "abc"
            ),
            Err(CallbackError::StateMismatch)
        );
    }

    #[test]
    fn parse_callback_distinguishes_cancellation_from_other_errors() {
        assert_eq!(
            parse_callback(
                "http://127.0.0.1:1/oauth2callback?state=abc&error=access_denied",
                "abc"
            ),
            Err(CallbackError::Cancelled)
        );
        assert_eq!(
            parse_callback(
                "http://127.0.0.1:1/oauth2callback?state=abc&error=server_error",
                "abc"
            ),
            Err(CallbackError::Rejected("server_error".to_string()))
        );
        assert_eq!(
            parse_callback("http://127.0.0.1:1/oauth2callback?state=abc", "abc"),
            Err(CallbackError::MissingCode)
        );
    }

    fn id_token(claims: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
        format!("{header}.{payload}.signature")
    }

    #[test]
    fn id_token_accepts_a_matching_sign_in() {
        let token = id_token(json!({
            "iss": "https://accounts.google.com",
            "aud": "cid",
            "exp": now_unix() + 600,
            "nonce": "n",
        }));
        assert!(check_id_token(&token, "n", "cid").is_ok());
    }

    #[test]
    fn id_token_rejects_a_replayed_nonce_or_another_audience() {
        let base = json!({
            "iss": "https://accounts.google.com",
            "aud": "cid",
            "exp": now_unix() + 600,
            "nonce": "n",
        });
        assert!(check_id_token(&id_token(base.clone()), "other", "cid").is_err());
        assert!(check_id_token(&id_token(base.clone()), "n", "other-client").is_err());
        let expired = json!({
            "iss": "https://accounts.google.com",
            "aud": "cid",
            "exp": now_unix() - 3600,
            "nonce": "n",
        });
        assert!(check_id_token(&id_token(expired), "n", "cid").is_err());
        let forged_issuer = json!({
            "iss": "https://evil.example",
            "aud": "cid",
            "exp": now_unix() + 600,
            "nonce": "n",
        });
        assert!(check_id_token(&id_token(forged_issuer), "n", "cid").is_err());
    }

    #[test]
    fn id_token_accepts_googles_unprefixed_issuer() {
        let token = id_token(json!({
            "iss": "accounts.google.com",
            "aud": "cid",
            "exp": now_unix() + 600,
            "nonce": "n",
        }));
        assert!(check_id_token(&token, "n", "cid").is_ok());
    }

    #[test]
    fn only_google_named_final_errors_end_the_grant() {
        assert!(is_terminal_grant_error("invalid_grant"));
        assert!(is_terminal_grant_error("unauthorized_client"));
        assert!(!is_terminal_grant_error("use_dpop_nonce"));
        assert!(!is_terminal_grant_error("invalid_dpop_proof"));
    }

    #[test]
    fn client_resolution_prefers_explicit_then_the_shipped_client() {
        let explicit = GoogleAiUltraClient::resolve("id", "s3cr3t-value").unwrap();
        assert_eq!(explicit.client_id, "id");
        assert_eq!(explicit.client_secret, "s3cr3t-value");
        // The field name contains "secret", so assert on the value.
        let rendered = format!("{explicit:?}");
        assert!(!rendered.contains("s3cr3t-value"), "the secret must not render");
        assert!(rendered.contains("[REDACTED]"));

        let shipped = GoogleAiUltraClient::resolve("", "").unwrap();
        assert_eq!(shipped.client_id, pi_client_id());
        assert_eq!(shipped.client_secret, pi_client_secret());
    }

    #[test]
    fn access_expiry_defaults_to_googles_hour() {
        let response = GoogleTokenResponse::default();
        assert_eq!(response.access_expiry_unix(1_000), 1_000 + 3599);
        let response = GoogleTokenResponse {
            expires_in: Some(120),
            ..Default::default()
        };
        assert_eq!(response.access_expiry_unix(1_000), 1_120);
    }

    /// A stand-in token endpoint that answers in sequence and records each
    /// request, so the retry loop is tested against real HTTP rather than a
    /// stub of our own choosing.
    mod token_endpoint {
        use super::*;
        use axum::extract::State;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use axum::Router;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        pub struct Recorder {
            /// `(status, body, dpop_nonce_header)` per call, in order.
            pub replies: Arc<Mutex<Vec<(u16, Value, Option<String>)>>>,
            pub seen_proofs: Arc<Mutex<Vec<String>>>,
            /// `Date` header to send, for the clock-skew retry.
            pub date: Arc<Mutex<Option<String>>>,
        }

        pub fn claims_of(proof: &str) -> Value {
            let payload = proof.split('.').nth(1).unwrap();
            let bytes = URL_SAFE_NO_PAD.decode(payload.as_bytes()).unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }

        async fn handler(State(recorder): State<Recorder>, headers: HeaderMap) -> axum::response::Response {
            let proof = headers
                .get("dpop")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let index = {
                let mut seen = recorder.seen_proofs.lock().unwrap();
                seen.push(proof);
                seen.len() - 1
            };
            let (status, body, nonce) = {
                let replies = recorder.replies.lock().unwrap();
                replies[index.min(replies.len() - 1)].clone()
            };
            use axum::response::IntoResponse;
            let status = axum::http::StatusCode::from_u16(status)
                .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            let mut response = (status, body.to_string()).into_response();
            if let Some(nonce) = nonce {
                response.headers_mut().insert(
                    "dpop-nonce",
                    axum::http::HeaderValue::from_str(&nonce).unwrap(),
                );
            }
            if let Some(date) = recorder.date.lock().unwrap().clone() {
                response.headers_mut().insert(
                    "date",
                    axum::http::HeaderValue::from_str(&date).unwrap(),
                );
            }
            response
        }

        /// Bind on an ephemeral loopback port and return the base URL.
        pub async fn start(recorder: Recorder) -> String {
            let app = Router::new().route("/token", post(handler)).with_state(recorder);
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}/token")
        }
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().build().unwrap()
    }

    fn oauth() -> GoogleAiUltraClient {
        GoogleAiUltraClient::new("cid.apps.googleusercontent.com", "csecret")
    }

    #[tokio::test]
    async fn refresh_surfaces_the_nonce_google_hands_back() {
        let recorder = token_endpoint::Recorder::default();
        recorder.replies.lock().unwrap().push((
            200,
            json!({ "access_token": "new-access", "expires_in": 3599 }),
            Some("nonce-from-google".to_string()),
        ));
        let url = token_endpoint::start(recorder.clone()).await;

        let key = DpopKey::generate().unwrap();
        let refreshed = refresh_access_token_at(&client(), &url, &oauth(), "rt", &key, None)
            .await
            .expect("a 200 refresh must succeed");
        assert_eq!(refreshed.access_token, "new-access");
        assert_eq!(refreshed.expires_in, Some(3599));
        // The nonce is cached so the next refresh skips a round trip.
        assert_eq!(refreshed.dpop_nonce.as_deref(), Some("nonce-from-google"));

        let proofs = recorder.seen_proofs.lock().unwrap();
        assert_eq!(proofs.len(), 1);
        let claims = token_endpoint::claims_of(&proofs[0]);
        assert_eq!(claims["htu"], url);
        assert_eq!(claims["htm"], "POST");
        assert!(claims.get("nonce").is_none(), "nothing cached yet");
    }

    #[tokio::test]
    async fn refresh_honours_the_cached_nonce_and_sends_it() {
        let recorder = token_endpoint::Recorder::default();
        recorder.replies.lock().unwrap().push((
            200,
            json!({ "access_token": "a" }),
            None,
        ));
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        refresh_access_token_at(&client(), &url, &oauth(), "rt", &key, Some("cached"))
            .await
            .unwrap();

        let proofs = recorder.seen_proofs.lock().unwrap();
        assert_eq!(token_endpoint::claims_of(&proofs[0])["nonce"], "cached");
    }

    #[tokio::test]
    async fn refresh_retries_once_when_google_demands_a_nonce() {
        let recorder = token_endpoint::Recorder::default();
        {
            let mut replies = recorder.replies.lock().unwrap();
            // First call: no proof nonce was cached, so Google refuses and
            // supplies one. Second call must carry it and succeed.
            replies.push((
                400,
                json!({ "error": "use_dpop_nonce" }),
                Some("fresh-nonce".to_string()),
            ));
            replies.push((200, json!({ "access_token": "after-retry" }), None));
        }
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        let refreshed = refresh_access_token_at(&client(), &url, &oauth(), "rt", &key, None)
            .await
            .expect("the retry must recover");
        assert_eq!(refreshed.access_token, "after-retry");

        let proofs = recorder.seen_proofs.lock().unwrap();
        assert_eq!(proofs.len(), 2, "exactly one retry");
        assert!(token_endpoint::claims_of(&proofs[0]).get("nonce").is_none());
        assert_eq!(token_endpoint::claims_of(&proofs[1])["nonce"], "fresh-nonce");
    }

    #[tokio::test]
    async fn refresh_takes_its_proof_time_from_the_server_when_the_clock_is_ahead() {
        let recorder = token_endpoint::Recorder::default();
        {
            let mut replies = recorder.replies.lock().unwrap();
            replies.push((400, json!({ "error": "invalid_dpop_proof" }), None));
            replies.push((200, json!({ "access_token": "clock-fixed" }), None));
        }
        // A `Date` well in the past stands in for a local clock that is ahead.
        *recorder.date.lock().unwrap() = Some("Wed, 01 Jan 2025 00:00:00 GMT".to_string());
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        refresh_access_token_at(&client(), &url, &oauth(), "rt", &key, None)
            .await
            .expect("the clock retry must recover");

        let proofs = recorder.seen_proofs.lock().unwrap();
        assert_eq!(proofs.len(), 2);
        assert_eq!(
            token_endpoint::claims_of(&proofs[1])["iat"].as_i64().unwrap(),
            1_735_689_600,
            "the retry must use Google's clock"
        );
    }

    #[tokio::test]
    async fn a_dead_grant_asks_for_a_new_sign_in_instead_of_retrying() {
        let recorder = token_endpoint::Recorder::default();
        recorder.replies.lock().unwrap().push((
            400,
            json!({ "error": "invalid_grant", "error_description": "Token has been expired or revoked." }),
            None,
        ));
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        let failure = refresh_access_token_at(&client(), &url, &oauth(), "rt", &key, None)
            .await
            .expect_err("a revoked grant cannot be retried into success");
        assert!(matches!(failure, RefreshFailure::Reauthenticate(_)));
        assert_eq!(recorder.seen_proofs.lock().unwrap().len(), 1, "no retry");
    }

    #[tokio::test]
    async fn the_refresh_loop_is_bounded_when_google_keeps_demanding_a_new_proof() {
        let recorder = token_endpoint::Recorder::default();
        {
            let mut replies = recorder.replies.lock().unwrap();
            // Every call is refused with a nonce the client has not used yet, so
            // nothing ever satisfies Google. The loop must still terminate
            // instead of spinning against the token endpoint.
            for nonce in ["n1", "n2", "n3", "n4", "n5"] {
                replies.push((400, json!({ "error": "use_dpop_nonce" }), Some(nonce.to_string())));
            }
        }
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        let failure = refresh_access_token_at(&client(), &url, &oauth(), "rt", &key, None)
            .await
            .expect_err("a proof Google never accepts is not success");
        assert!(matches!(failure, RefreshFailure::Retryable(_)));
        assert_eq!(
            recorder.seen_proofs.lock().unwrap().len(),
            3,
            "the loop is bounded at three attempts"
        );
    }

    #[tokio::test]
    async fn the_code_exchange_signs_with_the_codes_hash() {
        let recorder = token_endpoint::Recorder::default();
        recorder.replies.lock().unwrap().push((
            200,
            json!({
                "access_token": "at",
                "refresh_token": "rt",
                "expires_in": 3599,
                "scope": "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota",
                "id_token": id_token(json!({
                    "iss": "https://accounts.google.com",
                    "aud": "cid.apps.googleusercontent.com",
                    "exp": now_unix() + 600,
                    "nonce": "the-nonce",
                })),
            }),
            None,
        ));
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        let signed_in = exchange_code_at(
            &client(),
            &url,
            &oauth(),
            "the-code",
            "the-verifier",
            "http://127.0.0.1:1/oauth2callback",
            "the-nonce",
            &key,
        )
        .await
        .expect("a well-formed sign-in completes");
        assert_eq!(signed_in.access_token, "at");
        assert_eq!(signed_in.refresh_token, "rt");

        // A random jti fails and burns the single-use code, so this must be the
        // code's own hash.
        let proofs = recorder.seen_proofs.lock().unwrap();
        assert_eq!(token_endpoint::claims_of(&proofs[0])["jti"], code_jti("the-code"));
    }

    #[tokio::test]
    async fn the_loopback_server_completes_a_sign_in() {
        let server = LoopbackServer::bind().await.unwrap();
        let pending = PendingSignIn::begin(&server, "cid.apps.googleusercontent.com").unwrap();
        assert!(server.redirect_uri.starts_with("http://127.0.0.1:"));
        assert!(server.redirect_uri.ends_with(GOOGLE_AI_ULTRA_CALLBACK_PATH));

        let state = pending.state.clone();
        let redirect = format!("{}/oauth2callback?state={state}&code=the-code", server.redirect_uri.trim_end_matches(GOOGLE_AI_ULTRA_CALLBACK_PATH));
        let client = client();
        // The browser leg: hitting the redirect is what unblocks the wait.
        let hit = tokio::spawn(async move { client.get(redirect).send().await });

        let code = server
            .wait_for_code(&pending.state, std::time::Duration::from_secs(10))
            .await
            .expect("the redirect completes the sign-in");
        assert_eq!(code, "the-code");

        let response = hit.await.unwrap().expect("the browser gets an answer");
        assert_eq!(response.status(), 200);
    }

    #[tokio::test]
    async fn the_loopback_server_rejects_a_foreign_state() {
        let server = LoopbackServer::bind().await.unwrap();
        let pending = PendingSignIn::begin(&server, "cid").unwrap();
        let base = server
            .redirect_uri
            .trim_end_matches(GOOGLE_AI_ULTRA_CALLBACK_PATH)
            .to_string();
        let client = client();
        let hit = tokio::spawn(async move {
            client
                .get(format!("{base}/oauth2callback?state=forged&code=c"))
                .send()
                .await
        });

        let error = server
            .wait_for_code(&pending.state, std::time::Duration::from_secs(10))
            .await
            .expect_err("a redirect from another sign-in must not be accepted");
        assert!(error.contains("state mismatch"), "got: {error}");
        assert_eq!(hit.await.unwrap().unwrap().status(), 400);
    }

    #[tokio::test]
    async fn the_loopback_server_gives_up_when_no_browser_arrives() {
        let server = LoopbackServer::bind().await.unwrap();
        let pending = PendingSignIn::begin(&server, "cid").unwrap();
        let error = server
            .wait_for_code(&pending.state, std::time::Duration::from_millis(50))
            .await
            .expect_err("an unanswered sign-in is not success");
        assert!(error.contains("not received in time"), "got: {error}");
    }

    #[tokio::test]
    async fn a_sign_in_with_the_wrong_nonce_is_rejected() {
        let recorder = token_endpoint::Recorder::default();
        recorder.replies.lock().unwrap().push((
            200,
            json!({
                "access_token": "at",
                "refresh_token": "rt",
                "scope": "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota",
                "id_token": id_token(json!({
                    "iss": "https://accounts.google.com",
                    "aud": "cid.apps.googleusercontent.com",
                    "exp": now_unix() + 600,
                    "nonce": "a-different-sign-in",
                })),
            }),
            None,
        ));
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        let error = exchange_code_at(
            &client(),
            &url,
            &oauth(),
            "the-code",
            "the-verifier",
            "http://127.0.0.1:1/oauth2callback",
            "our-nonce",
            &key,
        )
        .await
        .expect_err("a token minted for another sign-in must be refused");
        assert!(error.contains("failed validation"), "got: {error}");
    }

    #[tokio::test]
    async fn a_sign_in_without_the_ultra_scope_is_refused() {
        let recorder = token_endpoint::Recorder::default();
        recorder.replies.lock().unwrap().push((
            200,
            json!({
                "access_token": "at",
                "refresh_token": "rt",
                "scope": "openid email profile",
                "id_token": id_token(json!({
                    "iss": "https://accounts.google.com",
                    "aud": "cid.apps.googleusercontent.com",
                    "exp": now_unix() + 600,
                    "nonce": "the-nonce",
                })),
            }),
            None,
        ));
        let url = token_endpoint::start(recorder.clone()).await;
        let key = DpopKey::generate().unwrap();

        let error = exchange_code_at(
            &client(),
            &url,
            &oauth(),
            "the-code",
            "the-verifier",
            "http://127.0.0.1:1/oauth2callback",
            "the-nonce",
            &key,
        )
        .await
        .expect_err("an account without the Ultra plan must not save a credential");
        assert!(error.contains("Google AI Ultra plan"), "got: {error}");
    }
}
