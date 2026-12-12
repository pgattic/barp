//! OpenID Connect login (authorization code flow with PKCE S256).
//!
//! The in-flight login (state, nonce, PKCE verifier, return path) lives in a
//! short-lived, HMAC-signed, HttpOnly cookie scoped to `/auth/oidc`, so there
//! is no server-side table for unauthenticated clients to fill up. The signing
//! key is random per process; a restart just makes in-flight logins retry.

use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, ensure, Context};
use axum::{
    extract::{ConnectInfo, Query, State},
    http::{
        header::{self, HeaderMap},
        StatusCode,
    },
    response::{IntoResponse, Redirect, Response},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{
    decode, decode_header,
    jwk::{Jwk, PublicKeyUse},
    Algorithm, DecodingKey, Validation,
};
use rand::{rngs::SysRng, TryRng};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::{
    app::{AppError, AppState},
    auth::{
        constant_time_eq, cookie_header, cookie_value, create_session, expired_cookie,
        login_page_html, new_token, sanitize_next, session_cookie_value, NextQuery, User,
    },
    config::OidcConfig,
};

pub(crate) const LOGIN_PATH: &str = "/auth/oidc/login";
pub(crate) const CALLBACK_PATH: &str = "/auth/oidc/callback";
const FLOW_COOKIE: &str = "barp_oidc";
const FLOW_COOKIE_PATH: &str = "/auth/oidc";
const FLOW_MAX_AGE_SECS: u64 = 10 * 60;
const METADATA_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Minimum gap between JWKS refetches triggered by an unknown `kid`.
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Asymmetric algorithms only: accepting HS* would let anyone holding the
/// client secret (or a confused key lookup) mint tokens. Kanidm uses ES256.
const ALLOWED_ALGORITHMS: &[Algorithm] = &[
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::EdDSA,
];

type HmacSha256 = Hmac<Sha256>;

pub(crate) struct OidcClient {
    config: OidcConfig,
    issuer: String,
    client_secret: String,
    redirect_uri: String,
    https_only: bool,
    http: OnceLock<reqwest::Client>,
    flow_key: [u8; 32],
    provider: Mutex<Option<Arc<Provider>>>,
}

struct Provider {
    metadata: ProviderMetadata,
    keys: Vec<Jwk>,
    fetched_at: Instant,
    keys_fetched_at: Instant,
}

#[derive(Debug, Clone, Deserialize)]
struct ProviderMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    code_challenge_methods_supported: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawJwkSet {
    keys: Vec<Value>,
}

/// What we remember between the redirect to the provider and the callback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingLogin {
    state: String,
    nonce: String,
    verifier: String,
    next: String,
    /// Unix seconds.
    expires: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) username: String,
    pub(crate) groups: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
enum TokenError {
    #[error("invalid ID token: no signing key matches")]
    UnknownKey,
    #[error("invalid ID token: {0}")]
    Invalid(String),
}

impl OidcClient {
    pub(crate) async fn new(config: OidcConfig, public_origin: &str) -> anyhow::Result<Self> {
        ensure!(
            !config.client_id.is_empty(),
            "oidc.client_id must not be empty"
        );
        ensure!(
            !config.username_claim.is_empty(),
            "oidc.username_claim must not be empty"
        );
        let issuer = config.issuer.trim_end_matches('/').to_string();
        let issuer_url = Url::parse(&issuer).context("oidc.issuer is not a valid URL")?;
        ensure!(
            matches!(issuer_url.scheme(), "https" | "http"),
            "oidc.issuer must be an http(s) URL"
        );
        if issuer_url.scheme() == "http" {
            warn!(%issuer, "oidc.issuer is not HTTPS; only use this for local testing");
        }
        let client_secret = read_secret(&config.client_secret_file).await?;
        let mut flow_key = [0_u8; 32];
        SysRng
            .try_fill_bytes(&mut flow_key)
            .map_err(|err| anyhow!("OS random number generator failed: {err}"))?;
        if config.auto_create_users && config.allowed_groups.is_empty() {
            warn!(
                "oidc.auto_create_users is on without oidc.allowed_groups: anyone the \
                 provider issues a token to for this client can sign in"
            );
        }
        Ok(Self {
            redirect_uri: format!("{public_origin}{CALLBACK_PATH}"),
            https_only: issuer_url.scheme() == "https",
            config,
            issuer,
            client_secret,
            http: OnceLock::new(),
            flow_key,
            provider: Mutex::new(None),
        })
    }

