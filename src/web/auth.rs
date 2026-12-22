use anyhow::anyhow;
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect};
use oauth2::basic::BasicClient;
use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use super::pages::not_found_page;
use super::{AppResult, AppState, Ctx, MessagePage, render};
use crate::config::{Config, OAuthCreds};
use crate::db;
use crate::i18n::Tr;

// ---------- passwords ----------

/// Each Argon2 run takes 19 MiB: a burst of logins waits here instead of running out of memory.
static HASHING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub async fn hash_password(password: String) -> anyhow::Result<String> {
    let _permit = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
            .map_err(|e| anyhow!("hashing failed: {e}"))
    })
    .await?
}

async fn verify_password(password: String, hash: String) -> anyhow::Result<bool> {
    let _permit = HASHING.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let parsed = PasswordHash::new(&hash).map_err(|e| anyhow!("stored hash is invalid: {e}"))?;
        Ok(Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
    })
    .await?
}

/// Well-formed is all we can check without sending an email: one '@', a dotted domain, no spaces.
fn is_valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && !local.is_empty()
        && !domain.contains('@')
        && domain.split('.').count() >= 2
        && domain.split('.').all(|label| !label.is_empty())
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Emails are compared and stored lowercase.
fn normalize_email(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Traefik appends the real client address as the last X-Forwarded-For entry.
fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .map(|ip| ip.trim().to_owned())
        .unwrap_or_else(|| "direct".into())
}

// ---------- login / signup / logout ----------

struct ProviderLink {
    id: &'static str,
    label: &'static str,
    icon: &'static str,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    t: Tr,
    providers: Vec<ProviderLink>,
    email: String,
    error: Option<&'static str>,
    signups_open: bool,
}

impl LoginPage {
    fn new(t: Tr, state: &AppState, email: String, error: Option<&'static str>) -> Self {
        let providers = Provider::ALL
            .into_iter()
            .filter(|p| p.creds(&state.config).is_some())
            .map(|p| ProviderLink {
                id: p.id(),
                label: p.label(),
                icon: p.icon(),
            })
            .collect();
        Self {
            t,
            providers,
            email,
            error,
            signups_open: state.signups_open(),
        }
    }
}

fn signups_closed_page(t: Tr) -> AppResult {
    render(MessagePage {
        t,
        title: t.get("auth.signups_closed"),
        text: t.get("auth.signups_closed_text"),
    })
}

pub async fn login_page(ctx: Ctx, State(state): State<AppState>) -> AppResult {
    if ctx.user.is_some() {
        return Ok(Redirect::to("/me").into_response());
    }
    render(LoginPage::new(ctx.t, &state, String::new(), None))
}

#[derive(Deserialize)]
pub struct LoginForm {
    email: String,
    password: String,
}

