use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, REFERER, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};
use rand::seq::IndexedRandom;
use serde::Deserialize;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

use super::auth::Provider;
use super::{AppResult, AppState, Ctx, LANG_COOKIE, render};
use crate::changelog::{self, Release};
use crate::db::{self, Picture};
use crate::game::{self, Edition, Formula, Phase};
use crate::i18n::Tr;
use crate::names;

fn edition_label(t: Tr, edition: &Edition) -> &'static str {
    t.get(&format!("edition.y{}", edition.year))
}

/// `?edition=YEAR` picks an edition; without it, the current one. Unknown years give None (a 404).
fn pick_edition(raw: Option<&str>) -> Option<&'static Edition> {
    match raw {
        None => Some(game::current()),
        Some(raw) => raw.parse().ok().and_then(game::edition),
    }
}

struct EditionLink {
    href: String,
    year: i32,
    selected: bool,
}

/// The edition switcher on `path`, newest first. It shows only years: the page header names the edition.
fn edition_links(path: &str, selected: &Edition) -> Vec<EditionLink> {
    game::EDITIONS
        .iter()
        .rev()
        .map(|e| EditionLink {
            href: format!("{path}?edition={}", e.year),
            year: e.year,
            selected: e.year == selected.year,
        })
        .collect()
}

/// Day numbers come from the URL; anything that is not a plain number is a 404.
fn parse_day(raw: &str) -> Option<u32> {
    raw.parse().ok()
}

// ---------- home ----------

