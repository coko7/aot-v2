//! Game rules: editions, unlock schedule, scoring. Pure functions, no I/O.

use chrono::{DateTime, Duration, TimeZone, Utc};
use std::sync::LazyLock;

pub const DAYS: u32 = 25;

#[derive(Debug, Clone, Copy)]
pub enum Formula {
    /// v1 formula: `max · (1 − (diff / divider)^exponent)`.
    Power { exponent: f64, divider: f64 },
    /// `max · e^(−diff / tau)`.
    Exp { tau: f64 },
}

#[derive(Debug)]
pub struct Edition {
    pub year: i32,
    /// Day 1 unlocks at this instant; day N unlocks N−1 days later.
    pub starts_at: DateTime<Utc>,
    /// Guesses are accepted strictly before this instant.
    pub ends_at: DateTime<Utc>,
    pub max_points: f64,
    pub formula: Formula,
    /// Measure the time difference around the clock (23:00 vs 01:00 = 2h).
    pub wraparound: bool,
    /// Flat bonus for a guess made before the next picture unlocks.
    pub same_day_bonus: u32,
}

fn utc(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
}

/// All editions, oldest first. The last one is the current edition.
/// Times are UTC: 05:00 UTC = 06:00 CET; 23:00 UTC on Dec 25 = midnight CET.
pub static EDITIONS: LazyLock<Vec<Edition>> = LazyLock::new(|| {
    vec![
        Edition {
            year: 2025,
            starts_at: utc(2025, 12, 1, 5),
            ends_at: utc(2025, 12, 25, 23),
            max_points: 200.0,
            formula: Formula::Power {
                exponent: 0.75,
                divider: 1440.0,
            },
            wraparound: false,
            same_day_bonus: 0,
        },
        Edition {
            year: 2026,
            starts_at: utc(2026, 12, 1, 5),
            ends_at: utc(2026, 12, 25, 23),
            max_points: 200.0,
            // Calibrated on the 2025 guesses: the median error was 82 min, which scores ~100 with tau 120.
            formula: Formula::Exp { tau: 120.0 },
            wraparound: true,
            same_day_bonus: 20,
        },
    ]
});

pub fn current() -> &'static Edition {
    EDITIONS.last().expect("at least one edition")
}

pub fn edition(year: i32) -> Option<&'static Edition> {
    EDITIONS.iter().find(|e| e.year == year)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Upcoming,
    Running,
    Over,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Score {
    pub base: u32,
    pub bonus: u32,
}

impl Score {
    pub fn total(self) -> u32 {
        self.base + self.bonus
    }
}

impl Edition {
    pub fn phase(&self, now: DateTime<Utc>) -> Phase {
        if now < self.starts_at {
            Phase::Upcoming
        } else if now < self.ends_at {
            Phase::Running
        } else {
            Phase::Over
        }
    }

    pub fn unlock_at(&self, day: u32) -> DateTime<Utc> {
        self.starts_at + Duration::days(i64::from(day) - 1)
    }

    /// The single gate for viewing a day: valid day number and its unlock time has passed.
    pub fn is_unlocked(&self, day: u32, now: DateTime<Utc>) -> bool {
        (1..=DAYS).contains(&day) && now >= self.unlock_at(day)
    }

    /// The single gate for guessing: the day is unlocked and the edition has not ended.
    pub fn accepts_guess(&self, day: u32, now: DateTime<Utc>) -> bool {
        self.is_unlocked(day, now) && now < self.ends_at
    }

    /// Next instant something unlocks (game start or next day), if any.
    pub fn next_unlock(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        (1..=DAYS).map(|d| self.unlock_at(d)).find(|t| *t > now)
    }

    /// Highest day number currently visible (0 before the start).
    pub fn last_unlocked_day(&self, now: DateTime<Utc>) -> u32 {
        (1..=DAYS).filter(|d| self.is_unlocked(*d, now)).max().unwrap_or(0)
    }

    pub fn max_total(&self) -> u32 {
        DAYS * (self.max_points as u32 + self.same_day_bonus)
    }

    pub fn score(&self, day: u32, answer: u32, guess: u32, guessed_at: DateTime<Utc>) -> Score {
        let diff = f64::from(diff_minutes(answer, guess, self.wraparound));
        let base = match self.formula {
            Formula::Power { exponent, divider } => self.max_points * (1.0 - (diff / divider).powf(exponent)),
            Formula::Exp { tau } => self.max_points * (-diff / tau).exp(),
        };
        let same_day = guessed_at < self.unlock_at(day + 1);
        Score {
            // Truncation matches v1, so 2025 scores stay identical.
            base: base.max(0.0) as u32,
            bonus: if same_day { self.same_day_bonus } else { 0 },
        }
    }
}

pub fn diff_minutes(a: u32, b: u32, wraparound: bool) -> u32 {
    let d = a.abs_diff(b);
    if wraparound { d.min(1440 - d) } else { d }
}