    /// Built on first use: loading the OS trust store fails when it is
    /// missing, and that should break OIDC, not BARP's startup.
    fn http(&self) -> anyhow::Result<&reqwest::Client> {
        if let Some(client) = self.http.get() {
            return Ok(client);
        }
        // rustls with the OS trust store (/etc/ssl/certs, or SSL_CERT_FILE).
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .connect_timeout(HTTP_TIMEOUT)
            .https_only(self.https_only)
            .user_agent(concat!("barp/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed to build OIDC HTTP client (are CA certificates installed?)")?;
        Ok(self.http.get_or_init(|| client))
    }

    pub(crate) fn display_name(&self) -> &str {
        &self.config.display_name
    }

    pub(crate) fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Fetches (or reuses) discovery metadata and signing keys. Done lazily so
    /// BARP still starts, and password logins still work, while the provider
    /// is unreachable.
    async fn provider(&self, refresh_keys: bool) -> anyhow::Result<Arc<Provider>> {
        let mut cached = self.provider.lock().await;
        if let Some(provider) = cached.as_ref() {
            let fresh = provider.fetched_at.elapsed() < METADATA_MAX_AGE;
            let keys_cooling = provider.keys_fetched_at.elapsed() < JWKS_REFRESH_COOLDOWN;
            if fresh && !(refresh_keys && !keys_cooling) {
                return Ok(provider.clone());
            }
            if fresh {
                let keys = self.fetch_keys(&provider.metadata.jwks_uri).await?;
                let refreshed = Arc::new(Provider {
                    metadata: provider.metadata.clone(),
                    keys,
                    fetched_at: provider.fetched_at,
                    keys_fetched_at: Instant::now(),
                });
                *cached = Some(refreshed.clone());
                return Ok(refreshed);
            }
        }
        let metadata = self.fetch_metadata().await?;
        let keys = self.fetch_keys(&metadata.jwks_uri).await?;
        let now = Instant::now();
        let provider = Arc::new(Provider {
            metadata,
            keys,
            fetched_at: now,
            keys_fetched_at: now,
        });
        *cached = Some(provider.clone());
        Ok(provider)
    }

    async fn fetch_metadata(&self) -> anyhow::Result<ProviderMetadata> {
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let metadata: ProviderMetadata = self
            .http()?
            .get(&url)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .with_context(|| format!("failed to fetch OIDC discovery document {url}"))?
            .json()
            .await
            .with_context(|| format!("invalid OIDC discovery document at {url}"))?;
        validate_metadata(&metadata, &self.issuer)?;
        info!(issuer = %metadata.issuer, "loaded OIDC provider metadata");
        Ok(metadata)
    }

    async fn fetch_keys(&self, jwks_uri: &str) -> anyhow::Result<Vec<Jwk>> {
        let raw: RawJwkSet = self
            .http()?
            .get(jwks_uri)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .with_context(|| format!("failed to fetch OIDC signing keys {jwks_uri}"))?
            .json()
            .await
            .with_context(|| format!("invalid OIDC signing keys at {jwks_uri}"))?;
        // Skip key types we do not understand instead of failing the set.
        let keys = raw
            .keys
            .into_iter()
            .filter_map(|key| serde_json::from_value::<Jwk>(key).ok())
            .collect::<Vec<_>>();
        ensure!(
            !keys.is_empty(),
            "OIDC provider published no usable signing keys"
        );
        Ok(keys)
    }

    /// Builds the provider redirect and the signed flow cookie value.
    async fn begin(&self, next: &str) -> anyhow::Result<(String, String)> {
        let provider = self.provider(false).await?;
        let pending = PendingLogin {
            state: new_token(),
            nonce: new_token(),
            verifier: new_token(),
            next: next.to_string(),
            expires: unix_now() + FLOW_MAX_AGE_SECS,
        };
        let mut url = Url::parse(&provider.metadata.authorization_endpoint)
            .context("invalid authorization_endpoint")?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", &self.config.effective_scopes().join(" "))
            .append_pair("state", &pending.state)
            .append_pair("nonce", &pending.nonce)
            .append_pair("code_challenge", &pkce_challenge(&pending.verifier))
            .append_pair("code_challenge_method", "S256");
        Ok((url.into(), self.seal(&pending)?))
    }

    fn seal(&self, pending: &PendingLogin) -> anyhow::Result<String> {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(pending)?);
        let mut mac = HmacSha256::new_from_slice(&self.flow_key).expect("HMAC takes any key");
        mac.update(payload.as_bytes());
        let tag = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        Ok(format!("{payload}.{tag}"))
    }