pub async fn login(
    ctx: Ctx,
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> AppResult {
    let t = ctx.t;
    let email = normalize_email(&form.email);
    let fail = |key: &str| render(LoginPage::new(t, &state, email.clone(), Some(t.get(key))));

    let window = Duration::from_secs(15 * 60);
    let ip = client_ip(&headers);
    // Per email *and* IP: a stranger hammering someone's email must not lock its owner out.
    if !state.limiter.allow(&format!("login-ip:{ip}"), 30, window)
        || !state.limiter.allow(&format!("login:{ip}:{email}"), 10, window)
    {
        return fail("auth.error_rate_limited");
    }
    let Some((user_id, hash)) = db::password_user(&state.pool, &email).await? else {
        return fail("auth.error_invalid");
    };
    if !verify_password(form.password, hash).await? {
        return fail("auth.error_invalid");
    }
    ctx.log_in(user_id).await?;
    Ok(Redirect::to("/").into_response())
}

#[derive(Template)]
#[template(path = "signup.html")]
struct SignupPage {
    t: Tr,
    email: String,
    error: Option<&'static str>,
}

pub async fn signup_page(ctx: Ctx, State(state): State<AppState>) -> AppResult {
    if ctx.user.is_some() {
        return Ok(Redirect::to("/me").into_response());
    }
    if !state.signups_open() {
        return signups_closed_page(ctx.t);
    }
    render(SignupPage {
        t: ctx.t,
        email: String::new(),
        error: None,
    })
}

#[derive(Deserialize)]
pub struct SignupForm {
    email: String,
    password: String,
    password_confirm: String,
}

pub async fn signup(
    ctx: Ctx,
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<SignupForm>,
) -> AppResult {
    let t = ctx.t;
    if !state.signups_open() {
        return signups_closed_page(t);
    }
    let email = normalize_email(&form.email);
    let fail = |key: &str| {
        render(SignupPage {
            t,
            email: email.clone(),
            error: Some(t.get(key)),
        })
    };

    if !state.limiter.allow(
        &format!("signup-ip:{}", client_ip(&headers)),
        10,
        Duration::from_secs(3600),
    ) {
        return fail("auth.error_rate_limited");
    }
    if !is_valid_email(&email) {
        return fail("auth.error_email_format");
    }
    if !(8..=128).contains(&form.password.chars().count()) {
        return fail("auth.error_password_length");
    }
    if form.password != form.password_confirm {
        return fail("auth.error_password_mismatch");
    }
    if db::user_by_identity(&state.pool, "password", &email).await?.is_some() {
        return fail("auth.error_email_taken");
    }
    let hash = hash_password(form.password).await?;
    let user = match db::create_user(&state.pool, "password", &email, &email, Some(&hash)).await {
        Ok(user) => user,
        // Another signup with the same email won the race since the check above.
        Err(e) if db::is_identity_taken(&e) => return fail("auth.error_email_taken"),
        Err(e) => return Err(e.into()),
    };
    tracing::info!("new password user {}", user.name);
    ctx.log_in(user.id).await?;
    Ok(Redirect::to("/").into_response())
}

pub async fn logout(ctx: Ctx) -> AppResult {
    ctx.session.flush().await?;
    Ok(Redirect::to("/").into_response())
}

// ---------- OAuth ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Provider {
    Discord,
    GitHub,
    Microsoft,
}

impl Provider {
    const ALL: [Self; 3] = [Self::Discord, Self::GitHub, Self::Microsoft];

    pub(super) fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    fn id(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::GitHub => "github",
            Self::Microsoft => "microsoft",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Discord => "Discord",
            Self::GitHub => "GitHub",
            Self::Microsoft => "Microsoft",
        }
    }

    /// Nerd Font glyph, as an HTML entity.
    fn icon(self) -> &'static str {
        match self {
            Self::Discord => "&#xF1FF;",
            Self::GitHub => "&#xF09B;",
            Self::Microsoft => "&#xED04;",
        }
    }

    fn creds(self, config: &Config) -> Option<&OAuthCreds> {
        match self {
            Self::Discord => config.discord.as_ref(),
            Self::GitHub => config.github.as_ref(),
            Self::Microsoft => config.microsoft.as_ref(),
        }
    }

    /// (authorize URL, token URL, user info URL, scope). Scopes are the minimum needed to read the user id.
    fn endpoints(self) -> (&'static str, &'static str, &'static str, Option<&'static str>) {
        match self {
            Self::Discord => (
                "https://discord.com/oauth2/authorize",
                "https://discord.com/api/oauth2/token",
                "https://discord.com/api/v10/users/@me",
                Some("identify"),
            ),
            Self::GitHub => (
                "https://github.com/login/oauth/authorize",
                "https://github.com/login/oauth/access_token",
                "https://api.github.com/user",
                None, // public profile only
            ),
            Self::Microsoft => (
                "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
                "https://login.microsoftonline.com/common/oauth2/v2.0/token",
                "https://graph.microsoft.com/v1.0/me",
                Some("User.Read"),
            ),
        }
    }
}

type OAuthClient = BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

fn oauth_client(provider: Provider, creds: &OAuthCreds, base_url: &str) -> anyhow::Result<OAuthClient> {
    let (auth_url, token_url, _, _) = provider.endpoints();
    Ok(BasicClient::new(ClientId::new(creds.client_id.clone()))
        .set_client_secret(ClientSecret::new(creds.client_secret.clone()))
        .set_auth_uri(AuthUrl::new(auth_url.into())?)
        .set_token_uri(TokenUrl::new(token_url.into())?)
        .set_redirect_uri(RedirectUrl::new(format!(
            "{base_url}/auth/oauth2-redirect/{}",
            provider.id()
        ))?)
        .set_auth_type(AuthType::RequestBody))
}

