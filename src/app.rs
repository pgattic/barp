use std::{
    collections::HashMap,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{bail, ensure, Context};
use argon2::PasswordHash;
use axum::{
    extract::{DefaultBodyLimit, Path as AxumPath, State},
    http::{
        header::{self, HeaderMap, HeaderName, HeaderValue},
        StatusCode,
    },
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use reqwest::Url;
use rust_embed::RustEmbed;
use tokio::{
    fs,
    sync::{Mutex, Semaphore},
};
use tower_http::trace::{DefaultMakeSpan, DefaultOnFailure, DefaultOnResponse, TraceLayer};
use tracing::{error, info, warn, Level};

use crate::{
    auth::{self, maybe_user, HttpSettings, LoginLimiter, SessionStore, User},
    config::{effective_options, Config, EffectiveOptions, PasswordHashSource, UserConfig},
    oidc::{self, OidcClient},
    pages::{content_href, normalize_content_path, render_browse_page, render_play_page},
    storage::{self, join_checked, save_path_for_rom, validate_play_path},
    systems::SystemRegistry,
};

#[derive(RustEmbed)]
#[folder = "frontend/"]
#[exclude = "emulatorjs/*"]
struct Assets;

/// Axum caps request bodies at 2 MiB by default, which silently rejects save
/// states from anything beefier than an 8-bit core (mGBA states run several
/// megabytes; N64 states are larger still).
const MAX_SAVE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) address: IpAddr,
    pub(crate) port: u16,
    pub(crate) users: Arc<HashMap<String, User>>,
    /// Options for OIDC users that are not listed in `users`.
    pub(crate) default_options: EffectiveOptions,
    pub(crate) sessions: Arc<SessionStore>,
    pub(crate) login_limiter: Arc<LoginLimiter>,
    pub(crate) password_checks: Arc<Semaphore>,
    pub(crate) http: Arc<HttpSettings>,
    pub(crate) oidc: Option<Arc<OidcClient>>,
    pub(crate) roms_path: Arc<PathBuf>,
    pub(crate) saves_path: Arc<PathBuf>,
    pub(crate) emulatorjs_path: Arc<PathBuf>,
    pub(crate) systems: Arc<SystemRegistry>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AppError {
    #[error("unauthorized")]
    Unauthorized,
    #[error("too many requests")]
    TooManyRequests,
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("not found")]
    NotFound,
    #[error("range not satisfiable")]
    RangeNotSatisfiable,
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<io::Error> for AppError {
    fn from(err: io::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            AppError::Unauthorized => StatusCode::UNAUTHORIZED,
            AppError::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::NotFound => StatusCode::NOT_FOUND,
            AppError::RangeNotSatisfiable => StatusCode::RANGE_NOT_SATISFIABLE,
            AppError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = match &self {
            AppError::Internal(_) => "internal server error".to_string(),
            _ => self.to_string(),
        };
        match &self {
            AppError::Internal(detail) => {
                error!(status = status.as_u16(), error = %detail, "request failed");
            }
            AppError::BadRequest(detail) => {
                warn!(status = status.as_u16(), error = %detail, "invalid request");
            }
            _ => {}
        }
        (status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}

pub(crate) fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/login", get(auth::login_page).post(auth::login_form))
        .route("/logout", post(auth::logout_form))
        .route(oidc::LOGIN_PATH, get(oidc::oidc_login))
        .route(oidc::CALLBACK_PATH, get(oidc::oidc_callback))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/roms/{*path}", get(storage::get_rom))
        .route(
            "/api/saves/{*path}",
            get(storage::get_save)
                .put(storage::put_save)
                .layer(DefaultBodyLimit::max(MAX_SAVE_BYTES)),
        )
        .route("/emulatorjs/data/{*path}", get(serve_emulatorjs))
        .route("/{*path}", get(content_or_asset))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::guard_requests,
        ))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(Level::DEBUG))
                .on_response(DefaultOnResponse::new().level(Level::DEBUG))
                .on_failure(DefaultOnFailure::new().level(Level::ERROR)),
        )
        .with_state(state)
}