    fn open(&self, sealed: &str) -> Option<PendingLogin> {
        let (payload, tag) = sealed.split_once('.')?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        let mut mac = HmacSha256::new_from_slice(&self.flow_key).expect("HMAC takes any key");
        mac.update(payload.as_bytes());
        mac.verify_slice(&tag).ok()?;
        let pending: PendingLogin =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        (pending.expires > unix_now()).then_some(pending)
    }

    /// Exchanges the authorization code and validates the resulting ID token.
    async fn complete(&self, pending: &PendingLogin, code: &str) -> anyhow::Result<Identity> {
        let provider = self.provider(false).await?;
        let response = self
            .http()?
            .post(&provider.metadata.token_endpoint)
            .basic_auth(
                form_encode(&self.config.client_id),
                Some(form_encode(&self.client_secret)),
            )
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", self.redirect_uri.as_str()),
                ("code_verifier", pending.verifier.as_str()),
            ])
            .send()
            .await
            .context("token request failed")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "token endpoint returned {status}: {}",
                body.chars().take(300).collect::<String>()
            );
        }
        let tokens: TokenResponse = response.json().await.context("invalid token response")?;
        let id_token = tokens
            .id_token
            .ok_or_else(|| anyhow!("token response has no id_token"))?;

        let mut claims = match validate_id_token(
            &id_token,
            &provider.keys,
            &provider.metadata.issuer,
            &self.config.client_id,
            &pending.nonce,
        ) {
            Err(TokenError::UnknownKey) => {
                // The provider may have rotated keys since we cached them.
                let provider = self.provider(true).await?;
                validate_id_token(
                    &id_token,
                    &provider.keys,
                    &provider.metadata.issuer,
                    &self.config.client_id,
                    &pending.nonce,
                )?
            }
            other => other?,
        };

        let needs_userinfo = !claims.contains_key(&self.config.username_claim)
            || (!self.config.allowed_groups.is_empty()
                && !claims.contains_key(&self.config.groups_claim));
        if needs_userinfo {
            if let (Some(endpoint), Some(access_token)) = (
                provider.metadata.userinfo_endpoint.as_deref(),
                tokens.access_token.as_deref(),
            ) {
                let userinfo = self.fetch_userinfo(endpoint, access_token).await?;
                merge_userinfo(&mut claims, userinfo)?;
            }
        }

        identity_from_claims(
            &claims,
            &self.config.username_claim,
            &self.config.groups_claim,
        )
    }

    async fn fetch_userinfo(
        &self,
        endpoint: &str,
        access_token: &str,
    ) -> anyhow::Result<Map<String, Value>> {
        self.http()?
            .get(endpoint)
            .bearer_auth(access_token)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .context("userinfo request failed")?
            .json()
            .await
            .context("invalid userinfo response")
    }

    fn resolve_user(&self, state: &AppState, identity: &Identity) -> Result<User, &'static str> {
        if !self.config.allowed_groups.is_empty()
            && !in_allowed_group(&identity.groups, &self.config.allowed_groups)
        {
            return Err("Your account is not allowed to use BARP.");
        }
        if let Some(user) = state.users.get(&identity.username) {
            return Ok(user.clone());
        }
        if self.config.auto_create_users && valid_auto_username(&identity.username) {
            return Ok(User {
                username: identity.username.clone(),
                password_hash: None,
                options: state.default_options.clone(),
            });
        }
        Err("Your account is not set up in BARP.")
    }
}

