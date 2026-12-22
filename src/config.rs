use anyhow::Context;
use std::path::PathBuf;

/// Runtime configuration, read from environment variables (see `.env.example`).
#[derive(Debug, Clone)]
pub struct Config {
    pub listen: String,
    /// Public URL without trailing slash, e.g. `https://aot.example.com`.
    pub base_url: String,
    /// Holds `aot.db` and `pictures/`.
    pub data_dir: PathBuf,
    pub static_dir: PathBuf,
    pub discord: Option<OAuthCreds>,
    pub github: Option<OAuthCreds>,
    pub microsoft: Option<OAuthCreds>,
    /// No new accounts from this instant on (`AOT_SIGNUPS_CLOSE_AT`, RFC 3339). Existing accounts still log in.
    pub signups_close_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Debug builds only: pretend the current time is this (`AOT_FAKE_NOW`, RFC 3339).
    pub fake_now: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone)]
pub struct OAuthCreds {
    pub client_id: String,
    pub client_secret: String,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let var = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        let creds = |name: &str| {
            Some(OAuthCreds {
                client_id: var(&format!("AOT_{name}_CLIENT_ID"))?,
                client_secret: var(&format!("AOT_{name}_CLIENT_SECRET"))?,
            })
        };

        let fake_now = if cfg!(debug_assertions) {
            var("AOT_FAKE_NOW")
                .map(|v| chrono::DateTime::parse_from_rfc3339(&v).map(|d| d.to_utc()))
                .transpose()
                .context("AOT_FAKE_NOW must be RFC 3339, e.g. 2026-12-05T10:00:00Z")?
        } else {
            None
        };

        let signups_close_at = var("AOT_SIGNUPS_CLOSE_AT")
            .map(|v| chrono::DateTime::parse_from_rfc3339(&v).map(|d| d.to_utc()))
            .transpose()
            .context("AOT_SIGNUPS_CLOSE_AT must be RFC 3339, e.g. 2026-12-10T05:00:00Z")?;

        Ok(Self {
            listen: var("AOT_LISTEN").unwrap_or_else(|| "127.0.0.1:7878".into()),
            base_url: var("AOT_BASE_URL")
                .unwrap_or_else(|| "http://localhost:7878".into())
                .trim_end_matches('/')
                .to_owned(),
            data_dir: var("AOT_DATA_DIR").unwrap_or_else(|| "data".into()).into(),
            static_dir: var("AOT_STATIC_DIR").unwrap_or_else(|| "static".into()).into(),
            discord: creds("DISCORD"),
            github: creds("GITHUB"),
            microsoft: creds("MICROSOFT"),
            signups_close_at,
            fake_now,
        })
    }

    pub fn secure_cookies(&self) -> bool {
        self.base_url.starts_with("https://")
    }

    pub fn pictures_dir(&self) -> PathBuf {
        self.data_dir.join("pictures")
    }
}