pub(crate) async fn load_state(config_path: &Path) -> anyhow::Result<AppState> {
    let config_text = fs::read_to_string(config_path)
        .await
        .with_context(|| format!("failed to read config file {}", config_path.display()))?;
    let config: Config = serde_json::from_str(&config_text)
        .with_context(|| format!("invalid JSON configuration in {}", config_path.display()))?;
    ensure!(
        !config.users.is_empty()
            || config
                .oidc
                .as_ref()
                .is_some_and(|oidc| oidc.auto_create_users),
        "configuration must contain at least one user (or oidc.auto_create_users)"
    );

    let roms_path = config.roms_path.canonicalize().with_context(|| {
        format!(
            "roms_path could not be resolved ({})",
            config.roms_path.display()
        )
    })?;
    ensure!(
        roms_path.is_dir(),
        "roms_path is not a directory: {}",
        roms_path.display()
    );
    fs::create_dir_all(&config.saves_path)
        .await
        .with_context(|| {
            format!(
                "failed to create saves_path {}",
                config.saves_path.display()
            )
        })?;
    let saves_path = config.saves_path.canonicalize().with_context(|| {
        format!(
            "saves_path could not be resolved ({})",
            config.saves_path.display()
        )
    })?;
    verify_saves_writable(&saves_path).await?;

    let emulatorjs_path = validate_emulatorjs_path(&config.emulatorjs_path)?;
    let systems = SystemRegistry::new(&emulatorjs_path, &config.system_mappings)
        .context("failed to load EmulatorJS system registry")?;
    validate_rom_folders(&roms_path, &systems).await?;

    let public_origin = config
        .public_url
        .as_deref()
        .map(parse_public_url)
        .transpose()?;

    let oidc_enabled = config.oidc.is_some();
    let mut users = HashMap::new();
    for (username, user) in &config.users {
        validate_username(username)?;
        let password_hash = load_password_hash(username, user, oidc_enabled).await?;
        users.insert(
            username.clone(),
            User {
                username: username.clone(),
                password_hash,
                options: effective_options(&config.default_options, &user.option_overrides),
            },
        );
    }

    let oidc = match config.oidc.clone() {
        Some(oidc_config) => {
            let Some(origin) = public_origin.as_deref() else {
                bail!(
                    "public_url is required when oidc is configured (it defines the redirect URI)"
                );
            };
            let client = OidcClient::new(oidc_config, origin)
                .await
                .context("invalid oidc configuration")?;
            info!(redirect_uri = %client.redirect_uri(), "OIDC login enabled");
            Some(Arc::new(client))
        }
        None => None,
    };

    let options = effective_options(&config.default_options, &Default::default());
    info!(
        roms_path = %roms_path.display(),
        saves_path = %saves_path.display(),
        emulatorjs_path = %emulatorjs_path.display(),
        address = %config.address,
        port = config.port,
        users = users.len(),
        systems = systems.len(),
        shader = %options.shader,
        smooth = options.smooth,
        integer_scale = options.integer_scale,
        four_score = options.four_score,
        "configuration validated"
    );

    Ok(AppState {
        address: config.address,
        port: config.port,
        users: Arc::new(users),
        default_options: options,
        sessions: Arc::new(Mutex::new(HashMap::new())),
        login_limiter: Arc::new(LoginLimiter::new()),
        password_checks: Arc::new(Semaphore::new(auth::MAX_CONCURRENT_PASSWORD_CHECKS)),
        http: Arc::new(HttpSettings {
            public_origin,
            trusted_proxies: config.trusted_proxies,
        }),
        oidc,
        roms_path: Arc::new(roms_path),
        saves_path: Arc::new(saves_path),
        emulatorjs_path: Arc::new(emulatorjs_path),
        systems: Arc::new(systems),
    })
}

