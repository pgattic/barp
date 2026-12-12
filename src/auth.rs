use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use argon2::{Argon2, PasswordHash, PasswordVerifier};
use axum::{
    extract::{ConnectInfo, Form, Query, Request, State},
    http::{
        header::{self, HeaderMap, HeaderName, HeaderValue},
        Method, StatusCode,
    },
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ipnet::{IpNet, Ipv6Net};
use rand::{rngs::SysRng, TryRng};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::{
    app::{AppError, AppState},
    config::EffectiveOptions,
    pages::render_login_page,
};

const SESSION_COOKIE: &str = "barp_session";
/// Keep the browser cookie for a year. The server forgets sessions on restart
/// and after the same lifetime; this only stops the browser from dropping the
/// cookie early.
const SESSION_MAX_AGE_SECS: u64 = 60 * 60 * 24 * 365;
const SESSION_MAX_AGE: Duration = Duration::from_secs(SESSION_MAX_AGE_SECS);
/// Oldest sessions are dropped once a user has this many, so a shared account
/// (e.g. `guest`) cannot grow the in-memory session table without bound.
const MAX_SESSIONS_PER_USER: usize = 64;
const LOGIN_MAX_FAILURES: usize = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Prune every stale limiter bucket once the table grows past this.
const LIMITER_PRUNE_THRESHOLD: usize = 4096;
/// Argon2 verification is deliberately expensive (~19 MiB, tens of ms), so
/// cap how many run at once to keep login floods from exhausting memory.
pub(crate) const MAX_CONCURRENT_PASSWORD_CHECKS: usize = 4;
/// Verified when the username is unknown (or has no password) so a failed
/// login takes as long as a real one and does not reveal which users exist.
const DUMMY_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$SHpROFBPZXl3em1oZncyeg$ZvmiveNlWejxoZ8TDLc0swktotkG7cexPBhZ/GKreSU";

#[derive(Clone)]
pub(crate) struct User {
    pub(crate) username: String,
    /// `None` for OIDC-only users.
    pub(crate) password_hash: Option<String>,
    pub(crate) options: EffectiveOptions,
}

pub(crate) struct Session {
    user: User,
    expires_at: Instant,
}

pub(crate) type SessionStore = Mutex<HashMap<String, Session>>;

/// How BARP is reached from the outside.
#[derive(Debug, Default)]
pub(crate) struct HttpSettings {
    /// `scheme://host[:port]` of `public_url`, if configured.
    pub(crate) public_origin: Option<String>,
    pub(crate) trusted_proxies: Vec<IpNet>,
}

impl HttpSettings {
    fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.trusted_proxies.iter().any(|net| net.contains(&ip))
    }

    /// Whether the browser talks to us over HTTPS. Only a trusted proxy may
    /// vouch for that via `X-Forwarded-Proto`.
    pub(crate) fn is_https(&self, headers: &HeaderMap, peer: SocketAddr) -> bool {
        if let Some(origin) = &self.public_origin {
            return origin.starts_with("https://");
        }
        self.is_trusted_proxy(peer.ip())
            && headers
                .get("x-forwarded-proto")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
    }

    /// The real client address. `X-Forwarded-For` is only honoured when the
    /// TCP peer is a trusted proxy; we then walk it right to left and skip
    /// further trusted hops, so a client cannot spoof its address by sending
    /// its own header.
    pub(crate) fn client_ip(&self, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
        let peer_ip = peer.ip().to_canonical();
        if !self.is_trusted_proxy(peer_ip) {
            return peer_ip;
        }
        let forwarded = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .collect::<Vec<_>>();
        if !forwarded.is_empty() {
            for hop in forwarded.iter().rev() {
                let Ok(ip) = hop.parse::<IpAddr>() else {
                    // Garbage in the chain: stop at the last address we trust.
                    return peer_ip;
                };
                let ip = ip.to_canonical();
                if !self.is_trusted_proxy(ip) {
                    return ip;
                }
            }
            return peer_ip;
        }
        headers
            .get("x-real-ip")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
            .unwrap_or(peer_ip)
    }
}

