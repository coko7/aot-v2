//! End-to-end tests through the real router, with an in-memory database and a pinned clock.

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, header};
use chrono::{DateTime, Duration, Utc};
use tower::ServiceExt;

use super::*;
use crate::game;

const BASE_URL: &str = "http://localhost:7878";

async fn app_at(now: DateTime<Utc>) -> Router {
    app_with_pool(now).await.0
}

async fn app_with_pool(now: DateTime<Utc>) -> (Router, SqlitePool) {
    app_with(now, |_| {}).await
}

/// `tweak` can change the state (config, HTTP client) before the router is built.
async fn app_with(now: DateTime<Utc>, tweak: impl FnOnce(&mut AppState)) -> (Router, SqlitePool) {
    let pool = db::connect_memory().await;
    let data_dir = std::env::temp_dir().join(format!("aot-test-{:x}", rand::random::<u64>()));
    std::fs::create_dir_all(data_dir.join("pictures")).unwrap();
    std::fs::write(data_dir.join("pictures/day1.jpg"), b"fake jpeg").unwrap();
    let picture = db::Picture {
        edition: game::current().year,
        day: 1,
        file: "day1.jpg".into(),
        answer_minutes: 10 * 60,
        date_hint: "July".into(),
        location_hint: "Lisbon".into(),
    };
    db::upsert_picture(&pool, &picture).await.unwrap();
    let config = Config {
        listen: String::new(),
        base_url: BASE_URL.into(),
        data_dir,
        static_dir: "static".into(),
        discord: None,
        github: None,
        microsoft: None,
        signups_close_at: None,
        fake_now: None,
    };
    let store = SqliteStore::new(pool.clone());
    store.migrate().await.unwrap();
    let mut state = AppState::new(config, pool.clone(), Clock::starting_at(now));
    tweak(&mut state);
    (router(state, store), pool)
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap())
            .unwrap_or_default()
    }

    /// The session cookie set by this reply, ready to send back.
    fn cookie(&self) -> String {
        let cookie = self
            .headers
            .get(header::SET_COOKIE)
            .expect("session cookie")
            .to_str()
            .unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }
}

async fn send(app: &Router, method: &str, uri: &str, cookie: Option<&str>, form: Option<&str>, origin: &str) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        req = req.header(header::COOKIE, cookie);
    }
    let body = match form {
        Some(form) => {
            req = req
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, origin);
            Body::from(form.to_owned())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let body = String::from_utf8_lossy(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).into_owned();
    Reply { status, headers, body }
}

async fn get(app: &Router, uri: &str, cookie: Option<&str>) -> Reply {
    send(app, "GET", uri, cookie, None, BASE_URL).await
}

async fn post(app: &Router, uri: &str, cookie: Option<&str>, form: &str) -> Reply {
    send(app, "POST", uri, cookie, Some(form), BASE_URL).await
}

