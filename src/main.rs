mod changelog;
mod cli;
mod config;
mod db;
mod game;
mod i18n;
mod names;
mod web;

use clap::{Parser, Subcommand};
use std::io::IsTerminal;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "aot", version, about = "Advent of Time: web server and admin commands")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web server (default).
    Serve,
    /// Import and edit daily pictures.
    #[command(subcommand)]
    Picture(cli::PictureCmd),
    /// Manage players.
    #[command(subcommand)]
    User(cli::UserCmd),
    /// Write a consistent copy of the database to PATH (must not exist yet).
    Backup { path: PathBuf },
    /// Import players, pictures and guesses of a past edition from the v1 JSON files.
    ImportV1(cli::ImportV1),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("aot=info,tower_http=info")),
        )
        // No colour codes in `docker logs` or files.
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let cli = Cli::parse();
    let config = config::Config::from_env()?;
    let pool = db::connect(&config.data_dir).await?;

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => web::serve(config, pool).await,
        Command::Picture(cmd) => cli::picture(cmd, &config, &pool).await,
        Command::User(cmd) => cli::user(cmd, &pool).await,
        Command::ImportV1(args) => cli::import_v1(args, &config, &pool).await,
        Command::Backup { path } => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            db::backup(&pool, &path).await?;
            println!("Backup written to {}", path.display());
            Ok(())
        }
    }
}
