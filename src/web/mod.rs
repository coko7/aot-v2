mod auth;
mod pages;
#[cfg(test)]
mod tests;

pub use auth::hash_password;

use askama::Template;
use axum::Router;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{
    ACCEPT_LANGUAGE, CACHE_CONTROL, CONTENT_SECURITY_POLICY, COOKIE, ORIGIN, REFERRER_POLICY,
    STRICT_TRANSPORT_SECURITY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;
use tower_sessions::cookie::SameSite;
use tower_sessions::session_store::ExpiredDeletion;
use tower_sessions::{Expiry, Session, SessionManagerLayer};
use tower_sessions_sqlx_store::SqliteStore;

use crate::config::Config;
use crate::db::{self, User};
use crate::game::Clock;
use crate::i18n::Tr;

const USER_ID_KEY: &str = "user_id";
const LOGGED_IN_AT_KEY: &str = "logged_in_at";
const SESSION_EXPIRY: Expiry = Expiry::OnInactivity(tower_sessions::cookie::time::Duration::days(30));

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub clock: Clock,
    pub limiter: Arc<RateLimiter>,
    pub http: reqwest::Client,
}

pub async fn serve(config: Config, pool: SqlitePool) -> anyhow::Result<()> {
    let clock = match config.fake_now {
        Some(fake) => {
            tracing::warn!("FAKE CLOCK: pretending it is {fake} (debug build only)");
            Clock::starting_at(fake)
        }
        None => Clock::system(),
    };
    let store = SqliteStore::new(pool.clone());
    store.migrate().await?;
    tokio::spawn({
        let store = store.clone();
        async move {
            loop {
                if let Err(e) = store.delete_expired().await {
                    tracing::warn!("deleting expired sessions failed: {e}");
                }
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
    });

    let listen = config.listen.clone();
    let state = AppState::new(config, pool, clock);
    let app = router(state, store);
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tracing::info!("listening on {listen}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

impl AppState {
    /// Whether new accounts (password or first OAuth login) can be created right now.
    pub fn signups_open(&self) -> bool {
        self.config.signups_close_at.is_none_or(|at| self.clock.now() < at)
    }

    pub fn new(config: Config, pool: SqlitePool, clock: Clock) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("advent-of-time")
            // OAuth endpoints must not redirect; following redirects there is an SSRF risk.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .expect("valid reqwest client");
        Self {
            pool,
            config: Arc::new(config),
            clock,
            limiter: Arc::default(),
            http,
        }
    }
}

pub fn router(state: AppState, store: SqliteStore) -> Router {
    let sessions = SessionManagerLayer::new(store)
        .with_name("aot_session")
        .with_secure(state.config.secure_cookies())
        .with_same_site(SameSite::Lax)
        .with_http_only(true)
        .with_expiry(SESSION_EXPIRY);

    let static_files = Router::new()
        .fallback_service(ServeDir::new(&state.config.static_dir))
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        ));

    Router::new()
        .route("/", get(pages::index))
        .route("/day/{day}", get(pages::day))
        .route("/day/{day}/picture", get(pages::picture))
        .route("/day/{day}/guess", post(pages::guess))
        .route("/leaderboard", get(pages::leaderboard))
        .route("/about", get(pages::about))
        .route("/changelog", get(pages::changelog))
        .route("/lang", post(pages::set_language))
        .route("/me", get(pages::profile))
        .route("/me/name", post(pages::rename))
        .route("/login", get(auth::login_page).post(auth::login))
        .route("/signup", get(auth::signup_page).post(auth::signup))
        .route("/logout", post(auth::logout))
        .route("/auth/{provider}", get(auth::oauth_start))
        .route("/auth/oauth2-redirect/{provider}", get(auth::oauth_callback))
        .nest("/static", static_files)
        .fallback(pages::not_found)
        .layer(middleware::from_fn_with_state(state.clone(), check_origin))
        .layer(sessions)
        .layer(middleware::from_fn_with_state(state.clone(), security_headers))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = ctrl_c => {},
        _ = term.recv() => {},
    }
}

