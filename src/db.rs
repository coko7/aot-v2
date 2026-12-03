//! SQLite access. Every query lives here.

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use std::path::Path;
use std::time::Duration;

use crate::names;

pub async fn connect(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    const WRITABLE: &str = "the data folder must be writable by the user running aot (uid 1000 in Docker)";
    let pictures = data_dir.join("pictures");
    std::fs::create_dir_all(&pictures).with_context(|| format!("cannot create {}: {WRITABLE}", pictures.display()))?;
    let db_file = data_dir.join("aot.db");
    let options = SqliteConnectOptions::new()
        .filename(&db_file)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .with_context(|| format!("cannot open {}: {WRITABLE}", db_file.display()))?;
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
pub async fn connect_memory() -> SqlitePool {
    let options = SqliteConnectOptions::new().in_memory(true).foreign_keys(true);
    // One connection: each in-memory connection would otherwise be its own empty database.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::migrate!().run(&pool).await.unwrap();
    pool
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub provider: String,
    pub account_name: String,
    /// Unix milliseconds; sessions logged in before this are no longer valid.
    pub sessions_revoked_at: Option<i64>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Picture {
    pub edition: i32,
    pub day: u32,
    pub file: String,
    pub answer_minutes: u32,
    pub date_hint: String,
    pub location_hint: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Guess {
    pub user_id: i64,
    pub day: u32,
    pub guess_minutes: u32,
    pub created_at: DateTime<Utc>,
}

// Column lists as macros: sqlx only accepts SQL that is a literal, and concat! keeps it one.
macro_rules! user_cols {
    () => {
        "id, name, provider, account_name, sessions_revoked_at"
    };
}

pub async fn user_by_id(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<User>> {
    sqlx::query_as(concat!("SELECT ", user_cols!(), " FROM users WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn user_by_name(pool: &SqlitePool, name: &str) -> sqlx::Result<Option<User>> {
    sqlx::query_as(concat!("SELECT ", user_cols!(), " FROM users WHERE name = ?"))
        .bind(name)
        .fetch_optional(pool)
        .await
}

pub async fn user_by_identity(pool: &SqlitePool, provider: &str, subject: &str) -> sqlx::Result<Option<User>> {
    sqlx::query_as(concat!(
        "SELECT ",
        user_cols!(),
        " FROM users WHERE provider = ? AND subject = ?"
    ))
    .bind(provider)
    .bind(subject)
    .fetch_optional(pool)
    .await
}

/// Returns the user and their password hash for a password login.
pub async fn password_user(pool: &SqlitePool, login: &str) -> sqlx::Result<Option<(i64, String)>> {
    sqlx::query_as(
        "SELECT id, password_hash FROM users WHERE provider = 'password' AND subject = ? AND password_hash IS NOT NULL",
    )
    .bind(login)
    .fetch_optional(pool)
    .await
}

pub async fn users(pool: &SqlitePool) -> sqlx::Result<Vec<User>> {
    sqlx::query_as(concat!("SELECT ", user_cols!(), " FROM users ORDER BY id"))
        .fetch_all(pool)
        .await
}

fn is_unique_violation_on(err: &sqlx::Error, column: &str) -> bool {
    matches!(err, sqlx::Error::Database(e) if e.is_unique_violation() && e.message().contains(column))
}

/// True when `create_user` failed because that provider identity already has an account.
pub fn is_identity_taken(err: &anyhow::Error) -> bool {
    err.downcast_ref::<sqlx::Error>()
        .is_some_and(|e| is_unique_violation_on(e, "users.provider, users.subject"))
}

/// Creates a user with a random unique display name. Fails if the identity already exists.
/// SQLite reuses the highest id after a delete: `sessions_revoked_at` logs out any session left over
/// from a deleted user who had the same id.
pub async fn create_user(
    pool: &SqlitePool,
    provider: &str,
    subject: &str,
    account_name: &str,
    password_hash: Option<&str>,
) -> anyhow::Result<User> {
    for _ in 0..100 {
        let result = sqlx::query_as(concat!(
            "INSERT INTO users (name, provider, subject, account_name, password_hash, created_at, sessions_revoked_at)
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING ",
            user_cols!(),
            ""
        ))
        .bind(names::random_name())
        .bind(provider)
        .bind(subject)
        .bind(account_name)
        .bind(password_hash)
        .bind(Utc::now())
        .bind(Utc::now().timestamp_millis())
        .fetch_one(pool)
        .await;
        match result {
            Err(e) if is_unique_violation_on(&e, "users.name") => continue, // name taken: draw another
            other => return Ok(other?),
        }
    }
    bail!("could not find a free random name after 100 tries")
}

pub async fn update_account_name(pool: &SqlitePool, id: i64, account_name: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET account_name = ? WHERE id = ?")
        .bind(account_name)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Hides a player from one edition's leaderboard, or shows them again.
pub async fn set_hidden(pool: &SqlitePool, id: i64, edition: i32, hidden: bool) -> sqlx::Result<()> {
    let sql = if hidden {
        "INSERT OR IGNORE INTO hidden_players (user_id, edition) VALUES (?, ?)"
    } else {
        "DELETE FROM hidden_players WHERE user_id = ? AND edition = ?"
    };
    sqlx::query(sql).bind(id).bind(edition).execute(pool).await?;
    Ok(())
}

/// Every (user id, edition) a player is hidden from, oldest edition first.
pub async fn hidden_players(pool: &SqlitePool) -> sqlx::Result<Vec<(i64, i32)>> {
    sqlx::query_as("SELECT user_id, edition FROM hidden_players ORDER BY edition, user_id")
        .fetch_all(pool)
        .await
}

/// Returns false if another user already has this name (case-insensitive).
pub async fn rename(pool: &SqlitePool, id: i64, name: &str) -> sqlx::Result<bool> {
    match sqlx::query("UPDATE users SET name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(pool)
        .await
    {
        Err(e) if is_unique_violation_on(&e, "users.name") => Ok(false),
        other => other.map(|_| true),
    }
}

/// Deletes the user and all their guesses. Returns the number of guesses deleted.
pub async fn delete_user(pool: &SqlitePool, id: i64) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let guesses = sqlx::query("DELETE FROM guesses WHERE user_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(guesses)
}

/// Also logs out every existing session of this user.
pub async fn set_password_hash(pool: &SqlitePool, id: i64, hash: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET password_hash = ?, sessions_revoked_at = ? WHERE id = ?")
        .bind(hash)
        .bind(Utc::now().timestamp_millis())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

macro_rules! picture_cols {
    () => {
        "edition, day, file, answer_minutes, date_hint, location_hint"
    };
}

pub async fn picture(pool: &SqlitePool, edition: i32, day: u32) -> sqlx::Result<Option<Picture>> {
    sqlx::query_as(concat!(
        "SELECT ",
        picture_cols!(),
        " FROM pictures WHERE edition = ? AND day = ?"
    ))
    .bind(edition)
    .bind(day)
    .fetch_optional(pool)
    .await
}

pub async fn pictures(pool: &SqlitePool, edition: i32) -> sqlx::Result<Vec<Picture>> {
    sqlx::query_as(concat!(
        "SELECT ",
        picture_cols!(),
        " FROM pictures WHERE edition = ? ORDER BY day"
    ))
    .bind(edition)
    .fetch_all(pool)
    .await
}

pub async fn upsert_picture(pool: &SqlitePool, p: &Picture) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pictures (edition, day, file, answer_minutes, date_hint, location_hint) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (edition, day) DO UPDATE SET file = excluded.file, answer_minutes = excluded.answer_minutes,
         date_hint = excluded.date_hint, location_hint = excluded.location_hint",
    )
    .bind(p.edition)
    .bind(p.day)
    .bind(&p.file)
    .bind(p.answer_minutes)
    .bind(&p.date_hint)
    .bind(&p.location_hint)
    .execute(pool)
    .await?;
    Ok(())
}

macro_rules! guess_cols {
    () => {
        "user_id, day, guess_minutes, created_at"
    };
}

pub async fn guess(pool: &SqlitePool, user_id: i64, edition: i32, day: u32) -> sqlx::Result<Option<Guess>> {
    sqlx::query_as(concat!(
        "SELECT ",
        guess_cols!(),
        " FROM guesses WHERE user_id = ? AND edition = ? AND day = ?"
    ))
    .bind(user_id)
    .bind(edition)
    .bind(day)
    .fetch_optional(pool)
    .await
}

pub async fn guesses(pool: &SqlitePool, edition: i32) -> sqlx::Result<Vec<Guess>> {
    sqlx::query_as(concat!("SELECT ", guess_cols!(), " FROM guesses WHERE edition = ?"))
        .bind(edition)
        .fetch_all(pool)
        .await
}

pub async fn user_guesses(pool: &SqlitePool, user_id: i64, edition: i32) -> sqlx::Result<Vec<Guess>> {
    sqlx::query_as(concat!(
        "SELECT ",
        guess_cols!(),
        " FROM guesses WHERE user_id = ? AND edition = ?"
    ))
    .bind(user_id)
    .bind(edition)
    .fetch_all(pool)
    .await
}

pub async fn guess_count(pool: &SqlitePool, edition: i32, day: u32) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM guesses WHERE edition = ? AND day = ?")
        .bind(edition)
        .bind(day)
        .fetch_one(pool)
        .await
}

/// Records a guess. Returns false if the user already guessed this day (guesses are final).
pub async fn insert_guess(
    pool: &SqlitePool,
    user_id: i64,
    edition: i32,
    day: u32,
    minutes: u32,
    at: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "INSERT INTO guesses (user_id, edition, day, guess_minutes, created_at) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(user_id)
    .bind(edition)
    .bind(day)
    .bind(minutes)
    .bind(at)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Writes a consistent snapshot of the live database to `path`.
pub async fn backup(pool: &SqlitePool, path: &Path) -> sqlx::Result<()> {
    sqlx::query("VACUUM INTO ?")
        .bind(path.to_string_lossy().into_owned())
        .execute(pool)
        .await?;
    Ok(())
}

/// A player from a past edition, as read from the v1 JSON export.
pub struct ImportUser {
    pub provider: String,
    pub subject: String,
    pub name: String,
    pub account_name: String,
    /// Hidden from this edition's leaderboard.
    pub hidden: bool,
    /// (day, guessed minutes, guessed at)
    pub guesses: Vec<(u32, u32, DateTime<Utc>)>,
}

/// Imports a past edition in one transaction: its pictures, its players and their guesses.
/// A player whose identity already exists is reused and keeps their current name.
/// Returns (players created, players reused).
pub async fn import_edition(
    pool: &SqlitePool,
    edition: i32,
    pictures: &[Picture],
    users: &[ImportUser],
) -> anyhow::Result<(usize, usize)> {
    let mut tx = pool.begin().await?;
    for p in pictures {
        sqlx::query(
            "INSERT INTO pictures (edition, day, file, answer_minutes, date_hint, location_hint) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(p.edition)
        .bind(p.day)
        .bind(&p.file)
        .bind(p.answer_minutes)
        .bind(&p.date_hint)
        .bind(&p.location_hint)
        .execute(&mut *tx)
        .await?;
    }
    let (mut created, mut reused) = (0, 0);
    for u in users {
        let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE provider = ? AND subject = ?")
            .bind(&u.provider)
            .bind(&u.subject)
            .fetch_optional(&mut *tx)
            .await?;
        let id = match existing {
            Some(id) => {
                reused += 1;
                id
            }
            None => {
                let first_guess = u.guesses.iter().map(|g| g.2).min().unwrap_or_else(Utc::now);
                let result = sqlx::query_scalar(
                    "INSERT INTO users (name, provider, subject, account_name, created_at)
                     VALUES (?, ?, ?, ?, ?) RETURNING id",
                )
                .bind(&u.name)
                .bind(&u.provider)
                .bind(&u.subject)
                .bind(&u.account_name)
                .bind(first_guess)
                .fetch_one(&mut *tx)
                .await;
                match result {
                    Err(e) if is_unique_violation_on(&e, "users.name") => {
                        bail!("the name {} is already used by another account", u.name)
                    }
                    other => {
                        created += 1;
                        other?
                    }
                }
            }
        };
        if u.hidden {
            sqlx::query("INSERT INTO hidden_players (user_id, edition) VALUES (?, ?)")
                .bind(id)
                .bind(edition)
                .execute(&mut *tx)
                .await?;
        }
        for (day, minutes, at) in &u.guesses {
            sqlx::query(
                "INSERT INTO guesses (user_id, edition, day, guess_minutes, created_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(edition)
            .bind(day)
            .bind(minutes)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok((created, reused))
}