/// Tracks failed logins by client IP and username.
pub(crate) struct LoginLimiter {
    max_failures: usize,
    window: Duration,
    failures: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl LoginLimiter {
    pub(crate) fn new() -> Self {
        Self {
            max_failures: LOGIN_MAX_FAILURES,
            window: LOGIN_WINDOW,
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// Atomically checks the limits and, if allowed, counts this attempt as a
    /// failure up front. Checking and recording separately would let a burst
    /// of parallel requests all slip past the check before any is recorded.
    pub(crate) async fn try_begin(&self, ip: IpAddr, username: &str) -> bool {
        let mut failures = self.failures.lock().await;
        let now = Instant::now();
        if failures.len() > LIMITER_PRUNE_THRESHOLD {
            failures.retain(|_, times| {
                prune_window(times, now, self.window);
                !times.is_empty()
            });
        }
        let ip_key = ip_key(ip);
        let user_key = user_key(username);
        if self.bucket_limited(&mut failures, &ip_key, now)
            || (!username.is_empty() && self.bucket_limited(&mut failures, &user_key, now))
        {
            return false;
        }
        self.push_failure(&mut failures, ip_key, now);
        if !username.is_empty() {
            self.push_failure(&mut failures, user_key, now);
        }
        true
    }

    /// Undoes the provisional failure from [`Self::try_begin`] and resets the
    /// user's bucket.
    pub(crate) async fn succeeded(&self, ip: IpAddr, username: &str) {
        let mut failures = self.failures.lock().await;
        let ip_key = ip_key(ip);
        if let Some(times) = failures.get_mut(&ip_key) {
            times.pop_back();
            if times.is_empty() {
                failures.remove(&ip_key);
            }
        }
        failures.remove(&user_key(username));
    }

    fn bucket_limited(
        &self,
        failures: &mut HashMap<String, VecDeque<Instant>>,
        key: &str,
        now: Instant,
    ) -> bool {
        let Some(times) = failures.get_mut(key) else {
            return false;
        };
        prune_window(times, now, self.window);
        if times.is_empty() {
            failures.remove(key);
            return false;
        }
        times.len() >= self.max_failures
    }

    fn push_failure(
        &self,
        failures: &mut HashMap<String, VecDeque<Instant>>,
        key: String,
        now: Instant,
    ) {
        let times = failures.entry(key).or_default();
        prune_window(times, now, self.window);
        times.push_back(now);
    }
}

fn prune_window(times: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while times
        .front()
        .is_some_and(|stamp| now.saturating_duration_since(*stamp) > window)
    {
        times.pop_front();
    }
}

/// IPv6 clients usually control a whole /64, so rate limit per prefix.
fn ip_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(ip) => format!("ip:{ip}"),
        IpAddr::V6(ip) => format!(
            "ip:{}",
            Ipv6Net::new(ip, 64).expect("64 is a valid prefix").trunc()
        ),
    }
}

fn user_key(username: &str) -> String {
    format!("user:{}", username.to_lowercase())
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct NextQuery {
    #[serde(default)]
    pub(crate) next: Option<String>,
}

pub(crate) fn login_page_html(state: &AppState, next: &str, error: Option<&str>) -> Html<String> {
    Html(render_login_page(
        next,
        error,
        state.oidc.as_ref().map(|oidc| oidc.display_name()),
    ))
}

pub(crate) async fn login_page(
    State(state): State<AppState>,
    Query(query): Query<NextQuery>,
) -> Html<String> {
    login_page_html(&state, &sanitize_next(query.next.as_deref()), None)
}

pub(crate) async fn login_form(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let next = sanitize_next(form.next.as_deref());
    let ip = state.http.client_ip(&headers, peer);
    match attempt_login(&state, ip, &form.username, &form.password).await {
        Ok(user) => {
            let token = create_session(&state, user, cookie_token(&headers)).await;
            let mut response_headers = HeaderMap::new();
            response_headers.append(
                header::SET_COOKIE,
                session_cookie_value(&token, state.http.is_https(&headers, peer)),
            );
            (response_headers, Redirect::to(&next)).into_response()
        }
        Err(AppError::TooManyRequests) => (
            StatusCode::TOO_MANY_REQUESTS,
            login_page_html(
                &state,
                &next,
                Some("Too many failed login attempts. Try again in a few minutes."),
            ),
        )
            .into_response(),
        Err(AppError::Unauthorized) => (
            StatusCode::UNAUTHORIZED,
            login_page_html(&state, &next, Some("Invalid username or password")),
        )
            .into_response(),
        Err(err) => err.into_response(),
    }
}

pub(crate) async fn logout_form(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(username) = remove_session(&state, &headers).await {
        info!(%username, "user logged out");
    }
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        header::SET_COOKIE,
        expired_cookie(SESSION_COOKIE, "/", state.http.is_https(&headers, peer)),
    );
    (response_headers, Redirect::to("/login")).into_response()
}

pub(crate) async fn require_user(state: &AppState, headers: &HeaderMap) -> Result<User, AppError> {
    maybe_user(state, headers)
        .await
        .ok_or(AppError::Unauthorized)
}

pub(crate) async fn maybe_user(state: &AppState, headers: &HeaderMap) -> Option<User> {
    let token = cookie_token(headers)?;
    let mut sessions = state.sessions.lock().await;
    let session = sessions.get(&token)?;
    if session.expires_at <= Instant::now() {
        sessions.remove(&token);
        return None;
    }
    Some(session.user.clone())
}

/// Starts a fresh session (new random token, never one the client supplied)
/// and drops the session the browser presented before, if any.
pub(crate) async fn create_session(
    state: &AppState,
    user: User,
    previous_token: Option<String>,
) -> String {
    let token = new_token();
    let now = Instant::now();
    let mut sessions = state.sessions.lock().await;
    if let Some(previous) = previous_token {
        sessions.remove(&previous);
    }
    sessions.retain(|_, session| session.expires_at > now);
    let mut own = sessions
        .iter()
        .filter(|(_, session)| session.user.username == user.username)
        .map(|(token, session)| (session.expires_at, token.clone()))
        .collect::<Vec<_>>();
    if own.len() >= MAX_SESSIONS_PER_USER {
        own.sort();
        for (_, stale) in own.iter().take(own.len() + 1 - MAX_SESSIONS_PER_USER) {
            sessions.remove(stale);
        }
    }
    sessions.insert(
        token.clone(),
        Session {
            user,
            expires_at: now + SESSION_MAX_AGE,
        },
    );
    token
}

pub(crate) fn new_token() -> String {
    let mut bytes = [0_u8; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .expect("OS random number generator failed");
    URL_SAFE_NO_PAD.encode(bytes)
}

async fn attempt_login(
    state: &AppState,
    ip: IpAddr,
    username: &str,
    password: &str,
) -> Result<User, AppError> {
    if !state.login_limiter.try_begin(ip, username).await {
        warn!(%ip, %username, "login rate limited");
        return Err(AppError::TooManyRequests);
    }

    let user = authenticate_user(state, username, password).await?;
    state.login_limiter.succeeded(ip, username).await;
    Ok(user)
}

async fn authenticate_user(
    state: &AppState,
    username: &str,
    password: &str,
) -> Result<User, AppError> {
    let user = state.users.get(username);
    let hash = user
        .and_then(|user| user.password_hash.clone())
        .unwrap_or_else(|| DUMMY_PASSWORD_HASH.to_string());
    let password = password.to_owned();
    let _permit = state
        .password_checks
        .acquire()
        .await
        .map_err(|err| AppError::Internal(format!("password check semaphore closed: {err}")))?;
    let verified = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
        .await
        .map_err(|err| AppError::Internal(format!("password check panicked: {err}")))??;
    match user {
        Some(user) if verified && user.password_hash.is_some() => {
            info!(%username, "user logged in");
            Ok(user.clone())
        }
        _ => {
            warn!(%username, "login failed");
            Err(AppError::Unauthorized)
        }
    }
}

fn verify_password(password: &str, hash: &str) -> Result<bool, AppError> {
    let parsed_hash = PasswordHash::new(hash)
        .map_err(|err| AppError::Internal(format!("configured password hash is invalid: {err}")))?;
    Ok(Argon2::default()
        .verify_password(password.as_bytes(), &parsed_hash)
        .is_ok())
}

pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == name).then(|| value.to_owned())
        })
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, SESSION_COOKIE)
}