/// Only our own scripts, styles and fonts; the 404 cat comes from http.cat. No framing by other sites.
const CSP: &str = "default-src 'self'; img-src 'self' https://http.cat; style-src 'self' 'unsafe-inline'; \
                   frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

/// Browser hardening headers on every response. HSTS only when the site is served over https.
async fn security_headers(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    if state.config.secure_cookies() {
        headers.insert(STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    }
    res
}

/// CSRF defense on top of SameSite=Lax cookies: a POST that says it comes from another site is refused.
async fn check_origin(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.method() == Method::POST
        && let Some(origin) = req.headers().get(ORIGIN)
        && origin.as_bytes() != state.config.base_url.as_bytes()
    {
        tracing::warn!(
            "refused POST from origin {origin:?} (expected {})",
            state.config.base_url
        );
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

/// The language picked in the footer, remembered for a year. It wins over the browser's `Accept-Language`.
pub const LANG_COOKIE: &str = "aot_lang";

fn lang_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(LANG_COOKIE)?.strip_prefix('='))
}

/// Per-request context every page needs: language, logged-in user, session.
pub struct Ctx {
    pub t: Tr,
    pub user: Option<User>,
    pub session: Session,
}

impl FromRequestParts<AppState> for Ctx {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let session = Session::from_request_parts(parts, state)
            .await
            .map_err(|(_, msg)| anyhow::anyhow!(msg))?;
        let t = lang_cookie(&parts.headers).and_then(Tr::from_code).unwrap_or_else(|| {
            Tr::from_accept_language(parts.headers.get(ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()))
        });
        let mut user = match session.get::<i64>(USER_ID_KEY).await? {
            Some(id) => db::user_by_id(&state.pool, id).await?,
            None => None,
        };
        // A password change logs out every session that logged in before it.
        if let Some(revoked_at) = user.as_ref().and_then(|u| u.sessions_revoked_at) {
            let logged_in_at = session.get::<i64>(LOGGED_IN_AT_KEY).await?.unwrap_or(0);
            if logged_in_at < revoked_at {
                session.flush().await?;
                user = None;
            }
        }
        // Slides the inactivity window. Not `with_always_save`: that also writes a fresh row for every
        // unknown cookie on responses that never read the session (static files, 403, 405).
        if user.is_some() {
            session.set_expiry(Some(SESSION_EXPIRY));
        }
        Ok(Ctx { t, user, session })
    }
}

impl Ctx {
    pub async fn log_in(&self, user_id: i64) -> anyhow::Result<()> {
        self.session.cycle_id().await?; // new session id on login prevents session fixation
        self.session.insert(USER_ID_KEY, user_id).await?;
        self.session
            .insert(LOGGED_IN_AT_KEY, chrono::Utc::now().timestamp_millis())
            .await?;
        Ok(())
    }
}

/// Any handler error: logged, shown to the user as a generic 500 page.
pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(err: E) -> Self {
        Self(err.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!("{:#}", self.0);
        let t = Tr { lang: "en" };
        let page = MessagePage {
            t,
            title: t.get("error.title"),
            text: t.get("error.text"),
        };
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(page.render().unwrap_or_default()),
        )
            .into_response()
    }
}

pub type AppResult<T = Response> = Result<T, AppError>;

pub fn render(page: impl Template) -> AppResult {
    Ok(Html(page.render()?).into_response())
}

#[derive(Template)]
#[template(path = "message.html")]
pub struct MessagePage {
    pub t: Tr,
    pub title: &'static str,
    pub text: &'static str,
}

/// In-memory sliding-window limiter. Fine for one instance; state resets on restart.
#[derive(Default)]
pub struct RateLimiter(Mutex<HashMap<String, Vec<Instant>>>);

impl RateLimiter {
    /// Records an attempt for `key`. Returns false if `max` attempts already happened within `window`.
    pub fn allow(&self, key: &str, max: usize, window: Duration) -> bool {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap();
        if map.len() > 10_000 {
            map.retain(|_, hits| hits.iter().any(|t| now - *t < window));
        }
        let hits = map.entry(key.to_owned()).or_default();
        hits.retain(|t| now - *t < window);
        if hits.len() >= max {
            return false;
        }
        hits.push(now);
        true
    }
}
