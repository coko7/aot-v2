//! Random alliterative player names like `brave-badger`.

use rand::seq::IndexedRandom;

const ADJECTIVES: &str = include_str!("../names/adjectives.txt");
const ANIMALS: &str = include_str!("../names/animals.txt");

fn words(list: &'static str) -> impl Iterator<Item = &'static str> {
    list.lines().map(str::trim).filter(|w| !w.is_empty())
}

pub fn random_name() -> String {
    let mut rng = rand::rng();
    let animals: Vec<_> = words(ANIMALS).collect();
    let animal = animals.choose(&mut rng).expect("animal list is not empty");
    let adjectives: Vec<_> = words(ADJECTIVES)
        .filter(|a| a.as_bytes()[0] == animal.as_bytes()[0])
        .collect();
    let adjective = adjectives
        .choose(&mut rng)
        .expect("tests guarantee an adjective for every animal letter");
    format!("{adjective}-{animal}")
}

/// Rules for chosen display names: 3–24 ASCII letters, digits, '_' or '-'.
pub fn is_valid_name(name: &str) -> bool {
    (3..=24).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn lists_are_clean() {
        for list in [ADJECTIVES, ANIMALS] {
            let all: Vec<_> = words(list).collect();
            let unique: HashSet<_> = all.iter().collect();
            assert_eq!(all.len(), unique.len(), "duplicate word");
            assert!(
                all.iter().all(|w| w.bytes().all(|b| b.is_ascii_lowercase())),
                "word not lowercase a-z"
            );
        }
    }

    #[test]
    fn every_animal_has_an_alliterative_adjective() {
        for animal in words(ANIMALS) {
            assert!(
                words(ADJECTIVES).any(|a| a.as_bytes()[0] == animal.as_bytes()[0]),
                "no adjective for {animal}"
            );
        }
    }

    #[test]
    fn generated_names_alliterate_and_are_valid() {
        for _ in 0..200 {
            let name = random_name();
            let (adj, animal) = name.split_once('-').unwrap();
            assert_eq!(adj.as_bytes()[0], animal.as_bytes()[0]);
            assert!(is_valid_name(&name), "{name}");
        }
    }

    #[test]
    fn name_rules() {
        assert!(is_valid_name("brave-badger") && is_valid_name("Bob_42"));
        assert!(
            !is_valid_name("ab")
                && !is_valid_name("way-too-long-name-here-ok")
                && !is_valid_name("bob smith")
                && !is_valid_name("élise")
        );
    }
}