struct CalendarDay {
    day: u32,
    open: bool,
    guessed: bool,
    /// For screen readers: the star of a guessed day hides its number.
    label: String,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexPage {
    t: Tr,
    logged_in: bool,
    greeting: String,
    edition_label: &'static str,
    days: Vec<CalendarDay>,
    countdown_label: &'static str,
    /// Seconds until the next unlock, computed on the server so browser clock skew does not matter.
    countdown_secs: Option<i64>,
    ends_soon: bool,
    over: bool,
    /// The top 3 once the game is over, in leaderboard order, each with its medal.
    podium: Vec<(&'static str, Standing)>,
}

pub async fn index(ctx: Ctx, State(state): State<AppState>) -> AppResult {
    let edition = game::current();
    let now = state.clock.now();
    let phase = edition.phase(now);
    let with_picture: Vec<u32> = db::pictures(&state.pool, edition.year)
        .await?
        .iter()
        .map(|p| p.day)
        .collect();
    let guessed: Vec<u32> = match &ctx.user {
        Some(user) => db::user_guesses(&state.pool, user.id, edition.year)
            .await?
            .into_iter()
            .map(|g| g.day)
            .collect(),
        None => vec![],
    };
    let days = (1..=game::DAYS)
        .map(|day| {
            let open = edition.is_unlocked(day, now) && with_picture.contains(&day);
            let guessed = guessed.contains(&day);
            let key = match (open, guessed) {
                (false, _) => "index.day_locked",
                (true, true) => "index.day_guessed",
                (true, false) => "index.day",
            };
            CalendarDay {
                day,
                open,
                guessed,
                label: ctx.t.get(key).replace("{day}", &day.to_string()),
            }
        })
        .collect();

    let (countdown_label, countdown_to) = match phase {
        Phase::Upcoming => ("index.starts_in", Some(edition.starts_at)),
        Phase::Running => ("index.next_unlock", edition.next_unlock(now)),
        Phase::Over => ("index.next_unlock", None),
    };
    let podium = if phase == Phase::Over {
        let top = standings(&state.pool, edition).await?.into_iter().filter(|s| !s.hidden);
        ["🥇", "🥈", "🥉"].into_iter().zip(top).collect()
    } else {
        vec![]
    };
    let name = ctx.user.as_ref().map_or(ctx.t.get("index.world"), |u| u.name.as_str());

    render(IndexPage {
        t: ctx.t,
        logged_in: ctx.user.is_some(),
        greeting: ctx.t.get("index.hello").replace("{name}", name),
        edition_label: edition_label(ctx.t, edition),
        days,
        countdown_label: ctx.t.get(countdown_label),
        countdown_secs: countdown_to.map(|t| (t - now).num_seconds()),
        ends_soon: phase == Phase::Running && edition.ends_at - now <= chrono::Duration::days(5),
        over: phase == Phase::Over,
        podium,
    })
}

// ---------- day ----------

struct GuessView {
    time: String,
    base: u32,
    bonus: u32,
}

#[derive(Template)]
#[template(path = "day.html")]
struct DayPage {
    t: Tr,
    title: String,
    day: u32,
    /// Neighbouring unlocked days, with their link text.
    prev: Option<(u32, String)>,
    next: Option<(u32, String)>,
    logged_in: bool,
    picture: Option<Picture>,
    guess: Option<GuessView>,
    answer: Option<String>,
    can_guess: bool,
    notice: Option<String>,
    error: Option<&'static str>,
}

#[derive(Deserialize)]
pub struct DayQuery {
    error: Option<String>,
    guessed: Option<String>,
}

pub async fn day(
    ctx: Ctx,
    State(state): State<AppState>,
    Path(raw_day): Path<String>,
    Query(query): Query<DayQuery>,
) -> AppResult {
    let edition = game::current();
    let now = state.clock.now();
    let Some(day) = parse_day(&raw_day).filter(|d| edition.is_unlocked(*d, now)) else {
        return Ok(not_found_page(ctx.t));
    };
    let picture = db::picture(&state.pool, edition.year, day).await?;
    let guess = match (&ctx.user, &picture) {
        (Some(user), Some(picture)) => db::guess(&state.pool, user.id, edition.year, day).await?.map(|g| {
            let score = edition.score(day, picture.answer_minutes, g.guess_minutes, g.created_at);
            GuessView {
                time: game::fmt_hm(g.guess_minutes),
                base: score.base,
                bonus: score.bonus,
            }
        }),
        _ => None,
    };
    // The answer is revealed to players who guessed, and to everyone once the game is over.
    let answer = picture
        .as_ref()
        .filter(|_| guess.is_some() || edition.phase(now) == Phase::Over)
        .map(|p| game::fmt_hm(p.answer_minutes));
    let notice = match &guess {
        Some(g) if query.guessed.is_some() => Some(
            ctx.t
                .get("day.guessed")
                .replace("{points}", &(g.base + g.bonus).to_string()),
        ),
        _ => None,
    };
    let error = match query.error.as_deref() {
        Some("already_guessed") => Some(ctx.t.get("day.error_already_guessed")),
        Some("invalid_time") => Some(ctx.t.get("day.error_invalid_time")),
        Some("closed") => Some(ctx.t.get("day.error_closed")),
        _ => None,
    };

    let day_link = |d: u32| (d, ctx.t.get("day.title").replace("{day}", &d.to_string()));
    render(DayPage {
        t: ctx.t,
        title: ctx.t.get("day.title").replace("{day}", &day.to_string()),
        day,
        prev: (day > 1).then(|| day_link(day - 1)),
        next: Some(day + 1).filter(|d| edition.is_unlocked(*d, now)).map(day_link),
        logged_in: ctx.user.is_some(),
        can_guess: ctx.user.is_some() && guess.is_none() && picture.is_some() && edition.accepts_guess(day, now),
        picture,
        guess,
        answer,
        notice,
        error,
    })
}

pub async fn picture(ctx: Ctx, State(state): State<AppState>, Path(raw_day): Path<String>) -> AppResult {
    let edition = game::current();
    let Some(day) = parse_day(&raw_day).filter(|d| edition.is_unlocked(*d, state.clock.now())) else {
        return Ok(not_found_page(ctx.t));
    };
    let Some(picture) = db::picture(&state.pool, edition.year, day).await? else {
        return Ok(not_found_page(ctx.t));
    };
    let bytes = tokio::fs::read(state.config.pictures_dir().join(&picture.file)).await?;
    Ok((
        [(CONTENT_TYPE, "image/jpeg"), (CACHE_CONTROL, "public, max-age=86400")],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct GuessForm {
    guess: String,
}

pub async fn guess(
    ctx: Ctx,
    State(state): State<AppState>,
    Path(raw_day): Path<String>,
    Form(form): Form<GuessForm>,
) -> AppResult {
    let Some(user) = ctx.user else {
        return Ok(Redirect::to("/login").into_response());
    };
    let Some(day) = parse_day(&raw_day).filter(|d| (1..=game::DAYS).contains(d)) else {
        return Ok(not_found_page(ctx.t));
    };
    let edition = game::current();
    let now = state.clock.now();
    let back = |query: &str| Ok(Redirect::to(&format!("/day/{day}?{query}")).into_response());

    if !edition.accepts_guess(day, now) || db::picture(&state.pool, edition.year, day).await?.is_none() {
        return back("error=closed");
    }
    let Some(minutes) = game::parse_hm(&form.guess) else {
        return back("error=invalid_time");
    };
    if !db::insert_guess(&state.pool, user.id, edition.year, day, minutes, now).await? {
        return back("error=already_guessed");
    }
    tracing::info!("{} guessed {} for day {day}", user.name, game::fmt_hm(minutes));
    back("guessed=1")
}

// ---------- leaderboard ----------

pub struct Standing {
    pub name: String,
    pub guesses: usize,
    pub total: u32,
    pub accuracy: Option<u32>,
    pub hidden: bool,
    last_guess_at: Option<DateTime<Utc>>,
}

/// Everyone's score for an edition, best first. Ties go to whoever made their last guess earlier.
pub async fn standings(pool: &SqlitePool, edition: &Edition) -> anyhow::Result<Vec<Standing>> {
    let answers: HashMap<u32, u32> = db::pictures(pool, edition.year)
        .await?
        .into_iter()
        .map(|p| (p.day, p.answer_minutes))
        .collect();
    #[derive(Default, Clone, Copy)]
    struct Tally {
        total: u32,
        base_sum: u32,
        guesses: usize,
        last_guess_at: Option<DateTime<Utc>>,
    }
    let mut per_user: HashMap<i64, Tally> = HashMap::new();
    for g in db::guesses(pool, edition.year).await? {
        let Some(answer) = answers.get(&g.day) else { continue };
        let score = edition.score(g.day, *answer, g.guess_minutes, g.created_at);
        let tally = per_user.entry(g.user_id).or_default();
        tally.total += score.total();
        tally.base_sum += score.base;
        tally.guesses += 1;
        tally.last_guess_at = tally.last_guess_at.max(Some(g.created_at));
    }
    let hidden: HashSet<i64> = db::hidden_players(pool)
        .await?
        .into_iter()
        .filter(|&(_, year)| year == edition.year)
        .map(|(id, _)| id)
        .collect();
    let mut rows: Vec<Standing> = db::users(pool)
        .await?
        .into_iter()
        .map(|u| {
            let Tally {
                total,
                base_sum,
                guesses,
                last_guess_at,
            } = per_user.get(&u.id).copied().unwrap_or_default();
            Standing {
                name: u.name,
                guesses,
                total,
                accuracy: (guesses > 0).then(|| base_sum / guesses as u32),
                hidden: hidden.contains(&u.id) || guesses == 0,
                last_guess_at,
            }
        })
        .collect();
    rows.sort_by(|a, b| b.total.cmp(&a.total).then(a.last_guess_at.cmp(&b.last_guess_at)));
    Ok(rows)
}

struct LeaderboardRow {
    rank: usize,
    standing: Standing,
}

#[derive(Template)]
#[template(path = "leaderboard.html")]
struct LeaderboardPage {
    t: Tr,
    year: i32,
    edition_label: &'static str,
    editions: Vec<EditionLink>,
    archived: bool,
    max_score_text: String,
    rows: Vec<LeaderboardRow>,
    show_hidden: bool,
}

#[derive(Deserialize)]
pub struct LeaderboardQuery {
    hidden: Option<String>,
    edition: Option<String>,
}

pub async fn leaderboard(ctx: Ctx, State(state): State<AppState>, Query(query): Query<LeaderboardQuery>) -> AppResult {
    let Some(edition) = pick_edition(query.edition.as_deref()) else {
        return Ok(not_found_page(ctx.t));
    };
    let show_hidden = query.hidden.is_some();
    let rows = standings(&state.pool, edition)
        .await?
        .into_iter()
        .filter(|s| show_hidden || !s.hidden)
        .enumerate()
        .map(|(i, standing)| LeaderboardRow { rank: i + 1, standing })
        .collect();
    let max_score_key = if edition.same_day_bonus > 0 {
        "leaderboard.text_max_score"
    } else {
        "leaderboard.text_max_score_no_bonus"
    };
    let max_score_text = ctx
        .t
        .get(max_score_key)
        .replace("{max}", &(edition.max_points as u32).to_string())
        .replace("{bonus}", &edition.same_day_bonus.to_string())
        .replace("{total}", &edition.max_total().to_string());
    render(LeaderboardPage {
        t: ctx.t,
        year: edition.year,
        edition_label: edition_label(ctx.t, edition),
        editions: edition_links("/leaderboard", edition),
        archived: edition.year != game::current().year,
        max_score_text,
        rows,
        show_hidden,
    })
}

// ---------- profile ----------

struct ProfileRow {
    day: u32,
    guess: Option<String>,
    answer: Option<String>,
    base: u32,
    bonus: u32,
}

#[derive(Template)]
#[template(path = "profile.html")]
struct ProfilePage {
    t: Tr,
    edition_label: &'static str,
    editions: Vec<EditionLink>,
    archived: bool,
    name: String,
    /// How the player logs in: "Email", "Discord", … and their address or handle there.
    account_label: &'static str,
    account: String,
    rows: Vec<ProfileRow>,
    total: u32,
    notice: Option<&'static str>,
    error: Option<&'static str>,
}

#[derive(Deserialize)]
pub struct ProfileQuery {
    error: Option<String>,
    renamed: Option<String>,
    edition: Option<String>,
}

pub async fn profile(ctx: Ctx, State(state): State<AppState>, Query(query): Query<ProfileQuery>) -> AppResult {
    let Some(user) = ctx.user else {
        return Ok(Redirect::to("/login").into_response());
    };
    let Some(edition) = pick_edition(query.edition.as_deref()) else {
        return Ok(not_found_page(ctx.t));
    };
    let now = state.clock.now();
    let over = edition.phase(now) == Phase::Over;
    let pictures: HashMap<u32, Picture> = db::pictures(&state.pool, edition.year)
        .await?
        .into_iter()
        .map(|p| (p.day, p))
        .collect();
    let guesses: HashMap<u32, db::Guess> = db::user_guesses(&state.pool, user.id, edition.year)
        .await?
        .into_iter()
        .map(|g| (g.day, g))
        .collect();

    let rows: Vec<ProfileRow> = (1..=edition.last_unlocked_day(now))
        .map(|day| {
            let picture = pictures.get(&day);
            let guess = guesses.get(&day);
            let score = match (picture, guess) {
                (Some(p), Some(g)) => edition.score(day, p.answer_minutes, g.guess_minutes, g.created_at),
                _ => game::Score { base: 0, bonus: 0 },
            };
            ProfileRow {
                day,
                guess: guess.map(|g| game::fmt_hm(g.guess_minutes)),
                answer: picture
                    .filter(|_| guess.is_some() || over)
                    .map(|p| game::fmt_hm(p.answer_minutes)),
                base: score.base,
                bonus: score.bonus,
            }
        })
        .collect();
    let total = rows.iter().map(|r| r.base + r.bonus).sum();
    let provider = Provider::from_id(&user.provider).map_or(ctx.t.get("auth.email"), Provider::label);
    let error = match query.error.as_deref() {
        Some("invalid_name") => Some(ctx.t.get("profile.error_invalid_name")),
        Some("name_taken") => Some(ctx.t.get("profile.error_name_taken")),
        _ => None,
    };
    render(ProfilePage {
        t: ctx.t,
        edition_label: edition_label(ctx.t, edition),
        editions: edition_links("/me", edition),
        archived: edition.year != game::current().year,
        name: user.name,
        account_label: provider,
        account: user.account_name,
        rows,
        total,
        notice: query.renamed.map(|_| ctx.t.get("profile.renamed")),
        error,
    })
}

#[derive(Deserialize)]
pub struct RenameForm {
    name: String,
}

pub async fn rename(ctx: Ctx, State(state): State<AppState>, Form(form): Form<RenameForm>) -> AppResult {
    let Some(user) = ctx.user else {
        return Ok(Redirect::to("/login").into_response());
    };
    let name = form.name.trim();
    let target = if !names::is_valid_name(name) {
        "/me?error=invalid_name"
    } else if !db::rename(&state.pool, user.id, name).await? {
        "/me?error=name_taken"
    } else {
        tracing::info!("{} renamed to {name}", user.name);
        "/me?renamed=1"
    };
    Ok(Redirect::to(target).into_response())
}

// ---------- language ----------

#[derive(Deserialize)]
pub struct LanguageForm {
    lang: String,
}

/// Remembers the language picked in the footer, then goes back to the page it was picked on.
pub async fn set_language(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<LanguageForm>,
) -> Response {
    let Some(t) = Tr::from_code(&form.lang) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let secure = if state.config.secure_cookies() { "; Secure" } else { "" };
    let cookie = format!(
        "{LANG_COOKIE}={}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly{secure}",
        t.lang
    );
    // Only a path on this site: "//other.site" would be an open redirect.
    let back = headers
        .get(REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.strip_prefix(state.config.base_url.as_str()))
        .filter(|path| path.starts_with('/') && !path.starts_with("//") && !path.starts_with("/\\"))
        .unwrap_or("/");
    ([(SET_COOKIE, cookie)], Redirect::to(back)).into_response()
}

// ---------- about ----------

#[derive(Template)]
#[template(path = "about.html")]
struct AboutPage {
    t: Tr,
    max_points: u32,
    tau: f64,
    bonus: u32,
    max_total: u32,
    examples: Vec<(String, u32)>,
}

pub async fn about(ctx: Ctx) -> AppResult {
    let edition = game::current();
    let tau = match edition.formula {
        Formula::Exp { tau } => tau,
        Formula::Power { .. } => unreachable!("the current edition uses the exponential formula"),
    };
    let at = edition.ends_at; // past the same-day window: base points only
    let examples = [0, 15, 30, 60, 120, 180, 360]
        .into_iter()
        .map(|diff| (game::fmt_hm(diff), edition.score(1, 0, diff, at).base))
        .collect();
    render(AboutPage {
        t: ctx.t,
        max_points: edition.max_points as u32,
        tau,
        bonus: edition.same_day_bonus,
        max_total: edition.max_total(),
        examples,
    })
}

// ---------- changelog ----------

#[derive(Template)]
#[template(path = "changelog.html")]
struct ChangelogPage {
    t: Tr,
    releases: &'static [Release],
}

pub async fn changelog(ctx: Ctx) -> AppResult {
    render(ChangelogPage {
        t: ctx.t,
        releases: &changelog::RELEASES,
    })
}

// ---------- 404 ----------

const NOT_FOUND_PHRASES: &str = include_str!("../../content/404_phrases.html");

#[derive(Template)]
#[template(path = "404.html")]
struct NotFoundPage {
    t: Tr,
    phrase: &'static str,
}

pub fn not_found_page(t: Tr) -> Response {
    let phrases: Vec<&'static str> = NOT_FOUND_PHRASES.lines().collect();
    let phrase = phrases.choose(&mut rand::rng()).copied().unwrap_or_default();
    let body = NotFoundPage { t, phrase }.render().unwrap_or_default();
    (StatusCode::NOT_FOUND, Html(body)).into_response()
}

pub async fn not_found(ctx: Ctx) -> Response {
    not_found_page(ctx.t)
}
