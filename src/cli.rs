//! Admin commands: `aot picture ...`, `aot user ...`.

use anyhow::{Context, bail, ensure};
use clap::Subcommand;
use exif::{Exif, In, Reader, Tag, Value};
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader};
use rand::RngExt;
use rand::distr::Alphanumeric;
use sqlx::SqlitePool;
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
    /// Hide a user from the leaderboard.
    Hide { name: String },
    /// Show a hidden user on the leaderboard again.
    Unhide { name: String },
    /// Change a user's public name.
    Rename { name: String, new_name: String },
    /// Give a password account a new random password and print it.
    ResetPassword { name: String },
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
                "{:>4}  {:<24} {:<10} {:<30} hidden",
                "id", "name", "provider", "account"
            );
            for u in db::users(pool).await? {
                println!(
                    "{:>4}  {:<24} {:<10} {:<30} {}",
                    u.id,
                    u.name,
                    u.provider,
                    u.account_name,
                    if u.hidden { "yes" } else { "" }
                );
            }
        }
        UserCmd::Hide { name } => db::set_hidden(pool, find(name).await?.id, true).await?,
        UserCmd::Unhide { name } => db::set_hidden(pool, find(name).await?.id, false).await?,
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
    }
    Ok(())
}
