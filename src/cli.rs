//! Admin commands: `aot picture ...`, `aot user ...`.

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use exif::{Exif, In, Reader, Tag, Value};
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader};
use rand::RngExt;
use rand::distr::Alphanumeric;
use serde::Deserialize;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::db::{self, Picture};
use crate::game::{self, Edition};
use crate::{names, web};

const MAX_WIDTH: u32 = 1600;

#[derive(Subcommand)]
pub enum PictureCmd {
    /// Import a photo for a day: reads the answer from EXIF, saves a resized copy without any metadata.
    Import {
        file: PathBuf,
        #[arg(long)]
        day: u32,
        /// Answer as HH:MM (local time where the photo was taken). Overrides the EXIF time.
        #[arg(long)]
        time: Option<String>,
        #[arg(long, default_value = "")]
        date_hint: String,
        #[arg(long, default_value = "")]
        location: String,
        /// Edition year (default: current edition).
        #[arg(long)]
        edition: Option<i32>,
    },
    /// Change the answer or the hints of an imported day.
    Edit {
        #[arg(long)]
        day: u32,
        #[arg(long)]
        time: Option<String>,
        #[arg(long)]
        date_hint: Option<String>,
        #[arg(long)]
        location: Option<String>,
        #[arg(long)]
        edition: Option<i32>,
        /// Change the answer even though players already guessed (changes their scores).
        #[arg(long)]
        force: bool,
    },
    /// List imported pictures.
    List {
        #[arg(long)]
        edition: Option<i32>,
    },
}

#[derive(Subcommand)]
pub enum UserCmd {
    /// List all users.
    List,
    /// Hide a user from one edition's leaderboard.
    Hide {
        name: String,
        /// Edition year (default: current edition).
        #[arg(long)]
        edition: Option<i32>,
    },
    /// Show a hidden user on one edition's leaderboard again.
    Unhide {
        name: String,
        /// Edition year (default: current edition).
        #[arg(long)]
        edition: Option<i32>,
    },
    /// Change a user's public name.
    Rename { name: String, new_name: String },
    /// Give a password account a new random password and print it.
    ResetPassword { name: String },
    /// Delete a user and their guesses in every edition. Cannot be undone.
    Delete {
        name: String,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
    },
}

fn edition_arg(year: Option<i32>) -> anyhow::Result<&'static Edition> {
    match year {
        None => Ok(game::current()),
        Some(y) => game::edition(y).with_context(|| format!("unknown edition {y}")),
    }
}