async fn remove_session(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let token = cookie_token(headers)?;
    state
        .sessions
        .lock()
        .await
        .remove(&token)
        .map(|session| session.user.username)
}

pub(crate) fn cookie_header(
    name: &str,
    value: &str,
    path: &str,
    max_age: u64,
    secure: bool,
) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{name}={value}; Max-Age={max_age}; HttpOnly; SameSite=Lax; Path={path}{secure}"
    ))
    .expect("cookie is ASCII")
}

pub(crate) fn expired_cookie(name: &str, path: &str, secure: bool) -> HeaderValue {
    cookie_header(name, "", path, 0, secure)
}

pub(crate) fn session_cookie_value(token: &str, secure: bool) -> HeaderValue {
    cookie_header(SESSION_COOKIE, token, "/", SESSION_MAX_AGE_SECS, secure)
}

/// Only allow same-origin absolute paths. Browsers treat `\` like `/` and
/// strip tabs/newlines, so `/\evil.com` or `/\t/evil.com` would become a
/// protocol-relative URL; control characters would also make the `Location`
/// header invalid and panic `Redirect::to`.
pub(crate) fn sanitize_next(next: Option<&str>) -> String {
    match next {
        Some(next)
            if next.starts_with('/')
                && !next.starts_with("//")
                && !next.contains("://")
                && !next.chars().any(|c| c == '\\' || c.is_control()) =>
        {
            next.to_string()
        }
        _ => "/".to_string(),
    }
}

pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Rejects cross-site state-changing requests (CSRF) and adds baseline
/// security headers to every response.
///
/// `SameSite=Lax` alone is not enough: sibling subdomains count as the same
/// "site", and the login form needs no cookie at all (login CSRF).
pub(crate) async fn guard_requests(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let unsafe_method = !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if unsafe_method && is_cross_site(&state.http, request.headers()) {
        warn!(
            method = %request.method(),
            path = %request.uri().path(),
            "rejected cross-site request"
        );
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "SAMEORIGIN"),
        ("referrer-policy", "same-origin"),
    ] {
        headers
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    response
}

fn is_cross_site(settings: &HttpSettings, headers: &HeaderMap) -> bool {
    // Every current browser sends Fetch Metadata; it is the most precise
    // signal and also covers sibling subdomains.
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
    {
        return !matches!(site, "same-origin" | "none");
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        // Non-browser clients (curl, scripts) send neither header; they also
        // cannot be tricked into riding a victim's cookie.
        return false;
    };
    let Ok(origin) = origin.to_str() else {
        return true;
    };
    match &settings.public_origin {
        Some(expected) => !origin.eq_ignore_ascii_case(expected),
        None => {
            let origin_host = origin
                .split_once("://")
                .map(|(_, host)| host)
                .unwrap_or_default();
            let host = headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            origin_host.is_empty() || !origin_host.eq_ignore_ascii_case(host)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(addr: &str) -> IpAddr {
        addr.parse().unwrap()
    }

    #[tokio::test]
    async fn limits_after_too_many_failures_for_ip_or_username() {
        let limiter = LoginLimiter {
            max_failures: 3,
            window: Duration::from_secs(60),
            failures: Mutex::new(HashMap::new()),
        };

        for _ in 0..3 {
            assert!(limiter.try_begin(ip("1.2.3.4"), "alice").await);
        }
        // Same IP, other user: IP bucket is full.
        assert!(!limiter.try_begin(ip("1.2.3.4"), "bob").await);
        // Other IP, same user: user bucket is full.
        assert!(!limiter.try_begin(ip("9.9.9.9"), "alice").await);
        assert!(limiter.try_begin(ip("9.9.9.9"), "bob").await);
        limiter.succeeded(ip("9.9.9.9"), "bob").await;

        limiter.succeeded(ip("1.2.3.4"), "alice").await;
        assert!(limiter.try_begin(ip("9.9.9.9"), "alice").await);
        // Success only removes its own provisional failure from the IP bucket,
        // so a known-good login cannot reset an attacker's IP budget.
        assert!(limiter.try_begin(ip("1.2.3.4"), "carol").await);
        assert!(!limiter.try_begin(ip("1.2.3.4"), "dave").await);
    }

    #[tokio::test]
    async fn limits_ipv6_clients_per_64() {
        let limiter = LoginLimiter {
            max_failures: 2,
            window: Duration::from_secs(60),
            failures: Mutex::new(HashMap::new()),
        };
        assert!(limiter.try_begin(ip("2001:db8::1"), "a").await);
        assert!(limiter.try_begin(ip("2001:db8::2"), "b").await);
        assert!(!limiter.try_begin(ip("2001:db8::ffff"), "c").await);
        assert!(limiter.try_begin(ip("2001:db8:0:1::1"), "d").await);
    }

    fn proxied() -> HttpSettings {
        HttpSettings {
            public_origin: None,
            trusted_proxies: vec!["127.0.0.1/32".parse().unwrap(), "::1/128".parse().unwrap()],
        }
    }

    #[test]
    fn ignores_forwarded_headers_from_untrusted_peers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.1.1.1"));
        headers.insert("x-real-ip", HeaderValue::from_static("1.1.1.1"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let peer = "203.0.113.9:5000".parse().unwrap();
        let settings = HttpSettings::default();
        assert_eq!(settings.client_ip(&headers, peer), ip("203.0.113.9"));
        assert!(!settings.is_https(&headers, peer));
        assert_eq!(proxied().client_ip(&headers, peer), ip("203.0.113.9"));
    }

    #[test]
    fn uses_rightmost_untrusted_forwarded_hop() {
        let mut headers = HeaderMap::new();
        // Client-supplied junk first, then what nginx appended.
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("6.6.6.6, 198.51.100.7, 127.0.0.1"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let peer = "127.0.0.1:40000".parse().unwrap();
        assert_eq!(proxied().client_ip(&headers, peer), ip("198.51.100.7"));
        assert!(proxied().is_https(&headers, peer));

        let peer_v6 = "[::1]:40000".parse().unwrap();
        assert_eq!(proxied().client_ip(&headers, peer_v6), ip("198.51.100.7"));

        let mut real_ip = HeaderMap::new();
        real_ip.insert("x-real-ip", HeaderValue::from_static("198.51.100.8"));
        assert_eq!(proxied().client_ip(&real_ip, peer), ip("198.51.100.8"));

        let mut garbage = HeaderMap::new();
        garbage.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        assert_eq!(proxied().client_ip(&garbage, peer), ip("127.0.0.1"));
    }

    #[test]
    fn public_https_url_forces_secure_cookies() {
        let settings = HttpSettings {
            public_origin: Some("https://roms.example.com".into()),
            trusted_proxies: Vec::new(),
        };
        let peer = "203.0.113.9:5000".parse().unwrap();
        assert!(settings.is_https(&HeaderMap::new(), peer));
        let cookie = session_cookie_value("abc", true);
        let cookie = cookie.to_str().unwrap();
        assert!(cookie.contains("; Secure"));
        assert!(cookie.contains("; HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(!session_cookie_value("abc", false)
            .to_str()
            .unwrap()
            .contains("Secure"));
    }

    #[test]
    fn detects_cross_site_requests() {
        let pinned = HttpSettings {
            public_origin: Some("https://roms.example.com".into()),
            trusted_proxies: Vec::new(),
        };
        let unpinned = HttpSettings::default();
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_static(value));
            }
            map
        };

        assert!(!is_cross_site(&pinned, &headers(&[])));
        assert!(!is_cross_site(
            &pinned,
            &headers(&[("sec-fetch-site", "same-origin")])
        ));
        assert!(is_cross_site(
            &pinned,
            &headers(&[("sec-fetch-site", "same-site")])
        ));
        assert!(is_cross_site(
            &pinned,
            &headers(&[("sec-fetch-site", "cross-site")])
        ));
        assert!(!is_cross_site(
            &pinned,
            &headers(&[("origin", "https://roms.example.com")])
        ));
        assert!(is_cross_site(
            &pinned,
            &headers(&[("origin", "https://files.example.com")])
        ));
        assert!(is_cross_site(&pinned, &headers(&[("origin", "null")])));
        assert!(!is_cross_site(
            &unpinned,
            &headers(&[
                ("origin", "http://localhost:3000"),
                ("host", "localhost:3000")
            ])
        ));
        assert!(is_cross_site(
            &unpinned,
            &headers(&[("origin", "http://evil.test"), ("host", "localhost:3000")])
        ));
    }

    #[test]
    fn reads_cookies_from_any_cookie_header() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("a=1; b=2"));
        headers.append(header::COOKIE, HeaderValue::from_static("barp_session=tok"));
        assert_eq!(cookie_token(&headers).as_deref(), Some("tok"));
        assert_eq!(cookie_value(&headers, "b").as_deref(), Some("2"));
        assert_eq!(cookie_value(&headers, "c"), None);
    }

    #[test]
    fn dummy_hash_is_valid_and_rejects_everything() {
        assert!(!verify_password("", DUMMY_PASSWORD_HASH).unwrap());
        assert!(!verify_password("hunter2", DUMMY_PASSWORD_HASH).unwrap());
    }

    #[test]
    fn only_accepts_local_redirect_targets() {
        assert_eq!(sanitize_next(Some("/nes/game.nes")), "/nes/game.nes");
        assert_eq!(sanitize_next(Some("//example.com")), "/");
        assert_eq!(sanitize_next(Some("https://example.com")), "/");
        assert_eq!(sanitize_next(Some("/\\example.com")), "/");
        assert_eq!(sanitize_next(Some("/\t/example.com")), "/");
        assert_eq!(sanitize_next(Some("/nes\nSet-Cookie: x")), "/");
        assert_eq!(sanitize_next(None), "/");
    }
}
