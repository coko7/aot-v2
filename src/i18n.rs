//! Translations from `locales/*.toml`, compiled into the binary. Missing keys fall back to English.
//! To add a language: add `locales/<lang>.toml`, list it in `CATALOG_SOURCES`, add `templates/about_<lang>.html`.

use std::collections::HashMap;
use std::sync::LazyLock;

const CATALOG_SOURCES: &[(&str, &str)] = &[
    ("en", include_str!("../locales/en.toml")),
    ("fr", include_str!("../locales/fr.toml")),
];

type Catalog = HashMap<String, String>;

static CATALOGS: LazyLock<HashMap<&'static str, Catalog>> = LazyLock::new(|| {
    CATALOG_SOURCES
        .iter()
        .map(|(lang, src)| {
            let table: toml::Table = toml::from_str(src).unwrap_or_else(|e| panic!("locales/{lang}.toml: {e}"));
            let mut catalog = Catalog::new();
            flatten("", &table, &mut catalog);
            (*lang, catalog)
        })
        .collect()
});

fn flatten(prefix: &str, table: &toml::Table, out: &mut Catalog) {
    for (key, value) in table {
        let key = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::Table(t) => flatten(&key, t, out),
            toml::Value::String(s) => {
                out.insert(key, s.clone());
            }
            other => panic!("translation {key} is not a string: {other}"),
        }
    }
}

/// Translator for one language, handed to every template as `t`.
#[derive(Debug, Clone, Copy)]
pub struct Tr {
    pub lang: &'static str,
}

impl Tr {
    pub fn get(&self, key: &str) -> &'static str {
        let catalogs: &'static HashMap<&'static str, Catalog> = &CATALOGS;
        catalogs[self.lang]
            .get(key)
            .or_else(|| catalogs["en"].get(key))
            .map(String::as_str)
            .unwrap_or("[missing translation]")
    }

    /// The language with this code, if it is supported.
    pub fn from_code(code: &str) -> Option<Self> {
        CATALOG_SOURCES
            .iter()
            .find(|(l, _)| *l == code)
            .map(|(lang, _)| Self { lang })
    }

    /// Picks the first supported language of an `Accept-Language` header (browsers list them by preference).
    pub fn from_accept_language(header: Option<&str>) -> Self {
        let lang = header
            .unwrap_or_default()
            .split(',')
            .filter_map(|part| {
                let primary = part.split(';').next()?.trim().split('-').next()?.to_ascii_lowercase();
                CATALOG_SOURCES.iter().map(|(l, _)| *l).find(|l| *l == primary)
            })
            .next()
            .unwrap_or("en");
        Self { lang }
    }
}

/// Every supported language as (code, own name), for the language picker.
pub fn languages() -> Vec<(&'static str, &'static str)> {
    CATALOG_SOURCES
        .iter()
        .map(|(lang, _)| (*lang, Tr { lang }.get("language")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_languages_have_the_same_keys() {
        let en: Vec<_> = CATALOGS["en"].keys().collect();
        for (lang, catalog) in CATALOGS.iter() {
            for key in &en {
                assert!(catalog.contains_key(*key), "{lang} is missing {key}");
            }
            for key in catalog.keys() {
                assert!(CATALOGS["en"].contains_key(key), "{lang} has extra key {key}");
            }
        }
    }

    #[test]
    fn every_edition_has_a_name() {
        for e in crate::game::EDITIONS.iter() {
            let key = format!("edition.y{}", e.year);
            assert!(CATALOGS["en"].contains_key(&key), "add {key} to every locales/*.toml");
        }
    }

    #[test]
    fn accept_language() {
        assert_eq!(Tr::from_accept_language(Some("fr-FR,fr;q=0.9,en;q=0.8")).lang, "fr");
        assert_eq!(Tr::from_accept_language(Some("de-DE,fr;q=0.5")).lang, "fr");
        assert_eq!(Tr::from_accept_language(Some("de-DE")).lang, "en");
        assert_eq!(Tr::from_accept_language(None).lang, "en");
        assert_eq!(Tr { lang: "fr" }.get("index.login"), "Connexion");
    }
}