pub async fn picture(cmd: PictureCmd, config: &Config, pool: &SqlitePool) -> anyhow::Result<()> {
    match cmd {
        PictureCmd::Import {
            file,
            day,
            time,
            date_hint,
            location,
            edition,
        } => {
            let edition = edition_arg(edition)?;
            ensure!(
                (1..=game::DAYS).contains(&day),
                "day must be between 1 and {}",
                game::DAYS
            );
            let exif = Reader::new()
                .read_from_container(&mut std::io::BufReader::new(std::fs::File::open(&file)?))
                .ok();
            let exif_time = exif.as_ref().and_then(print_exif);
            let answer = match time {
                Some(t) => game::parse_hm(&t).with_context(|| format!("--time {t} is not HH:MM"))?,
                None => exif_time.context("no EXIF time in this file: pass --time HH:MM")?,
            };

            let existing = db::picture(pool, edition.year, day).await?;
            let guesses = db::guess_count(pool, edition.year, day).await?;
            if existing.is_some() && guesses > 0 {
                bail!(
                    "day {day} already has {guesses} guesses; replacing its picture would change their scores. Use `picture edit` for hints."
                );
            }

            let file_name = format!("{}.jpg", random_hex());
            let dest = config.pictures_dir().join(&file_name);
            let (width, height) = tokio::task::spawn_blocking(move || reencode(&file, &dest)).await??;
            db::upsert_picture(
                pool,
                &Picture {
                    edition: edition.year,
                    day,
                    file: file_name.clone(),
                    answer_minutes: answer,
                    date_hint,
                    location_hint: location,
                },
            )
            .await?;
            if let Some(old) = existing {
                std::fs::remove_file(config.pictures_dir().join(old.file)).ok();
            }
            println!(
                "Imported day {day} of {}: answer {}, saved as {file_name} ({width}x{height}).",
                edition.year,
                game::fmt_hm(answer)
            );
        }
        PictureCmd::Edit {
            day,
            time,
            date_hint,
            location,
            edition,
            force,
        } => {
            let edition = edition_arg(edition)?;
            let mut picture = db::picture(pool, edition.year, day)
                .await?
                .with_context(|| format!("day {day} is not imported"))?;
            if let Some(t) = time {
                let answer = game::parse_hm(&t).with_context(|| format!("--time {t} is not HH:MM"))?;
                let guesses = db::guess_count(pool, edition.year, day).await?;
                if answer != picture.answer_minutes && guesses > 0 && !force {
                    bail!(
                        "{guesses} players already guessed day {day}; changing the answer changes their scores. Re-run with --force if intended."
                    );
                }
                picture.answer_minutes = answer;
            }
            picture.date_hint = date_hint.unwrap_or(picture.date_hint);
            picture.location_hint = location.unwrap_or(picture.location_hint);
            db::upsert_picture(pool, &picture).await?;
            println!(
                "Day {day}: answer {}, date hint {:?}, location {:?}",
                game::fmt_hm(picture.answer_minutes),
                picture.date_hint,
                picture.location_hint
            );
        }
        PictureCmd::List { edition } => {
            let edition = edition_arg(edition)?;
            println!(
                "{:>3}  {:<6} {:>7}  {:<20} {:<20} file",
                "day", "answer", "guesses", "date hint", "location"
            );
            for p in db::pictures(pool, edition.year).await? {
                let guesses = db::guess_count(pool, edition.year, p.day).await?;
                println!(
                    "{:>3}  {:<6} {guesses:>7}  {:<20} {:<20} {}",
                    p.day,
                    game::fmt_hm(p.answer_minutes),
                    p.date_hint,
                    p.location_hint,
                    p.file
                );
            }
        }
    }
    Ok(())
}

/// Prints what the photo's metadata says and returns the local time it was taken, in minutes.
fn print_exif(exif: &Exif) -> Option<u32> {
    let datetime = ascii(exif, Tag::DateTimeOriginal);
    let offset = ascii(exif, Tag::OffsetTimeOriginal);
    println!("EXIF DateTimeOriginal:   {}", datetime.as_deref().unwrap_or("-"));
    println!(
        "EXIF OffsetTimeOriginal: {}",
        offset
            .as_deref()
            .unwrap_or("- (camera clock zone unknown: double-check the time)")
    );
    match gps(exif) {
        Some((lat, lon)) => println!(
            "EXIF GPS:                {lat:.5}, {lon:.5}  https://www.openstreetmap.org/?mlat={lat:.5}&mlon={lon:.5}&zoom=12"
        ),
        None => println!("EXIF GPS:                -"),
    }
    // "2025:07:12 14:32:05" -> time part
    datetime.and_then(|dt| game::parse_hm(dt.split_whitespace().nth(1)?))
}

fn ascii(exif: &Exif, tag: Tag) -> Option<String> {
    match &exif.get_field(tag, In::PRIMARY)?.value {
        Value::Ascii(values) => values.first().map(|v| String::from_utf8_lossy(v).trim().to_owned()),
        _ => None,
    }
}

fn gps(exif: &Exif) -> Option<(f64, f64)> {
    let coord = |tag: Tag, ref_tag: Tag, negative: &str| {
        let Value::Rational(v) = &exif.get_field(tag, In::PRIMARY)?.value else {
            return None;
        };
        let degrees = v.first()?.to_f64() + v.get(1)?.to_f64() / 60.0 + v.get(2)?.to_f64() / 3600.0;
        Some(if ascii(exif, ref_tag)? == negative {
            -degrees
        } else {
            degrees
        })
    };
    Some((
        coord(Tag::GPSLatitude, Tag::GPSLatitudeRef, "S")?,
        coord(Tag::GPSLongitude, Tag::GPSLongitudeRef, "W")?,
    ))
}