fn validate_metadata(metadata: &ProviderMetadata, issuer: &str) -> anyhow::Result<()> {
    ensure!(
        metadata.issuer.trim_end_matches('/') == issuer,
        "OIDC discovery issuer {:?} does not match configured issuer {issuer:?}",
        metadata.issuer
    );
    let secure = issuer.starts_with("https://");
    for (name, endpoint) in [
        (
            "authorization_endpoint",
            Some(&metadata.authorization_endpoint),
        ),
        ("token_endpoint", Some(&metadata.token_endpoint)),
        ("jwks_uri", Some(&metadata.jwks_uri)),
        ("userinfo_endpoint", metadata.userinfo_endpoint.as_ref()),
    ] {
        let Some(endpoint) = endpoint else { continue };
        let url = Url::parse(endpoint).with_context(|| format!("invalid {name}"))?;
        ensure!(
            url.scheme() == "https" || (!secure && url.scheme() == "http"),
            "{name} must use HTTPS: {endpoint}"
        );
    }
    if let Some(methods) = &metadata.code_challenge_methods_supported {
        ensure!(
            methods.iter().any(|method| method == "S256"),
            "OIDC provider does not support PKCE S256"
        );
    }
    Ok(())
}

/// Verifies signature, issuer, audience, expiry and nonce. Returns the claims.
fn validate_id_token(
    token: &str,
    keys: &[Jwk],
    issuer: &str,
    client_id: &str,
    nonce: &str,
) -> Result<Map<String, Value>, TokenError> {
    let header =
        decode_header(token).map_err(|err| TokenError::Invalid(format!("bad header: {err}")))?;
    if !ALLOWED_ALGORITHMS.contains(&header.alg) {
        return Err(TokenError::Invalid(format!(
            "unsupported signing algorithm {:?}",
            header.alg
        )));
    }
    let key = select_key(keys, header.kid.as_deref(), header.alg)?;

    let mut validation = Validation::new(header.alg);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[client_id]);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation.leeway = 60;
    let claims = decode::<Map<String, Value>>(token, &key, &validation)
        .map_err(|err| TokenError::Invalid(err.to_string()))?
        .claims;

    let token_nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    if nonce.is_empty() || !constant_time_eq(token_nonce, nonce) {
        return Err(TokenError::Invalid("nonce mismatch".into()));
    }
    // With several audiences the authorized party must be us (OIDC Core 3.1.3.7).
    let multiple_audiences = claims
        .get("aud")
        .and_then(Value::as_array)
        .is_some_and(|aud| aud.len() > 1);
    match claims.get("azp").and_then(Value::as_str) {
        Some(azp) if azp != client_id => {
            return Err(TokenError::Invalid("azp is not this client".into()))
        }
        None if multiple_audiences => {
            return Err(TokenError::Invalid(
                "azp missing for multiple audiences".into(),
            ))
        }
        _ => {}
    }
    Ok(claims)
}