/// Returns the `scheme://host[:port]` origin of `public_url`. BARP's routes
/// are absolute, so only a root URL is supported.
fn parse_public_url(raw: &str) -> anyhow::Result<String> {
    let url = Url::parse(raw).with_context(|| format!("public_url is not a valid URL: {raw}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "public_url must be an http(s) URL: {raw}"
    );
    ensure!(
        url.host_str().is_some()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "public_url must be a bare origin such as https://roms.example.com (no path): {raw}"
    );
    Ok(url.origin().ascii_serialization())
}

async fn load_password_hash(
    username: &str,
    user: &UserConfig,
    oidc_enabled: bool,
) -> anyhow::Result<Option<String>> {
    let raw = match user.password_hash_source(username, oidc_enabled)? {
        PasswordHashSource::None => return Ok(None),
        PasswordHashSource::Inline(hash) => hash,
        PasswordHashSource::File(path) => fs::read_to_string(&path)
            .await
            .with_context(|| {
                format!(
                    "failed to read password hash for user {username} from {}",
                    path.display()
                )
            })?
            .trim()
            .to_owned(),
    };
    ensure!(
        !raw.is_empty(),
        "password hash for user {username} must not be empty"
    );
    let parsed_hash = PasswordHash::new(&raw)
        .map_err(|err| anyhow::anyhow!("invalid password hash for user {username}: {err}"))?;
    ensure!(
        parsed_hash.algorithm.as_str().starts_with("argon2"),
        "password hash for user {username} is not an Argon2 hash"
    );
    Ok(Some(raw))
}

async fn verify_saves_writable(path: &Path) -> anyhow::Result<()> {
    let probe = path.join(format!(".barp-write-test-{}", auth::new_token()));
    fs::write(&probe, b"ok")
        .await
        .with_context(|| format!("saves_path is not writable: {}", path.display()))?;
    fs::remove_file(&probe).await.with_context(|| {
        format!(
            "saves_path write probe could not be removed: {}",
            probe.display()
        )
    })?;
    info!(saves_path = %path.display(), "save directory is writable");
    Ok(())
}

async fn validate_rom_folders(path: &Path, systems: &SystemRegistry) -> anyhow::Result<()> {
    let mut entries = fs::read_dir(path)
        .await
        .with_context(|| format!("failed to inspect roms_path {}", path.display()))?;
    let mut recognized = 0_usize;
    while let Some(entry) = entries
        .next_entry()
        .await
        .with_context(|| format!("failed to inspect roms_path {}", path.display()))?
    {
        let file_type = entry
            .file_type()
            .await
            .with_context(|| format!("failed to inspect ROM entry {}", entry.path().display()))?;
        if !file_type.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().to_string();
        if folder.starts_with('.') {
            continue;
        }
        if let Some(system) = systems.for_folder(&folder) {
            recognized += 1;
            tracing::debug!(%folder, core = %system.core, "recognized ROM folder");
        } else {
            warn!(
                %folder,
                "ROM folder has no system mapping; hiding from browser"
            );
        }
    }
    info!(recognized, "ROM folders inspected");
    Ok(())
}

fn validate_username(username: &str) -> anyhow::Result<()> {
    ensure!(!username.is_empty(), "usernames must not be empty");
    let path = Path::new(username);
    ensure!(
        path.components().count() == 1
            && path
                .components()
                .next()
                .is_some_and(|component| matches!(component, std::path::Component::Normal(_))),
        "invalid username {username:?}: usernames must be a single path-safe component"
    );
    Ok(())
}

fn validate_emulatorjs_path(path: &Path) -> anyhow::Result<PathBuf> {
    let emulatorjs_path = path
        .canonicalize()
        .with_context(|| format!("emulatorjs_path could not be resolved ({})", path.display()))?;
    ensure!(
        emulatorjs_path.is_dir(),
        "emulatorjs_path is not a directory: {}",
        emulatorjs_path.display()
    );
    for required in ["loader.js", "cores/cores.json"] {
        ensure!(
            emulatorjs_path.join(required).is_file(),
            "emulatorjs_path is missing {required}: {}",
            emulatorjs_path.display()
        );
    }
    Ok(emulatorjs_path)
}

async fn serve_emulatorjs(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Result<Response, AppError> {
    let file = join_checked(&state.emulatorjs_path, &path)?;
    storage::stream_file(file, headers).await
}

async fn index(State(state): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    content_page(&state, &headers, "").await
}

async fn content_or_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Response {
    if let Some(asset) = Assets::get(&path) {
        return asset_response(&path, asset);
    }

    let normalized = normalize_content_path(&path);
    if path.ends_with('/') && !normalized.is_empty() {
        return Redirect::to(&content_href(&normalized)).into_response();
    }

    content_page(&state, &headers, &normalized).await
}

fn asset_response(path: &str, asset: rust_embed::EmbeddedFile) -> Response {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.as_ref()).unwrap(),
    );
    (headers, asset.data).into_response()
}