/// Decodes, applies the EXIF rotation, shrinks to MAX_WIDTH and writes a fresh JPEG.
/// The output has no metadata at all (no time, no GPS); the random file name hides the original one.
fn reencode(src: &Path, dest: &Path) -> anyhow::Result<(u32, u32)> {
    let mut decoder = ImageReader::open(src)?.with_guessed_format()?.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    if img.width() > MAX_WIDTH {
        img = img.resize(MAX_WIDTH, u32::MAX, FilterType::Lanczos3);
    }
    let out = std::io::BufWriter::new(std::fs::File::create(dest)?);
    DynamicImage::ImageRgb8(img.to_rgb8())
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(out, 85))?;
    Ok((img.width(), img.height()))
}

fn random_hex() -> String {
    rand::random::<[u8; 16]>().iter().map(|b| format!("{b:02x}")).collect()
}

pub async fn user(cmd: UserCmd, pool: &SqlitePool) -> anyhow::Result<()> {
    let find = |name: String| async move {
        db::user_by_name(pool, &name)
            .await?
            .with_context(|| format!("no user named {name}"))
    };
    match cmd {
        UserCmd::List => {
            println!(
                "{:>4}  {:<24} {:<10} {:<30} hidden in",
                "id", "name", "provider", "account"
            );
            let hidden = db::hidden_players(pool).await?;
            for u in db::users(pool).await? {
                let years: Vec<String> = hidden
                    .iter()
                    .filter(|&&(id, _)| id == u.id)
                    .map(|(_, year)| year.to_string())
                    .collect();
                println!(
                    "{:>4}  {:<24} {:<10} {:<30} {}",
                    u.id,
                    u.name,
                    u.provider,
                    u.account_name,
                    years.join(", ")
                );
            }
        }
        UserCmd::Hide { name, edition } => {
            db::set_hidden(pool, find(name).await?.id, edition_arg(edition)?.year, true).await?
        }
        UserCmd::Unhide { name, edition } => {
            db::set_hidden(pool, find(name).await?.id, edition_arg(edition)?.year, false).await?
        }
        UserCmd::Rename { name, new_name } => {
            ensure!(
                names::is_valid_name(&new_name),
                "names are 3-24 characters: letters, digits, '_' or '-'"
            );
            ensure!(
                db::rename(pool, find(name).await?.id, &new_name).await?,
                "the name {new_name} is already taken"
            );
        }
        UserCmd::ResetPassword { name } => {
            let user = find(name).await?;
            ensure!(
                user.provider == "password",
                "{} logs in with {}, not a password",
                user.name,
                user.provider
            );
            let password: String = rand::rng().sample_iter(Alphanumeric).take(16).map(char::from).collect();
            db::set_password_hash(pool, user.id, &web::hash_password(password.clone()).await?).await?;
            println!(
                "New password for {} (login {}): {password}",
                user.name, user.account_name
            );
        }
        UserCmd::Delete { name, yes } => {
            let user = find(name).await?;
            ensure!(
                yes,
                "this deletes {} ({}) and all their guesses, in every edition, for good. Run again with --yes",
                user.name,
                user.provider
            );
            let guesses = db::delete_user(pool, user.id).await?;
            println!("Deleted {} and their {guesses} guesses.", user.name);
        }
    }
    Ok(())
}

/// Arguments of `aot import-v1`.
#[derive(clap::Args)]
pub struct ImportV1 {
    /// v1 users.json. Token fields are never read, but empty them before copying the file around.
    #[arg(long)]
    users: PathBuf,
    /// v1 pictures.json.
    #[arg(long)]
    pictures: PathBuf,
    /// Folder holding the v1 picture files (matched by file name).
    #[arg(long)]
    images: PathBuf,
    #[arg(long, default_value_t = 2025)]
    edition: i32,
}