fn select_key(keys: &[Jwk], kid: Option<&str>, alg: Algorithm) -> Result<DecodingKey, TokenError> {
    let mut candidates = keys.iter().filter(|key| {
        let usable = !matches!(
            key.common.public_key_use,
            Some(ref usage) if *usage != PublicKeyUse::Signature
        );
        let alg_ok = key
            .common
            .key_algorithm
            .is_none_or(|key_alg| format!("{key_alg:?}") == format!("{alg:?}"));
        let kid_ok = kid.is_none_or(|kid| key.common.key_id.as_deref() == Some(kid));
        usable && alg_ok && kid_ok
    });
    let jwk = candidates.next().ok_or(TokenError::UnknownKey)?;
    if kid.is_none() && candidates.next().is_some() {
        return Err(TokenError::Invalid(
            "ID token has no kid and the provider has several keys".into(),
        ));
    }
    let key = DecodingKey::from_jwk(jwk)
        .map_err(|err| TokenError::Invalid(format!("unusable signing key: {err}")))?;
    if key.family() != alg.family() {
        return Err(TokenError::Invalid(
            "signing key type does not match alg".into(),
        ));
    }
    Ok(key)
}

fn merge_userinfo(
    claims: &mut Map<String, Value>,
    userinfo: Map<String, Value>,
) -> anyhow::Result<()> {
    // OIDC Core 5.3.2: the userinfo `sub` must match the ID token.
    ensure!(
        userinfo.get("sub").is_some() && userinfo.get("sub") == claims.get("sub"),
        "userinfo sub does not match ID token"
    );
    for (key, value) in userinfo {
        claims.entry(key).or_insert(value);
    }
    Ok(())
}

fn identity_from_claims(
    claims: &Map<String, Value>,
    username_claim: &str,
    groups_claim: &str,
) -> anyhow::Result<Identity> {
    let username = claims
        .get(username_claim)
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow!("ID token has no string {username_claim:?} claim"))?
        .to_string();
    let groups = match claims.get(groups_claim) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(Value::String(group)) => vec![group.clone()],
        _ => Vec::new(),
    };
    Ok(Identity { username, groups })
}

/// Kanidm emits groups as `name@domain`; a configured name without `@` matches
/// the name part so configs need not repeat the domain.
fn in_allowed_group(groups: &[String], allowed: &[String]) -> bool {
    groups.iter().any(|group| {
        allowed.iter().any(|wanted| {
            group == wanted
                || (!wanted.contains('@')
                    && group
                        .split_once('@')
                        .is_some_and(|(name, _)| name == wanted))
        })
    })
}