async fn content_page(state: &AppState, headers: &HeaderMap, path: &str) -> Response {
    let Some(user) = maybe_user(state, headers).await else {
        let next = content_href(path);
        return Redirect::to(&format!("/login?next={}", urlencoding::encode(&next)))
            .into_response();
    };

    let target = match join_checked(&state.roms_path, path) {
        Ok(target) => target,
        Err(err) => return err.into_response(),
    };
    let metadata = match fs::metadata(&target).await {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return AppError::NotFound.into_response();
        }
        Err(err) => return AppError::from(err).into_response(),
    };

    if metadata.is_dir() {
        return match render_browse_page(state, &user, path).await {
            Ok(html) => Html(html).into_response(),
            Err(err) => err.into_response(),
        };
    }
    if !metadata.is_file() {
        return AppError::NotFound.into_response();
    }

    let system = match validate_play_path(&state.systems, path) {
        Ok(system) => system,
        Err(err) => return err.into_response(),
    };
    let save_path = save_path_for_rom(path);
    let mut response = Html(render_play_page(
        path,
        &save_path,
        &system.core,
        &user.options,
        system.threads,
    ))
    .into_response();
    if system.threads {
        response.headers_mut().insert(
            HeaderName::from_static("cross-origin-opener-policy"),
            HeaderValue::from_static("same-origin"),
        );
        response.headers_mut().insert(
            HeaderName::from_static("cross-origin-embedder-policy"),
            HeaderValue::from_static("require-corp"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use std::net::SocketAddr;
    use tower::ServiceExt;

    /// Argon2id of "correct horse" with tiny parameters so tests stay fast.
    const TEST_HASH: &str =
        "$argon2id$v=19$m=8,t=1,p=1$c2FsdHNhbHRzYWx0$4Smw+8uJE9vkMuQHTI8JCch07funn1w88/v1CwyXAOw";

    fn test_state(saves_path: PathBuf, public_origin: Option<&str>) -> AppState {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let emulatorjs_path = fixtures.join("emulatorjs/data");
        let systems = SystemRegistry::new(&emulatorjs_path, &HashMap::new()).unwrap();
        let options = effective_options(&Default::default(), &Default::default());
        let users = ["alice", "bob"]
            .into_iter()
            .map(|name| {
                (
                    name.to_string(),
                    User {
                        username: name.to_string(),
                        password_hash: Some(TEST_HASH.to_string()),
                        options: options.clone(),
                    },
                )
            })
            .chain([(
                "sso-only".to_string(),
                User {
                    username: "sso-only".to_string(),
                    password_hash: None,
                    options: options.clone(),
                },
            )])
            .collect();
        AppState {
            address: "127.0.0.1".parse().unwrap(),
            port: 0,
            users: Arc::new(users),
            default_options: options,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            login_limiter: Arc::new(LoginLimiter::new()),
            password_checks: Arc::new(Semaphore::new(auth::MAX_CONCURRENT_PASSWORD_CHECKS)),
            http: Arc::new(HttpSettings {
                public_origin: public_origin.map(str::to_string),
                trusted_proxies: Vec::new(),
            }),
            oidc: None,
            roms_path: Arc::new(fixtures),
            saves_path: Arc::new(saves_path),
            emulatorjs_path: Arc::new(emulatorjs_path),
            systems: Arc::new(systems),
        }
    }

    fn request(method: &str, uri: &str) -> axum::http::request::Builder {
        Request::builder().method(method).uri(uri)
    }

    async fn send(app: &Router, request: Request<Body>) -> Response {
        let mut request = request;
        request.extensions_mut().insert(ConnectInfo::<SocketAddr>(
            "203.0.113.5:1234".parse().unwrap(),
        ));
        app.clone().oneshot(request).await.unwrap()
    }

    async fn login(app: &Router, username: &str, password: &str) -> Response {
        send(
            app,
            request("POST", "/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("sec-fetch-site", "same-origin")
                .body(Body::from(format!(
                    "username={username}&password={}&next=%2Fnes",
                    urlencoding::encode(password)
                )))
                .unwrap(),
        )
        .await
    }

    fn session_cookie(response: &Response) -> String {
        let set_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        set_cookie.split(';').next().unwrap().to_string()
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("barp-test-{}", auth::new_token()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn router_builds() {
        // axum validates route patterns at runtime; this catches syntax drift
        // (e.g. `/*path` vs `/{*path}`) at test time instead of on startup.
        let _ = router(test_state(PathBuf::from("/nonexistent"), None));
    }

    #[test]
    fn public_url_must_be_a_bare_origin() {
        assert_eq!(
            parse_public_url("https://roms.example.com").unwrap(),
            "https://roms.example.com"
        );
        assert_eq!(
            parse_public_url("https://roms.example.com/").unwrap(),
            "https://roms.example.com"
        );
        assert_eq!(
            parse_public_url("http://localhost:3000").unwrap(),
            "http://localhost:3000"
        );
        assert!(parse_public_url("https://roms.example.com/barp").is_err());
        assert!(parse_public_url("ftp://roms.example.com").is_err());
        assert!(parse_public_url("roms.example.com").is_err());
    }

    #[tokio::test]
    async fn password_login_sets_hardened_cookie_and_session() {
        let saves = temp_dir();
        let app = router(test_state(saves.clone(), Some("https://roms.example.com")));

        let response = login(&app, "alice", "correct horse").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/nes");
        let set_cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("Secure"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");

        for (user, password) in [
            ("alice", "wrong"),
            ("nobody", "correct horse"),
            ("sso-only", ""),
        ] {
            let response = login(&app, user, password).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{user}");
        }
        std::fs::remove_dir_all(saves).unwrap();
    }

    #[tokio::test]
    async fn rejects_cross_site_posts() {
        let app = router(test_state(PathBuf::from("/nonexistent"), None));
        let response = send(
            &app,
            request("POST", "/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("sec-fetch-site", "same-site")
                .body(Body::from("username=alice&password=correct+horse"))
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn saves_are_isolated_per_user() {
        let saves = temp_dir();
        let app = router(test_state(saves.clone(), None));
        let alice = session_cookie(&login(&app, "alice", "correct horse").await);
        let bob = session_cookie(&login(&app, "bob", "correct horse").await);

        let put = send(
            &app,
            request("PUT", "/api/saves/nes/Game.srm")
                .header(header::COOKIE, &alice)
                .body(Body::from("alice-save"))
                .unwrap(),
        )
        .await;
        assert_eq!(put.status(), StatusCode::NO_CONTENT);
        assert!(saves.join("alice/nes/Game.srm").is_file());

        let get = |cookie: Option<String>, path: &'static str| {
            let mut builder = request("GET", path);
            if let Some(cookie) = cookie {
                builder = builder.header(header::COOKIE, cookie);
            }
            builder.body(Body::empty()).unwrap()
        };
        let own = send(&app, get(Some(alice.clone()), "/api/saves/nes/Game.srm")).await;
        assert_eq!(own.status(), StatusCode::OK);
        assert_eq!(own.headers()[header::CACHE_CONTROL], "no-store");
        let other = send(&app, get(Some(bob), "/api/saves/nes/Game.srm")).await;
        assert_eq!(other.status(), StatusCode::NOT_FOUND);
        let anonymous = send(&app, get(None, "/api/saves/nes/Game.srm")).await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        let traversal = send(
            &app,
            get(
                Some(alice.clone()),
                "/api/saves/nes/..%2F..%2Fbob%2FGame.srm",
            ),
        )
        .await;
        assert!(traversal.status().is_client_error());

        let logout = send(
            &app,
            request("POST", "/logout")
                .header(header::COOKIE, &alice)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(logout.status(), StatusCode::SEE_OTHER);
        let after = send(&app, get(Some(alice), "/api/saves/nes/Game.srm")).await;
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
        std::fs::remove_dir_all(saves).unwrap();
    }

    #[test]
    fn usernames_must_be_single_safe_path_components() {
        assert!(validate_username("player1").is_ok());
        assert!(validate_username("").is_err());
        assert!(validate_username("../outside").is_err());
        assert!(validate_username("/absolute").is_err());
        assert!(validate_username("nested/player").is_err());
    }

    #[tokio::test]
    async fn internal_errors_do_not_leak_details_to_clients() {
        let response = AppError::Internal("/secret/path: permission denied".into()).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("internal server error"));
        assert!(!text.contains("/secret/path"));
    }
}