/// Parses "HH:MM" (optionally ":SS", ignored) into minutes since midnight.
pub fn parse_hm(s: &str) -> Option<u32> {
    let mut parts = s.trim().split(':');
    let (h, m) = (parts.next()?, parts.next()?);
    let num = |p: &str| {
        (!p.is_empty() && p.len() <= 2 && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse::<u32>().ok())
            .flatten()
    };
    let (h, m) = (num(h)?, num(m)?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

pub fn fmt_hm(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Wall clock with an optional offset, so a debug build can pretend to be in December.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    offset: Duration,
}

impl Clock {
    pub fn system() -> Self {
        Self {
            offset: Duration::zero(),
        }
    }

    /// A clock that reads `fake` right now and keeps ticking from there.
    pub fn starting_at(fake: DateTime<Utc>) -> Self {
        Self {
            offset: fake - Utc::now(),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        Utc::now() + self.offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e2025() -> &'static Edition {
        edition(2025).unwrap()
    }

    fn e2026() -> &'static Edition {
        edition(2026).unwrap()
    }

    #[test]
    fn v1_scores_are_reproduced() {
        let e = e2025();
        let at = e.ends_at; // no bonus in 2025 anyway
        assert_eq!(e.score(1, 0, 0, at).base, 200);
        assert_eq!(e.score(1, 0, 24 * 60 - 1, at).base, 0);
        assert_eq!(e.score(1, 12 * 60, 0, at).base, 81);
        assert_eq!(e.score(1, 75, 0, at).base, 178);
        // no wraparound in 2025: 01:00 vs 23:00 is 22h
        assert_eq!(e.score(1, 60, 23 * 60, at).base, e.score(1, 0, 22 * 60, at).base);
    }

    #[test]
    fn exp_scores_and_wraparound() {
        let e = e2026();
        let late = e.ends_at;
        assert_eq!(e.score(1, 600, 600, late).base, 200);
        assert_eq!(e.score(1, 600, 660, late).base, 121); // 1h off
        assert_eq!(e.score(1, 600, 682, late).base, 100); // 2025 median error (82 min) scores ~half
        assert_eq!(e.score(1, 60, 23 * 60, late), e.score(1, 600, 720, late)); // 2h either way
        assert!(e.score(1, 0, 720, late).base <= 1);
    }

    #[test]
    fn same_day_bonus_until_next_unlock() {
        let e = e2026();
        let day3 = e.unlock_at(3);
        assert_eq!(e.score(3, 0, 0, day3).bonus, 20);
        assert_eq!(e.score(3, 0, 0, e.unlock_at(4) - Duration::seconds(1)).bonus, 20);
        assert_eq!(e.score(3, 0, 0, e.unlock_at(4)).bonus, 0);
        assert_eq!(e.score(25, 0, 0, e.ends_at - Duration::seconds(1)).bonus, 20);
        assert_eq!(e2025().score(3, 0, 0, e2025().unlock_at(3)).bonus, 0);
    }

    #[test]
    fn unlock_gates() {
        let e = e2026();
        let before = e.starts_at - Duration::seconds(1);
        assert_eq!(e.phase(before), Phase::Upcoming);
        assert!(!e.is_unlocked(1, before));
        assert!(e.is_unlocked(1, e.starts_at));
        // day 2 at 04:59 UTC on Dec 2 (05:59 CET) is still locked: the v1 early-access bug
        assert!(!e.is_unlocked(2, utc(2026, 12, 2, 4) + Duration::minutes(59)));
        assert!(e.is_unlocked(2, utc(2026, 12, 2, 5)));
        assert!(!e.is_unlocked(0, e.ends_at) && !e.is_unlocked(26, e.ends_at));
        assert!(e.accepts_guess(25, e.ends_at - Duration::seconds(1)));
        assert!(!e.accepts_guess(25, e.ends_at));
        assert_eq!(e.phase(e.ends_at), Phase::Over);
        // a whole year later the game is still over (v1 bug: month was ignored)
        assert_eq!(e.phase(utc(2027, 12, 20, 12)), Phase::Over);
        assert_eq!(e.last_unlocked_day(before), 0);
        assert_eq!(e.last_unlocked_day(e.ends_at), 25);
        assert_eq!(e.next_unlock(before), Some(e.starts_at));
        assert_eq!(e.next_unlock(e.unlock_at(25)), None);
    }

    #[test]
    fn parse_and_format_times() {
        assert_eq!(parse_hm("00:00"), Some(0));
        assert_eq!(parse_hm("23:59"), Some(1439));
        assert_eq!(parse_hm("7:05"), Some(425));
        assert_eq!(parse_hm("07:05:30"), Some(425));
        for bad in ["24:00", "12:60", "+1:00", "12", "", "ab:cd", "123:00", "12:"] {
            assert_eq!(parse_hm(bad), None, "{bad}");
        }
        assert_eq!(fmt_hm(425), "07:05");
        assert_eq!(e2026().max_total(), 5500);
    }
}