/// Auto-created usernames become save directory names, so keep them boring.
fn valid_auto_username(username: &str) -> bool {
    (1..=64).contains(&username.len())
        && !username.starts_with('.')
        && username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// RFC 6749 2.3.1: client credentials are form-encoded before Basic auth.
fn form_encode(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

async fn read_secret(path: &Path) -> anyhow::Result<String> {
    let secret = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("failed to read oidc.client_secret_file {}", path.display()))?;
    let secret = secret.trim().to_string();
    ensure!(
        !secret.is_empty(),
        "oidc.client_secret_file {} is empty",
        path.display()
    );
    Ok(secret)
}

pub(crate) async fn oidc_login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> Response {
    let Some(oidc) = state.oidc.clone() else {
        return AppError::NotFound.into_response();
    };
    let next = sanitize_next(query.next.as_deref());
    match oidc.begin(&next).await {
        Ok((location, sealed)) => {
            let mut response_headers = HeaderMap::new();
            response_headers.insert(
                header::SET_COOKIE,
                cookie_header(
                    FLOW_COOKIE,
                    &sealed,
                    FLOW_COOKIE_PATH,
                    FLOW_MAX_AGE_SECS,
                    state.http.is_https(&headers, peer),
                ),
            );
            response_headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            (response_headers, Redirect::to(&location)).into_response()
        }
        Err(err) => {
            warn!(error = %format!("{err:#}"), "could not start OIDC login");
            (
                StatusCode::BAD_GATEWAY,
                login_page_html(
                    &state,
                    &next,
                    Some("Single sign-on is unavailable right now. Try again later."),
                ),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct CallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

pub(crate) async fn oidc_callback(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(oidc) = state.oidc.clone() else {
        return AppError::NotFound.into_response();
    };
    let secure = state.http.is_https(&headers, peer);
    let mut response_headers = HeaderMap::new();
    response_headers.append(
        header::SET_COOKIE,
        expired_cookie(FLOW_COOKIE, FLOW_COOKIE_PATH, secure),
    );
    let fail = |status: StatusCode, next: &str, message: &str, headers: HeaderMap| {
        (
            status,
            headers,
            login_page_html(&state, next, Some(message)),
        )
            .into_response()
    };

    let Some(pending) = cookie_value(&headers, FLOW_COOKIE).and_then(|value| oidc.open(&value))
    else {
        return fail(
            StatusCode::BAD_REQUEST,
            "/",
            "Sign-in expired or was started in another browser. Please try again.",
            response_headers,
        );
    };
    if let Some(error) = &query.error {
        warn!(
            %error,
            description = query.error_description.as_deref().unwrap_or(""),
            "OIDC provider returned an error"
        );
        return fail(
            StatusCode::UNAUTHORIZED,
            &pending.next,
            "Sign-in was cancelled or denied.",
            response_headers,
        );
    }
    let state_ok = query
        .state
        .as_deref()
        .is_some_and(|value| constant_time_eq(value, &pending.state));
    let Some(code) = query.code.as_deref().filter(|_| state_ok) else {
        warn!("OIDC callback with missing code or mismatched state");
        return fail(
            StatusCode::BAD_REQUEST,
            &pending.next,
            "Sign-in failed. Please try again.",
            response_headers,
        );
    };

    let ip = state.http.client_ip(&headers, peer);
    if !state.login_limiter.try_begin(ip, "").await {
        warn!(%ip, "OIDC callback rate limited");
        return fail(
            StatusCode::TOO_MANY_REQUESTS,
            &pending.next,
            "Too many failed login attempts. Try again in a few minutes.",
            response_headers,
        );
    }
    let identity = match oidc.complete(&pending, code).await {
        Ok(identity) => identity,
        Err(err) => {
            warn!(error = %format!("{err:#}"), "OIDC login failed");
            return fail(
                StatusCode::UNAUTHORIZED,
                &pending.next,
                "Sign-in failed. Please try again.",
                response_headers,
            );
        }
    };
    state.login_limiter.succeeded(ip, "").await;
    let user = match oidc.resolve_user(&state, &identity) {
        Ok(user) => user,
        Err(message) => {
            warn!(
                username = %identity.username,
                groups = ?identity.groups,
                "OIDC user rejected"
            );
            return fail(
                StatusCode::FORBIDDEN,
                &pending.next,
                message,
                response_headers,
            );
        }
    };

    info!(username = %user.username, "user logged in via OIDC");
    let previous = cookie_value(&headers, "barp_session");
    let token = create_session(&state, user, previous).await;
    response_headers.append(header::SET_COOKIE, session_cookie_value(&token, secure));
    (response_headers, Redirect::to(&pending.next)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};

    // Throwaway P-256 key, only used to sign test tokens.
    const TEST_EC_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgMnmqDZbd2b9eJSmN
TiNecZngKuHBAypAF1rl/qNEAvmhRANCAAQJArmfqYy6hjlhP4UCMB+eJpk3bQGB
/u9dFMSDcmaHPhyH0oRScQP7VuBJ/bzaZVeTLe+dzQrMBP3EVoqLz35K
-----END PRIVATE KEY-----";
    const ISSUER: &str = "https://auth.example.com/oauth2/openid/barp";

    fn signing_key() -> EncodingKey {
        EncodingKey::from_ec_pem(TEST_EC_KEY.as_bytes()).unwrap()
    }

    fn public_jwk(kid: &str) -> Jwk {
        let mut jwk = Jwk::from_encoding_key(&signing_key(), Algorithm::ES256).unwrap();
        jwk.common.key_id = Some(kid.to_string());
        jwk
    }

    fn claims(nonce: &str) -> Value {
        serde_json::json!({
            "iss": ISSUER,
            "sub": "00000000-0000-0000-0000-000000000001",
            "aud": "barp",
            "exp": unix_now() + 300,
            "iat": unix_now(),
            "nonce": nonce,
            "preferred_username": "pgattic",
            "groups": ["barp_users@auth.example.com", "admins@auth.example.com"],
        })
    }

    fn sign(claims: &Value, kid: &str) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(kid.to_string());
        encode(&header, claims, &signing_key()).unwrap()
    }

    #[test]
    fn accepts_valid_es256_id_token() {
        let token = sign(&claims("n0nce"), "k1");
        let claims =
            validate_id_token(&token, &[public_jwk("k1")], ISSUER, "barp", "n0nce").unwrap();
        let identity = identity_from_claims(&claims, "preferred_username", "groups").unwrap();
        assert_eq!(identity.username, "pgattic");
        assert_eq!(identity.groups.len(), 2);
    }

    #[test]
    fn rejects_bad_nonce_issuer_audience_and_expiry() {
        let keys = [public_jwk("k1")];
        let token = sign(&claims("n0nce"), "k1");
        assert!(validate_id_token(&token, &keys, ISSUER, "barp", "other").is_err());
        assert!(validate_id_token(&token, &keys, "https://evil.test", "barp", "n0nce").is_err());
        assert!(validate_id_token(&token, &keys, ISSUER, "not-barp", "n0nce").is_err());

        let mut expired = claims("n0nce");
        expired["exp"] = (unix_now() - 3600).into();
        assert!(validate_id_token(&sign(&expired, "k1"), &keys, ISSUER, "barp", "n0nce").is_err());

        let mut no_nonce = claims("n0nce");
        no_nonce.as_object_mut().unwrap().remove("nonce");
        assert!(validate_id_token(&sign(&no_nonce, "k1"), &keys, ISSUER, "barp", "").is_err());

        let mut wrong_azp = claims("n0nce");
        wrong_azp["aud"] = serde_json::json!(["barp", "other"]);
        assert!(
            validate_id_token(&sign(&wrong_azp, "k1"), &keys, ISSUER, "barp", "n0nce").is_err()
        );
        wrong_azp["azp"] = "barp".into();
        assert!(validate_id_token(&sign(&wrong_azp, "k1"), &keys, ISSUER, "barp", "n0nce").is_ok());
    }

    #[test]
    fn rejects_tampered_tokens_and_symmetric_algorithms() {
        let keys = [public_jwk("k1")];
        let token = sign(&claims("n0nce"), "k1");
        let (head, rest) = token.split_once('.').unwrap();
        let (_, signature) = rest.split_once('.').unwrap();
        let mut forged = claims("n0nce");
        forged["preferred_username"] = "admin".into();
        let forged_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        let tampered = format!("{head}.{forged_payload}.{signature}");
        assert!(validate_id_token(&tampered, &keys, ISSUER, "barp", "n0nce").is_err());

        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("k1".into());
        let hs = encode(
            &header,
            &claims("n0nce"),
            &EncodingKey::from_secret(b"client-secret").unwrap(),
        )
        .unwrap();
        assert!(matches!(
            validate_id_token(&hs, &keys, ISSUER, "barp", "n0nce"),
            Err(TokenError::Invalid(_))
        ));
    }

    #[test]
    fn unknown_kid_requests_key_refresh() {
        let token = sign(&claims("n0nce"), "rotated");
        assert!(matches!(
            validate_id_token(&token, &[public_jwk("k1")], ISSUER, "barp", "n0nce"),
            Err(TokenError::UnknownKey)
        ));
    }

    #[test]
    fn matches_kanidm_style_groups() {
        let groups = vec!["barp_users@auth.example.com".to_string()];
        assert!(in_allowed_group(&groups, &["barp_users".into()]));
        assert!(in_allowed_group(
            &groups,
            &["barp_users@auth.example.com".into()]
        ));
        assert!(!in_allowed_group(&groups, &["barp".into()]));
        assert!(!in_allowed_group(
            &groups,
            &["barp_users@other.example.com".into()]
        ));
        assert!(!in_allowed_group(&[], &["barp_users".into()]));
    }

    #[test]
    fn auto_created_usernames_are_path_safe() {
        assert!(valid_auto_username("skylar"));
        assert!(valid_auto_username("a.b_c-1"));
        assert!(!valid_auto_username(""));
        assert!(!valid_auto_username(".."));
        assert!(!valid_auto_username(".hidden"));
        assert!(!valid_auto_username("a/b"));
        assert!(!valid_auto_username("pgattic@auth.example.com"));
        assert!(!valid_auto_username(&"x".repeat(65)));
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn rejects_mismatched_discovery_metadata() {
        let metadata = ProviderMetadata {
            issuer: ISSUER.into(),
            authorization_endpoint: "https://auth.example.com/ui/oauth2".into(),
            token_endpoint: "https://auth.example.com/oauth2/token".into(),
            jwks_uri: format!("{ISSUER}/public_key.jwk"),
            userinfo_endpoint: None,
            code_challenge_methods_supported: Some(vec!["S256".into()]),
        };
        assert!(validate_metadata(&metadata, ISSUER).is_ok());
        assert!(validate_metadata(&metadata, "https://auth.example.com/other").is_err());
        let mut plain = metadata.clone();
        plain.token_endpoint = "http://auth.example.com/oauth2/token".into();
        assert!(validate_metadata(&plain, ISSUER).is_err());
        let mut no_s256 = metadata;
        no_s256.code_challenge_methods_supported = Some(vec!["plain".into()]);
        assert!(validate_metadata(&no_s256, ISSUER).is_err());
    }

    #[tokio::test]
    async fn flow_cookie_is_tamper_proof_and_expires() {
        let dir = std::env::temp_dir().join(format!("barp-oidc-test-{}", new_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret");
        std::fs::write(&secret, "s3cret\n").unwrap();
        let client = OidcClient::new(
            OidcConfig {
                issuer: format!("{ISSUER}/"),
                client_id: "barp".into(),
                client_secret_file: secret,
                display_name: "Kanidm".into(),
                scopes: vec!["openid".into(), "profile".into()],
                username_claim: "preferred_username".into(),
                groups_claim: "groups".into(),
                allowed_groups: Vec::new(),
                auto_create_users: false,
            },
            "https://roms.example.com",
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(client.client_secret, "s3cret");
        assert_eq!(client.issuer, ISSUER);
        assert_eq!(
            client.redirect_uri(),
            "https://roms.example.com/auth/oidc/callback"
        );

        let pending = PendingLogin {
            state: "s".into(),
            nonce: "n".into(),
            verifier: "v".into(),
            next: "/nes".into(),
            expires: unix_now() + 60,
        };
        let sealed = client.seal(&pending).unwrap();
        assert_eq!(client.open(&sealed), Some(pending.clone()));

        let (payload, tag) = sealed.split_once('.').unwrap();
        let mut evil = pending.clone();
        evil.next = "/elsewhere".into();
        let evil_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&evil).unwrap());
        assert_eq!(client.open(&format!("{evil_payload}.{tag}")), None);
        assert_eq!(client.open(payload), None);

        let mut expired = pending;
        expired.expires = unix_now() - 1;
        assert_eq!(client.open(&client.seal(&expired).unwrap()), None);
    }

    #[test]
    fn userinfo_must_match_subject() {
        let mut claims = claims("n").as_object().unwrap().clone();
        claims.remove("groups");
        let mut userinfo = Map::new();
        userinfo.insert("sub".into(), "someone-else".into());
        userinfo.insert("groups".into(), serde_json::json!(["barp_users@x"]));
        assert!(merge_userinfo(&mut claims.clone(), userinfo.clone()).is_err());
        userinfo.insert("sub".into(), claims["sub"].clone());
        merge_userinfo(&mut claims, userinfo).unwrap();
        assert_eq!(claims["groups"], serde_json::json!(["barp_users@x"]));
    }
}