const PENDING_OAUTH_KEY: &str = "pending_oauth";

/// Kept in the session between the redirect to the provider and the callback.
#[derive(Serialize, Deserialize)]
struct PendingOAuth {
    provider: String,
    csrf: String,
    pkce_verifier: String,
}

pub async fn oauth_start(ctx: Ctx, State(state): State<AppState>, Path(provider): Path<String>) -> AppResult {
    let Some((provider, creds)) = Provider::from_id(&provider).and_then(|p| Some((p, p.creds(&state.config)?))) else {
        return Ok(not_found_page(ctx.t));
    };
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
    let client = oauth_client(provider, creds, &state.config.base_url)?;
    let mut request = client
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(pkce_challenge);
    if let Some(scope) = provider.endpoints().3 {
        request = request.add_scope(Scope::new(scope.into()));
    }
    let (url, csrf) = request.url();
    let pending = PendingOAuth {
        provider: provider.id().into(),
        csrf: csrf.secret().clone(),
        pkce_verifier: pkce_verifier.secret().clone(),
    };
    ctx.session.insert(PENDING_OAUTH_KEY, pending).await?;
    // Abandoned logins are cleaned up within the hour; a successful callback saves with the normal expiry.
    ctx.session.set_expiry(Some(tower_sessions::Expiry::OnInactivity(
        tower_sessions::cookie::time::Duration::minutes(10),
    )));
    Ok(Redirect::to(url.as_str()).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn oauth_callback(
    ctx: Ctx,
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> AppResult {
    let t = ctx.t;
    let fail = |reason: String| {
        tracing::warn!("oauth login failed: {reason}");
        render(MessagePage {
            t,
            title: t.get("auth.oauth_failed"),
            text: t.get("auth.oauth_failed_text"),
        })
    };
    let Some((provider, creds)) = Provider::from_id(&provider).and_then(|p| Some((p, p.creds(&state.config)?))) else {
        return Ok(not_found_page(t));
    };
    // Single use: removed before anything else so a replayed callback cannot reuse it.
    let pending: Option<PendingOAuth> = ctx.session.remove(PENDING_OAUTH_KEY).await?;
    if let Some(error) = query.error {
        return fail(format!("{} returned error {error}", provider.id()));
    }
    let (Some(code), Some(returned_state), Some(pending)) = (query.code, query.state, pending) else {
        return fail("missing code, state or pending login".into());
    };
    if pending.provider != provider.id() || pending.csrf != returned_state {
        return fail("state mismatch".into());
    }

    let client = oauth_client(provider, creds, &state.config.base_url)?;
    let token = match client
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(PkceCodeVerifier::new(pending.pkce_verifier))
        .request_async(&state.http)
        .await
    {
        Ok(token) => token,
        Err(e) => return fail(format!("token exchange with {}: {e}", provider.id())),
    };
    // The provider token is used once to read the user id, then dropped: nothing is stored.
    let (subject, account_name) = match fetch_identity(&state.http, provider, token.access_token().secret()).await {
        Ok(identity) => identity,
        Err(e) => return fail(format!("user info from {}: {e:#}", provider.id())),
    };

    let user = match db::user_by_identity(&state.pool, provider.id(), &subject).await? {
        Some(user) => {
            if user.account_name != account_name {
                db::update_account_name(&state.pool, user.id, &account_name).await?;
            }
            user
        }
        None if !state.signups_open() => {
            tracing::info!("refused new {} user: signups are closed", provider.id());
            return signups_closed_page(t);
        }
        None => {
            let user = db::create_user(&state.pool, provider.id(), &subject, &account_name, None).await?;
            tracing::info!("new {} user {}", provider.id(), user.name);
            user
        }
    };
    ctx.log_in(user.id).await?;
    Ok(Redirect::to("/").into_response())
}

/// Returns (provider user id, provider account name).
async fn fetch_identity(
    http: &reqwest::Client,
    provider: Provider,
    access_token: &str,
) -> anyhow::Result<(String, String)> {
    let info: serde_json::Value = http
        .get(provider.endpoints().2)
        .bearer_auth(access_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    // Keys only: the values are personal data.
    parse_identity(provider, &info).ok_or_else(|| {
        let keys: Vec<&String> = info.as_object().map(|o| o.keys().collect()).unwrap_or_default();
        anyhow!("unexpected user info, keys: {keys:?}")
    })
}

/// Reads (provider user id, provider account name) from the provider's user info.
/// The id is the account key: changing its format gives returning players a new, empty account.
fn parse_identity(provider: Provider, info: &serde_json::Value) -> Option<(String, String)> {
    let text = |key: &str| info[key].as_str().map(str::to_owned);
    match provider {
        Provider::Discord => text("id").zip(text("username")),
        Provider::GitHub => info["id"].as_u64().map(|id| id.to_string()).zip(text("login")),
        Provider::Microsoft => text("id").map(|id| {
            (
                id,
                text("userPrincipalName")
                    .or_else(|| text("displayName"))
                    .unwrap_or_default(),
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_format() {
        for ok in ["a@b.co", "first.last+aot@example.org", "x@sub.domain.eu"] {
            assert!(is_valid_email(ok), "{ok}");
        }
        for bad in [
            "", "alice", "@b.co", "a@b", "a@b.", "a@.co", "a@@b.co", "a b@c.de", "a@b..co",
        ] {
            assert!(!is_valid_email(bad), "{bad}");
        }
        assert!(!is_valid_email(&format!("{}@example.com", "a".repeat(250))));
        assert_eq!(normalize_email("  Alice@Example.COM "), "alice@example.com");
    }

    #[test]
    fn client_ip_uses_last_forwarded_entry() {
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(&headers), "direct");
        headers.insert("x-forwarded-for", "6.6.6.6, 1.2.3.4".parse().unwrap());
        assert_eq!(client_ip(&headers), "1.2.3.4");
    }

    #[test]
    fn identity_from_each_provider() {
        let parse = |provider, json: &str| parse_identity(provider, &serde_json::from_str(json).unwrap());
        let pair = |id: &str, name: &str| Some((id.to_owned(), name.to_owned()));
        // GitHub sends its id as a number; it is stored as text, like the v1 import did ("42").
        assert_eq!(
            parse(Provider::GitHub, r#"{"id": 42, "login": "bob"}"#),
            pair("42", "bob")
        );
        assert_eq!(
            parse(Provider::Discord, r#"{"id": "7", "username": "al"}"#),
            pair("7", "al")
        );
        let ms = r#"{"id": "4f2a9c1e-8b3d-4e5f-a6b7-c8d9e0f1a2b3", "userPrincipalName": "a@b.eu"}"#;
        assert_eq!(
            parse(Provider::Microsoft, ms),
            pair("4f2a9c1e-8b3d-4e5f-a6b7-c8d9e0f1a2b3", "a@b.eu")
        );
        assert_eq!(
            parse(Provider::Microsoft, r#"{"id": "x", "displayName": "Al"}"#),
            pair("x", "Al")
        );
        assert_eq!(parse(Provider::Discord, r#"{"id": "7"}"#), None, "no username");
    }

    #[tokio::test]
    async fn password_hash_roundtrip() {
        let hash = hash_password("correct horse".into()).await.unwrap();
        assert!(verify_password("correct horse".into(), hash.clone()).await.unwrap());
        assert!(!verify_password("wrong horse".into(), hash).await.unwrap());
    }

    #[tokio::test]
    async fn password_checks_wait_for_a_free_slot() {
        let all_slots = HASHING.acquire_many(4).await.unwrap();
        // An invalid hash fails at once: only waiting for a slot can make this time out.
        let check = verify_password("x".into(), "not a hash".into());
        assert!(tokio::time::timeout(Duration::from_millis(100), check).await.is_err());
        drop(all_slots);
        assert!(verify_password("x".into(), "not a hash".into()).await.is_err());
    }
}
