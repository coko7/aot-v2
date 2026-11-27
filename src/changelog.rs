//! Release notes for players, from `changelog.toml`, compiled into the binary.

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::LazyLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
pub struct Release {
    pub version: String,
    pub date: toml::value::Datetime,
    /// Notes per language code.
    #[serde(flatten)]
    notes: HashMap<String, Vec<String>>,
}

impl Release {
    pub fn notes(&self, lang: &str) -> &[String] {
        self.notes
            .get(lang)
            .or_else(|| self.notes.get("en"))
            .map_or(&[], Vec::as_slice)
    }
}

/// Newest first.
pub static RELEASES: LazyLock<Vec<Release>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct File {
        release: Vec<Release>,
    }
    let file: File =
        toml::from_str(include_str!("../changelog.toml")).unwrap_or_else(|e| panic!("changelog.toml: {e}"));
    file.release
});

#[cfg(test)]
mod tests {
    use super::*;

    fn semver(v: &str) -> (u32, u32, u32) {
        let parts: Vec<u32> = v.split('.').map(|p| p.parse().expect("version numbers")).collect();
        match parts[..] {
            [major, minor, patch] => (major, minor, patch),
            _ => panic!("{v} is not major.minor.patch"),
        }
    }

    #[test]
    fn newest_release_is_the_crate_version() {
        assert_eq!(
            RELEASES[0].version, VERSION,
            "Cargo.toml and changelog.toml disagree: bump both in the same PR"
        );
    }

    #[test]
    fn releases_are_newest_first_with_english_notes() {
        for pair in RELEASES.windows(2) {
            assert!(
                semver(&pair[0].version) > semver(&pair[1].version),
                "{} is listed before {}",
                pair[0].version,
                pair[1].version
            );
        }
        for r in RELEASES.iter() {
            assert!(
                r.date.date.is_some() && r.date.time.is_none(),
                "{}: date must be YYYY-MM-DD",
                r.version
            );
            assert!(
                r.notes.get("en").is_some_and(|n| !n.is_empty()),
                "{} has no English notes",
                r.version
            );
        }
    }

    #[test]
    fn missing_language_falls_back_to_english() {
        assert_eq!(RELEASES[0].notes("xx"), RELEASES[0].notes("en"));
    }
}