#[derive(Deserialize)]
struct V1User {
    id: String,
    username: String,
    /// May be null (redacted); filled in again at the next OAuth login.
    oauth_username: Option<String>,
    oauth_provider: String,
    hidden: bool,
    guess_data: HashMap<u32, V1Guess>,
}

#[derive(Deserialize)]
struct V1Guess {
    taken_at: DateTime<Utc>,
    hm: (u32, u32),
}

#[derive(Deserialize)]
struct V1Picture {
    id: u32,
    path: PathBuf,
    original_date: String,
    time_taken: String,
    #[serde(default)]
    location: Option<String>,
}

/// Imports a v1 edition: players keep their name and login, their guesses and the pictures become an archive.
pub async fn import_v1(args: ImportV1, config: &Config, pool: &SqlitePool) -> anyhow::Result<()> {
    let edition = edition_arg(Some(args.edition))?;
    ensure!(
        db::pictures(pool, edition.year).await?.is_empty(),
        "edition {} was already imported",
        edition.year
    );
    let v1_users: Vec<V1User> =
        serde_json::from_str(&std::fs::read_to_string(&args.users)?).context("parsing the users file")?;
    let v1_pictures: Vec<V1Picture> =
        serde_json::from_str(&std::fs::read_to_string(&args.pictures)?).context("parsing the pictures file")?;

    // Validate everything before touching the database or the pictures folder.
    let mut sources = Vec::new();
    let mut pictures = Vec::new();
    for p in &v1_pictures {
        ensure!((1..=game::DAYS).contains(&p.id), "picture day {} is out of range", p.id);
        let answer =
            game::parse_hm(&p.time_taken).with_context(|| format!("day {}: bad time {}", p.id, p.time_taken))?;
        let src = args
            .images
            .join(p.path.file_name().with_context(|| format!("day {}: bad path", p.id))?);
        ensure!(src.is_file(), "day {}: missing image {}", p.id, src.display());
        sources.push(src);
        pictures.push(Picture {
            edition: edition.year,
            day: p.id,
            file: format!("{}.jpg", random_hex()),
            answer_minutes: answer,
            date_hint: p.original_date.clone(),
            location_hint: p.location.clone().unwrap_or_default(),
        });
    }
    let days: HashSet<u32> = pictures.iter().map(|p| p.day).collect();
    let mut users = Vec::new();
    let mut taken_names = Vec::new();
    for u in v1_users {
        for (day, g) in &u.guess_data {
            ensure!(
                days.contains(day),
                "{} guessed day {day}, which has no picture",
                u.username
            );
            ensure!(
                g.hm.0 < 24 && g.hm.1 < 60,
                "{} has an invalid guess for day {day}",
                u.username
            );
        }
        let new_player = db::user_by_identity(pool, &u.oauth_provider, &u.id).await?.is_none();
        if new_player && db::user_by_name(pool, &u.username).await?.is_some() {
            taken_names.push(u.username.clone());
        }
        users.push(db::ImportUser {
            guesses: u
                .guess_data
                .into_iter()
                .map(|(day, g)| (day, g.hm.0 * 60 + g.hm.1, g.taken_at))
                .collect(),
            provider: u.oauth_provider,
            subject: u.id,
            name: u.username,
            account_name: u.oauth_username.unwrap_or_default(),
            hidden: u.hidden,
        });
    }
    ensure!(
        taken_names.is_empty(),
        "these names already belong to other accounts, rename those accounts first: {}",
        taken_names.join(", ")
    );

    // v1 pictures were already resized and stripped of metadata by its import script: a plain copy is enough.
    std::fs::create_dir_all(config.pictures_dir())?;
    for (src, p) in sources.iter().zip(&pictures) {
        std::fs::copy(src, config.pictures_dir().join(&p.file))?;
    }
    let result = db::import_edition(pool, edition.year, &pictures, &users).await;
    if result.is_err() {
        for p in &pictures {
            std::fs::remove_file(config.pictures_dir().join(&p.file)).ok();
        }
    }
    let (created, reused) = result?;
    let guesses: usize = users.iter().map(|u| u.guesses.len()).sum();
    println!(
        "Imported edition {}: {} pictures, {guesses} guesses, {created} new players, {reused} existing players.",
        edition.year,
        pictures.len()
    );
    println!("Top 5 with the {} scoring rules:", edition.year);
    for (i, s) in web::standings(pool, edition)
        .await?
        .iter()
        .filter(|s| !s.hidden)
        .take(5)
        .enumerate()
    {
        println!("{:>3}. {:<24} {:>5}", i + 1, s.name, s.total);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const USERS: &str = r#"[
      {"id": "42", "username": "many-bun", "oauth_username": "bob", "oauth_provider": "github", "hidden": false,
       "access_token": "", "access_token_expire_at": null, "refresh_token": null,
       "guess_data": {"1": {"taken_at": "2025-12-01T09:36:11.094118662Z", "hm": [8, 16]}}},
      {"id": "7", "username": "quiet-rook", "oauth_username": null, "oauth_provider": "discord", "hidden": true,
       "access_token": "", "access_token_expire_at": null, "refresh_token": null, "guess_data": {}}
    ]"#;
    const PICTURES: &str = r#"[{"id": 1, "path": "day-pics/01.jpg", "original_date": "Mid-November",
                               "time_taken": "07:01", "location": "Up North"}]"#;

    fn test_config(dir: &Path) -> Config {
        Config {
            listen: String::new(),
            base_url: String::new(),
            data_dir: dir.join("data"),
            static_dir: dir.to_owned(),
            discord: None,
            github: None,
            microsoft: None,
            fake_now: None,
        }
    }

    #[tokio::test]
    async fn answers_are_locked_once_players_guessed() {
        let pool = db::connect_memory().await;
        let dir = std::env::temp_dir().join(format!("aot-picture-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("new.jpg"), b"not a jpeg").unwrap();
        let config = test_config(&dir);
        let year = game::current().year;
        let old = Picture {
            edition: year,
            day: 1,
            file: "old.jpg".into(),
            answer_minutes: 10 * 60,
            date_hint: String::new(),
            location_hint: String::new(),
        };
        db::upsert_picture(&pool, &old).await.unwrap();
        let player = db::create_user(&pool, "password", "a@example.com", "a@example.com", None)
            .await
            .unwrap();
        db::insert_guess(&pool, player.id, year, 1, 10 * 60 + 5, Utc::now())
            .await
            .unwrap();
        let answer = || async { db::picture(&pool, year, 1).await.unwrap().unwrap().answer_minutes };
        let edit = |time: Option<&str>, force| PictureCmd::Edit {
            day: 1,
            time: time.map(Into::into),
            date_hint: None,
            location: Some("Lisbon".into()),
            edition: None,
            force,
        };
        let replace = PictureCmd::Import {
            file: dir.join("new.jpg"),
            day: 1,
            time: Some("11:00".into()),
            date_hint: String::new(),
            location: String::new(),
            edition: None,
        };

        let err = picture(replace, &config, &pool).await.unwrap_err();
        assert!(err.to_string().contains("already has 1 guesses"), "{err:#}");
        let err = picture(edit(Some("11:00"), false), &config, &pool).await.unwrap_err();
        assert!(err.to_string().contains("already guessed"), "{err:#}");
        assert_eq!(answer().await, 10 * 60);

        picture(edit(None, false), &config, &pool).await.unwrap(); // hints stay editable
        picture(edit(Some("11:00"), true), &config, &pool).await.unwrap();
        assert_eq!(answer().await, 11 * 60);
    }

    #[tokio::test]
    async fn delete_needs_yes_and_removes_guesses() {
        let pool = db::connect_memory().await;
        let year = game::current().year;
        let picture = Picture {
            edition: year,
            day: 1,
            file: "1.jpg".into(),
            answer_minutes: 600,
            date_hint: String::new(),
            location_hint: String::new(),
        };
        db::upsert_picture(&pool, &picture).await.unwrap();
        let alice = db::create_user(&pool, "password", "a@example.com", "a@example.com", None)
            .await
            .unwrap();
        db::insert_guess(&pool, alice.id, year, 1, 605, Utc::now())
            .await
            .unwrap();
        let delete = |yes| UserCmd::Delete {
            name: alice.name.clone(),
            yes,
        };

        let err = user(delete(false), &pool).await.unwrap_err();
        assert!(err.to_string().contains("--yes"), "{err:#}");
        assert_eq!(db::guess_count(&pool, year, 1).await.unwrap(), 1);

        user(delete(true), &pool).await.unwrap();
        assert!(db::users(&pool).await.unwrap().is_empty());
        assert_eq!(db::guess_count(&pool, year, 1).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn imports_a_v1_export() {
        let pool = db::connect_memory().await;
        let dir = std::env::temp_dir().join(format!("aot-import-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(dir.join("day-pics")).unwrap();
        std::fs::write(dir.join("day-pics/01.jpg"), b"jpeg").unwrap();
        std::fs::write(dir.join("users.json"), USERS).unwrap();
        std::fs::write(dir.join("pictures.json"), PICTURES).unwrap();
        let config = test_config(&dir);
        let args = || ImportV1 {
            users: dir.join("users.json"),
            pictures: dir.join("pictures.json"),
            images: dir.join("day-pics"),
            edition: 2025,
        };
        // The second player already signed in to v2: their account is reused, not duplicated.
        let existing = db::create_user(&pool, "discord", "7", "al", None).await.unwrap();

        import_v1(args(), &config, &pool).await.unwrap();

        let bob = db::user_by_identity(&pool, "github", "42").await.unwrap().unwrap();
        assert_eq!((bob.name.as_str(), bob.account_name.as_str()), ("many-bun", "bob"));
        let guess = db::guess(&pool, bob.id, 2025, 1).await.unwrap().unwrap();
        assert_eq!(guess.guess_minutes, 8 * 60 + 16);
        let picture = db::picture(&pool, 2025, 1).await.unwrap().unwrap();
        assert_eq!(
            (picture.answer_minutes, picture.location_hint.as_str()),
            (7 * 60 + 1, "Up North")
        );
        assert!(config.pictures_dir().join(&picture.file).is_file());
        // 75 minutes off under the 2025 rules: the same 178 points v1 gave
        let score =
            game::edition(2025)
                .unwrap()
                .score(1, picture.answer_minutes, guess.guess_minutes, guess.created_at);
        assert_eq!(score.base, 178);
        assert_eq!(
            db::user_by_identity(&pool, "discord", "7").await.unwrap().unwrap().name,
            existing.name
        );
        assert_eq!(db::users(&pool).await.unwrap().len(), 2);
        assert_eq!(
            db::hidden_players(&pool).await.unwrap(),
            [(existing.id, 2025)],
            "hidden in the imported edition only"
        );

        assert!(
            import_v1(args(), &config, &pool).await.is_err(),
            "a second import is refused"
        );
    }

    #[tokio::test]
    async fn hide_defaults_to_the_current_edition() {
        let pool = db::connect_memory().await;
        let u = db::create_user(&pool, "password", "a@example.com", "a@example.com", None)
            .await
            .unwrap();
        let hide = |edition| UserCmd::Hide {
            name: u.name.clone(),
            edition,
        };
        let unhide = |edition| UserCmd::Unhide {
            name: u.name.clone(),
            edition,
        };
        user(hide(None), &pool).await.unwrap();
        user(hide(Some(2025)), &pool).await.unwrap();
        user(unhide(None), &pool).await.unwrap();
        assert_eq!(db::hidden_players(&pool).await.unwrap(), [(u.id, 2025)]);
        assert!(user(hide(Some(1999)), &pool).await.is_err(), "unknown edition");
    }
}