/// Signs up a password user and returns the session cookie.
async fn signup(app: &Router, login: &str) -> String {
    let reply = post(
        app,
        "/signup",
        None,
        &format!("email={login}@example.com&password=secretpass&password_confirm=secretpass"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    reply.cookie()
}

#[tokio::test]
async fn full_guess_flow() {
    let edition = game::current();
    let app = app_at(edition.starts_at + Duration::hours(1)).await;
    let cookie = signup(&app, "alice").await;

    let page = get(&app, "/day/1", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("action=\"/day/1/guess\""));
    assert!(!page.body.contains("10:00"), "answer must stay hidden before guessing");
    assert!(
        page.body.contains(r#"src="/day/1/picture?v=day1.jpg""#),
        "cache-busting URL"
    );

    let home = get(&app, "/", Some(&cookie)).await;
    assert!(home.body.contains(r#"aria-label="Day 1""#) && home.body.contains(r#"aria-label="Day 2, locked""#));

    let reply = post(&app, "/day/1/guess", Some(&cookie), "guess=11%3A00").await;
    assert_eq!(reply.location(), "/day/1?guessed=1");
    assert!(
        get(&app, "/", Some(&cookie))
            .await
            .body
            .contains(r#"aria-label="Day 1, guessed""#)
    );

    // 1h off -> 121 points, plus the 20-point same-day bonus
    let page = get(&app, "/day/1?guessed=1", Some(&cookie)).await;
    assert!(page.body.contains("10:00"), "answer revealed after guessing");
    assert!(page.body.contains("141 points"), "{}", page.body);

    let reply = post(&app, "/day/1/guess", Some(&cookie), "guess=10%3A00").await;
    assert_eq!(reply.location(), "/day/1?error=already_guessed");

    let board = get(&app, "/leaderboard", None).await;
    assert!(board.body.contains(r#"<td class="score">141 "#), "{}", board.body);
    assert!(!board.body.contains("@example.com"), "emails stay private");
    let me = get(&app, "/me", Some(&cookie)).await;
    assert!(me.body.contains("11:00") && me.body.contains("Email:</span> alice@example.com"));

    // Alice's guess shows on her pages only.
    let bob = signup(&app, "bob").await;
    assert!(!get(&app, "/", Some(&bob)).await.body.contains("Day 1, guessed"));
    assert!(!get(&app, "/me", Some(&bob)).await.body.contains("11:00"));

    let reply = post(&app, "/day/1/guess", None, "guess=10%3A00").await;
    assert_eq!(reply.location(), "/login", "anonymous guess goes to login");
}

#[tokio::test]
async fn nothing_is_visible_before_unlock() {
    let edition = game::current();
    let app = app_at(edition.starts_at - Duration::minutes(1)).await;
    assert_eq!(get(&app, "/day/1", None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/day/1/picture", None).await.status, StatusCode::NOT_FOUND);
    let cookie = signup(&app, "early-bird").await;
    let reply = post(&app, "/day/1/guess", Some(&cookie), "guess=10%3A00").await;
    assert_eq!(reply.location(), "/day/1?error=closed");
    let home = get(&app, "/", None).await;
    assert!(home.body.contains("id=\"time-left\""), "countdown to the start");
}

#[tokio::test]
async fn unlocked_day_without_picture_is_coming_soon() {
    let edition = game::current();
    let app = app_at(edition.unlock_at(2) + Duration::minutes(1)).await;
    let page = get(&app, "/day/2", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("daily-pic"));
    assert_eq!(get(&app, "/day/2/picture", None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/day/3", None).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn day_page_links_to_neighbouring_unlocked_days() {
    let edition = game::current();
    let app = app_at(edition.unlock_at(3) + Duration::minutes(1)).await;

    let first = get(&app, "/day/1", None).await.body;
    assert!(!first.contains(r#"rel="prev""#), "no day 0");
    assert!(first.contains(r#"<a href="/day/2" rel="next">Day 2"#));

    let middle = get(&app, "/day/2", None).await.body;
    assert!(middle.contains(r#"<a href="/day/1" rel="prev"><span aria-hidden="true">&#xF104;</span> Day 1</a>"#));
    assert!(middle.contains(r#"<a href="/day/3" rel="next">Day 3"#));

    let last = get(&app, "/day/3", None).await.body;
    assert!(last.contains(r#"<a href="/day/2" rel="prev">"#));
    assert!(!last.contains(r#"rel="next""#), "day 4 is still locked");
}

#[tokio::test]
async fn game_over_reveals_answers_and_blocks_guesses() {
    let edition = game::current();
    let app = app_at(edition.ends_at + Duration::hours(1)).await;
    let page = get(&app, "/day/1", None).await;
    assert!(page.body.contains("10:00"), "answer shown to everyone after the end");
    let cookie = signup(&app, "latecomer").await;
    let reply = post(&app, "/day/1/guess", Some(&cookie), "guess=10%3A00").await;
    assert_eq!(reply.location(), "/day/1?error=closed");
}

#[tokio::test]
async fn game_over_shows_the_top_3() {
    let edition = game::current();
    let (app, pool) = app_with_pool(edition.ends_at + Duration::hours(1)).await;
    let mut players = vec![];
    // minutes off the 10:00 answer; the hidden player is best but stays off the podium
    for (login, off, hidden) in [
        ("ann", 30, false),
        ("hid", 0, true),
        ("bea", 10, false),
        ("cid", 60, false),
        ("dan", 90, false),
    ] {
        let user = db::create_user(&pool, "password", login, login, None).await.unwrap();
        db::insert_guess(&pool, user.id, edition.year, 1, 10 * 60 + off, edition.starts_at)
            .await
            .unwrap();
        db::set_hidden(&pool, user.id, edition.year, hidden).await.unwrap();
        players.push(user.name);
    }
    let [ann, hid, bea, cid, dan] = players.try_into().unwrap();

    let home = get(&app, "/", None).await.body;
    let podium = &home[home.find(r#"<ol id="podium">"#).expect("podium")..];
    let podium = &podium[..podium.find("</ol>").unwrap()];
    let at = |name: &str| podium.find(name);
    assert!(
        podium.contains(&format!(r#"<span id="winner-span">{bea}</span>"#)),
        "{podium}"
    );
    assert!(
        at(&bea) < at(&ann) && at(&ann) < at(&cid),
        "leaderboard order: {podium}"
    );
    assert_eq!(
        (at(&hid), at(&dan)),
        (None, None),
        "hidden players and 4th place stay off"
    );
    assert_eq!(podium.matches("<li>").count(), 3);

    let running = app_at(edition.starts_at).await;
    assert!(
        !get(&running, "/", None).await.body.contains("podium"),
        "nothing before the end"
    );
}

#[tokio::test]
async fn picture_is_served_once_unlocked() {
    let app = app_at(game::current().starts_at).await;
    let reply = get(&app, "/day/1/picture", None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
    assert_eq!(reply.body, "fake jpeg");
}

#[tokio::test]
async fn auth_rules() {
    let app = app_at(game::current().starts_at).await;
    let foreign = send(
        &app,
        "POST",
        "/signup",
        None,
        Some("email=x@example.com&password=y&password_confirm=y"),
        "https://evil.example",
    )
    .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);

    signup(&app, "bob").await;
    let taken = post(
        &app,
        "/signup",
        None,
        "email=BOB@Example.com&password=secretpass&password_confirm=secretpass",
    )
    .await;
    assert!(taken.body.contains("already exists"), "emails are case-insensitive");
    let wrong = post(&app, "/login", None, "email=bob@example.com&password=nopenopenope").await;
    assert!(wrong.body.contains("Wrong email or password"));
    let ok = post(&app, "/login", None, "email=%20Bob@EXAMPLE.com&password=secretpass").await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let invalid = post(
        &app,
        "/signup",
        None,
        "email=carol&password=secretpass&password_confirm=secretpass",
    )
    .await;
    assert!(invalid.body.contains("valid email"));
    let short = post(
        &app,
        "/signup",
        None,
        "email=carol@example.com&password=short&password_confirm=short",
    )
    .await;
    assert!(short.body.contains("8 to 128"));
}

#[tokio::test]
async fn signups_close_at_the_configured_time() {
    let close_at = game::current().starts_at + Duration::days(3);
    let close = move |state: &mut AppState| Arc::make_mut(&mut state.config).signups_close_at = Some(close_at);
    let signup_link = r#"href="/signup""#;

    let (before, _) = app_with(close_at - Duration::hours(1), close).await;
    signup(&before, "early").await;
    assert!(get(&before, "/login", None).await.body.contains(signup_link));

    let (after, pool) = app_with(close_at, close).await;
    assert!(!get(&after, "/login", None).await.body.contains(signup_link));
    assert!(get(&after, "/signup", None).await.body.contains("Signups are closed"));
    let refused = post(
        &after,
        "/signup",
        None,
        "email=late@example.com&password=secretpass&password_confirm=secretpass",
    )
    .await;
    assert!(refused.body.contains("Signups are closed"));
    let late = db::user_by_identity(&pool, "password", "late@example.com")
        .await
        .unwrap();
    assert!(late.is_none(), "no account was created");

    let hash = hash_password("secretpass".into()).await.unwrap();
    db::create_user(&pool, "password", "old@example.com", "old@example.com", Some(&hash))
        .await
        .unwrap();
    let login = post(&after, "/login", None, "email=old@example.com&password=secretpass").await;
    assert_eq!(login.status, StatusCode::SEE_OTHER, "existing players still log in");
}

#[tokio::test]
async fn static_pages_render() {
    let app = app_at(game::current().starts_at).await;
    for (uri, status) in [
        ("/", 200),
        ("/about", 200),
        ("/changelog", 200),
        ("/login", 200),
        ("/signup", 200),
        ("/leaderboard", 200),
        ("/day/1", 200),
        ("/nope", 404),
        ("/day/abc", 404),
    ] {
        let reply = get(&app, uri, None).await;
        assert_eq!(reply.status.as_u16(), status, "{uri}");
        // Static files are cached for an hour: a new release must change their URLs.
        for link in reply.body.split("=\"/static/").skip(1) {
            let url = link.split('"').next().unwrap();
            let versioned = url.ends_with(&format!("?v={}", crate::changelog::VERSION));
            assert!(versioned, "{uri}: /static/{url} has no ?v=");
        }
    }
    assert_eq!(get(&app, "/me", None).await.location(), "/login");

    let footer = format!(r#"<a href="/changelog">v{}"#, crate::changelog::VERSION);
    assert!(get(&app, "/", None).await.body.contains(&footer));
    assert!(get(&app, "/changelog", None).await.body.contains("Europe edition"));
    assert!(
        get(&app, "/about", None)
            .await
            .body
            .contains(r##"<h2 id="faq-tools"><a href="#faq-tools">"##)
    );
}

#[test]
fn about_anchors_match_across_languages() {
    let ids = |html: &str| -> Vec<String> {
        html.match_indices(r#" id=""#)
            .map(|(i, _)| html[i + 5..].split('"').next().unwrap().to_owned())
            .collect()
    };
    let en = ids(include_str!("../../templates/about_en.html"));
    assert!(
        en.iter().any(|id| id == "faq-point-system"),
        "the day, leaderboard and profile pages link to it"
    );
    assert_eq!(
        en,
        ids(include_str!("../../templates/about_fr.html")),
        "a shared link must work in every language"
    );
}

#[tokio::test]
async fn players_can_rename_themselves() {
    let app = app_at(game::current().starts_at).await;
    let alice = signup(&app, "alice").await;
    let bob = signup(&app, "bob").await;
    let rename = |cookie: Option<String>, form: &'static str| {
        let app = app.clone();
        async move {
            post(&app, "/me/name", cookie.as_deref(), form)
                .await
                .location()
                .to_owned()
        }
    };

    assert_eq!(rename(Some(alice.clone()), "name=Alice_K").await, "/me?renamed=1");
    let me = get(&app, "/me?renamed=1", Some(&alice)).await;
    assert!(me.body.contains("Alice_K") && me.body.contains("Your name has been changed."));

    assert_eq!(
        rename(Some(bob.clone()), "name=alice_k").await,
        "/me?error=name_taken",
        "unique ignoring case"
    );
    assert_eq!(rename(Some(bob.clone()), "name=a+b").await, "/me?error=invalid_name");
    assert_eq!(rename(Some(bob), "name=ab").await, "/me?error=invalid_name");
    assert_eq!(rename(None, "name=whatever").await, "/login");
    assert_eq!(
        rename(Some(alice), "name=alice_k").await,
        "/me?renamed=1",
        "own name, other case"
    );

    // The email is separate from the display name.
    let login = post(&app, "/login", None, "email=alice@example.com&password=secretpass").await;
    assert_eq!(login.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn players_are_hidden_per_edition() {
    let edition = game::current();
    let (app, pool) = app_with_pool(edition.starts_at + Duration::hours(1)).await;
    let ann = db::create_user(&pool, "password", "ann", "ann", None).await.unwrap();
    for (year, at) in [
        (2025, game::edition(2025).unwrap().starts_at),
        (edition.year, edition.starts_at),
    ] {
        let picture = db::Picture {
            edition: year,
            day: 1,
            file: format!("{year}.jpg"),
            answer_minutes: 9 * 60,
            date_hint: String::new(),
            location_hint: String::new(),
        };
        db::upsert_picture(&pool, &picture).await.unwrap();
        db::insert_guess(&pool, ann.id, year, 1, 9 * 60, at).await.unwrap();
    }
    db::set_hidden(&pool, ann.id, 2025, true).await.unwrap();
    let shown = |uri: &'static str| {
        let app = app.clone();
        let name = ann.name.clone();
        async move { get(&app, uri, None).await.body.contains(&name) }
    };

    assert!(!shown("/leaderboard?edition=2025").await, "hidden in 2025");
    assert!(
        shown("/leaderboard?edition=2025&hidden=1").await,
        "listed with the hidden players"
    );
    assert!(shown("/leaderboard").await, "still shown this year");

    db::set_hidden(&pool, ann.id, 2025, false).await.unwrap();
    assert!(shown("/leaderboard?edition=2025").await, "shown again");
}

#[tokio::test]
async fn past_editions_stay_visible() {
    let (app, pool) = app_with_pool(game::current().starts_at + Duration::hours(1)).await;
    let cookie = signup(&app, "alice").await;
    let alice = db::users(&pool).await.unwrap().remove(0);
    let past = game::edition(2025).unwrap();
    let picture = db::Picture {
        edition: 2025,
        day: 3,
        file: "old.jpg".into(),
        answer_minutes: 9 * 60,
        date_hint: String::new(),
        location_hint: String::new(),
    };
    db::upsert_picture(&pool, &picture).await.unwrap();
    db::insert_guess(&pool, alice.id, 2025, 3, 10 * 60 + 15, past.starts_at)
        .await
        .unwrap();
    let points = past.score(3, 9 * 60, 10 * 60 + 15, past.starts_at).total();

    let board = get(&app, "/leaderboard?edition=2025", None).await;
    assert!(board.body.contains(&alice.name) && board.body.contains(&format!(r#"<td class="score">{points} "#)));
    assert!(
        board.body.contains("Sweden 2025 edition")
            && board.body.contains(r#"<a href="/leaderboard?edition=2026">2026</a>"#)
    );
    assert!(
        !board.body.contains("/about#faq-point-system"),
        "the about page explains this year's scoring"
    );
    assert!(
        !get(&app, "/leaderboard", None).await.body.contains(&alice.name),
        "no 2026 guesses yet"
    );

    let me = get(&app, "/me?edition=2025", Some(&cookie)).await;
    assert!(me.body.contains("10:15") && me.body.contains("09:00"), "{}", me.body);
    assert!(
        !me.body.contains(r#"href="/day/3""#),
        "archived days don't link to this year's pictures"
    );

    for uri in [
        "/leaderboard?edition=1999",
        "/leaderboard?edition=abc",
        "/me?edition=1999",
    ] {
        assert_eq!(
            get(&app, uri, Some(&cookie)).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn security_headers_on_every_page() {
    let app = app_at(game::current().starts_at).await;
    for uri in ["/", "/nope", "/static/css/main.css"] {
        let reply = get(&app, uri, None).await;
        let header = |name: &str| reply.headers.get(name).map(|v| v.to_str().unwrap().to_owned());
        assert!(
            header("content-security-policy")
                .unwrap()
                .contains("frame-ancestors 'none'"),
            "{uri}"
        );
        assert_eq!(header("referrer-policy").as_deref(), Some("same-origin"), "{uri}");
        assert_eq!(header("x-content-type-options").as_deref(), Some("nosniff"), "{uri}");
        assert_eq!(header("strict-transport-security"), None, "no HSTS over plain http");
    }
}

/// A login attempt from a given client IP (as Traefik reports it).
async fn login_from(app: &Router, ip: &str, form: &str) -> Reply {
    let req = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ORIGIN, BASE_URL)
        .header("x-forwarded-for", ip)
        .body(Body::from(form.to_owned()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let body = String::from_utf8_lossy(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).into_owned();
    Reply { status, headers, body }
}

#[tokio::test]
async fn strangers_cannot_lock_an_owner_out() {
    let app = app_at(game::current().starts_at).await;
    signup(&app, "bob").await;
    for _ in 0..10 {
        login_from(&app, "6.6.6.6", "email=bob@example.com&password=guessing1").await;
    }
    let attacker = login_from(&app, "6.6.6.6", "email=bob@example.com&password=guessing1").await;
    assert!(attacker.body.contains("Too many attempts"));
    let owner = login_from(&app, "1.2.3.4", "email=bob@example.com&password=secretpass").await;
    assert_eq!(owner.status, StatusCode::SEE_OTHER, "{}", owner.body);
}

#[tokio::test]
async fn password_change_logs_out_old_sessions() {
    let (app, pool) = app_with_pool(game::current().starts_at).await;
    let old = signup(&app, "alice").await;
    assert_eq!(get(&app, "/me", Some(&old)).await.status, StatusCode::OK);

    let alice = db::users(&pool).await.unwrap().remove(0);
    let hash = hash_password("brand-new-pass".into()).await.unwrap();
    db::set_password_hash(&pool, alice.id, &hash).await.unwrap();

    assert_eq!(
        get(&app, "/me", Some(&old)).await.location(),
        "/login",
        "old session is gone"
    );
    let login = post(&app, "/login", None, "email=alice@example.com&password=brand-new-pass").await;
    assert_eq!(login.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn deleted_user_session_does_not_log_in_the_next_user() {
    let (app, pool) = app_with_pool(game::current().starts_at).await;
    let old = signup(&app, "alice").await;
    let alice = db::users(&pool).await.unwrap().remove(0);
    db::delete_user(&pool, alice.id).await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2)); // revocation compares milliseconds

    let bob = signup(&app, "bob").await;
    assert_eq!(db::users(&pool).await.unwrap()[0].id, alice.id, "SQLite reused the id");
    assert_eq!(get(&app, "/me", Some(&old)).await.location(), "/login");
    assert_eq!(get(&app, "/me", Some(&bob)).await.status, StatusCode::OK);
}

#[tokio::test]
async fn unknown_session_cookie_stores_nothing() {
    let (app, pool) = app_with_pool(game::current().starts_at).await;
    let fake = format!("aot_session={}", tower_sessions::session::Id::default());
    get(&app, "/static/css/main.css", Some(&fake)).await;
    get(&app, "/", Some(&fake)).await;
    send(
        &app,
        "POST",
        "/signup",
        Some(&fake),
        Some("a=b"),
        "https://evil.example",
    )
    .await; // 403
    send(&app, "POST", "/leaderboard", Some(&fake), Some("a=b"), BASE_URL).await; // 405
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tower_sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn oauth_callback_needs_its_own_unused_state() {
    // Every request to the provider goes through this proxy. A bad callback must stop before sending one.
    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = reqwest::Proxy::all(format!("http://{}", provider.local_addr().unwrap())).unwrap();
    let (app, _) = app_with(game::current().starts_at, |state| {
        Arc::make_mut(&mut state.config).github = Some(crate::config::OAuthCreds {
            client_id: "id".into(),
            client_secret: "secret".into(),
        });
        state.http = reqwest::Client::builder()
            .proxy(proxy)
            .timeout(std::time::Duration::from_secs(1))
            .build()
            .unwrap();
    })
    .await;
    let callback = |state: &str| format!("/auth/oauth2-redirect/github?code=x&state={state}");
    let failed = |reply: Reply| reply.body.contains("Login failed");

    assert!(failed(get(&app, &callback("y"), None).await), "no login was started");
    let start = get(&app, "/auth/github", None).await;
    let cookie = start.cookie();
    let state = start
        .location()
        .split(['?', '&'])
        .find_map(|p| p.strip_prefix("state="))
        .expect("state in the provider URL");
    assert!(
        failed(get(&app, &callback("wrong"), Some(&cookie)).await),
        "state mismatch"
    );
    assert!(
        failed(get(&app, &callback(state), Some(&cookie)).await),
        "a state is single use"
    );

    let contacted = tokio::time::timeout(std::time::Duration::from_millis(100), provider.accept()).await;
    assert!(contacted.is_err(), "no request reached the provider");
}

#[tokio::test]
async fn duplicate_identity_is_recognised() {
    let pool = db::connect_memory().await;
    db::create_user(&pool, "password", "x@example.com", "x@example.com", Some("h"))
        .await
        .unwrap();
    let err = db::create_user(&pool, "password", "x@example.com", "x@example.com", Some("h"))
        .await
        .unwrap_err();
    assert!(db::is_identity_taken(&err), "{err:#}");
}

#[tokio::test]
async fn language_picker_wins_over_the_browser_language() {
    let app = app_at(game::current().starts_at).await;
    let send = |req: axum::http::request::Builder, body: &str| {
        let req = req.body(Body::from(body.to_owned())).unwrap();
        async { app.clone().oneshot(req).await.unwrap() }
    };
    let pick = |lang: &str, referer: &str| {
        let req = Request::builder()
            .method("POST")
            .uri("/lang")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::ORIGIN, BASE_URL)
            .header(header::REFERER, referer);
        send(req, &format!("lang={lang}"))
    };

    let res = pick("fr", &format!("{BASE_URL}/day/3?edition=2025")).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        res.headers()[header::LOCATION],
        "/day/3?edition=2025",
        "back to the same page"
    );
    let cookie = res.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(
        cookie.starts_with("aot_lang=fr;") && cookie.contains("Max-Age=31536000"),
        "{cookie}"
    );

    let home = |cookie: &str| {
        let req = Request::builder()
            .uri("/")
            .header(header::ACCEPT_LANGUAGE, "en-GB,en;q=0.9")
            .header(header::COOKIE, cookie);
        send(req, "")
    };
    let body = |res: Response| async {
        String::from_utf8(to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
    };
    let fr = body(home("aot_session=x; aot_lang=fr").await).await;
    assert!(
        fr.contains(r#"<html lang="fr">"#),
        "the cookie wins over Accept-Language"
    );
    assert!(fr.contains(r#"<b lang="fr" aria-current="true">Français</b>"#));
    assert!(fr.contains(r#"<button class="link" name="lang" value="en" lang="en">English</button>"#));
    let en = body(home("aot_lang=xx").await).await;
    assert!(
        en.contains(r#"<html lang="en">"#),
        "an unknown cookie value falls back to the browser"
    );

    assert_eq!(pick("xx", BASE_URL).await.status(), StatusCode::BAD_REQUEST);
    for referer in [
        format!("{BASE_URL}//evil.example/x"),
        "https://evil.example/x".into(),
        String::new(),
    ] {
        assert_eq!(pick("en", &referer).await.headers()[header::LOCATION], "/", "{referer}");
    }
}
